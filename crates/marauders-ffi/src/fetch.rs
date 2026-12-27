//! Fetch: `mm_fetch` and the result handle (`mm_result_t`).

use std::ffi::{CString, c_char, c_int};

use marauders_core::{FetchResult, SiteKind, fetch, normalize::normalize};

use crate::config::{MmConfig, config_ref};
use crate::error::{Failure, MM_ERR_NUL_IN_DATA, c_str, free_handle, run, to_c_string};

/// The body as the handle holds it.
enum Body {
    /// No body: the plan was `Skip` or `StopAndReport`.
    Absent,
    /// The body text, NUL-terminated.
    Text(CString),
    /// The body has a NUL byte, so C cannot read it as a string. Reported by `mm_result_body`.
    HasNul,
}

/// The outcome of one `mm_fetch`. Opaque to C. Freed by `mm_result_free`.
pub struct MmResult {
    status: u16,
    kind: CString,
    body: Body,
}

impl MmResult {
    fn from_core(result: FetchResult) -> Self {
        let body = match result.body {
            None => Body::Absent,
            Some(text) => to_c_string(text).map_or(Body::HasNul, Body::Text),
        };
        Self {
            status: result.status,
            kind: CString::new(kind_name(result.kind)).unwrap_or_default(),
            body,
        }
    }
}

/// Stable name of a page kind, as C callers see it.
fn kind_name(kind: SiteKind) -> &'static str {
    match kind {
        SiteKind::Static => "static",
        SiteKind::ServerRendered => "server_rendered",
        SiteKind::EmbeddedJson => "embedded_json",
        SiteKind::ClientRendered => "client_rendered",
        SiteKind::Php => "php",
        SiteKind::Blocked => "blocked",
        SiteKind::Challenge => "challenge",
        SiteKind::Captcha => "captcha",
        SiteKind::LoginRequired => "login_required",
        SiteKind::UnsupportedContent => "unsupported_content",
        SiteKind::Unknown => "unknown",
    }
}

/// Fetches one URL with the given configuration (blocking).
///
/// On success `*out` is a new result handle; free it with `mm_result_free`. A
/// stop (SSRF, robots, challenge, rate limit) is success with no body. `cfg` is
/// validated here. `url` is copied before the call returns.
///
/// Blocks the calling thread. Called from a thread that is already inside a
/// Tokio runtime, it returns `MM_ERR_INTERNAL`. The library runs one
/// process-wide runtime; a process forked after its first use also gets
/// `MM_ERR_INTERNAL`, so start a new process instead.
///
/// # Safety
/// `cfg` is a live handle from `mm_config_new`. `url` is a NUL-terminated UTF-8
/// string. `out` is NULL or valid writable `mm_result_t*` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_fetch(
    cfg: *const MmConfig,
    url: *const c_char,
    out: *mut *mut MmResult,
) -> c_int {
    run(|| {
        if out.is_null() {
            return Err(Failure::null("out"));
        }
        let cfg = config_ref(cfg)?;
        // SAFETY: forwarded from this function's contract for `url`.
        let url = normalize(unsafe { c_str(url, "url") }?)?;
        let result = fetch(&url, cfg)?;
        let handle = Box::into_raw(Box::new(MmResult::from_core(result)));
        // SAFETY: `out` is non-null and writable (checked above and in the contract).
        unsafe { *out = handle };
        Ok(())
    })
}

/// HTTP status of the final response.
///
/// # Safety
/// `res` is a live result handle; `out` is valid writable `uint16_t` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_result_status(res: *const MmResult, out: *mut u16) -> c_int {
    run(|| {
        let res = result_ref(res)?;
        if out.is_null() {
            return Err(Failure::null("out"));
        }
        // SAFETY: `out` is non-null and writable (see `# Safety`).
        unsafe { *out = res.status };
        Ok(())
    })
}

/// The body as a UTF-8 string owned by the handle. Valid until `mm_result_free`.
/// `*out` is NULL, with `MM_OK`, when the result has no body. A body with a NUL
/// byte fails with `MM_ERR_NUL_IN_DATA`.
///
/// # Safety
/// `res` is a live result handle; `out` is valid writable `const char*` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_result_body(res: *const MmResult, out: *mut *const c_char) -> c_int {
    run(|| {
        let res = result_ref(res)?;
        if out.is_null() {
            return Err(Failure::null("out"));
        }
        let ptr = match &res.body {
            Body::Absent => std::ptr::null(),
            Body::Text(text) => text.as_ptr(),
            Body::HasNul => {
                return Err(Failure::new(
                    MM_ERR_NUL_IN_DATA,
                    "body contains a NUL byte and cannot be returned as a C string",
                ));
            }
        };
        // SAFETY: `out` is non-null and writable (see `# Safety`).
        unsafe { *out = ptr };
        Ok(())
    })
}

/// The page kind as a name such as `static` or `blocked`. Owned by the handle.
///
/// # Safety
/// `res` is a live result handle; `out` is valid writable `const char*` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_result_kind(res: *const MmResult, out: *mut *const c_char) -> c_int {
    run(|| {
        let res = result_ref(res)?;
        if out.is_null() {
            return Err(Failure::null("out"));
        }
        // SAFETY: `out` is non-null and writable (see `# Safety`).
        unsafe { *out = res.kind.as_ptr() };
        Ok(())
    })
}

/// Frees a result handle and the strings it owns. NULL is accepted.
///
/// # Safety
/// `res` is NULL or a handle from `mm_fetch` that has not been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_result_free(res: *mut MmResult) {
    free_handle(res);
}

fn result_ref<'a>(res: *const MmResult) -> Result<&'a MmResult, Failure> {
    if res.is_null() {
        return Err(Failure::null("res"));
    }
    // SAFETY: the caller of every entry point guarantees a live handle; the
    // reference lasts only for this call.
    Ok(unsafe { &*res })
}
