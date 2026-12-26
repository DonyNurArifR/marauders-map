//! Crawl (PLAN 4.10, 4.21): the frontier loop on the shared runtime, bounded
//! concurrency, and the stream of results. Link discovery, scope and sitemaps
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
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use url::Url;

use frontier::Frontier;

use crate::config::Config;
use crate::crawl::links::extract_links;
use crate::crawl::scope::in_scope;
use crate::error::Error;
use crate::fetch::{Pause, TokioPause, fetch_gated, log_run_warnings};
use crate::guard::RunGuard;
use crate::normalize::normalize;
use crate::runtime;
use crate::types::{CrawlError, FetchPlan, FetchResult, Link, LinkKind, StopReason};

/// Items buffered between the crawl loop and the consumer (4.21).
const CHANNEL_CAPACITY: usize = 64;
/// Requests in flight at once across all hosts. Per-host limits are applied
/// by the fetch pipeline.
const MAX_IN_FLIGHT: usize = 32;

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
    /// Link candidates offered to the frontier, seeds included. A URL seen
    /// again is not counted again.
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

/// Hosts stopped in one run, with the reason (4.8.2, 4.10). A host stopped by
/// a 429, 403, login wall, challenge, server error or SSRF refusal gets no
/// further requests in the run. The first reason is kept.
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

/// The frontier loop (PLAN 4.10.1, 4.21). Runs on the shared runtime.
async fn run(shared: Shared, seeds: Vec<Url>, tx: mpsc::Sender<CrawlItem>) -> CrawlSummary {
    let started = Instant::now();
    let mut summary = CrawlSummary::default();
    if let Some(origin) = seeds.first().cloned() {
        let cfg = &shared.guard.cfg;
        let mut frontier = Frontier::new(
            origin.clone(),
            cfg.follow_scope,
            cfg.max_depth,
            cfg.max_pages,
        );
        let limit = cfg.max_crawl_duration;
        drive(
            &shared,
            Arc::new(origin),
            seeds,
            &tx,
            &mut frontier,
            &mut summary,
            limit,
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

/// Seeds the frontier, then dispatches and joins until the frontier is empty,
/// the consumer is gone, or the crawl time limit passes. At most
/// `MAX_IN_FLIGHT` tasks exist at once. Finished tasks wait in the `JoinSet`
/// while the channel is full, so memory stays bounded.
async fn drive(
    shared: &Shared,
    origin: Arc<Url>,
    seeds: Vec<Url>,
    tx: &mpsc::Sender<CrawlItem>,
    frontier: &mut Frontier,
    summary: &mut CrawlSummary,
    time_limit: Duration,
) {
    for seed in seeds {
        match normalize(seed.as_str()) {
            Ok(url) => {
                frontier.offer(url, 0);
            }
            Err(error) => {
                let item = Err(CrawlError { url: seed, error });
                summary.record(&item);
                if tx.send(item).await.is_err() {
                    return;
                }
            }
        }
    }
    let mut tasks: JoinSet<Done> = JoinSet::new();
    // A limit too large to add to the clock means no deadline.
    let until = Instant::now().checked_add(time_limit);
    loop {
        while tasks.len() < MAX_IN_FLIGHT {
            let Some((url, depth)) = frontier.pop() else {
                break;
            };
            let shared = shared.clone();
            let origin = Arc::clone(&origin);
            tasks.spawn(async move { process(&shared, &origin, url, depth).await });
        }
        if tasks.is_empty() {
            return;
        }
        let joined = if let Some(until) = until {
            if let Ok(joined) = tokio::time::timeout_at(until, tasks.join_next()).await {
                joined
            } else {
                tracing::warn!("crawl time limit reached; no further requests");
                return;
            }
        } else {
            tasks.join_next().await
        };
        let Some(joined) = joined else {
            return;
        };
        let Ok(done) = joined else {
            tracing::warn!("crawl task ended unexpectedly; its page is not reported");
            continue;
        };
        for link in done.links {
            frontier.offer(link.url, done.depth.saturating_add(1));
        }
        summary.record(&done.item);
        if tx.send(done.item).await.is_err() {
            return;
        }
    }
}

/// One URL: a gated fetch through the pipeline, then links if the page is
/// usable. A host stop is recorded in the gate before the loop dispatches
/// anything else.
async fn process(shared: &Shared, origin: &Url, url: Url, depth: u16) -> Done {
    let fetched = fetch_gated(&shared.guard, shared.pause.as_ref(), &url, &shared.gate).await;
    match fetched {
        Err(error) => Done {
            depth,
            item: Err(CrawlError { url, error }),
            links: Vec::new(),
        },
        Ok(fetched) => {
            if let FetchPlan::StopAndReport { reason } = &fetched.result.plan
                && is_host_stop(reason)
                && let Some(host) = fetched.stop_hop.as_ref().and_then(Url::host_str)
            {
                shared.gate.insert(host, reason.clone());
            }
            let links = links_of(&shared.guard, origin, &fetched.result).await;
            Done {
                depth,
                item: Ok(fetched.result),
                links,
            }
        }
    }
}

/// Stops that end a host's requests for the run. A robots disallow applies to
/// one path, and a redirect limit to one chain, so neither stops the host.
fn is_host_stop(reason: &StopReason) -> bool {
    !matches!(
        reason,
        StopReason::RobotsDisallowed | StopReason::RedirectLimit
    )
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
