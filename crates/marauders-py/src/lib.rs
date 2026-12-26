//! Python bindings for marauders-core.
//!
//! The extension is built by maturin as `marauders_map._native`. The
//! `pyo3/extension-module` feature is enabled in `pyproject.toml`
//! (`[tool.maturin] features`), not here, so `cargo test` links libpython.

use pyo3::prelude::*;

/// Returns the version of the native extension.
#[pyfunction]
fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(version, m)?)?;
    Ok(())
}
