//! Extraction (PLAN 4.12 to 4.13). Owner: rust-extract.
//!
//! Nothing here is reachable from the public API until T3.4 and T3.6 wire it
//! in, so the modules carry an explicit `dead_code` allowance.

#[allow(
    dead_code,
    reason = "wired into extract_fields by T3.2 and the API by T3.6"
)]
pub(crate) mod embedded_json;
