//! C ABI for marauders-core.
//!
//! Every function returns an `int` status (`MM_OK` is 0) or, for the free
//! functions, nothing. Results come back through out-parameters. Input strings
//! are UTF-8 and NUL-terminated, and are copied before the call returns. No
//! panic crosses the boundary. The last error on each thread is available from
//! `mm_last_error` and `mm_error_code`.
//!
//! Handles: `mm_config_t` (see `mm_config_new`), `mm_result_t` (see `mm_fetch`)
//! and `mm_extracted_t` (see `mm_extract_json`). Each has one free function.
//! Strings borrowed from a handle are valid until that handle is freed.
//!
//! Threads: a handle is used by one thread at a time. The library owns one
//! process-wide Tokio runtime, created on first use. A process forked after
//! that use gets `MM_ERR_INTERNAL` from `mm_fetch` and `mm_extract_json` is
//! unaffected.

#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::c_int;

/// ABI version. Increases with any breaking change to this header.
pub const MM_ABI_VERSION: c_int = 1;

mod config;
mod error;
mod extract;
mod fetch;

pub use config::{
    MmConfig, mm_config_free, mm_config_new, mm_config_set_bool, mm_config_set_str,
    mm_config_set_u64,
};
pub use error::{
    MM_ERR_BODY_TOO_LARGE, MM_ERR_CACHE, MM_ERR_CONFIG, MM_ERR_EXTRACTION, MM_ERR_INTERNAL,
    MM_ERR_INVALID_URL, MM_ERR_INVALID_UTF8, MM_ERR_NETWORK, MM_ERR_NUL_IN_DATA,
    MM_ERR_NULL_POINTER, MM_ERR_PANIC, MM_ERR_REQUIRED_MISSING, MM_ERR_SPACING_LIMIT,
    MM_ERR_TIMEOUT, MM_ERR_UNKNOWN_KEY, MM_OK, mm_error_code, mm_last_error,
};
pub use extract::{MmExtracted, mm_extract_json, mm_extracted_free, mm_extracted_json};
pub use fetch::{
    MmResult, mm_fetch, mm_result_body, mm_result_final_url, mm_result_free, mm_result_kind,
    mm_result_plan, mm_result_retry_after, mm_result_status, mm_result_stop_reason,
    mm_result_warning, mm_result_warning_count,
};
