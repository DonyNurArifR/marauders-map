//! Python bindings for marauders-core.
//!
//! The extension is built by maturin as `marauders_map._native`. Python
//! callers use the `marauders_map` package; this module only returns plain
//! values, and `python/marauders_map/types.py` builds the dataclasses.
//!
//! Blocking work (`fetch`, `check_request`, `extract`, `main_content`) runs
//! with the GIL released. Core
//! events reach Python `logging` through `pyo3-log` under `marauders_map.*`.

mod browser;
mod convert;
mod crawl_iter;
mod errors;
mod extract;

use log::LevelFilter;
use marauders_core::normalize::normalize;
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict};
use pyo3_log::{Caching, Logger};

/// Returns the version of the native extension.
#[pyfunction]
fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Fetches one URL. `options` holds `Config` field names (4.4.1).
#[pyfunction]
fn fetch<'py>(
    py: Python<'py>,
    url: &Bound<'py, PyAny>,
    options: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyDict>> {
    let cfg = convert::config_from_options(options).map_err(|e| errors::to_py(py, &e))?;
    let url = convert::url_arg(url)
        .and_then(|raw| normalize(&raw))
        .map_err(|e| errors::to_py(py, &e))?;
    let result = py
        .detach(|| marauders_core::fetch(&url, &cfg))
        .map_err(|e| errors::to_py(py, &e))?;
    convert::fetch_result_dict(py, &result)
}

/// Returns the stop for `url`, or `None` when it may be requested (4.9, 4.8.1).
#[pyfunction]
fn check_request<'py>(
    py: Python<'py>,
    url: &Bound<'py, PyAny>,
    options: &Bound<'py, PyDict>,
) -> PyResult<Option<Bound<'py, PyDict>>> {
    let cfg = convert::config_from_options(options).map_err(|e| errors::to_py(py, &e))?;
    let url = convert::url_arg(url)
        .and_then(|raw| normalize(&raw))
        .map_err(|e| errors::to_py(py, &e))?;
    let stop = py
        .detach(|| marauders_core::guard::check_request(&url, &cfg))
        .map_err(|e| errors::to_py(py, &e))?;
    stop.as_ref().map(|s| convert::stop_dict(py, s)).transpose()
}

/// Classifies a response body. Returns a `SiteKind` name. The GIL is released
/// while the body is parsed.
#[pyfunction]
fn classify(
    py: Python<'_>,
    final_url: &Bound<'_, PyAny>,
    status: &Bound<'_, PyAny>,
    headers: &Bound<'_, PyAny>,
    body: &Bound<'_, PyAny>,
) -> PyResult<&'static str> {
    let response = convert::read_response(final_url, status, headers, body)
        .map_err(|e| errors::to_py(py, &e))?;
    let kind = py
        .detach(|| convert::classify_response(&response))
        .map_err(|e| errors::to_py(py, &e))?;
    Ok(convert::site_kind_name(kind))
}

/// Returns the plan for a response body as a dict (see `_native.pyi`). The GIL
/// is released while the body is parsed. `rendered` marks a body the browser
/// rendered, which is never sent back to the browser (G67).
#[pyfunction]
#[pyo3(signature = (final_url, status, headers, body, rendered = false))]
fn plan<'py>(
    py: Python<'py>,
    final_url: &Bound<'py, PyAny>,
    status: &Bound<'py, PyAny>,
    headers: &Bound<'py, PyAny>,
    body: &Bound<'py, PyAny>,
    rendered: bool,
) -> PyResult<Bound<'py, PyDict>> {
    let response = convert::read_response(final_url, status, headers, body)
        .map_err(|e| errors::to_py(py, &e))?;
    let plan = py
        .detach(|| convert::plan_response(&response, rendered))
        .map_err(|e| errors::to_py(py, &e))?;
    convert::plan_dict(py, &plan)
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // Only marauders' own targets reach Python. Third-party crates (html5ever
    // logs parsed text, cookie_store logs cookies) are switched off. Installing
    // is process-wide; if another logger is already set, the existing one stays.
    if let Ok(logger) = Logger::new(m.py(), Caching::LoggersAndLevels) {
        let _ = logger
            .filter(LevelFilter::Off)
            .filter_target("marauders_core".to_owned(), LevelFilter::Debug)
            .set_prefix("marauders_map")
            .install();
    }
    m.add_function(wrap_pyfunction!(version, m)?)?;
    m.add_function(wrap_pyfunction!(fetch, m)?)?;
    m.add_function(wrap_pyfunction!(check_request, m)?)?;
    m.add_function(wrap_pyfunction!(classify, m)?)?;
    m.add_function(wrap_pyfunction!(plan, m)?)?;
    browser::register(m)?;
    extract::register(m)?;
    crawl_iter::register(m)?;
    Ok(())
}
