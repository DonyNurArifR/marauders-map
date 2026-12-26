//! Crawl frontier (PLAN 4.10.1): a FIFO of URLs to fetch, with dedup, scope
//! and limits applied on enqueue. Memory is bounded by `max_pages`, whatever
//! the pages contain: only enqueued URLs enter the seen set and the queue.

use std::collections::{HashSet, VecDeque};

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

/// FIFO frontier of one crawl.
pub(crate) struct Frontier {
    origin: Url,
    scope: Scope,
    max_depth: u16,
    max_pages: usize,
    queue: VecDeque<(Url, u16)>,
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
            queue: VecDeque::new(),
            seen: HashSet::new(),
            discovered: 0,
            dropped_by_scope: 0,
            dropped_by_limit: 0,
        }
    }

    /// Offers a normalized URL found at `depth`. A URL refused by depth is not
    /// remembered, so a shallower discovery can still enqueue it.
    pub(crate) fn offer(&mut self, url: Url, depth: u16) -> Offer {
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
        self.queue.push_back((url, depth));
        Offer::Enqueued
    }

    /// The next URL to fetch, with its depth.
    pub(crate) fn pop(&mut self) -> Option<(Url, u16)> {
        self.queue.pop_front()
    }

    /// URLs waiting in the queue.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.queue.len()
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
