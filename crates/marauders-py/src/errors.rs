//! Maps core [`Error`] values to the Python exception classes of PLAN 4.16.
//!
//! The classes live in `marauders_map.errors` (pure Python), so the native
//! module never defines its own exception types.

use marauders_core::Error;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

/// Converts a core error into the matching Python exception.
///
/// The message is the core error's `Display` text, which never echoes a URL's
/// userinfo or a response body. If the Python classes cannot be loaded, the
/// result is a `RuntimeError` carrying the same message.
pub(crate) fn to_py(py: Python<'_>, err: &Error) -> PyErr {
    let (class, message) = match err {
        Error::Config(_) => ("ConfigError", err.to_string()),
        Error::InvalidUrl(_) | Error::Timeout(_) | Error::Network(_) | Error::BodyTooLarge(_) => {
            ("FetchError", err.to_string())
        }
        Error::Extraction(_) => ("ExtractionError", err.to_string()),
        Error::RequiredMissing(_) => ("RequiredFieldMissing", err.to_string()),
        Error::Cache(_) | Error::Internal(_) => ("MaraudersError", err.to_string()),
    };
    match build(py, class, &message) {
        Ok(exc) => PyErr::from_value(exc),
        Err(_) => PyRuntimeError::new_err(message),
    }
}

fn build<'py>(py: Python<'py>, class: &str, message: &str) -> PyResult<Bound<'py, PyAny>> {
    let module = py.import("marauders_map.errors")?;
    module.getattr(class)?.call1((message,))
}
