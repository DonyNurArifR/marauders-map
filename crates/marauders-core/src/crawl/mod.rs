//! Crawl (PLAN 4.10, 4.21): the frontier loop on the shared runtime, per-host
//! scheduling, and the stream of results. Link discovery, scope and sitemaps
//! are in the submodules.

mod frontier;
pub mod links;
pub mod scope;
pub mod sitemap;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::{Id, JoinHandle, JoinSet};
use tokio::time::Instant;
use url::Url;

use frontier::{Frontier, host_key};

use crate::config::Config;
use crate::crawl::links::extract_links;
use crate::crawl::scope::in_scope;
use crate::crawl::sitemap::read_gated;
use crate::error::Error;
use crate::fetch::{Pause, TokioPause, fetch_gated, log_run_warnings};
use crate::guard::RunGuard;
use crate::limits;
use crate::normalize::normalize;
use crate::runtime;
use crate::types::{CrawlError, FetchPlan, FetchResult, Link, LinkKind, StopReason};

/// Items buffered between the crawl loop and the consumer (4.21).
const CHANNEL_CAPACITY: usize = 64;
/// Requests in flight at once across all hosts. Per-host limits are applied
/// by the scheduler and the fetch pipeline.
const MAX_IN_FLIGHT: usize = 32;
/// How often a waiting frontier re-checks host spacing and Retry-After.
const POLL: Duration = Duration::from_millis(5);

/// One item of a crawl: a page result or a failure (4.10.5).
pub type CrawlItem = Result<FetchResult, CrawlError>;

/// Counts for a finished crawl (PLAN 4.10.6). Every item the stream yields is
/// counted once: `pages_ok + pages_stopped + pages_skipped +
/// pages_needs_browser + errors` equals the number of items.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrawlSummary {
    /// Pages fetched with a body (plan `UseHttp`), from the network or the cache.
    pub pages_ok: usize,
    /// Stop results, counted per [`StopReason`] name.
    pub pages_stopped: BTreeMap<&'static str, usize>,
    /// Results with plan `Skip` (unsupported media type, empty body).
    pub pages_skipped: usize,
    /// Results with plan `NeedsBrowser`. The core does not render, so the
    /// caller decides what to do with them.
    pub pages_needs_browser: usize,
    /// Items that were errors (network, timeout, body too large, internal).
    pub errors: usize,
    /// Of `pages_ok`, the pages served from the cache.
    pub from_cache: usize,
    /// Time from the start of the crawl to the end of the stream.
    pub elapsed: Duration,
    /// Link candidates offered to the frontier, seeds and sitemap URLs
    /// included. A URL seen again is not counted again.
    pub urls_discovered: usize,
    /// Candidates dropped because they are out of scope.
    pub urls_dropped_by_scope: usize,
    /// Candidates dropped by `max_pages` or `max_depth`.
    pub urls_dropped_by_limit: usize,
}

impl CrawlSummary {
    /// Counts one item.
    fn record(&mut self, item: &CrawlItem) {
        match item {
            Err(_) => self.errors += 1,
            Ok(result) => match &result.plan {
                FetchPlan::UseHttp => {
                    self.pages_ok += 1;
                    if result.from_cache {
                        self.from_cache += 1;
                    }
                }
                FetchPlan::StopAndReport { reason } => {
                    *self.pages_stopped.entry(reason.name()).or_insert(0) += 1;
                }
                FetchPlan::Skip { .. } => self.pages_skipped += 1,
                FetchPlan::NeedsBrowser { .. } => self.pages_needs_browser += 1,
            },
        }
    }
}

