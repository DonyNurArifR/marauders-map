//! Python bindings for marauders-core.
//!
//! The extension is built by maturin as `marauders_map._native`. Python
//! callers use the `marauders_map` package; this module only returns plain
//! values, and `python/marauders_map/types.py` builds the dataclasses.
//!
//! Blocking work (`fetch`, `check_request`) runs with the GIL released. Core
//! events reach Python `logging` through `pyo3-log` under `marauders_map.*`.

mod convert;
mod errors;

use marauders_core::normalize::normalize;
use pyo3::prelude::*;
use pyo3::types::PyDict;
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
    url: &str,
    options: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyDict>> {
    let cfg = convert::config_from_options(options).map_err(|e| errors::to_py(py, &e))?;
    let url = normalize(url).map_err(|e| errors::to_py(py, &e))?;
    let result = py
        .detach(|| marauders_core::fetch(&url, &cfg))
        .map_err(|e| errors::to_py(py, &e))?;
    convert::fetch_result_dict(py, &result)
}

/// Returns the stop for `url`, or `None` when it may be requested (4.9, 4.8.1).
#[pyfunction]
fn check_request<'py>(
    py: Python<'py>,
    url: &str,
    options: &Bound<'py, PyDict>,
) -> PyResult<Option<Bound<'py, PyDict>>> {
    let cfg = convert::config_from_options(options).map_err(|e| errors::to_py(py, &e))?;
    let url = normalize(url).map_err(|e| errors::to_py(py, &e))?;
    let stop = py
        .detach(|| marauders_core::guard::check_request(&url, &cfg))
        .map_err(|e| errors::to_py(py, &e))?;
    stop.as_ref().map(|s| convert::stop_dict(py, s)).transpose()
}

/// Classifies a response body. Returns a `SiteKind` name.
#[pyfunction]
#[allow(clippy::needless_pass_by_value)] // pyo3 extraction needs an owned Vec
fn classify(
    py: Python<'_>,
    final_url: &str,
    status: i128,
    headers: Vec<(String, String)>,
    body: &str,
) -> PyResult<&'static str> {
    convert::classify_response(final_url, status, &headers, body)
        .map(convert::site_kind_name)
        .map_err(|e| errors::to_py(py, &e))
}

/// Returns the plan for a response body as a dict (see `_native.pyi`).
#[pyfunction]
#[allow(clippy::needless_pass_by_value)] // pyo3 extraction needs an owned Vec
fn plan<'py>(
    py: Python<'py>,
    final_url: &str,
    status: i128,
    headers: Vec<(String, String)>,
    body: &str,
) -> PyResult<Bound<'py, PyDict>> {
    let plan = convert::plan_response(final_url, status, &headers, body)
        .map_err(|e| errors::to_py(py, &e))?;
    convert::plan_dict(py, &plan)
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // Installing is process-wide. A second install (another extension has
    // already set a logger) leaves the existing logger in place.
    if let Ok(logger) = Logger::new(m.py(), Caching::LoggersAndLevels) {
        let _ = logger.set_prefix("marauders_map").install();
    }
    m.add_function(wrap_pyfunction!(version, m)?)?;
    m.add_function(wrap_pyfunction!(fetch, m)?)?;
    m.add_function(wrap_pyfunction!(check_request, m)?)?;
    m.add_function(wrap_pyfunction!(classify, m)?)?;
    m.add_function(wrap_pyfunction!(plan, m)?)?;
    Ok(())
}
