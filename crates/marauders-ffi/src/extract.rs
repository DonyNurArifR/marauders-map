//! Extraction: `mm_extract_json` and the extracted-data handle (`mm_extracted_t`).

use std::ffi::{CString, c_char, c_int};

use marauders_core::normalize::normalize;
use marauders_core::{ExtractSource, Extracted, extract, schema_from_json};

use crate::error::{Failure, MM_ERR_INTERNAL, MM_ERR_INVALID_URL, c_str, free_handle, run};

/// Extracted fields as a JSON document, owned by the handle. Opaque to C.
/// Freed by `mm_extracted_free`.
pub struct MmExtracted {
    json: CString,
}

/// Extracts the fields of `schema_json` from `html`, read as the page at `url`.
///
/// `schema_json` is a schema in JSON (the schema file format, as JSON). On success
/// `*out` is a new handle; `mm_extracted_json` returns the JSON object with
/// keys `url`, `fields`, `missing_optional`, `source` and `fallback_used`.
/// Every string is copied before the call returns. `url` must be http or https,
/// and its userinfo is dropped.
///
/// # Safety
/// `schema_json`, `url` and `html` are NUL-terminated UTF-8 strings. `out` is
/// NULL or valid writable `mm_extracted_t*` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_extract_json(
    schema_json: *const c_char,
    url: *const c_char,
    html: *const c_char,
    out: *mut *mut MmExtracted,
) -> c_int {
    run(|| {
        if out.is_null() {
            return Err(Failure::null("out"));
        }
        // All three strings are read before any parsing, so a bad argument is
        // reported as such whatever the others contain.
        // SAFETY: each argument is forwarded from this function's contract.
        let schema_text = unsafe { c_str(schema_json, "schema") }?;
        // SAFETY: as above.
        let url_text = unsafe { c_str(url, "url") }?;
        // SAFETY: as above.
        let html = unsafe { c_str(html, "html") }?;
        let schema = schema_from_json(schema_text)?;
        let mut url = normalize(url_text)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Failure::new(MM_ERR_INVALID_URL, "URL is not http or https"));
        }
        // Credentials never reach the extracted fields.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        let extracted = extract(html, &url, &schema, None)?;
        let json = CString::new(extracted_json(&extracted))
            .map_err(|_| Failure::new(MM_ERR_INTERNAL, "extracted JSON contained a NUL byte"))?;
        let handle = Box::into_raw(Box::new(MmExtracted { json }));
        // SAFETY: `out` is non-null and writable (checked above and in the contract).
        unsafe { *out = handle };
        Ok(())
    })
}

/// The extracted fields as a UTF-8 JSON object owned by the handle. Valid until
/// `mm_extracted_free`.
///
/// # Safety
/// `ex` is a live handle from `mm_extract_json`; `out` is valid writable
/// `const char*` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_extracted_json(
    ex: *const MmExtracted,
    out: *mut *const c_char,
) -> c_int {
    run(|| {
        if ex.is_null() {
            return Err(Failure::null("ex"));
        }
        if out.is_null() {
            return Err(Failure::null("out"));
        }
        // SAFETY: `ex` is non-null and live (see `# Safety`); used only during this call.
        let json = unsafe { &(*ex).json };
        // SAFETY: `out` is non-null and writable (see `# Safety`).
        unsafe { *out = json.as_ptr() };
        Ok(())
    })
}

/// Frees an extracted-data handle and its JSON. NULL is accepted.
///
/// # Safety
/// `ex` is NULL or a handle from `mm_extract_json` that has not been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_extracted_free(ex: *mut MmExtracted) {
    free_handle(ex);
}

fn extracted_json(extracted: &Extracted) -> String {
    let source = match extracted.source {
        ExtractSource::EmbeddedJson => "embedded_json",
        ExtractSource::Selector => "selector",
        // `MainContent`, and a source these bindings do not know yet.
        _ => "main_content",
    };
    serde_json::json!({
        "url": extracted.url.as_str(),
        "fields": extracted.fields,
        "missing_optional": extracted.missing_optional,
        "source": source,
        "fallback_used": extracted.fallback_used,
    })
    .to_string()
}
