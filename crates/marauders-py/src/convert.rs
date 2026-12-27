//! Conversions between Python values and core types.
//!
//! Option dicts come from the Python `Config` class. Every value is checked
//! here, so a bad value is a `ConfigError` and never a panic or an
//! `OverflowError`. Results go back to Python as plain dicts and lists; the
//! Python layer builds the frozen dataclasses from them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use marauders_core::normalize::normalize;
use marauders_core::{
    Cache, Config, ConfigBuilder, Error, FetchPlan, FetchResult, MemoryCache, ResponseParts,
    RobotsMode, Scope, Signals, SiteKind, SkipReason, SsrfMode, StopReason, classify, measure,
    plan,
};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyBool, PyDict, PyList, PyTuple};
use url::Url;

/// Builds a validated core [`Config`] from an option dict.
///
/// # Errors
/// [`Error::Config`] for an unknown name, a value of the wrong type, an
/// unsupported feature (`cache`), or a value out of range.
pub(crate) fn config_from_options(options: &Bound<'_, PyDict>) -> Result<Config, Error> {
    let mut builder = Config::builder();
    let mut use_cache = false;
    let mut max_bytes = DEFAULT_CACHE_MAX_BYTES;
    for (key, value) in options.iter() {
        let name: String = key
            .extract()
            .map_err(|_| Error::Config("option names must be strings".to_owned()))?;
        if name == "cache" {
            use_cache = flag(&name, &value)?;
        }
        if name == "cache_max_bytes" {
            max_bytes = int(&name, &value)?;
        }
        builder = apply(builder, &name, &value)?;
    }
    if use_cache {
        builder = builder.cache(Some(memory_store(max_bytes)?));
    }
    builder.build()
}

/// Entry cap of the in-memory store. Bytes are capped by
/// `cache_max_bytes`.
const MEMORY_CACHE_ENTRIES: usize = 1_000;
/// Default `cache_max_bytes`.
const DEFAULT_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Process-wide in-memory caches, one per `cache_max_bytes` value. Sharing the
/// store is what lets a later call hit an earlier call's entries.
/// Entries stay until evicted; each store is capped at its byte limit.
/// The registry and the process that created it. A forked child must not lock
/// it: the parent may have held the lock at the moment of the fork.
struct Registry {
    owner: u32,
    stores: Mutex<HashMap<u64, Arc<dyn Cache>>>,
}

static MEMORY_STORES: OnceLock<Registry> = OnceLock::new();

fn memory_store(max_bytes: u64) -> Result<Arc<dyn Cache>, Error> {
    let registry = MEMORY_STORES.get_or_init(|| Registry {
        owner: std::process::id(),
        stores: Mutex::new(HashMap::new()),
    });
    if registry.owner != std::process::id() {
        return Err(Error::Internal(
            "response cache used in a forked child; start a new process".to_owned(),
        ));
    }
    let mut map = registry
        .stores
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Ok(Arc::clone(map.entry(max_bytes).or_insert_with(|| {
        Arc::new(MemoryCache::new(MEMORY_CACHE_ENTRIES, max_bytes))
    })))
}

