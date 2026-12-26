//! Fetch pipeline (PLAN 4.5 steps 1 and 3 to 9; 4.21; 4.22). Steps 2 and 10
//! (the cache) come with T4.7.
//!
//! [`fetch`] is the public entry for one call: it builds one client, cookie
//! jar and robots cache, and drops them when the call ends (4.4.3).
//! [`fetch_with`] is the internal form that takes a guard, so crawl can share
//! one client, jar and robots cache across many URLs.

mod decode;
#[cfg(test)]
mod tests;

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::time::{Duration, Instant};

use time::OffsetDateTime;
use url::Url;

use crate::classify::classify;
use crate::config::Config;
use crate::error::Error;
use crate::guard::pinning::{BoxFuture, GetRequest, RawResponse};
use crate::guard::{RunGuard, effective_delay};
use crate::limits;
use crate::measure::measure;
use crate::normalize::normalize;
use crate::plan::plan;
use crate::runtime;
use crate::types::{FetchPlan, FetchResult, ResponseParts, SiteKind, SkipReason, StopReason};

/// Media types that are read as pages (4.5 step 6).
const SUPPORTED_MEDIA: [&str; 3] = ["text/html", "application/xhtml+xml", "application/json"];
/// Warning when a response has no `Content-Type` (4.5 step 6, G49).
const MISSING_CONTENT_TYPE: &str = "missing content-type assumed text/html";
/// Largest wait taken from `Retry-After` (4.22).
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Waits between attempts and before per-host spacing. Production uses
/// [`TokioPause`]; tests record the calls.
pub(crate) trait Pause: Send + Sync {
    fn pause(&self, d: Duration) -> BoxFuture<'_, ()>;
}

/// Production pause: `tokio::time::sleep`.
pub(crate) struct TokioPause;

impl Pause for TokioPause {
    fn pause(&self, d: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(d))
    }
}

/// Fetches one URL (PLAN 4.2). Blocking.
///
/// Validates `cfg`, logs one `warn` line when the policy weakens a guard, and
/// returns a result whose `warnings` carry the same policy warnings. A stop
/// (SSRF, robots, challenge, rate limit, ...) is `Ok` with `body = None`.
///
/// # Errors
/// [`Error::Config`] for an invalid config, [`Error::InvalidUrl`] for a
/// non-http(s) URL, [`Error::Network`], [`Error::Timeout`],
/// [`Error::BodyTooLarge`], [`Error::Extraction`]. [`Error::Internal`] when
/// called inside an async context (it never panics there).
pub fn fetch(url: &Url, cfg: &Config) -> Result<FetchResult, Error> {
    cfg.validate()?;
    log_run_warnings(cfg);
    let url = url.clone();
    let cfg = cfg.clone();
    runtime::block_on(async move {
        let guard = RunGuard::with_reqwest(cfg)?;
        fetch_with(&guard, &TokioPause, &url).await
    })?
}

/// Logs one `warn` line for a run whose guards are weakened (4.4.1).
pub(crate) fn log_run_warnings(cfg: &Config) {
    let warnings = cfg.policy_warnings();
    if !warnings.is_empty() {
        tracing::warn!(warnings = ?warnings, "run with weakened guards");
    }
}

/// Internal form: the pipeline for one URL with a shared guard (4.5).
///
/// # Errors
/// As [`fetch`], except config validation, which the caller does.
pub(crate) async fn fetch_with(
    guard: &RunGuard,
    pause: &dyn Pause,
    url: &Url,
) -> Result<FetchResult, Error> {
    let started = Instant::now();
    let request_url = normalize(url.as_str())?;
    require_http(&request_url)?;
    let max_redirects = guard.cfg.max_redirects;
    let mut warnings: Vec<String> = Vec::new();
    let mut current = request_url.clone();
    let mut redirects: u8 = 0;
    // The last redirect response and the URL that produced it, kept so a
    // stop on a later hop reports what was received.
    let mut previous: Option<(Url, RawResponse)> = None;
    loop {
        let slot = limits::acquire(&current, guard.cfg.per_host_concurrency).await?;
        let decision = guard.check(&current).await?;
        merge(&mut warnings, decision.warnings);
        if let Some(reason) = decision.stop {
            let (final_url, status, headers) = match previous {
                Some((from, resp)) => (from, resp.status, resp.headers),
                None => (current.clone(), 0, Vec::new()),
            };
            return Ok(stop_result(
                request_url,
                final_url,
                status,
                headers,
                reason,
                warnings,
            ));
        }
        slot.space(effective_delay(
            guard.cfg.per_host_delay,
            decision.crawl_delay,
        ))
        .await;
        let resp = send_with_retries(guard, pause, &current, started).await?;
        if let Some(location) = redirect_location(&resp) {
            if redirects >= max_redirects {
                return Ok(stop_result(
                    request_url,
                    current,
                    resp.status,
                    resp.headers,
                    StopReason::RedirectLimit,
                    warnings,
                ));
            }
            let joined = current
                .join(location)
                .map_err(|e| Error::InvalidUrl(e.to_string()))?;
            let next = normalize(joined.as_str())?;
            require_http(&next)?;
            redirects += 1;
            previous = Some((current.clone(), resp));
            current = next;
            continue;
        }
        let result = finish(guard, &request_url, &current, resp, warnings);
        tracing::debug!(
            url = %redact(&current),
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "fetched"
        );
        return result;
    }
}

