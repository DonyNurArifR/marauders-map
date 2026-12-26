//! Error model (PLAN 4.3).

/// Failures of core operations. Stop outcomes are not errors; they are
/// [`crate::FetchPlan::StopAndReport`] on an `Ok` result.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("invalid config: {0}")]
    /// A configuration value is missing, malformed or out of range.
    Config(String),
    #[error("invalid URL: {0}")]
    /// The URL cannot be parsed or is not an allowed http or https URL.
    InvalidUrl(String),
    #[error("request timed out after {0:?}")]
    /// A request ran past its time limit.
    Timeout(std::time::Duration),
    #[error("network error: {0}")]
    /// A connection or transport failure.
    Network(String),
    #[error("body exceeds {0} bytes")]
    /// The response body is larger than `max_body_bytes`.
    BodyTooLarge(u64),
    #[error("extraction failed: {0}")]
    /// A page could not be parsed or extracted from.
    Extraction(String),
    #[error("required field missing: {0}")]
    /// A required schema field was not found on the page.
    RequiredMissing(String),
    #[error("cache error: {0}")]
    /// The cache or the signature store failed.
    Cache(String),
    #[error("internal error: {0}")]
    /// An unexpected internal state. This is a bug; please report it.
    Internal(String),
}