#[allow(clippy::too_many_lines)] // one arm per option, in field order
fn apply(b: ConfigBuilder, name: &str, v: &Bound<'_, PyAny>) -> Result<ConfigBuilder, Error> {
    Ok(match name {
        "connect_timeout" => b.connect_timeout(secs(name, v)?),
        "read_idle_timeout" => b.read_idle_timeout(secs(name, v)?),
        "total_timeout" => b.total_timeout(secs(name, v)?),
        "max_body_bytes" => b.max_body_bytes(int(name, v)?),
        "max_redirects" => b.max_redirects(int(name, v)?),
        "user_agent" => b.user_agent(text(name, v)?),
        "accept" => b.accept(text(name, v)?),
        "proxy" => b.proxy(optional_url(name, v)?),
        "robots" => b.robots(match text(name, v)?.as_str() {
            "respect" => RobotsMode::Respect,
            "ignore" => RobotsMode::Ignore,
            _ => return Err(choice(name, "respect or ignore")),
        }),
        "ssrf" => b.ssrf(match text(name, v)?.as_str() {
            "block" => SsrfMode::Block,
            "allow" => SsrfMode::Allow,
            _ => return Err(choice(name, "block or allow")),
        }),
        "cookies" => b.cookies(flag(name, v)?),
        "per_host_concurrency" => b.per_host_concurrency(int(name, v)?),
        "per_host_delay" => b.per_host_delay(secs(name, v)?),
        "max_depth" => b.max_depth(int(name, v)?),
        "max_pages" => b.max_pages(int(name, v)?),
        "follow_scope" => b.follow_scope(match text(name, v)?.as_str() {
            "same_host" => Scope::SameHost,
            "same_domain" => Scope::SameDomain,
            "any" => Scope::Any,
            _ => return Err(choice(name, "same_host, same_domain or any")),
        }),
        "follow_nofollow" => b.follow_nofollow(flag(name, v)?),
        "sitemaps" => b.sitemaps(flag(name, v)?),
        // The cache is. Until it exists, `cache = False` is the only value.
        // Read in `config_from_options`, which attaches the shared store.
        "cache" => {
            flag(name, v)?;
            b
        }
        "cache_ttl" => b.cache_ttl(secs(name, v)?),
        "cache_max_bytes" => b.cache_max_bytes(int(name, v)?),
        "retries" => b.retries(int(name, v)?),
        "retry_backoff" => b.retry_backoff(secs(name, v)?),
        "max_dom_nodes" => b.max_dom_nodes(int(name, v)?),
        "max_crawl_duration" => b.max_crawl_duration(secs(name, v)?),
        "browser_pages" => b.browser_pages(int(name, v)?),
        "browser_timeout" => b.browser_timeout(secs(name, v)?),
        "browser_wait_selector" => b.browser_wait_selector(optional_text(name, v)?),
        _ => return Err(Error::Config(format!("unknown option {name:?}"))),
    })
}

fn config_err(name: &str, msg: &str) -> Error {
    Error::Config(format!("{name} {msg}"))
}

fn choice(name: &str, allowed: &str) -> Error {
    config_err(name, &format!("must be {allowed}"))
}

fn flag(name: &str, v: &Bound<'_, PyAny>) -> Result<bool, Error> {
    if !v.is_instance_of::<PyBool>() {
        return Err(config_err(name, "must be a bool"));
    }
    v.extract::<bool>()
        .map_err(|_| config_err(name, "must be a bool"))
}

fn int<T: TryFrom<i128>>(name: &str, v: &Bound<'_, PyAny>) -> Result<T, Error> {
    if v.is_instance_of::<PyBool>() {
        return Err(config_err(name, "must be an integer, not a bool"));
    }
    let n: i128 = v
        .extract()
        .map_err(|_| config_err(name, "must be an integer in range"))?;
    T::try_from(n).map_err(|_| config_err(name, "is out of range"))
}

fn secs(name: &str, v: &Bound<'_, PyAny>) -> Result<Duration, Error> {
    if v.is_instance_of::<PyBool>() {
        return Err(config_err(name, "must be a number of seconds, not a bool"));
    }
    let value: f64 = v
        .extract()
        .map_err(|_| config_err(name, "must be a number of seconds"))?;
    Duration::try_from_secs_f64(value)
        .map_err(|_| config_err(name, "must be a finite number of seconds, 0 or more"))
}

fn text(name: &str, v: &Bound<'_, PyAny>) -> Result<String, Error> {
    v.extract::<String>()
        .map_err(|_| config_err(name, "must be a string"))
}

fn optional_text(name: &str, v: &Bound<'_, PyAny>) -> Result<Option<String>, Error> {
    if v.is_none() {
        return Ok(None);
    }
    text(name, v).map(Some)
}

fn optional_url(name: &str, v: &Bound<'_, PyAny>) -> Result<Option<Url>, Error> {
    let Some(raw) = optional_text(name, v)? else {
        return Ok(None);
    };
    normalize(&raw)
        .map(Some)
        .map_err(|_| config_err(name, "must be a URL"))
}