/// Steps 6 to 10 minus the cache: content type, body, decode, measure,
/// classify and plan (4.5).
fn finish(
    guard: &RunGuard,
    request_url: &Url,
    final_url: &Url,
    resp: RawResponse,
    mut warnings: Vec<String>,
) -> Result<FetchResult, Error> {
    let cfg = &guard.cfg;
    let content_type = resp.header("content-type").map(str::to_owned);
    let media = if let Some(value) = content_type.as_deref() {
        decode::media_type(value)
    } else {
        merge(&mut warnings, [MISSING_CONTENT_TYPE.to_owned()]);
        "text/html".to_owned()
    };
    if !SUPPORTED_MEDIA.contains(&media.as_str()) {
        return Ok(no_body_result(
            request_url,
            final_url,
            &resp,
            SiteKind::UnsupportedContent,
            FetchPlan::Skip {
                reason: SkipReason::UnsupportedContent { media_type: media },
            },
            warnings,
        ));
    }
    if resp.truncated {
        return Err(Error::BodyTooLarge(cfg.max_body_bytes));
    }
    if resp.body.is_empty() {
        return Ok(no_body_result(
            request_url,
            final_url,
            &resp,
            SiteKind::Unknown,
            FetchPlan::Skip {
                reason: SkipReason::EmptyBody,
            },
            warnings,
        ));
    }
    let decoded = decode::decode(&resp.body, content_type.as_deref());
    merge(&mut warnings, decoded.warnings);
    let parts = ResponseParts {
        url: final_url,
        status: resp.status,
        headers: &resp.headers,
        body_text: &decoded.text,
        content_type: Some(&media),
    };
    let signals = measure(&parts);
    let limit = usize::try_from(cfg.max_dom_nodes).unwrap_or(usize::MAX);
    if signals.dom_nodes > limit {
        return Err(Error::Extraction(format!(
            "document has {} elements, limit is {limit}",
            signals.dom_nodes
        )));
    }
    let kind = classify(&parts, &signals);
    let page_plan = plan(kind, &parts, &signals, false);
    let body = match page_plan {
        FetchPlan::Skip { .. } | FetchPlan::StopAndReport { .. } => None,
        FetchPlan::UseHttp | FetchPlan::NeedsBrowser { .. } => Some(decoded.text),
    };
    Ok(FetchResult {
        url: request_url.clone(),
        final_url: final_url.clone(),
        status: resp.status,
        headers: resp.headers,
        body,
        kind,
        plan: page_plan,
        fetched_at: OffsetDateTime::now_utc(),
        from_cache: false,
        warnings,
    })
}

/// Result for a response that is not read as a page: status and headers are
/// kept, the body is `None`.
fn no_body_result(
    request_url: &Url,
    final_url: &Url,
    resp: &RawResponse,
    kind: SiteKind,
    plan: FetchPlan,
    warnings: Vec<String>,
) -> FetchResult {
    FetchResult {
        url: request_url.clone(),
        final_url: final_url.clone(),
        status: resp.status,
        headers: resp.headers.clone(),
        body: None,
        kind,
        plan,
        fetched_at: OffsetDateTime::now_utc(),
        from_cache: false,
        warnings,
    }
}

