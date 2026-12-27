//! Test doubles shared by the guard tests. No network is used.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::Error;
use crate::guard::pinning::{BodySource, BoxFuture, GetRequest, Head, Transport};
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

/// Resolver that answers the n-th call from `answers[n]`, repeating the last
/// answer after that. Models a name whose DNS answer changes (rebinding).
pub struct SequenceResolver {
    answers: Vec<Vec<IpAddr>>,
    calls: Mutex<usize>,
}

impl SequenceResolver {
    pub fn new(answers: &[&[&str]]) -> Self {
        let answers = answers
            .iter()
            .map(|addrs| addrs.iter().filter_map(|a| a.parse().ok()).collect())
            .collect();
        Self {
            answers,
            calls: Mutex::new(0),
        }
    }

    pub fn calls(&self) -> usize {
        *lock(&self.calls)
    }
}

impl Resolver for SequenceResolver {
    fn resolve(&self, _host: &str) -> Result<Vec<IpAddr>, Error> {
        let mut calls = lock(&self.calls);
        let index = (*calls).min(self.answers.len().saturating_sub(1));
        *calls += 1;
        self.answers
            .get(index)
            .cloned()
            .ok_or_else(|| Error::Network("no test answer".to_owned()))
    }
}

/// What a fake response body does when read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeBody {
    /// One chunk with these bytes, then the end.
    Bytes(Vec<u8>),
    /// The first read fails with a network error (a reset mid-body).
    Error,
    /// The first read never completes.
    Hang,
    /// One chunk with these bytes, then a network error or a read that never
    /// completes.
    Cut { bytes: Vec<u8>, hang: bool },
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: FakeBody,
}

/// Transport that replays queued replies per URL and records every send.
/// Sends to a URL with no queued reply fail with `Network`. Records which
/// URLs had a body read, so tests can check that skipped bodies are untouched.
#[derive(Default)]
pub struct FakeTransport {
    replies: Mutex<HashMap<String, VecDeque<Result<Reply, ()>>>>,
    sent: Mutex<Vec<Sent>>,
    pins: Mutex<Vec<(String, Vec<IpAddr>)>>,
    reads: Arc<Mutex<Vec<String>>>,
}

/// One request as the transport saw it, with the pin for its host at send time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub url: String,
    pub pinned: Option<Vec<IpAddr>>,
}

struct FakeStream {
    url: String,
    body: Option<FakeBody>,
    reads: Arc<Mutex<Vec<String>>>,
}

impl BodySource for FakeStream {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, Error>> {
        Box::pin(async move {
            lock(&self.reads).push(self.url.clone());
            match self.body.take() {
                None => Ok(None),
                Some(FakeBody::Bytes(bytes)) => Ok((!bytes.is_empty()).then_some(bytes)),
                Some(FakeBody::Error) => Err(Error::Network("fake body reset".to_owned())),
                Some(FakeBody::Hang) => std::future::pending().await,
                Some(FakeBody::Cut { bytes, hang }) => {
                    self.body = Some(if hang {
                        FakeBody::Hang
                    } else {
                        FakeBody::Error
                    });
                    Ok(Some(bytes))
                }
            }
        })
    }
}

impl FakeTransport {
    /// Queues a reply with a plain body for the next send to `url`.
    pub fn reply(&self, url: &str, status: u16, headers: &[(&str, &str)], body: &[u8]) {
        self.reply_with(url, status, headers, FakeBody::Bytes(body.to_vec()));
    }

    /// Queues a reply whose body behaves as `body` when read.
    pub fn reply_with(&self, url: &str, status: u16, headers: &[(&str, &str)], body: FakeBody) {
        let reply = Reply {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_ascii_lowercase(), (*v).to_owned()))
                .collect(),
            body,
        };
        lock(&self.replies)
            .entry(url.to_owned())
            .or_default()
            .push_back(Ok(reply));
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

    /// URLs whose body was read at least once.
    pub fn body_reads(&self) -> Vec<String> {
        lock(&self.reads).clone()
    }
}

impl Transport for FakeTransport {
    fn get(&self, req: GetRequest) -> BoxFuture<'_, Result<Head, Error>> {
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
                Some(Ok(reply)) => Ok(Head {
                    status: reply.status,
                    headers: reply.headers,
                    body: Box::new(FakeStream {
                        url,
                        body: Some(reply.body),
                        reads: Arc::clone(&self.reads),
                    }),
                }),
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
