//! Status codes, the thread-local last error, and the guard every entry point
//! runs inside. No panic crosses the boundary: a panic becomes `MM_ERR_PANIC`.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};

use marauders_core::Error;

/// Success.
pub const MM_OK: c_int = 0;
/// A config value is missing, malformed or out of range (`Error::Config`).
pub const MM_ERR_CONFIG: c_int = 2;
/// The URL cannot be parsed or is not an allowed http or https URL (`Error::InvalidUrl`).
pub const MM_ERR_INVALID_URL: c_int = 3;
/// A request ran past its time limit (`Error::Timeout`).
pub const MM_ERR_TIMEOUT: c_int = 4;
/// A connection or transport failure (`Error::Network`).
pub const MM_ERR_NETWORK: c_int = 5;
/// The response body is larger than `max_body_bytes` (`Error::BodyTooLarge`).
pub const MM_ERR_BODY_TOO_LARGE: c_int = 6;
/// A page could not be parsed or extracted from (`Error::Extraction`).
pub const MM_ERR_EXTRACTION: c_int = 7;
/// A required schema field was not found on the page (`Error::RequiredMissing`).
pub const MM_ERR_REQUIRED_MISSING: c_int = 8;
/// The cache or the signature store failed (`Error::Cache`).
pub const MM_ERR_CACHE: c_int = 9;
/// An unexpected internal state (`Error::Internal`). This is a bug; please report it.
pub const MM_ERR_INTERNAL: c_int = 10;
/// A required pointer argument is NULL.
pub const MM_ERR_NULL_POINTER: c_int = 11;
/// A string argument is not valid UTF-8.
pub const MM_ERR_INVALID_UTF8: c_int = 12;
/// A config key name is not known for the setter that received it.
pub const MM_ERR_UNKNOWN_KEY: c_int = 13;
/// A body contains a NUL byte, so it cannot be returned as a C string.
pub const MM_ERR_NUL_IN_DATA: c_int = 14;
/// A panic was caught at the boundary. This is a bug; please report it.
pub const MM_ERR_PANIC: c_int = 15;
/// Per-host spacing would need more waiting than is allowed (`Error::SpacingLimit`).
pub const MM_ERR_SPACING_LIMIT: c_int = 16;

/// A failed call: its status code and a message that names no URL userinfo,
/// response body or page text.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) code: c_int,
    pub(crate) message: String,
}

impl Failure {
    pub(crate) fn new(code: c_int, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn null(name: &str) -> Self {
        Self::new(MM_ERR_NULL_POINTER, format!("{name} is NULL"))
    }
}

impl From<Error> for Failure {
    fn from(err: Error) -> Self {
        let code = match &err {
            Error::Config(_) => MM_ERR_CONFIG,
            Error::InvalidUrl(_) => MM_ERR_INVALID_URL,
            Error::Timeout(_) => MM_ERR_TIMEOUT,
            Error::SpacingLimit(_) => MM_ERR_SPACING_LIMIT,
            Error::Network(_) => MM_ERR_NETWORK,
            Error::BodyTooLarge(_) => MM_ERR_BODY_TOO_LARGE,
            Error::Extraction(_) => MM_ERR_EXTRACTION,
            Error::RequiredMissing(_) => MM_ERR_REQUIRED_MISSING,
            Error::Cache(_) => MM_ERR_CACHE,
            // `Internal`, and an error these bindings do not know yet.
            _ => MM_ERR_INTERNAL,
        };
        let message = match &err {
            // A per-field message echoes the page value that failed to coerce,
            // so only the field name is kept (as the Python layer does).
            Error::Extraction(raw) => sanitize_extraction(raw),
            other => other.to_string(),
        };
        Self::new(code, message)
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

thread_local! {
    /// Status and message of the last call on this thread.
    static LAST: RefCell<(c_int, CString)> = RefCell::new((MM_OK, CString::default()));
}

/// Records the last error. If the thread-local is already being destroyed
/// (thread exit), the record is dropped rather than panicking.
fn record(code: c_int, message: &str) {
    // NUL bytes are replaced first, so the conversion cannot fail.
    let message = CString::new(message.replace('\0', " ")).unwrap_or_default();
    let _ = LAST.try_with(|last| {
        if let Ok(mut slot) = last.try_borrow_mut() {
            *slot = (code, message);
        }
    });
}

/// A static empty C string, returned when the thread-local is unavailable.
static EMPTY: &[u8] = b"\0";

/// Runs one entry point: clears the last error, calls `body`, records any
/// failure, and converts a panic into `MM_ERR_PANIC`. Output pointers are
/// written by `body` only on success.
pub(crate) fn run(body: impl FnOnce() -> Result<(), Failure>) -> c_int {
    record(MM_OK, "");
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(Ok(())) => MM_OK,
        Ok(Err(failure)) => {
            record(failure.code, &failure.message);
            failure.code
        }
        Err(_) => {
            record(MM_ERR_PANIC, "internal panic; please report this bug");
            MM_ERR_PANIC
        }
    }
}

/// Frees a handle made by `Box::into_raw`. NULL is a no-op. A panic in drop
/// is caught so it cannot unwind into C.
pub(crate) fn free_handle<T>(handle: *mut T) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller passes a pointer from `Box::into_raw` of this
        // type that has not been freed; ownership returns here once.
        drop(unsafe { Box::from_raw(handle) });
    }));
}

