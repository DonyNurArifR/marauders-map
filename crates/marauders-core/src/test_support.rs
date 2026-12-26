//! Test doubles shared by the guard tests. No network is used.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::error::Error;
use crate::guard::pinning::{BoxFuture, GetRequest, RawResponse, Transport};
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

/// Transport that replays queued replies per URL and records every send.
/// Sends to a URL with no queued reply fail with `Network`.
#[derive(Default)]
pub struct FakeTransport {
    replies: Mutex<HashMap<String, VecDeque<Result<RawResponse, ()>>>>,
    sent: Mutex<Vec<Sent>>,
    pins: Mutex<Vec<(String, Vec<IpAddr>)>>,
}

/// One request as the transport saw it, with the pin for its host at send time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub url: String,
    pub pinned: Option<Vec<IpAddr>>,
}

impl FakeTransport {
    /// Queues a reply for the next send to `url`.
    pub fn reply(&self, url: &str, status: u16, headers: &[(&str, &str)], body: &[u8]) {
        let resp = RawResponse {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_ascii_lowercase(), (*v).to_owned()))
                .collect(),
            body: body.to_vec(),
            truncated: false,
        };
        lock(&self.replies)
            .entry(url.to_owned())
            .or_default()
            .push_back(Ok(resp));
    }

    /// Queues a network failure for the next send to `url`.
    pub fn fail(&self, url: &str) {
        lock(&self.replies)
            .entry(url.to_owned())
            .or_default()
            .push_back(Err(()));
    }

    pub fn sent(&self) -> Vec<Sent> {
        lock(&self.sent).clone()
    }

    /// Every `pin` call, in order.
    pub fn pins(&self) -> Vec<(String, Vec<IpAddr>)> {
        lock(&self.pins).clone()
    }
}

impl Transport for FakeTransport {
    fn get(&self, req: GetRequest) -> BoxFuture<'_, Result<RawResponse, Error>> {
        Box::pin(async move {
            let url = req.url.to_string();
            let pinned = req.url.host_str().and_then(|h| {
                lock(&self.pins)
                    .iter()
                    .rev()
                    .find(|(host, _)| host == h)
                    .map(|(_, addrs)| addrs.clone())
            });
            lock(&self.sent).push(Sent {
                url: url.clone(),
                pinned,
            });
            let next = lock(&self.replies)
                .get_mut(&url)
                .and_then(VecDeque::pop_front);
            match next {
                Some(Ok(resp)) => Ok(resp),
                Some(Err(())) => Err(Error::Network("fake network failure".to_owned())),
                None => Err(Error::Network(format!("no fake reply for {url}"))),
            }
        })
    }

    fn pin(&self, host: &str, addrs: &[IpAddr]) {
        lock(&self.pins).push((host.to_owned(), addrs.to_vec()));
    }
}

/// Resolver that takes `delay` before answering. Used to check the DNS bound.
pub struct SlowResolver {
    pub delay: std::time::Duration,
}

impl Resolver for SlowResolver {
    fn resolve(&self, _host: &str) -> Result<Vec<IpAddr>, Error> {
        std::thread::sleep(self.delay);
        Ok(vec![IpAddr::from([93, 184, 216, 34])])
    }
}
