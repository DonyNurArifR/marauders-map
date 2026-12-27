//! Extraction bindings (PLAN 4.12 to 4.14, 4.16).
//!
//! `NativeSchema` holds a validated core [`Schema`]; the Python `Schema` class
//! wraps it. `extract` and `main_content` run with the GIL released. A
//! signature store exists only when the Python layer passes a directory, so a
//! call without one learns nothing (the core `store` argument works the same).

use std::path::Path;

use marauders_core::normalize::normalize;
use marauders_core::{Error, ExtractSource, FileSignatureStore, Schema, SignatureStore};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PyList};

use crate::errors;

/// A validated schema, returned by `from_json` and `from_file`.
#[pyclass(name = "Schema", module = "marauders_map._native", frozen)]
pub(crate) struct NativeSchema {
    inner: Schema,
}

#[pymethods]
impl NativeSchema {
    /// Parses and validates a JSON schema text.
    ///
    /// # Errors
    /// `SchemaError` for any invalid or oversize schema.
    #[staticmethod]
    fn from_json(py: Python<'_>, text: &Bound<'_, PyAny>) -> PyResult<Self> {
        let text = text_arg(text).map_err(|e| errors::schema_to_py(py, &e))?;
        py.detach(|| marauders_core::schema_from_json(&text))
            .map(|inner| Self { inner })
            .map_err(|e| errors::schema_to_py(py, &e))
    }

    /// Reads and validates a `.json`, `.yaml` or `.yml` schema file.
    ///
    /// # Errors
    /// `SchemaError` for an unknown extension, an unreadable or oversize file,
    /// or an invalid schema.
    #[staticmethod]
    fn from_file(py: Python<'_>, path: &Bound<'_, PyAny>) -> PyResult<Self> {
        let path = text_arg(path).map_err(|e| errors::schema_to_py(py, &e))?;
        // The file check and read run without the GIL: a FIFO must not block other threads.
        py.detach(|| marauders_core::schema_load_file(Path::new(&path)))
            .map(|inner| Self { inner })
            .map_err(|e| errors::schema_to_py(py, &e))
    }

    /// The schema name, which keys the signature store.
    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    /// The names of the fields the schema marks `required`, in schema order.
    #[getter]
    fn required_fields(&self) -> Vec<String> {
        self.inner
            .fields
            .iter()
            .filter(|field| field.required)
            .map(|field| field.name.clone())
            .collect()
    }
}

/// Extracts the fields of `schema` from `html`, which was served at `url`.
/// `signature_dir`, when given, is the directory of the signature store
/// (PLAN 4.14). Returns a dict: `url`, `fields_json` (a JSON object text),
/// `missing_optional`, `source` (an `ExtractSource` name) and `fallback_used`.
///
/// # Errors
/// `ConfigError` for a bad `html` argument, `FetchError` for a bad URL,
/// `RequiredFieldMissing` and `ExtractionError` from the core.
#[pyfunction]
#[pyo3(signature = (html, url, schema, signature_dir=None))]
fn extract<'py>(
    py: Python<'py>,
    html: &Bound<'py, PyAny>,
    url: &Bound<'py, PyAny>,
    schema: &Bound<'py, NativeSchema>,
    signature_dir: Option<String>,
) -> PyResult<Bound<'py, PyDict>> {
    let html = text_arg(html).map_err(|e| errors::to_py(py, &e))?;
    let url = crate::convert::url_arg(url)
        .and_then(|raw| page_url(&raw))
        .map_err(|e| errors::to_py(py, &e))?;
    let store = signature_dir.map(FileSignatureStore::new);
    let schema = schema.get();
    let extracted = py
        .detach(|| {
            let store: Option<&dyn SignatureStore> =
                store.as_ref().map(|s| s as &dyn SignatureStore);
            marauders_core::extract(&html, &url, &schema.inner, store)
        })
        .map_err(|e| errors::extraction_to_py(py, &e))?;
    let fields_json = serde_json::to_string(&extracted.fields)
        .map_err(|e| errors::to_py(py, &Error::Internal(format!("fields: {e}"))))?;
    let d = PyDict::new(py);
    d.set_item("url", extracted.url.as_str())?;
    d.set_item("fields_json", fields_json)?;
    d.set_item(
        "missing_optional",
        PyList::new(py, &extracted.missing_optional)?,
    )?;
    d.set_item("source", source_name(extracted.source))?;
    d.set_item("fallback_used", PyList::new(py, &extracted.fallback_used)?)?;
    Ok(d)
}

/// The main content of `html` as plain text (PLAN 4.13), with the GIL released.
///
/// # Errors
/// `ConfigError` for a bad `html` argument, `ExtractionError` past the parse
/// limits.
#[pyfunction]
fn main_content(py: Python<'_>, html: &Bound<'_, PyAny>) -> PyResult<String> {
    let html = text_arg(html).map_err(|e| errors::to_py(py, &e))?;
    py.detach(|| marauders_core::main_content(&html))
        .map_err(|e| errors::extraction_to_py(py, &e))
}

/// Registers the extraction classes and functions on the native module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<NativeSchema>()?;
    m.add_function(wrap_pyfunction!(extract, m)?)?;
    m.add_function(wrap_pyfunction!(main_content, m)?)?;
    Ok(())
}

/// The `ExtractSource` name in `PascalCase`, as the site kinds are (G73).
fn source_name(source: ExtractSource) -> &'static str {
    match source {
        ExtractSource::EmbeddedJson => "EmbeddedJson",
        ExtractSource::Selector => "Selector",
        ExtractSource::MainContent => "MainContent",
    }
}

/// The URL a page is extracted under: normalized (PLAN 4.8.3), http or https,
/// and without userinfo, so no credential reaches `Extracted.url`. The query
/// is kept as given. Errors never echo the URL.
///
/// # Errors
/// [`Error::InvalidUrl`] for an unparsable URL, another scheme, or userinfo.
fn page_url(raw: &str) -> Result<url::Url, Error> {
    let url = normalize(raw)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::InvalidUrl("URL must be http or https".to_owned()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::InvalidUrl(
            "URL must not contain a username or password".to_owned(),
        ));
    }
    Ok(url)
}

/// A Python `str` argument as Rust text. Anything else, or a string with lone
/// surrogates, is a `ConfigError`.
fn text_arg(value: &Bound<'_, PyAny>) -> Result<String, Error> {
    value
        .extract::<String>()
        .map_err(|_| Error::Config("argument must be a string without lone surrogates".to_owned()))
}
