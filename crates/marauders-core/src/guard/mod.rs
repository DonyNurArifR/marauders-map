//! Request guard (PLAN 4.5 steps 3 and 4, 4.8.1, 4.9).

pub mod ssrf;

use crate::config::{Config, SsrfMode};
use crate::error::Error;
use crate::resolver::{Resolver, SystemResolver};
use crate::types::StopReason;
use url::Url;

/// SSRF check for one URL with the system resolver. Blocking DNS: do not
/// call it on an async executor thread. Never panics.
///
/// # Errors
/// [`Error::Network`] when the host does not resolve. [`Error::InvalidUrl`]
/// when the URL has no host.
pub fn check_request(url: &Url, cfg: &Config) -> Result<Option<StopReason>, Error> {
    check_request_with(url, cfg, &SystemResolver)
}

/// [`check_request`] with an injected resolver.
pub(crate) fn check_request_with(
    url: &Url,
    cfg: &Config,
    resolver: &dyn Resolver,
) -> Result<Option<StopReason>, Error> {
    if cfg.ssrf == SsrfMode::Allow {
        return Ok(None);
    }
    match ssrf::validate(url, resolver)? {
        ssrf::Verdict::Refused(addr) => Ok(Some(StopReason::SsrfBlocked {
            address: addr.to_string(),
        })),
        ssrf::Verdict::Allowed(_) => Ok(None),
    }
}
