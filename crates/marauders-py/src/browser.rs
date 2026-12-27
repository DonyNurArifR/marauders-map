//! What the browser adapter needs from the core: the request guard
//! of one browser run, host turns, and link discovery on rendered HTML.
//!
//! The browser makes its own connections, so the SSRF and robots rules cannot
//! run inside the core's fetch. `Guard` exposes them per URL, with the
//! validated addresses that the adapter's proxy must connect to.

use std::sync::Mutex;

use marauders_core::crawl::links::extract_links as core_extract_links;
use marauders_core::guard::{Decision, RunGuard};
use marauders_core::normalize::normalize;
use marauders_core::runtime;
use marauders_core::{
    Config, Error, HostHold, HostTurn, LinkKind, ResponseParts, StopReason,
    check_dom_nodes as core_check_dom_nodes, deferred_for, measure, wait_for_turn,
};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict};
use std::net::IpAddr;
use std::time::Duration;
use url::Url;

use crate::{convert, errors};

fn forked() -> Error {
    Error::Internal("browser guard used in a forked child; start a new one".to_owned())
}

/// The guard of one browser run. robots.txt is fetched once per origin and
/// kept for the life of the object.
#[pyclass(name = "Guard", module = "marauders_map._native", frozen)]
pub(crate) struct NativeGuard {
    guard: RunGuard,
    cfg: Config,
    owner: u32,
}

impl NativeGuard {
    /// Checked before any lock is taken (the parent may have held one).
    fn check_owner(&self, py: Python<'_>) -> PyResult<()> {
        if std::process::id() == self.owner {
            Ok(())
        } else {
            Err(errors::to_py(py, &forked()))
        }
    }

    fn decide<'py>(
        &self,
        py: Python<'py>,
        url: &Bound<'py, PyAny>,
        robots: bool,
        wait: bool,
    ) -> PyResult<Bound<'py, PyDict>> {
        self.check_owner(py)?;
        let url = parse(url).map_err(|e| errors::to_py(py, &e))?;
        // A deferred host gets no request, whatever the robots setting. A caller
        // that may wait sits out a deferral no longer than `total_timeout`.
        let patience = if wait {
            self.cfg.total_timeout
        } else {
            Duration::ZERO
        };
        let too_long = deferred_for(&url).filter(|left| *left > patience);
        let (decision, addresses): (Decision, Vec<IpAddr>) = py
            .detach(|| {
                runtime::block_on(async {
                    if robots && let Some(left) = too_long {
                        Ok((deferred(left), Vec::new()))
                    } else if robots && wait {
                        self.guard.check_queued(&url).await
                    } else if robots {
                        self.guard.check_with_addresses(&url).await
                    } else {
                        self.guard.check_address(&url).await
                    }
                })?
            })
            .map_err(|e| errors::to_py(py, &e))?;
        let d = PyDict::new(py);
        let stop = decision
            .stop
            .as_ref()
            .map(|s| convert::stop_dict(py, s))
            .transpose()?;
        d.set_item("stop", stop)?;
        d.set_item("warnings", decision.warnings)?;
        d.set_item("crawl_delay", decision.crawl_delay.map(|c| c.as_secs_f64()))?;
        d.set_item(
            "addresses",
            addresses.iter().map(IpAddr::to_string).collect::<Vec<_>>(),
        )?;
        Ok(d)
    }
}

fn deferred(left: Duration) -> Decision {
    let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
    let mut decision = Decision::default();
    decision.stop = Some(StopReason::RateLimited {
        retry_after_secs: Some(secs),
    });
    decision
}

fn parse(url: &Bound<'_, PyAny>) -> Result<Url, Error> {
    normalize(&convert::url_arg(url)?)
}

#[pymethods]
impl NativeGuard {
    #[new]
    fn new(py: Python<'_>, options: &Bound<'_, PyDict>) -> PyResult<Self> {
        let cfg = convert::config_from_options(options).map_err(|e| errors::to_py(py, &e))?;
        let guard = py
            .detach(|| {
                let owned = cfg.clone();
                runtime::block_on(async move { RunGuard::with_reqwest(owned) })?
            })
            .map_err(|e| errors::to_py(py, &e))?;
        Ok(Self {
            guard,
            cfg,
            owner: std::process::id(),
        })
    }

    /// The configured user agent (the library's own when unset).
    #[getter]
    fn user_agent(&self) -> &str {
        &self.cfg.user_agent
    }