/// Hosts stopped in one run, with the reason (4.8.2, 4.10). Written by the
/// fetch pipeline at the moment of the stop, while the host's slot is held.
/// The first reason per host is kept.
#[derive(Default)]
pub(crate) struct HostGate {
    stopped: Mutex<HashMap<String, StopReason>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl HostGate {
    /// The stop reason recorded for `host`, if any.
    pub(crate) fn get(&self, host: &str) -> Option<StopReason> {
        lock(&self.stopped).get(host).cloned()
    }

    /// Records a stop for `host`. The first reason stays.
    pub(crate) fn insert(&self, host: &str, reason: StopReason) {
        lock(&self.stopped).entry(host.to_owned()).or_insert(reason);
    }
}

/// Stops that end a host's requests for the run. A robots disallow applies to
/// one path, and a redirect limit to one chain, so neither stops the host.
pub(crate) fn is_host_stop(reason: &StopReason) -> bool {
    !matches!(
        reason,
        StopReason::RobotsDisallowed | StopReason::RedirectLimit
    )
}

/// A crawl in progress (PLAN 4.10). Iterate it for results, in completion
/// order. When it ends, [`summary`](Self::summary) is available. Dropping it
/// cancels the crawl: no new request starts, and in-flight tasks are aborted.
pub struct CrawlStream {
    rx: mpsc::Receiver<CrawlItem>,
    handle: Option<JoinHandle<CrawlSummary>>,
    summary: Option<CrawlSummary>,
    /// The first seed, used to name the URL of an error item.
    anchor: Option<Url>,
    done: bool,
}

impl CrawlStream {
    /// The summary, once the stream has ended. `None` before then, or if the
    /// crawl was cancelled.
    #[must_use]
    pub fn summary(&self) -> Option<&CrawlSummary> {
        self.summary.as_ref()
    }

    /// Waits for the loop to finish and keeps its summary.
    fn finish(&mut self) {
        self.done = true;
        if let Some(handle) = self.handle.take()
            && let Ok(Ok(summary)) = runtime::block_on(handle)
        {
            self.summary = Some(summary);
        }
    }
}

impl Iterator for CrawlStream {
    type Item = CrawlItem;

