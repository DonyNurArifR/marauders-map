//! Crawl bindings.
//!
//! `CrawlStream` wraps the core stream. Python never blocks inside it for long:
//! `poll` waits at most the given time with the GIL released and returns, so
//! the Python iterator can check for Ctrl-C between polls. A second thread that
//! calls `poll` while one is waiting gets `MaraudersError`, not a hang.
//!
//! Items come back as plain values: `("item", fetch-result dict)`,
//! `("error", {url, error_class, message})`, `("pending", None)` or
//! `("ended", None)`. Item dicts carry `depth`, the depth the URL was found at.
//! `python/marauders_map/api.py` builds the dataclasses.
//!
//! The lock is never waited for with the GIL held: every method that takes it
//! detaches first.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use marauders_core::crawl::{CrawlStream, CrawlSummary, Poll, crawl as core_crawl};
use marauders_core::normalize::normalize;
use marauders_core::{CrawlError, Error, StopReason};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict};
use url::Url;

use crate::{convert, errors};

/// Longest wait `poll` accepts, in seconds. Keeps Ctrl-C responsive.
const MAX_POLL_SECS: f64 = 60.0;

/// A running crawl. The Python `CrawlIterator` is the only caller.
#[pyclass(name = "CrawlStream", module = "marauders_map._native")]
pub(crate) struct NativeCrawl {
    /// `None` only if the object was emptied; `close` cancels but keeps it.
    inner: Mutex<Option<CrawlStream>>,
    /// `true` while a `poll` is in progress; a second poll is refused.
    polling: AtomicBool,
    /// Process that created the crawl. In a forked child the crawl belongs to
    /// the parent's runtime and lock, so every method checks this first.
    owner: u32,
}

impl NativeCrawl {
    /// `Err` in a process forked after this crawl started. Checked before any
    /// lock is taken: the parent may have held it at the moment of the fork.
    fn check_owner(&self, py: Python<'_>) -> PyResult<()> {
        if std::process::id() == self.owner {
            Ok(())
        } else {
            Err(errors::to_py(
                py,
                &Error::Internal(
                    "crawl iterator used in a forked child; start a new crawl".to_owned(),
                ),
            ))
        }
    }
}

