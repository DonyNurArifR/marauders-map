//! Error model (PLAN 4.3).

/// Failures of core operations. Stop outcomes are not errors; they are
/// [`crate::FetchPlan::StopAndReport`] on an `Ok` result.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("invalid config: {0}")]
    Config(String),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("request timed out after {0:?}")]
    Timeout(std::time::Duration),
    #[error("network error: {0}")]
    Network(String),
    #[error("body exceeds {0} bytes")]
    BodyTooLarge(u64),
    #[error("extraction failed: {0}")]
    Extraction(String),
    #[error("required field missing: {0}")]
    RequiredMissing(String),
    #[error("cache error: {0}")]
    Cache(String),
    #[error("internal error: {0}")]
    Internal(String),
}
