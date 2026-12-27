//! Configuration handle (`mm_config_t`): create, set typed keys, free.

use std::ffi::{c_char, c_int};
use std::time::Duration;

use marauders_core::Config;
use marauders_core::config::{RobotsMode, SsrfMode};
use url::Url;

use crate::error::{Failure, MM_ERR_CONFIG, MM_ERR_UNKNOWN_KEY, c_str, free_handle, run};

/// A configuration. Opaque to C. Created by `mm_config_new`, freed by `mm_config_free`.
pub struct MmConfig {
    inner: Config,
}

/// Creates a configuration with the library defaults.
///
/// On success `*out` is a new handle; free it with `mm_config_free`.
///
/// # Safety
/// `out` must be NULL or a valid pointer to writable `mm_config_t*` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_config_new(out: *mut *mut MmConfig) -> c_int {
    run(|| {
        if out.is_null() {
            return Err(Failure::null("out"));
        }
        let handle = Box::into_raw(Box::new(MmConfig {
            inner: Config::default(),
        }));
        // SAFETY: `out` is non-null and writable (see `# Safety`).
        unsafe { *out = handle };
        Ok(())
    })
}

/// Frees a configuration. NULL is accepted.
///
/// # Safety
/// `cfg` is NULL or a handle from `mm_config_new` that has not been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_config_free(cfg: *mut MmConfig) {
    free_handle(cfg);
}

/// Sets an unsigned integer key. Durations are in milliseconds. Keys:
/// `connect_timeout_ms`, `read_idle_timeout_ms`, `total_timeout_ms`,
/// `per_host_delay_ms`, `retry_backoff_ms`, `max_body_bytes`, `max_redirects`,
/// `per_host_concurrency`, `retries`, `max_dom_nodes`.
///
/// A value that does not fit the field fails here with `MM_ERR_CONFIG`. A value
/// out of the field's range is checked by `mm_fetch`.
///
/// # Safety
/// `cfg` is a live handle from `mm_config_new`. `key` is a NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_config_set_u64(
    cfg: *mut MmConfig,
    key: *const c_char,
    value: u64,
) -> c_int {
    run(|| {
        let cfg = config_mut(cfg)?;
        // SAFETY: forwarded from this function's contract for `key`.
        let key = unsafe { c_str(key, "key") }?;
        set_u64(&mut cfg.inner, key, value)
    })
}

/// Sets a boolean key: `cookies`, `robots_respect` (true respects robots.txt,
/// false ignores it), `ssrf_block` (true blocks private addresses, false
/// allows them).
///
/// # Safety
/// `cfg` is a live handle from `mm_config_new`. `key` is a NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_config_set_bool(
    cfg: *mut MmConfig,
    key: *const c_char,
    value: bool,
) -> c_int {
    run(|| {
        let cfg = config_mut(cfg)?;
        // SAFETY: forwarded from this function's contract for `key`.
        let key = unsafe { c_str(key, "key") }?;
        match key {
            "cookies" => cfg.inner.cookies = value,
            "robots_respect" => {
                cfg.inner.robots = if value {
                    RobotsMode::Respect
                } else {
                    RobotsMode::Ignore
                };
            }
            "ssrf_block" => {
                cfg.inner.ssrf = if value {
                    SsrfMode::Block
                } else {
                    SsrfMode::Allow
                };
            }
            other => return Err(unknown_key(other)),
        }
        Ok(())
    })
}

/// Sets a string key: `user_agent`, `accept`, and `proxy` (an http, https or
/// socks5 URL; the empty string clears it). Values are checked by `mm_fetch`.
///
/// # Safety
/// `cfg` is a live handle from `mm_config_new`. `key` and `value` are
/// NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mm_config_set_str(
    cfg: *mut MmConfig,
    key: *const c_char,
    value: *const c_char,
) -> c_int {
    run(|| {
        let cfg = config_mut(cfg)?;
        // SAFETY: forwarded from this function's contract for `key`.
        let key = unsafe { c_str(key, "key") }?;
        // SAFETY: forwarded from this function's contract for `value`.
        let value = unsafe { c_str(value, "value") }?;
        match key {
            "user_agent" => value.clone_into(&mut cfg.inner.user_agent),
            "accept" => value.clone_into(&mut cfg.inner.accept),
            "proxy" => cfg.inner.proxy = parse_proxy(value)?,
            other => return Err(unknown_key(other)),
        }
        Ok(())
    })
}

/// The core config behind a handle, for the entry points in this crate.
pub(crate) fn config_ref<'a>(cfg: *const MmConfig) -> Result<&'a Config, Failure> {
    if cfg.is_null() {
        return Err(Failure::null("cfg"));
    }
    // SAFETY: the caller of every entry point guarantees a live handle; the
    // reference is used only for the duration of that call.
    Ok(unsafe { &(*cfg).inner })
}

fn config_mut<'a>(cfg: *mut MmConfig) -> Result<&'a mut MmConfig, Failure> {
    if cfg.is_null() {
        return Err(Failure::null("cfg"));
    }
    // SAFETY: the caller of every setter guarantees a live handle used by one
    // thread at a time; the reference lasts only for this call.
    Ok(unsafe { &mut *cfg })
}

fn unknown_key(_key: &str) -> Failure {
    // The key is not repeated: a swapped argument can carry a secret (such as
    // a proxy password), and the message must not echo it.
    Failure::new(MM_ERR_UNKNOWN_KEY, "unknown config key for this setter")
}

fn set_u64(cfg: &mut Config, key: &str, value: u64) -> Result<(), Failure> {
    match key {
        "connect_timeout_ms" => cfg.connect_timeout = Duration::from_millis(value),
        "read_idle_timeout_ms" => cfg.read_idle_timeout = Duration::from_millis(value),
        "total_timeout_ms" => cfg.total_timeout = Duration::from_millis(value),
        "per_host_delay_ms" => cfg.per_host_delay = Duration::from_millis(value),
        "retry_backoff_ms" => cfg.retry_backoff = Duration::from_millis(value),
        "max_body_bytes" => cfg.max_body_bytes = value,
        "max_redirects" => cfg.max_redirects = narrow(key, value)?,
        "per_host_concurrency" => cfg.per_host_concurrency = narrow(key, value)?,
        "retries" => cfg.retries = narrow(key, value)?,
        "max_dom_nodes" => cfg.max_dom_nodes = narrow(key, value)?,
        other => return Err(unknown_key(other)),
    }
    Ok(())
}

fn narrow<T: TryFrom<u64>>(key: &str, value: u64) -> Result<T, Failure> {
    T::try_from(value).map_err(|_| Failure::new(MM_ERR_CONFIG, format!("{key} is out of range")))
}

fn parse_proxy(value: &str) -> Result<Option<Url>, Failure> {
    if value.is_empty() {
        return Ok(None);
    }
    // The parser's message is not used: it could name the input, which may
    // carry credentials.
    Url::parse(value)
        .map(Some)
        .map_err(|_| Failure::new(MM_ERR_CONFIG, "proxy is not a valid URL"))
}