/// Reads a URL argument. A value that is not a clean string is an
/// `InvalidUrl`, which becomes a `FetchError`.
///
/// # Errors
/// [`Error::InvalidUrl`] for a non-string or a string with lone surrogates.
pub(crate) fn url_arg(value: &Bound<'_, PyAny>) -> Result<String, Error> {
    value
        .extract::<String>()
        .map_err(|_| Error::InvalidUrl("URL must be a string without lone surrogates".to_owned()))
}

/// The result of a fetch as a dict. Keys are listed in `_native.pyi`.
pub(crate) fn fetch_result_dict<'py>(
    py: Python<'py>,
    r: &FetchResult,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("url", r.url.as_str())?;
    d.set_item("final_url", r.final_url.as_str())?;
    d.set_item("status", r.status)?;
    d.set_item("headers", pairs(py, &r.headers)?)?;
    d.set_item("body", r.body.as_deref())?;
    d.set_item("kind", site_kind_name(r.kind))?;
    d.set_item("plan", plan_dict(py, &r.plan)?)?;
    d.set_item(
        "fetched_at_micros",
        r.fetched_at.unix_timestamp_nanos() / 1_000,
    )?;
    d.set_item("from_cache", r.from_cache)?;
    d.set_item("warnings", PyList::new(py, &r.warnings)?)?;
    Ok(d)
}

/// The stop as a dict, or `None` when the URL may be requested.
pub(crate) fn stop_dict<'py>(py: Python<'py>, stop: &StopReason) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    let (reason, status, signal, provider, retry_after, address) = match stop {
        StopReason::Challenge { signal } => {
            ("challenge", None, Some(signal.clone()), None, None, None)
        }
        StopReason::Captcha { provider } => ("captcha", None, None, provider.clone(), None, None),
        StopReason::LoginWall => ("login_wall", None, None, None, None, None),
        StopReason::RateLimited { retry_after_secs } => {
            ("rate_limited", None, None, None, *retry_after_secs, None)
        }
        StopReason::RobotsDisallowed => ("robots_disallowed", None, None, None, None, None),
        StopReason::SsrfBlocked { address } => (
            "ssrf_blocked",
            None,
            None,
            None,
            None,
            Some(address.clone()),
        ),
        StopReason::RedirectLimit => ("redirect_limit", None, None, None, None, None),
        StopReason::ServerError { status } => {
            ("server_error", Some(*status), None, None, None, None)
        }
        // `Forbidden`, and a variant these bindings do not know yet, which is
        // still a refusal.
        _ => ("forbidden", None, None, None, None, None),
    };
    d.set_item("reason", reason)?;
    d.set_item("status", status)?;
    d.set_item("signal", signal)?;
    d.set_item("provider", provider)?;
    d.set_item("retry_after_secs", retry_after)?;
    d.set_item("address", address)?;
    Ok(d)
}

pub(crate) fn plan_dict<'py>(py: Python<'py>, plan: &FetchPlan) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    match plan {
        FetchPlan::UseHttp => d.set_item("kind", "use_http")?,
        FetchPlan::NeedsBrowser { reason } => {
            d.set_item("kind", "needs_browser")?;
            d.set_item("reason", reason)?;
        }
        FetchPlan::Skip { reason } => {
            d.set_item("kind", "skip")?;
            // Else `EmptyBody`, or a variant these bindings do not know yet.
            if let SkipReason::UnsupportedContent { media_type } = reason {
                d.set_item("reason", "unsupported_content")?;
                d.set_item("media_type", media_type)?;
            } else {
                d.set_item("reason", "empty_body")?;
                d.set_item("media_type", None::<&str>)?;
            }
        }
        FetchPlan::StopAndReport { reason } => {
            for (key, value) in stop_dict(py, reason)?.iter() {
                d.set_item(key, value)?;
            }
            d.set_item("kind", "stop")?;
        }
        // A plan these bindings do not know yet has no usable body.
        _ => {
            d.set_item("kind", "skip")?;
            d.set_item("reason", "empty_body")?;
            d.set_item("media_type", None::<&str>)?;
        }
    }
    Ok(d)
}