/// Reads a NUL-terminated UTF-8 argument.
///
/// # Safety
/// `p` is NULL or points to a NUL-terminated string that stays valid and
/// unchanged for the duration of the call.
pub(crate) unsafe fn c_str<'a>(p: *const c_char, name: &str) -> Result<&'a str, Failure> {
    if p.is_null() {
        return Err(Failure::null(name));
    }
    // SAFETY: `p` is non-null, and the caller guarantees it is a valid,
    // NUL-terminated string for the duration of the call (see `# Safety`).
    let text = unsafe { CStr::from_ptr(p) };
    text.to_str()
        .map_err(|_| Failure::new(MM_ERR_INVALID_UTF8, format!("{name} is not valid UTF-8")))
}

/// Copies the bytes of `value` into a new C string handed to C through an
/// out-pointer. Fails for interior NUL, which C strings cannot carry.
pub(crate) fn to_c_string(value: String) -> Option<CString> {
    CString::new(value).ok()
}

/// The status of the last call on this thread: the message, valid until the
/// next call on this thread.
///
/// Returns a pointer to an empty string when the last call succeeded. The
/// pointer is owned by the library; do not free it.
///
/// # Safety
/// Takes no arguments. The returned pointer is valid until the next library
/// call on this thread, or until the thread exits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_last_error() -> *const c_char {
    LAST.try_with(|last| {
        last.try_borrow()
            .map_or(EMPTY.as_ptr().cast(), |slot| slot.1.as_ptr())
    })
    .unwrap_or_else(|_| EMPTY.as_ptr().cast())
}

/// The status code of the last call on this thread (`MM_OK` after success).
///
/// # Safety
/// Takes no arguments. Reads thread-local state only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_error_code() -> c_int {
    LAST.try_with(|last| last.try_borrow().map_or(MM_ERR_INTERNAL, |slot| slot.0))
        .unwrap_or(MM_ERR_INTERNAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_inside_run_becomes_panic_code() {
        let rc = run(|| panic!("boom"));
        assert_eq!(rc, MM_ERR_PANIC);
        assert_eq!(unsafe_error_code(), MM_ERR_PANIC);
        assert_eq!(run(|| Ok(())), MM_OK);
        assert_eq!(unsafe_error_code(), MM_OK);
    }

    #[test]
    fn failure_is_recorded_with_its_code() {
        let rc = run(|| Err(Failure::new(MM_ERR_CONFIG, "bad value")));
        assert_eq!(rc, MM_ERR_CONFIG);
        let msg = LAST.with(|last| last.borrow().1.clone());
        assert_eq!(msg.to_str(), Ok("bad value"));
    }

    #[test]
    fn extraction_message_keeps_only_field_name() {
        let f = Failure::from(Error::Extraction(
            "field `price`: value `secret page text`".into(),
        ));
        assert_eq!(f.code, MM_ERR_EXTRACTION);
        assert!(!f.message.contains("secret"));
        assert!(f.message.contains("price"));
    }

    fn unsafe_error_code() -> c_int {
        // SAFETY: takes no arguments and reads thread-local state only.
        unsafe { mm_error_code() }
    }
}
