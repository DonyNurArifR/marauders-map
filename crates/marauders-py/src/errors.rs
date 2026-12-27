//! Maps core [`Error`] values to the Python exception classes.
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
    let (class, message) = class_and_message(err);
    match build(py, class, &message) {
        Ok(exc) => PyErr::from_value(exc),
        Err(_) => PyRuntimeError::new_err(message),
    }
}

/// The Python exception class name and message for a core error. The message
/// is the core `Display` text, which never echoes a URL's userinfo or a body.
pub(crate) fn class_and_message(err: &Error) -> (&'static str, String) {
    match err {
        Error::Config(_) => ("ConfigError", err.to_string()),
        Error::InvalidUrl(_)
        | Error::Timeout(_)
        | Error::SpacingLimit(_)
        | Error::Network(_)
        | Error::BodyTooLarge(_) => ("FetchError", err.to_string()),
        Error::Extraction(_) => ("ExtractionError", err.to_string()),
        Error::RequiredMissing(_) => ("RequiredFieldMissing", err.to_string()),
        // `Cache`, `Internal`, and errors these bindings do not know yet.
        _ => ("MaraudersError", err.to_string()),
    }
}

/// Converts a schema error from core into `SchemaError`. Core reports schema
/// problems as `Error::Config("schema:...")`; the text names schema keys and
/// field names only, never page content.
pub(crate) fn schema_to_py(py: Python<'_>, err: &Error) -> PyErr {
    let message = match err {
        Error::Config(m) => m.clone(),
        other => other.to_string(),
    };
    match build(py, "SchemaError", &message) {
        Ok(exc) => PyErr::from_value(exc),
        Err(_) => PyRuntimeError::new_err(message),
    }
}

/// Converts an extraction error from core. A per-field message in core echoes
/// the clipped page value that failed to coerce, so only the field name is
/// kept for those. Other extraction messages name limits and never page text.
pub(crate) fn extraction_to_py(py: Python<'_>, err: &Error) -> PyErr {
    let (class, message) = match err {
        Error::RequiredMissing(name) => (
            "RequiredFieldMissing",
            format!("required field missing: {name}"),
        ),
        Error::Extraction(raw) => ("ExtractionError", sanitize_extraction(raw)),
        other => ("MaraudersError", other.to_string()),
    };
    match build(py, class, &message) {
        Ok(exc) => PyErr::from_value(exc),
        Err(_) => PyRuntimeError::new_err(message),
    }
}

/// Keeps the field name from "field `name`:..." and drops the detail after it.
fn sanitize_extraction(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("field `")
        && let Some(end) = rest.find('`')
    {
        return format!(
            "extraction failed: field `{}` could not be read",
            &rest[..end]
        );
    }
    format!("extraction failed: {raw}")
}

fn build<'py>(py: Python<'py>, class: &str, message: &str) -> PyResult<Bound<'py, PyAny>> {
    let module = py.import("marauders_map.errors")?;
    module.getattr(class)?.call1((message,))
}
