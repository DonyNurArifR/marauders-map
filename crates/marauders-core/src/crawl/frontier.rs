//! Crawl frontier (PLAN 4.10.1): URLs waiting to be fetched, kept per host.
//! Dedup, scope and limits apply on enqueue. Memory is bounded by `max_pages`,
//! whatever the pages contain: only enqueued URLs enter the seen set and the
//! queues. The loop picks, round-robin, the first host whose next URL is ready,
//! so one blocked host never holds back the others.

use std::collections::{HashMap, HashSet, VecDeque};

use url::Url;

use crate::config::Scope;
use crate::crawl::scope::in_scope;

/// What happened to a URL offered to the frontier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Offer {
    /// Queued for fetching.
    Enqueued,
    /// Already queued or fetched in this run; nothing counted.
    Known,
    /// Outside the crawl scope.
    OutOfScope,
    /// Over `max_depth` or `max_pages`.
    Limit,
}

/// Frontier of one crawl.
pub(crate) struct Frontier {
    origin: Url,
    scope: Scope,
    max_depth: u16,
    max_pages: usize,
    /// Pending URLs per host key (`scheme://host:port`).
    queues: HashMap<String, VecDeque<(Url, u16)>>,
    /// Hosts with pending URLs, in service order (round-robin).
    rotation: VecDeque<String>,
    /// URLs ever enqueued. Bounded by `max_pages`.
    seen: HashSet<String>,
    discovered: usize,
    dropped_by_scope: usize,
    dropped_by_limit: usize,
}

impl Frontier {
    /// A frontier for a crawl that started at `origin`.
    pub(crate) fn new(origin: Url, scope: Scope, max_depth: u16, max_pages: u32) -> Self {
        Self {
            origin,
            scope,
            max_depth,
            max_pages: usize::try_from(max_pages).unwrap_or(usize::MAX),
            queues: HashMap::new(),
            rotation: VecDeque::new(),
            seen: HashSet::new(),
            discovered: 0,
            dropped_by_scope: 0,
            dropped_by_limit: 0,
        }
    }

    /// Offers a normalized URL found at `depth`. A URL refused by depth is not
    /// remembered, so a later, shallower discovery can still enqueue it.
    pub(crate) fn offer(&mut self, url: Url, depth: u16) -> Offer {
        // Credentials never take part in dedup or reach a request (a URL with
        // `user:pw@` is the same page as one without it).
        let url = without_userinfo(url);
        if self.seen.contains(url.as_str()) {
            return Offer::Known;
        }
        self.discovered += 1;
        if !in_scope(&self.origin, &url, self.scope) {
            self.dropped_by_scope += 1;
            return Offer::OutOfScope;
        }
        if depth > self.max_depth || self.seen.len() >= self.max_pages {
            self.dropped_by_limit += 1;
            return Offer::Limit;
        }
        self.seen.insert(url.as_str().to_owned());
        let host = host_key(&url);
        if !self.queues.contains_key(&host) {
            self.rotation.push_back(host.clone());
        }
        self.queues.entry(host).or_default().push_back((url, depth));
        Offer::Enqueued
    }

    /// The next URL whose host `ready` accepts, round-robin across hosts. The
    /// host served moves to the back of the rotation.
    pub(crate) fn pop_ready(&mut self, ready: impl Fn(&Url) -> bool) -> Option<(Url, u16)> {
        let index = self.rotation.iter().position(|host| {
            self.queues
                .get(host)
                .and_then(VecDeque::front)
                .is_some_and(|(url, _)| ready(url))
        })?;
        let host = self.rotation.remove(index)?;
        let queue = self.queues.get_mut(&host)?;
        let item = queue.pop_front()?;
        if queue.is_empty() {
            self.queues.remove(&host);
        } else {
            self.rotation.push_back(host);
        }
        Some(item)
    }

    /// `true` while any URL waits in a queue.
    pub(crate) fn has_pending(&self) -> bool {
        !self.queues.is_empty()
    }

    /// URLs waiting in the queues.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.queues.values().map(VecDeque::len).sum()
    }

    /// URLs ever enqueued.
    #[cfg(test)]
    pub(crate) fn seen(&self) -> usize {
        self.seen.len()
    }

    /// Candidates offered and not already known: discovered, dropped by scope,
    /// dropped by limit.
    pub(crate) fn counts(&self) -> (usize, usize, usize) {
        (
            self.discovered,
            self.dropped_by_scope,
            self.dropped_by_limit,
        )
    }
}

/// `url` without userinfo. Crawl URLs never carry credentials: they would be
/// sent, logged and returned in results, and would make one page look like
/// several in the dedup set.
pub(crate) fn without_userinfo(mut url: Url) -> Url {
    if !url.username().is_empty() || url.password().is_some() {
        // Both calls fail only for URLs that cannot have credentials, which
        // are not http(s); nothing to strip there.
        let _ = url.set_username("");
        let _ = url.set_password(None);
    }
    url
}

/// The per-host key used for queues and for the per-host limits.
pub(crate) fn host_key(url: &Url) -> String {
    crate::limits::key(url).unwrap_or_default()
}