impl Drop for NativeCrawl {
    fn drop(&mut self) {
        // In a forked child the stream is leaked, never dropped: its channels
        // and task handle belong to the parent's runtime (see `CrawlStream::leak`).
        if std::process::id() != self.owner
            && let Some(stream) = self.inner.get_mut().ok().and_then(Option::take)
        {
            stream.leak();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[pymethods]
impl NativeCrawl {
    /// Starts a crawl from `seeds` with the option dict of `Config`.
    ///
    /// # Errors
    /// `ConfigError` for a bad option, `FetchError` naming the index of a seed
    /// that is not a clean URL (the URL itself is not echoed), `MaraudersError`
    /// when the runtime is unavailable (for example after a fork).
    #[new]
    fn new(
        py: Python<'_>,
        seeds: &Bound<'_, PyAny>,
        options: &Bound<'_, PyDict>,
    ) -> PyResult<Self> {
        let seeds: Vec<String> = seeds.extract()?;
        let cfg = convert::config_from_options(options).map_err(|e| errors::to_py(py, &e))?;
        let mut urls: Vec<Url> = Vec::with_capacity(seeds.len());
        for (index, raw) in seeds.iter().enumerate() {
            let url = normalize(raw).map_err(|_| {
                errors::to_py(
                    py,
                    &Error::InvalidUrl(format!("seed {index} is not a clean http or https URL")),
                )
            })?;
            urls.push(url);
        }
        let stream = py
            .detach(|| core_crawl(urls, &cfg))
            .map_err(|e| errors::to_py(py, &e))?;
        Ok(Self {
            inner: Mutex::new(Some(stream)),
            polling: AtomicBool::new(false),
            owner: std::process::id(),
        })
    }

    /// Waits up to `wait` seconds (at most 60) for the next item, with the GIL
    /// released. Returns `(state, payload)`; see the module comment.
    ///
    /// # Errors
    /// `ConfigError` for a bad wait, `MaraudersError` when another thread is
    /// already polling or the runtime is unavailable.
    fn poll<'py>(
        &self,
        py: Python<'py>,
        wait: f64,
    ) -> PyResult<(&'static str, Option<Bound<'py, PyDict>>)> {
        self.check_owner(py)?;
        if !wait.is_finite() || !(0.0..=MAX_POLL_SECS).contains(&wait) {
            return Err(errors::to_py(
                py,
                &Error::Config("poll wait must be between 0 and 60 seconds".to_owned()),
            ));
        }
        if self
            .polling
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(errors::to_py(
                py,
                &Error::Internal("crawl iterator is already in use by another thread".to_owned()),
            ));
        }
        let wait = Duration::from_secs_f64(wait);
        let polled = py.detach(|| {
            let mut guard = lock(&self.inner);
            match guard.as_mut() {
                None => Ok(Poll::Ended),
                Some(stream) => stream.poll_next(Some(wait)),
            }
        });
        self.polling.store(false, Ordering::SeqCst);
        match polled.map_err(|e| errors::to_py(py, &e))? {
            Poll::Ended => Ok(("ended", None)),
            Poll::Item(item, depth) => {
                let (state, dict) = match *item {
                    Ok(result) => ("item", convert::fetch_result_dict(py, &result)?),
                    Err(CrawlError { url, error, .. }) => ("error", error_dict(py, &url, &error)?),
                };
                dict.set_item("depth", depth)?;
                Ok((state, Some(dict)))
            }
            // `Pending`, and an answer these bindings do not know yet: ask again.
            _ => Ok(("pending", None)),
        }
    }

    /// Offers URLs to the running crawl. Returns how many were
    /// parsed and handed to the frontier; limits apply in the frontier.
    ///
    /// # Errors
    /// `ConfigError` for too many inputs or when too many are already waiting,
    /// `MaraudersError` when the crawl has ended.
    fn enqueue(&self, py: Python<'_>, urls: &Bound<'_, PyAny>, depth: u16) -> PyResult<usize> {
        self.check_owner(py)?;
        let urls: Vec<String> = urls.extract()?;
        // The lock is taken with the GIL released: a poll in another thread may
        // hold it for up to its wait, and that thread needs no GIL to finish.
        let queued = py.detach(|| {
            let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
            match lock(&self.inner).as_mut() {
                None => Err(Error::Internal("crawl has ended".to_owned())),
                Some(stream) => stream.enqueue(&refs, depth),
            }
        });
        queued.map_err(|e| errors::to_py(py, &e))
    }

    /// Ends `url`'s host for this crawl after a stop seen outside the core
    /// (the browser adapter). `reason` is a `snake_case` stop reason.
    ///
    /// # Errors
    /// `ConfigError` for an unknown reason, `FetchError` for a bad URL.
    #[pyo3(signature = (url, reason, status = None, retry_after_secs = None))]
    fn stop_host(
        &self,
        py: Python<'_>,
        url: &str,
        reason: &str,
        status: Option<u16>,
        retry_after_secs: Option<u64>,
    ) -> PyResult<()> {
        self.check_owner(py)?;
        let url = normalize(url).map_err(|e| errors::to_py(py, &e))?;
        let reason =
            host_stop(reason, status, retry_after_secs).map_err(|e| errors::to_py(py, &e))?;
        py.detach(|| {
            if let Some(stream) = lock(&self.inner).as_ref() {
                stream.stop_host(&url, reason);
            }
        });
        Ok(())
    }

    /// The stop dict that ended `url`'s host in this crawl, or `None`.
    ///
    /// # Errors
    /// `FetchError` for a bad URL.
    fn host_stopped<'py>(
        &self,
        py: Python<'py>,
        url: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        self.check_owner(py)?;
        let url = normalize(url).map_err(|e| errors::to_py(py, &e))?;
        let found = py.detach(|| {
            lock(&self.inner)
                .as_ref()
                .and_then(|stream| stream.host_stop(&url))
        });
        found
            .as_ref()
            .map(|reason| convert::stop_dict(py, reason))
            .transpose()
    }

