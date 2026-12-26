//! Test doubles shared by the guard tests. No network is used.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::error::Error;
use crate::resolver::Resolver;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Resolver backed by a fixed map. Unknown names fail with `Network`.
#[derive(Default)]
pub struct MapResolver {
    map: HashMap<String, Vec<IpAddr>>,
    calls: Mutex<usize>,
}

impl MapResolver {
    pub fn with(mut self, host: &str, addrs: &[&str]) -> Self {
        let parsed = addrs.iter().filter_map(|a| a.parse().ok()).collect();
        self.map.insert(host.to_owned(), parsed);
        self
    }

    pub fn calls(&self) -> usize {
        *lock(&self.calls)
    }
}

impl Resolver for MapResolver {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, Error> {
        *lock(&self.calls) += 1;
        self.map
            .get(host)
            .cloned()
            .ok_or_else(|| Error::Network(format!("no test mapping for {host}")))
    }
}