/// Result for a stop before classification. The kind is `Unknown`: no rule
/// ran for these stops.
fn stop_result(
    request_url: Url,
    final_url: Url,
    status: u16,
    headers: Vec<(String, String)>,
    reason: StopReason,
    warnings: Vec<String>,
) -> FetchResult {
    FetchResult {
        url: request_url,
        final_url,
        status,
        headers,
        body: None,
        kind: SiteKind::Unknown,
        plan: FetchPlan::StopAndReport { reason },
        fetched_at: OffsetDateTime::now_utc(),
        from_cache: false,
        warnings,
    }
}

/// Sends one hop, retrying per 4.22. Retries stay within `total_timeout`,
/// counted from `started`, and sleep through `pause`.
async fn send_with_retries(
    guard: &RunGuard,
    pause: &dyn Pause,
    url: &Url,
    started: Instant,
) -> Result<RawResponse, Error> {
    let cfg = &guard.cfg;
    let attempts_allowed = 1 + u32::from(cfg.retries);
    let mut attempt: u32 = 1;
    loop {
        let remaining = cfg.total_timeout.saturating_sub(started.elapsed());
        let outcome = guard
            .transport
            .get(GetRequest {
                url: url.clone(),
                accept: cfg.accept.clone(),
                timeout: remaining,
                max_body_bytes: cfg.max_body_bytes,
            })
            .await;
        let delay = match &outcome {
            Ok(resp) if is_retryable_status(resp.status) => {
                retry_after(resp).unwrap_or_else(|| backoff(cfg.retry_backoff, attempt))
            }
            Err(Error::Network(_)) => backoff(cfg.retry_backoff, attempt),
            _ => return outcome,
        };
        if attempt >= attempts_allowed || !budget_allows(cfg, started, delay) {
            return outcome;
        }
        tracing::debug!(attempt, delay_ms = delay.as_millis(), "retrying");
        pause.pause(delay).await;
        attempt += 1;
    }
}

/// A retry starts only if, after its wait, at least one `connect_timeout`
/// remains in `total_timeout` (4.22, G98).
fn budget_allows(cfg: &Config, started: Instant, delay: Duration) -> bool {
    let used = started.elapsed() + delay;
    cfg.total_timeout
        .checked_sub(used)
        .is_some_and(|left| left >= cfg.connect_timeout)
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 500 | 502 | 503 | 504)
}

/// `Retry-After` in seconds on a 503, capped at 60 s (4.22). Dates are not
/// parsed; a 503 with a date falls back to backoff.
fn retry_after(resp: &RawResponse) -> Option<Duration> {
    if resp.status != 503 {
        return None;
    }
    let secs: u64 = resp.header("retry-after")?.trim().parse().ok()?;
    Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER))
}

/// `retry_backoff × 2^(attempt−1)` with ±20% jitter (4.22).
fn backoff(base: Duration, attempt: u32) -> Duration {
    let exp = attempt.saturating_sub(1).min(16);
    let raw = base.saturating_mul(1u32 << exp);
    let jitter = 0.8 + 0.4 * unit_random();
    Duration::try_from_secs_f64(raw.as_secs_f64() * jitter).unwrap_or(raw)
}

/// A value in `[0, 1]` from the process's random hash seed. Not used for
/// anything security-sensitive; it only spreads retry times.
fn unit_random() -> f64 {
    let bits = RandomState::new().build_hasher().finish();
    let high = u32::try_from(bits >> 32).unwrap_or(0);
    f64::from(high) / f64::from(u32::MAX)
}

/// The location of a redirect that the pipeline follows (4.5 step 5).
fn redirect_location(resp: &RawResponse) -> Option<&str> {
    if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
        resp.header("location")
    } else {
        None
    }
}

fn require_http(url: &Url) -> Result<(), Error> {
    if matches!(url.scheme(), "http" | "https") {
        Ok(())
    } else {
        Err(Error::InvalidUrl(format!(
            "scheme {} is not http or https",
            url.scheme()
        )))
    }
}

fn merge(into: &mut Vec<String>, more: impl IntoIterator<Item = String>) {
    for warning in more {
        if !into.contains(&warning) {
            into.push(warning);
        }
    }
}

/// URL for logs: scheme, host, port and path. Credentials and query are
/// left out.
fn redact(url: &Url) -> String {
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    format!(
        "{}://{}{port}{}",
        url.scheme(),
        url.host_str().unwrap_or(""),
        url.path()
    )
}