    /// Whether `url` is within the crawl's `follow_scope`.
    ///
    /// # Errors
    /// `FetchError` for a bad URL.
    fn in_scope(&self, py: Python<'_>, url: &str) -> PyResult<bool> {
        self.check_owner(py)?;
        let url = normalize(url).map_err(|e| errors::to_py(py, &e))?;
        Ok(py.detach(|| {
            lock(&self.inner)
                .as_ref()
                .is_some_and(|stream| stream.in_scope(&url))
        }))
    }

    /// The summary as a dict, once the crawl has ended. `None` before then.
    fn summary<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        self.check_owner(py)?;
        let found = py.detach(|| {
            lock(&self.inner)
                .as_ref()
                .and_then(CrawlStream::summary)
                .cloned()
        });
        match found {
            None => Ok(None),
            Some(summary) => Ok(Some(summary_dict(py, &summary)?)),
        }
    }

    /// Cancels the crawl: no new request starts and in-flight tasks are aborted.
    /// A crawl that already ended keeps its summary. Safe in a forked child.
    fn close(&self, py: Python<'_>) {
        if std::process::id() != self.owner {
            // Nothing to cancel in a forked child, and the lock may be held.
            return;
        }
        py.detach(|| {
            if let Some(stream) = lock(&self.inner).as_mut() {
                stream.cancel();
            }
        });
    }
}

/// The stops the browser adapter can report for a host.
fn host_stop(
    name: &str,
    status: Option<u16>,
    retry_after_secs: Option<u64>,
) -> Result<StopReason, Error> {
    Ok(match name {
        "challenge" => StopReason::Challenge {
            signal: "rendered-page".to_owned(),
        },
        "captcha" => StopReason::Captcha { provider: None },
        "login_wall" => StopReason::LoginWall,
        "rate_limited" => StopReason::RateLimited { retry_after_secs },
        "forbidden" => StopReason::Forbidden,
        "server_error" => StopReason::ServerError {
            status: status.unwrap_or(500),
        },
        _ => return Err(Error::Config("not a host stop reason".to_owned())),
    })
}

/// The error item as a dict. The message never carries a URL's userinfo or a body.
fn error_dict<'py>(py: Python<'py>, url: &Url, error: &Error) -> PyResult<Bound<'py, PyDict>> {
    let (class, message) = errors::class_and_message(error);
    let d = PyDict::new(py);
    d.set_item("url", url.as_str())?;
    d.set_item("error_class", class)?;
    d.set_item("message", message)?;
    Ok(d)
}

/// The summary as a dict with the `CrawlSummary` field names.
fn summary_dict<'py>(py: Python<'py>, s: &CrawlSummary) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    let stopped = PyDict::new(py);
    for (name, count) in &s.pages_stopped {
        stopped.set_item(*name, *count)?;
    }
    d.set_item("pages_ok", s.pages_ok)?;
    d.set_item("pages_stopped", stopped)?;
    d.set_item("pages_skipped", s.pages_skipped)?;
    d.set_item("pages_needs_browser", s.pages_needs_browser)?;
    d.set_item("errors", s.errors)?;
    d.set_item("from_cache", s.from_cache)?;
    d.set_item("elapsed", s.elapsed.as_secs_f64())?;
    d.set_item("urls_discovered", s.urls_discovered)?;
    d.set_item("urls_dropped_by_scope", s.urls_dropped_by_scope)?;
    d.set_item("urls_dropped_by_limit", s.urls_dropped_by_limit)?;
    d.set_item("sitemap_warnings", &s.sitemap_warnings)?;
    let stops: Vec<&str> = s.sitemap_stops.iter().map(StopReason::name).collect();
    d.set_item("sitemap_stops", stops)?;
    Ok(d)
}

/// Adds the `CrawlStream` class to the extension module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<NativeCrawl>()
}