    /// SSRF and robots check. Returns a dict with `stop`,
    /// `warnings`, `crawl_delay` (seconds or None) and `addresses`.
    ///
    /// With `wait`, the caller holds nothing of the host and the robots
    /// request takes its slot and spacing and waits for holds. Without it
    /// nothing waits, and a host deferred by `Retry-After` is refused.
    #[pyo3(signature = (url, wait = false))]
    fn check<'py>(
        &self,
        py: Python<'py>,
        url: &Bound<'py, PyAny>,
        wait: bool,
    ) -> PyResult<Bound<'py, PyDict>> {
        self.decide(py, url, true, wait)
    }

    /// The SSRF check alone, for a tunnel whose paths are not visible.
    fn admit<'py>(&self, py: Python<'py>, url: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
        self.decide(py, url, false, false)
    }

    /// Waits for the host's turn in the process-wide registry. The turn
    /// holds a host slot until `release`.
    fn turn(
        &self,
        py: Python<'_>,
        url: &Bound<'_, PyAny>,
        crawl_delay: Option<f64>,
    ) -> PyResult<NativeTurn> {
        self.check_owner(py)?;
        let url = parse(url).map_err(|e| errors::to_py(py, &e))?;
        let delay = crawl_delay.and_then(|s| Duration::try_from_secs_f64(s).ok());
        let turn = py
            .detach(|| wait_for_turn(&url, &self.cfg, delay))
            .map_err(|e| errors::to_py(py, &e))?;
        Ok(NativeTurn {
            turn: Mutex::new(Some(turn)),
        })
    }
}

/// A held host slot.
#[pyclass(name = "HostTurn", module = "marauders_map._native", frozen)]
pub(crate) struct NativeTurn {
    turn: Mutex<Option<HostTurn>>,
}

#[pymethods]
impl NativeTurn {
    /// The page's response head arrived: the host's delay counts from now.
    fn answered(&self) {
        if let Ok(mut turn) = self.turn.lock()
            && let Some(turn) = turn.as_mut()
        {
            turn.answered();
        }
    }

    fn release(&self) {
        if let Ok(mut turn) = self.turn.lock() {
            turn.take();
        }
    }
}

/// A held host: nothing new is sent to it until `release`.
#[pyclass(name = "HostHold", module = "marauders_map._native", frozen)]
pub(crate) struct NativeHold {
    hold: Mutex<Option<HostHold>>,
}

#[pymethods]
impl NativeHold {
    fn release(&self) {
        if let Ok(mut hold) = self.hold.lock() {
            hold.take();
        }
    }
}

/// Holds `url`'s host if nobody does, else `None`. It never waits.
#[pyfunction]
fn try_hold_host(py: Python<'_>, url: &Bound<'_, PyAny>) -> PyResult<Option<NativeHold>> {
    let url = parse(url).map_err(|e| errors::to_py(py, &e))?;
    Ok(marauders_core::try_hold_host(&url).map(|hold| NativeHold {
        hold: Mutex::new(Some(hold)),
    }))
}

/// `true` while `url`'s host is held.
#[pyfunction]
fn host_held(py: Python<'_>, url: &Bound<'_, PyAny>) -> PyResult<bool> {
    let url = parse(url).map_err(|e| errors::to_py(py, &e))?;
    Ok(marauders_core::host_held(&url))
}

/// The URLs a crawl would follow from a rendered page: frames are
/// left out, as the core's crawl does.
#[pyfunction]
fn extract_links(
    py: Python<'_>,
    html: &str,
    url: &Bound<'_, PyAny>,
    follow_nofollow: bool,
) -> PyResult<Vec<String>> {
    let url = parse(url).map_err(|e| errors::to_py(py, &e))?;
    let links = py
        .detach(|| core_extract_links(html, &url, follow_nofollow))
        .map_err(|e| errors::extraction_to_py(py, &e))?;
    Ok(links
        .into_iter()
        .filter(|link| link.kind != LinkKind::Frame)
        .map(|link| link.url.into())
        .collect())
}

/// The host of `url` as the core keys it, for the adapter's stopped hosts.
#[pyfunction]
fn host_name(py: Python<'_>, url: &Bound<'_, PyAny>) -> PyResult<String> {
    let url = parse(url).map_err(|e| errors::to_py(py, &e))?;
    Ok(marauders_core::host_name(&url).unwrap_or_default())
}

/// The core's `max_dom_nodes` refusal, for a page the browser rendered.
#[pyfunction]
fn check_dom_nodes(
    py: Python<'_>,
    html: &str,
    url: &Bound<'_, PyAny>,
    max_dom_nodes: u32,
) -> PyResult<()> {
    let url = parse(url).map_err(|e| errors::to_py(py, &e))?;
    py.detach(|| {
        let signals = measure(&ResponseParts {
            url: &url,
            status: 200,
            headers: &[],
            body_text: html,
            content_type: Some("text/html"),
        });
        core_check_dom_nodes(&signals, max_dom_nodes)
    })
    .map_err(|e| errors::to_py(py, &e))
}

/// Adds the browser classes and functions to the extension module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<NativeGuard>()?;
    m.add_class::<NativeTurn>()?;
    m.add_class::<NativeHold>()?;
    m.add_function(wrap_pyfunction!(try_hold_host, m)?)?;
    m.add_function(wrap_pyfunction!(host_held, m)?)?;
    m.add_function(wrap_pyfunction!(host_name, m)?)?;
    m.add_function(wrap_pyfunction!(check_dom_nodes, m)?)?;
    m.add_function(wrap_pyfunction!(extract_links, m)?)
}