/// `SiteKind` names are `PascalCase` in every output.
pub(crate) fn site_kind_name(kind: SiteKind) -> &'static str {
    match kind {
        SiteKind::Static => "Static",
        SiteKind::ServerRendered => "ServerRendered",
        SiteKind::EmbeddedJson => "EmbeddedJson",
        SiteKind::ClientRendered => "ClientRendered",
        SiteKind::Php => "Php",
        SiteKind::Blocked => "Blocked",
        SiteKind::Challenge => "Challenge",
        SiteKind::Captcha => "Captcha",
        SiteKind::LoginRequired => "LoginRequired",
        SiteKind::UnsupportedContent => "UnsupportedContent",
        _ => "Unknown",
    }
}

/// A response argument, read and checked on the Python thread (before the GIL
/// is released).
pub(crate) struct Response {
    pub(crate) final_url: String,
    pub(crate) status: i128,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: String,
}

/// Reads the four arguments of `classify` and `plan`. Anything that is not the
/// right shape is a `ConfigError` or `InvalidUrl`, never a conversion error.
///
/// # Errors
/// [`Error::InvalidUrl`] for a URL that is not a clean string;
/// [`Error::Config`] for a bad status, headers or body.
pub(crate) fn read_response(
    final_url: &Bound<'_, PyAny>,
    status: &Bound<'_, PyAny>,
    headers: &Bound<'_, PyAny>,
    body: &Bound<'_, PyAny>,
) -> Result<Response, Error> {
    Ok(Response {
        final_url: final_url.extract::<String>().map_err(|_| {
            Error::InvalidUrl("URL must be a string without lone surrogates".to_owned())
        })?,
        status: status
            .extract::<i128>()
            .map_err(|_| config_err("status", "must be an integer"))?,
        headers: headers
            .extract::<Vec<(String, String)>>()
            .map_err(|_| config_err("headers", "must be a list of (name, value) string pairs"))?,
        body: body
            .extract::<String>()
            .map_err(|_| config_err("body", "must be a string without lone surrogates"))?,
    })
}

/// Classifies a response given as Python values.
///
/// # Errors
/// [`Error::Config`] for a bad status, [`Error::InvalidUrl`] for a bad URL.
pub(crate) fn classify_response(response: &Response) -> Result<SiteKind, Error> {
    with_parts(
        &response.final_url,
        response.status,
        &response.headers,
        &response.body,
        classify,
    )
}

/// The plan for a response given as Python values. `rendered` is true for a
/// body the browser rendered.
///
/// # Errors
/// As [`classify_response`].
pub(crate) fn plan_response(response: &Response, rendered: bool) -> Result<FetchPlan, Error> {
    with_parts(
        &response.final_url,
        response.status,
        &response.headers,
        &response.body,
        |parts, signals| plan(classify(parts, signals), parts, signals, rendered),
    )
}

fn with_parts<R>(
    final_url: &str,
    status: i128,
    headers: &[(String, String)],
    body: &str,
    f: impl FnOnce(&ResponseParts<'_>, &Signals) -> R,
) -> Result<R, Error> {
    let url = normalize(final_url)?;
    let status = u16::try_from(status).map_err(|_| config_err("status", "is out of range"))?;
    let lowered: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    let content_type = lowered
        .iter()
        .find(|(k, _)| k == "content-type")
        .map(|(_, v)| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
    let parts = ResponseParts {
        url: &url,
        status,
        headers: &lowered,
        body_text: body,
        content_type: content_type.as_deref(),
    };
    let signals = measure(&parts);
    Ok(f(&parts, &signals))
}

fn pairs<'py>(py: Python<'py>, headers: &[(String, String)]) -> PyResult<Bound<'py, PyList>> {
    let items = headers
        .iter()
        .map(|(k, v)| PyTuple::new(py, [k.as_str(), v.as_str()]))
        .collect::<PyResult<Vec<_>>>()?;
    PyList::new(py, items)
}
