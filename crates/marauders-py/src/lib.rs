//! Python bindings for marauders-core.
//!
//! The extension is built by maturin as `marauders_map._native`. maturin
//! sets up the `PyO3` build for the extension; the crate has no
//! `extension-module` feature, so `cargo test` links libpython as usual.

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