    fn next(&mut self) -> Option<CrawlItem> {
        if self.done {
            return None;
        }
        match runtime::block_on(self.rx.recv()) {
            Ok(Some(item)) => Some(item),
            Ok(None) => {
                self.finish();
                None
            }
            Err(error) => {
                // Called from an async context: report once, then end. Never panic.
                self.done = true;
                self.rx.close();
                if let Some(handle) = self.handle.take() {
                    handle.abort();
                }
                let url = self.anchor.clone()?;
                Some(Err(CrawlError { url, error }))
            }
        }
    }
}

impl Drop for CrawlStream {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Crawls from `seeds` under `cfg` (PLAN 4.10). Validates the config and logs
/// the run's policy warnings once. Seeds are depth 0; the scope origin is the
/// first seed.
///
/// # Errors
/// [`Error::Config`] for an invalid config, [`Error::Internal`] when the
/// runtime cannot be built or the guard cannot be created.
pub fn crawl(seeds: Vec<Url>, cfg: &Config) -> Result<CrawlStream, Error> {
    cfg.validate()?;
    log_run_warnings(cfg);
    let owned = cfg.clone();
    let guard = runtime::block_on(async move { RunGuard::with_reqwest(owned) })??;
    crawl_with(
        Arc::new(guard),
        Arc::new(TokioPause),
        Arc::new(HostGate::default()),
        seeds,
    )
}

/// The crawl with an injected guard, pause and gate. Tests use this to run
/// against a fake transport.
///
/// # Errors
/// [`Error::Internal`] when the runtime cannot be built.
pub(crate) fn crawl_with(
    guard: Arc<RunGuard>,
    pause: Arc<dyn Pause>,
    gate: Arc<HostGate>,
    seeds: Vec<Url>,
) -> Result<CrawlStream, Error> {
    let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
    let anchor = seeds.first().cloned();
    let shared = Shared { guard, pause, gate };
    let handle = runtime::runtime()?.spawn(run(shared, seeds, tx));
    Ok(CrawlStream {
        rx,
        handle: Some(handle),
        summary: None,
        anchor,
        done: false,
    })
}

/// What every fetch task of one crawl shares.
#[derive(Clone)]
struct Shared {
    guard: Arc<RunGuard>,
    pause: Arc<dyn Pause>,
    gate: Arc<HostGate>,
}

/// Result of one fetch task, back to the loop.
struct Done {
    depth: u16,
    item: CrawlItem,
    links: Vec<Link>,
}

/// The crawl loop (PLAN 4.10.1, 4.21). Runs on the shared runtime.
async fn run(shared: Shared, seeds: Vec<Url>, tx: mpsc::Sender<CrawlItem>) -> CrawlSummary {
    let started = Instant::now();
    let mut summary = CrawlSummary::default();
    if let Some(origin) = seeds.first().cloned() {
        let cfg = shared.guard.cfg.clone();
        // A limit too large for the clock means no deadline.
        let until = Instant::now().checked_add(cfg.max_crawl_duration);
        let mut frontier = Frontier::new(
            origin.clone(),
            cfg.follow_scope,
            cfg.max_depth,
            cfg.max_pages,
        );
        drive(
            &shared,
            Arc::new(origin),
            seeds,
            &tx,
            &mut frontier,
            &mut summary,
            until,
        )
        .await;
        let (discovered, by_scope, by_limit) = frontier.counts();
        summary.urls_discovered = discovered;
        summary.urls_dropped_by_scope = by_scope;
        summary.urls_dropped_by_limit = by_limit;
    }
    summary.elapsed = started.elapsed();
    summary
}

/// `true` while the crawl time limit has not passed.
fn before(until: Option<Instant>) -> bool {
    until.is_none_or(|until| Instant::now() < until)
}

/// Sends one item, bounded by the crawl time limit (item 3): a slow consumer
/// cannot extend the crawl. `false` when the consumer is gone or time is up.
async fn send(tx: &mpsc::Sender<CrawlItem>, item: CrawlItem, until: Option<Instant>) -> bool {
    match until {
        Some(until) => matches!(
            tokio::time::timeout_at(until, tx.send(item)).await,
            Ok(Ok(()))
        ),
        None => tx.send(item).await.is_ok(),
    }
}

/// `true` when a request to `url`'s host may be dispatched now: fewer than
/// `cap` requests of this crawl are in flight to the host, and the registry
/// allows the host's next start (spacing and Retry-After, 4.22).
fn host_ready(url: &Url, in_flight: &HashMap<String, usize>, cap: usize, now: Instant) -> bool {
    let busy = in_flight.get(&host_key(url)).copied().unwrap_or(0);
    busy < cap && limits::next_start(url).is_none_or(|next| next <= now)
}

/// Seeds the frontier (seeds, then sitemap URLs when `sitemaps` is set), then
/// dispatches per host and joins until the frontier is empty, the consumer is
/// gone, or the crawl time limit passes. A request is dispatched only when its
/// host has a free slot and its spacing allows, so queued work never burns the
/// request deadline in a wait (fix round 1, item 2). At most `MAX_IN_FLIGHT`
/// tasks exist at once.
async fn drive(
    shared: &Shared,
    origin: Arc<Url>,
    seeds: Vec<Url>,
    tx: &mpsc::Sender<CrawlItem>,
    frontier: &mut Frontier,
    summary: &mut CrawlSummary,
    until: Option<Instant>,
) {
    if !seed(shared, &origin, seeds, tx, frontier, summary, until).await {
        return;
    }
    let cap = usize::from(shared.guard.cfg.per_host_concurrency.max(1));
    let mut tasks: JoinSet<Done> = JoinSet::new();
    let mut task_hosts: HashMap<Id, String> = HashMap::new();
    let mut in_flight: HashMap<String, usize> = HashMap::new();
    loop {
        while tasks.len() < MAX_IN_FLIGHT && before(until) {
            let now = Instant::now();
            let busy = &in_flight;
            let Some((url, depth)) = frontier.pop_ready(|url| host_ready(url, busy, cap, now))
            else {
                break;
            };
            let host = host_key(&url);
            *in_flight.entry(host.clone()).or_insert(0) += 1;
            let task_shared = shared.clone();
            let task_origin = Arc::clone(&origin);
            let handle = tasks.spawn(async move {
                let (depth, item, links) = process(&task_shared, &task_origin, url, depth).await;
                Done { depth, item, links }
            });
            task_hosts.insert(handle.id(), host);
        }
        if tasks.is_empty() {
            if !frontier.has_pending() {
                return;
            }
            // Work waits on host spacing or Retry-After: check again shortly.
            let nap = until.map_or(POLL, |until| {
                POLL.min(until.saturating_duration_since(Instant::now()))
            });
            if nap.is_zero() {
                tracing::warn!("crawl time limit reached; no further requests");
                return;
            }
            tokio::time::sleep(nap).await;
            continue;
        }
        let wake = if frontier.has_pending() {
            Some(Instant::now() + POLL)
        } else {
            None
        };
        let joined = match (wake, until) {
            (None, None) => tasks.join_next_with_id().await,
            (wake, until) => {
                let at = match (wake, until) {
                    (Some(w), Some(u)) => w.min(u),
                    (Some(w), None) => w,
                    (None, Some(u)) => u,
                    (None, None) => Instant::now(),
                };
                if let Ok(joined) = tokio::time::timeout_at(at, tasks.join_next_with_id()).await {
                    joined
                } else {
                    if !before(until) {
                        tracing::warn!("crawl time limit reached; no further requests");
                        return;
                    }
                    continue;
                }
            }
        };
        let Some(joined) = joined else {
            return;
        };
        let (id, done) = match joined {
            Ok((id, done)) => (id, Some(done)),
            Err(error) => (error.id(), None),
        };
        if let Some(host) = task_hosts.remove(&id) {
            release(&mut in_flight, &host);
        }
        let Some(done) = done else {
            tracing::warn!("crawl task ended unexpectedly; its page is not reported");
            continue;
        };
        for link in done.links {
            frontier.offer(link.url, done.depth.saturating_add(1));
        }
        summary.record(&done.item);
        if !send(tx, done.item, until).await {
            return;
        }
    }
}

/// Offers the seeds (invalid ones are error items), then the sitemap URLs when
/// `sitemaps` is set. `false` when the consumer is gone or time is up.
async fn seed(
    shared: &Shared,
    origin: &Arc<Url>,
    seeds: Vec<Url>,
    tx: &mpsc::Sender<CrawlItem>,
    frontier: &mut Frontier,
    summary: &mut CrawlSummary,
    until: Option<Instant>,
) -> bool {
    for seed in seeds {
        match normalize(seed.as_str()) {
            Ok(url) => {
                frontier.offer(url, 0);
            }
            Err(error) => {
                let item = Err(CrawlError { url: seed, error });
                summary.record(&item);
                if !send(tx, item, until).await {
                    return false;
                }
            }
        }
    }
    if shared.guard.cfg.sitemaps {
        seed_from_sitemaps(shared, origin, frontier, until).await;
    }
    true
}

/// Frees one in-flight slot of `host` in the loop's count.
fn release(in_flight: &mut HashMap<String, usize>, host: &str) {
    if let Some(count) = in_flight.get_mut(host) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            in_flight.remove(host);
        }
    }
}

