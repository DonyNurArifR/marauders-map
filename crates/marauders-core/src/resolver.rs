//! DNS resolution seam (PLAN 4.9.2). The SSRF guard resolves through this
//! trait, so tests inject a map and need no network.

use std::net::{IpAddr, ToSocketAddrs};

use crate::error::Error;

/// Resolves a host name to the addresses it currently maps to.
pub trait Resolver: Send + Sync {
    /// Returns every address the name resolves to.
    ///
    /// # Errors
    /// [`Error::Network`] when resolution fails or yields no address.
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, Error>;
}

/// Resolves through the operating system (`getaddrinfo`). Blocking.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, Error> {
        let addrs: Vec<IpAddr> = (host, 0u16)
            .to_socket_addrs()
            .map_err(|e| Error::Network(format!("dns lookup failed: {e}")))?
            .map(|addr| addr.ip())
            .collect();
        if addrs.is_empty() {
            return Err(Error::Network(
                "dns lookup returned no addresses".to_owned(),
            ));
        }
        Ok(addrs)
    }
}
