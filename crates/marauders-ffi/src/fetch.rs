//! Fetch: `mm_fetch` and the result handle (`mm_result_t`).

use std::ffi::{CStr, CString, c_char, c_int};

use marauders_core::{FetchPlan, FetchResult, SiteKind, StopReason, fetch, normalize::normalize};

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
    plan: &'static CStr,
    stop_reason: Option<&'static CStr>,
    retry_after_secs: Option<u64>,
    final_url: CString,
    warnings: Vec<CString>,
}

impl MmResult {
    fn from_core(result: FetchResult) -> Self {
        let body = match result.body {
            None => Body::Absent,
            Some(text) => to_c_string(text).map_or(Body::HasNul, Body::Text),
        };
        let plan = match &result.plan {
            FetchPlan::UseHttp => c"use_http",
            FetchPlan::NeedsBrowser { .. } => c"needs_browser",
            FetchPlan::Skip { .. } => c"skip",
            // `StopAndReport`, and a plan these bindings do not know yet.
            _ => c"stop",
        };
        let (stop_reason, retry_after_secs) = match &result.plan {
            FetchPlan::StopAndReport { reason } => (
                Some(stop_name(reason)),
                match reason {
                    StopReason::RateLimited { retry_after_secs } => *retry_after_secs,
                    _ => None,
                },
            ),
            _ => (None, None),
        };
        Self {
            plan,
            stop_reason,
            retry_after_secs,
            // A URL never holds a NUL byte.
            final_url: CString::new(result.final_url.as_str()).unwrap_or_default(),
            warnings: result
                .warnings
                .into_iter()
                .map(|w| CString::new(w.replace('\0', " ")).unwrap_or_default())
                .collect(),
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
        _ => "unknown",
    }
}

/// Stable name of a stop reason, as C and Python callers see it.
fn stop_name(reason: &StopReason) -> &'static CStr {
    match reason {
        StopReason::Challenge { .. } => c"challenge",
        StopReason::Captcha { .. } => c"captcha",
        StopReason::LoginWall => c"login_wall",
        StopReason::RateLimited { .. } => c"rate_limited",
        StopReason::Forbidden => c"forbidden",
        StopReason::RobotsDisallowed => c"robots_disallowed",
        StopReason::SsrfBlocked { .. } => c"ssrf_blocked",
        StopReason::RedirectLimit => c"redirect_limit",
        StopReason::ServerError { .. } => c"server_error",
        _ => c"unknown",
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

/// Writes what `read` finds in the result to `out`.
///
/// # Safety
/// `res` is a live result handle; `out` is NULL or valid writable storage.
unsafe fn answer<T>(res: *const MmResult, out: *mut T, read: impl FnOnce(&MmResult) -> T) -> c_int {
    run(|| {
        let res = result_ref(res)?;
        if out.is_null() {
            return Err(Failure::null("out"));
        }
        // SAFETY: `out` is non-null and writable (see `# Safety`).
        unsafe { *out = read(res) };
        Ok(())
    })
}

/// The next step for the page: `use_http`, `needs_browser`, `skip` or `stop`.
/// Owned by the library.
///
/// # Safety
/// `res` is a live result handle; `out` is valid writable `const char*` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_result_plan(res: *const MmResult, out: *mut *const c_char) -> c_int {
    // SAFETY: forwarded from this function's contract.
    unsafe { answer(res, out, |res| res.plan.as_ptr()) }
}

/// Why fetching stopped, such as `rate_limited` or `robots_disallowed`. `*out`
/// is NULL, with `MM_OK`, when the plan is not `stop`.
///
/// # Safety
/// `res` is a live result handle; `out` is valid writable `const char*` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_result_stop_reason(
    res: *const MmResult,
    out: *mut *const c_char,
) -> c_int {
    // SAFETY: forwarded from this function's contract.
    unsafe {
        answer(res, out, |res| {
            res.stop_reason.map_or(std::ptr::null(), CStr::as_ptr)
        })
    }
}

/// The seconds a rate-limit stop asks to wait, or -1 when the result names none.
///
/// # Safety
/// `res` is a live result handle; `out` is valid writable `int64_t` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_result_retry_after(res: *const MmResult, out: *mut i64) -> c_int {
    // SAFETY: forwarded from this function's contract.
    unsafe {
        answer(res, out, |res| {
            res.retry_after_secs
                .map_or(-1, |secs| i64::try_from(secs).unwrap_or(i64::MAX))
        })
    }
}

/// The URL after redirects. Owned by the handle.
///
/// # Safety
/// `res` is a live result handle; `out` is valid writable `const char*` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_result_final_url(
    res: *const MmResult,
    out: *mut *const c_char,
) -> c_int {
    // SAFETY: forwarded from this function's contract.
    unsafe { answer(res, out, |res| res.final_url.as_ptr()) }
}

/// The number of warnings on the result.
///
/// # Safety
/// `res` is a live result handle; `out` is valid writable `size_t` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_result_warning_count(res: *const MmResult, out: *mut usize) -> c_int {
    // SAFETY: forwarded from this function's contract.
    unsafe { answer(res, out, |res| res.warnings.len()) }
}

/// Warning number `index`, from 0. Owned by the handle. `*out` is NULL, with
/// `MM_OK`, when there is no warning at `index`.
///
/// # Safety
/// `res` is a live result handle; `out` is valid writable `const char*` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_result_warning(
    res: *const MmResult,
    index: usize,
    out: *mut *const c_char,
) -> c_int {
    // SAFETY: forwarded from this function's contract.
    unsafe {
        answer(res, out, |res| {
            res.warnings
                .get(index)
                .map_or(std::ptr::null(), |w| w.as_ptr())
        })
    }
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