/// Reads `sitemap.xml` of the origin through the pipeline (4.8.2), under the
/// crawl time limit. Its URLs are offered to the frontier as depth 0; scope,
/// `max_pages` and host stops apply as for any URL.
async fn seed_from_sitemaps(
    shared: &Shared,
    origin: &Url,
    frontier: &mut Frontier,
    until: Option<Instant>,
) {
    let Ok(sitemap) = origin.join("/sitemap.xml") else {
        return;
    };
    let scope = shared.guard.cfg.follow_scope;
    let seeds = [sitemap];
    let reading = read_gated(
        &shared.guard,
        shared.pause.as_ref(),
        origin,
        &seeds,
        scope,
        &shared.gate,
    );
    let report = if let Some(until) = until {
        if let Ok(report) = tokio::time::timeout_at(until, reading).await {
            report
        } else {
            tracing::warn!("sitemap read stopped by the crawl time limit");
            return;
        }
    } else {
        reading.await
    };
    for url in report.urls {
        frontier.offer(url, 0);
    }
}

/// One URL: a gated fetch through the pipeline, then links if the page is
/// usable. Host stops are recorded in the gate by the fetch pipeline.
async fn process(
    shared: &Shared,
    origin: &Url,
    url: Url,
    depth: u16,
) -> (u16, CrawlItem, Vec<Link>) {
    let fetched = fetch_gated(&shared.guard, shared.pause.as_ref(), &url, &shared.gate).await;
    match fetched {
        Err(error) => (depth, Err(CrawlError { url, error }), Vec::new()),
        Ok(fetched) => {
            let links = links_of(&shared.guard, origin, &fetched.result).await;
            (depth, Ok(fetched.result), links)
        }
    }
}

/// Links of a page (4.10.2), only for a `UseHttp` page whose final URL is in
/// scope (4.10.3). A page redirected out of scope yields no links. Frame links
/// are never followed.
async fn links_of(guard: &RunGuard, origin: &Url, result: &FetchResult) -> Vec<Link> {
    if !matches!(result.plan, FetchPlan::UseHttp) {
        return Vec::new();
    }
    let Some(body) = result.body.clone() else {
        return Vec::new();
    };
    if !in_scope(origin, &result.final_url, guard.cfg.follow_scope) {
        return Vec::new();
    }
    let page = result.final_url.clone();
    let follow_nofollow = guard.cfg.follow_nofollow;
    let extracted =
        tokio::task::spawn_blocking(move || extract_links(&body, &page, follow_nofollow)).await;
    if let Ok(Ok(links)) = extracted {
        links
            .into_iter()
            .filter(|link| link.kind != LinkKind::Frame)
            .collect()
    } else {
        tracing::debug!("link extraction failed; page yields no links");
        Vec::new()
    }
}
