//! Crawl: the frontier loop on the shared runtime, per-host
//! scheduling, and the stream of results. Link discovery, scope and sitemaps
//! are in the submodules.

mod frontier;
pub mod links;
mod scope;
mod sitemap;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll::Ready;
use std::time::Duration;

use tokio::sync::{Notify, mpsc, watch};
use tokio::task::{Id, JoinError, JoinHandle, JoinSet};
use tokio::time::Instant;
use url::Url;

use frontier::{Frontier, host_key};

use crate::config::{Config, Scope};
use crate::crawl::links::{MAX_URL_LEN, extract_links};
use crate::crawl::scope::in_scope;
use crate::crawl::sitemap::read_gated;
use crate::error::Error;
use crate::fetch::{Pause, TokioPause, fetch_gated, log_run_warnings};
use crate::guard::RunGuard;
use crate::guard::pinning::host_key as host_key_of;
use crate::limits;
use crate::normalize::normalize;
use crate::runtime;
use crate::types::{CrawlError, FetchPlan, FetchResult, Link, LinkKind, StopReason};

/// Items buffered between the crawl loop and the consumer.
const CHANNEL_CAPACITY: usize = 64;
/// URLs accepted in one [`CrawlStream::enqueue`] call.
pub const MAX_ENQUEUE_URLS: usize = 1_000;
/// URLs accepted by `enqueue` but not yet offered to the frontier. Bounds the
/// memory a consumer can tie up without iterating.
pub const MAX_PENDING_ENQUEUE: usize = 10_000;
/// Requests in flight at once across all hosts. Per-host limits are applied
/// by the scheduler and the fetch pipeline.
const MAX_IN_FLIGHT: usize = 32;
/// How often a waiting frontier re-checks host spacing and Retry-After.
const POLL: Duration = Duration::from_millis(5);

/// One item of a crawl: a page result or a failure.
pub type CrawlItem = Result<FetchResult, CrawlError>;

/// Counts for a finished crawl. Every item the stream yields is
/// counted once: `pages_ok + pages_stopped + pages_skipped +
/// pages_needs_browser + errors` equals the number of items.
#[non_exhaustive]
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
    /// Problems met while reading sitemaps. Fixed text, without URLs.
    pub sitemap_warnings: Vec<String>,
    /// The stops met while reading sitemaps, one of each kind. They are not
    /// items, so `pages_stopped` does not count them.
    pub sitemap_stops: Vec<StopReason>,
}

/// The summary count one item adds. Taken before an item is sent and applied
/// only once it is delivered, so an undelivered item is never counted (fix
/// round 2, item E).
#[derive(Clone, Copy)]
enum Tally {
    Page { from_cache: bool },
    Stopped(&'static str),
    Skipped,
    NeedsBrowser,
    Error,
}

fn tally(item: &CrawlItem) -> Tally {
    match item {
        Err(_) => Tally::Error,
        Ok(result) => match &result.plan {
            FetchPlan::UseHttp => Tally::Page {
                from_cache: result.from_cache,
            },
            FetchPlan::StopAndReport { reason } => Tally::Stopped(reason.name()),
            FetchPlan::Skip { .. } => Tally::Skipped,
            FetchPlan::NeedsBrowser { .. } => Tally::NeedsBrowser,
        },
    }
}

impl CrawlSummary {
    /// Adds one delivered item to the counts.
    fn add(&mut self, tally: Tally) {
        match tally {
            Tally::Error => self.errors += 1,
            Tally::Page { from_cache } => {
                self.pages_ok += 1;
                if from_cache {
                    self.from_cache += 1;
                }
            }
            Tally::Stopped(name) => *self.pages_stopped.entry(name).or_insert(0) += 1,
            Tally::Skipped => self.pages_skipped += 1,
            Tally::NeedsBrowser => self.pages_needs_browser += 1,
        }
    }
}

/// Makes one path's verdict slow, to open the window it guards.
#[cfg(test)]
struct SlowVerdict {
    path: &'static str,
    arrived: watch::Sender<bool>,
}

#[cfg(test)]
impl SlowVerdict {
    /// Ample time for a wrongly allowed request to be sent.
    const DELAY: Duration = Duration::from_millis(300);
}

/// Hosts stopped in one run, with the reason. Written by the
/// fetch pipeline at the moment of the stop, while the host's slot is held.
/// The first reason per host is kept.
#[derive(Default)]
pub(crate) struct HostGate {
    /// Replaces [`POLL`] for the loop's wait while tasks run.
    #[cfg(test)]
    poll: Option<Duration>,
    /// Makes one path's stop verdict slow.
    #[cfg(test)]
    slow_verdict: Option<SlowVerdict>,
    stopped: Mutex<HashMap<String, StopReason>>,
    /// Crawl requests dispatched but not yet at their spacing point, as
    /// `(host, url)`. A host with one waits, so its spacing is reserved in
    /// order and a request never waits inside its own deadline (fix round 2, A).
    unstarted: Mutex<Vec<(String, String)>>,
    /// A request reserved its send, so the next one for its host may be
    /// dispatched. Only the crawl loop waits on it.
    reserved: Notify,
    /// Per host, responses that are in but whose stop verdict is not recorded.
    judging: watch::Sender<HashMap<String, usize>>,
}

/// One response awaiting its stop verdict. Dropped after the verdict is in the
/// gate.
#[must_use = "dropping this lets the host's next request start"]
pub(crate) struct Judging<'a> {
    gate: &'a HostGate,
    host: String,
}

impl Drop for Judging<'_> {
    fn drop(&mut self) {
        self.gate.judging.send_modify(|pending| {
            if let Some(count) = pending.get_mut(&self.host) {
                *count -= 1;
                if *count == 0 {
                    pending.remove(&self.host);
                }
            }
        });
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl HostGate {
    /// A gate whose loop re-checks running tasks only every `poll`.
    #[cfg(test)]
    pub(crate) fn with_poll(poll: Duration) -> Self {
        Self {
            poll: Some(poll),
            ..Self::default()
        }
    }

    /// A gate that takes [`SlowVerdict::DELAY`] to judge the response for
    /// `path`, and says so on the channel when that response is in.
    #[cfg(test)]
    pub(crate) fn with_slow_verdict(path: &'static str, arrived: watch::Sender<bool>) -> Self {
        Self {
            slow_verdict: Some(SlowVerdict { path, arrived }),
            ..Self::default()
        }
    }

    #[cfg(test)]
    async fn delay_verdict(&self, url: &Url) {
        if let Some(slow) = &self.slow_verdict
            && url.path() == slow.path
        {
            slow.arrived.send_replace(true);
            tokio::time::sleep(SlowVerdict::DELAY).await;
        }
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn poll(&self) -> Duration {
        #[cfg(test)]
        if let Some(poll) = self.poll {
            return poll;
        }
        POLL
    }

    /// The stop reason recorded for `host`, if any.
    pub(crate) fn get(&self, host: &str) -> Option<StopReason> {
        lock(&self.stopped).get(&host_key_of(host)).cloned()
    }

    /// Records a stop for `host`. The first reason stays.
    pub(crate) fn insert(&self, host: &str, reason: StopReason) {
        lock(&self.stopped)
            .entry(host_key_of(host))
            .or_insert(reason);
    }

    /// Notes that a crawl request for `url` was dispatched and has not yet
    /// reached its spacing point.
    fn queue(&self, url: &Url) {
        if let Some(host) = url.host_str() {
            lock(&self.unstarted).push((host_key_of(host), url.as_str().to_owned()));
        }
    }

    /// Notes that a response from `url`'s host is in and not yet judged.
    #[cfg_attr(
        not(test),
        allow(clippy::unused_async, clippy::unused_async_trait_impl)
    )]
    pub(crate) async fn judging(&self, url: &Url) -> Judging<'_> {
        let host = url.host_str().map(host_key_of).unwrap_or_default();
        self.judging
            .send_modify(|pending| *pending.entry(host.clone()).or_insert(0) += 1);
        let judging = Judging { gate: self, host };
        #[cfg(test)]
        self.delay_verdict(url).await;
        judging
    }

    /// Waits until no response from `url`'s host awaits its verdict. Call it
    /// before a send, then look for a stop. Requests already sent are not held.
    pub(crate) async fn judged(&self, url: &Url) {
        let host = url.host_str().map(host_key_of).unwrap_or_default();
        // The sender lives in `self`, so the wait cannot fail.
        let _ = self
            .judging
            .subscribe()
            .wait_for(|pending| !pending.contains_key(&host))
            .await;
    }

    /// Wakes the crawl loop: a request holds its spacing reservation. Called
    /// after the reservation, so the loop sees it in [`limits::ready`].
    pub(crate) fn reserved(&self) {
        self.reserved.notify_one();
    }

    /// Clears the note for `url`: its spacing point is reached, or it ended.
    pub(crate) fn start(&self, url: &Url) {
        let key = url.as_str();
        lock(&self.unstarted).retain(|(_, queued)| queued != key);
    }

    /// `true` while a dispatched request for `host` has not reached its spacing.
    fn has_unstarted(&self, host: &str) -> bool {
        let host = host_key_of(host);
        lock(&self.unstarted).iter().any(|(h, _)| *h == host)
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

/// A crawl in progress. Iterate it for results, in completion
/// order. When it ends, [`summary`](Self::summary) is available. Dropping it
/// cancels the crawl: no new request starts, and in-flight tasks are aborted.
pub struct CrawlStream {
    /// The run's host stops, shared with the loop.
    gate: Arc<HostGate>,
    rx: mpsc::Receiver<Event>,
    commands: mpsc::UnboundedSender<Command>,
    /// URLs accepted by `enqueue` and not yet offered (shared with the loop).
    pending: Arc<AtomicUsize>,
    handle: Option<JoinHandle<CrawlSummary>>,
    summary: Option<CrawlSummary>,
    /// The first seed: the scope origin, and the URL named by an error item.
    anchor: Option<Url>,
    scope: Scope,
    /// `enqueue` was called since the loop last went idle.
    dirty: bool,
    done: bool,
    /// Process that created the stream. A forked child must not touch the
    /// channels or the task handle, which belong to the parent's runtime.
    owner: u32,
}

/// What a bounded wait on the stream produced.
#[non_exhaustive]
#[derive(Debug)]
pub enum Poll {
    /// The next item and its depth (boxed: it is much larger than the other variants).
    Item(Box<CrawlItem>, u16),
    /// Nothing arrived within the wait. The crawl is still running.
    Pending,
    /// The crawl has ended. [`CrawlStream::summary`] is set unless it was cancelled.
    Ended,
}

/// Outcome of one receive, before the protocol is applied.
enum Recv {
    Event(Event),
    Closed,
    TimedOut,
}

impl CrawlStream {
    /// The summary, once the stream has ended. `None` before then, or if the
    /// crawl was cancelled.
    #[must_use]
    pub fn summary(&self) -> Option<&CrawlSummary> {
        self.summary.as_ref()
    }

    /// `true` in a process forked after the stream was created. Such a stream
    /// must not be used or dropped there: its channels and task belong to the
    /// parent's runtime. Call [`leak`](Self::leak) instead of dropping it.
    #[must_use]
    pub fn forked(&self) -> bool {
        std::process::id() != self.owner
    }

    /// Forgets the stream without running its destructor. For a forked child
    /// only: dropping the channels there can wake the parent's I/O driver.
    pub fn leak(self) {
        std::mem::forget(self);
    }

    /// Ends `url`'s host for this run, as a stop seen by the crawl itself
    /// would: the browser adapter reports a challenge, CAPTCHA, login
    /// wall or rate limit it saw after rendering. Later requests to the host
    /// are refused with `reason` without being sent. A stop that applies to one
    /// path or chain (robots, redirect limit) changes nothing.
    pub fn stop_host(&self, url: &Url, reason: StopReason) {
        if let Some(host) = url.host_str()
            && is_host_stop(&reason)
        {
            self.gate.insert(host, reason);
        }
    }

    /// The stop that ended `url`'s host in this run, if any: the gate the crawl
    /// itself consults before each request. The browser adapter consults it
    /// before rendering.
    #[must_use]
    pub fn host_stop(&self, url: &Url) -> Option<StopReason> {
        self.gate.get(url.host_str()?)
    }

    /// `true` if `url` is within `follow_scope` of the crawl's origin. The
    /// links of a page whose final URL is not are never queued.
    #[must_use]
    pub fn in_scope(&self, url: &Url) -> bool {
        self.anchor
            .as_ref()
            .is_some_and(|origin| in_scope(origin, url, self.scope))
    }

    /// Offers URLs to the running crawl. Each URL is parsed with
    /// [`normalize`]; unparseable or over-long ones are skipped. The rest go
    /// through the frontier rules: scope, dedup, `max_depth` and `max_pages`.
    /// Robots, SSRF and host stops still apply when each URL is fetched.
    ///
    /// Returns how many URLs were parsed and handed over, before the frontier
    /// applies its limits. A crawl that is waiting for the consumer resumes to
    /// fetch them.
    ///
    /// # Errors
    /// [`Error::Config`] for more than [`MAX_ENQUEUE_URLS`] inputs or when
    /// [`MAX_PENDING_ENQUEUE`] would be exceeded. [`Error::Internal`] when the
    /// crawl has ended.
    pub fn enqueue(&mut self, urls: &[&str], depth: u16) -> Result<usize, Error> {
        if self.forked() {
            return Err(Error::Internal(FORKED.to_owned()));
        }
        if self.done {
            return Err(Error::Internal("crawl has ended".to_owned()));
        }
        if urls.len() > MAX_ENQUEUE_URLS {
            return Err(Error::Config(format!(
                "at most {MAX_ENQUEUE_URLS} URLs per enqueue call"
            )));
        }
        let parsed: Vec<Url> = urls
            .iter()
            .filter(|raw| raw.len() <= MAX_URL_LEN)
            .filter_map(|raw| normalize(raw).ok())
            .filter(|url| url.as_str().len() <= MAX_URL_LEN)
            .collect();
        let count = parsed.len();
        if count == 0 {
            return Ok(0);
        }
        if self.pending.load(Ordering::SeqCst) + count > MAX_PENDING_ENQUEUE {
            return Err(Error::Config(
                "too many URLs are waiting to be queued; iterate the crawl first".to_owned(),
            ));
        }
        self.pending.fetch_add(count, Ordering::SeqCst);
        if self
            .commands
            .send(Command::Enqueue {
                urls: parsed,
                depth,
            })
            .is_err()
        {
            self.pending.fetch_sub(count, Ordering::SeqCst);
            return Err(Error::Internal("crawl has ended".to_owned()));
        }
        self.dirty = true;
        Ok(count)
    }

    /// Waits up to `wait` for the next item (`None` waits without a limit),
    /// applying the idle protocol: when the loop reports `Idle`, the stream
    /// either resumes (URLs were enqueued since) or finishes.
    ///
    /// # Errors
    /// [`Error::Internal`] when the runtime cannot be used (for example after a
    /// fork) or the call is made from inside an async context.
    pub fn poll_next(&mut self, wait: Option<Duration>) -> Result<Poll, Error> {
        if self.forked() {
            return Err(Error::Internal(FORKED.to_owned()));
        }
        if self.done {
            return Ok(Poll::Ended);
        }
        match self.recv_event(wait)? {
            Recv::TimedOut => Ok(Poll::Pending),
            Recv::Closed => {
                self.finish()?;
                Ok(Poll::Ended)
            }
            Recv::Event(Event::Item(item, depth)) => Ok(Poll::Item(item, depth)),
            Recv::Event(Event::Idle) if self.dirty => {
                self.dirty = false;
                // The loop is alive: it is waiting for this command. If it is
                // gone, the next receive reports `Closed`.
                let _ = self.commands.send(Command::Resume);
                Ok(Poll::Pending)
            }
            Recv::Event(Event::Idle) => {
                let _ = self.commands.send(Command::Finish);
                self.finish()?;
                Ok(Poll::Ended)
            }
        }
    }

    fn recv_event(&mut self, wait: Option<Duration>) -> Result<Recv, Error> {
        let rx = &mut self.rx;
        Ok(match wait {
            None => runtime::block_on(rx.recv())?.map_or(Recv::Closed, Recv::Event),
            // The timer is created inside the async block so it sees the runtime.
            Some(wait) => {
                match runtime::block_on(async { tokio::time::timeout(wait, rx.recv()).await })? {
                    Ok(Some(event)) => Recv::Event(event),
                    Ok(None) => Recv::Closed,
                    Err(_elapsed) => Recv::TimedOut,
                }
            }
        })
    }

    /// Ends the stream and keeps the loop's summary when it has one.
    fn finish(&mut self) -> Result<(), Error> {
        self.done = true;
        self.rx.close();
        if let Some(handle) = self.handle.take() {
            // Waiting for the loop's last step: it returns at once after `Finish`
            // or when the channel closed.
            if let Ok(summary) = runtime::block_on(handle)? {
                self.summary = Some(summary);
            }
        }
        Ok(())
    }

    /// Ends the crawl now: no new request starts, in-flight tasks are aborted.
    pub fn cancel(&mut self) {
        self.done = true;
        if self.forked() {
            // The handle and channels belong to the parent's runtime: touching
            // them here can wake its I/O driver. The owner leaks the stream.
            return;
        }
        self.rx.close();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

impl Iterator for CrawlStream {
    type Item = CrawlItem;

    fn next(&mut self) -> Option<CrawlItem> {
        loop {
            match self.poll_next(None) {
                Ok(Poll::Item(item, _)) => return Some(*item),
                Ok(Poll::Pending) => {}
                Ok(Poll::Ended) => return None,
                Err(error) => {
                    // Called from an async context or after a fork: report once,
                    // then end. Never panic.
                    self.cancel();
                    let url = self.anchor.clone()?;
                    return Some(Err(CrawlError { url, error }));
                }
            }
        }
    }
}

impl Drop for CrawlStream {
    fn drop(&mut self) {
        if self.forked() {
            // Not ours to abort: see `leak`. The owner forgets forked streams.
            if let Some(handle) = self.handle.take() {
                std::mem::forget(handle);
            }
            return;
        }
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Crawls from `seeds` under `cfg`. Validates the config and logs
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
    let (commands, command_rx) = mpsc::unbounded_channel();
    let pending = Arc::new(AtomicUsize::new(0));
    let anchor = seeds.first().cloned();
    let stops = Arc::clone(&gate);
    let scope = guard.cfg.follow_scope;
    let shared = Shared { guard, pause, gate };
    let ports = Ports {
        tx,
        commands: command_rx,
        pending: Arc::clone(&pending),
    };
    let handle = runtime::runtime()?.spawn(run(shared, seeds, ports));
    Ok(CrawlStream {
        gate: stops,
        rx,
        commands,
        pending,
        handle: Some(handle),
        summary: None,
        anchor,
        scope,
        dirty: false,
        done: false,
        owner: std::process::id(),
    })
}

/// Message for a stream used in a process forked after it was created.
const FORKED: &str = "crawl stream used in a forked child; start a new crawl";

/// What the loop sends to the consumer.
///
/// Idle protocol. The loop sends `Idle` only when nothing is
/// queued or in flight, then waits for a command. The consumer sends `Resume`
/// (it called `enqueue` since the last `Idle`) or `Finish` (it did not). So the
/// loop cannot end while the consumer still holds an item: the consumer only
/// answers `Idle` by asking for the next event, after it has finished with the
/// item it holds, and enqueues made meanwhile are taken before the answer.
enum Event {
    /// One finished item and its depth (boxed to keep the channel small).
    Item(Box<CrawlItem>, u16),
    /// Nothing is queued or in flight. The consumer answers with `Resume` or
    /// `Finish`, and the loop waits for that answer.
    Idle,
}

/// What the consumer sends to the loop.
enum Command {
    /// URLs already parsed by [`CrawlStream::enqueue`].
    Enqueue { urls: Vec<Url>, depth: u16 },
    /// Continue after `Idle`: the consumer enqueued URLs meanwhile.
    Resume,
    /// End the crawl after `Idle`.
    Finish,
}

/// The loop's ends of the channels.
struct Ports {
    tx: mpsc::Sender<Event>,
    commands: mpsc::UnboundedReceiver<Command>,
    pending: Arc<AtomicUsize>,
}

/// Offers enqueued URLs to the frontier and releases their pending count.
fn take_enqueued(frontier: &mut Frontier, urls: Vec<Url>, depth: u16, pending: &AtomicUsize) {
    let count = urls.len();
    for url in urls {
        frontier.offer(url, depth);
    }
    pending.fetch_sub(count, Ordering::SeqCst);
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

/// The crawl loop. Runs on the shared runtime.
async fn run(shared: Shared, seeds: Vec<Url>, mut ports: Ports) -> CrawlSummary {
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
            &mut ports,
            &mut frontier,
            &mut summary,
            until,
        )
        .await;
        let (discovered, by_scope, by_limit) = frontier.counts();
        summary.urls_discovered = discovered;
        summary.urls_dropped_by_scope += by_scope;
        summary.urls_dropped_by_limit += by_limit;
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
async fn send(tx: &mpsc::Sender<Event>, event: Event, until: Option<Instant>) -> bool {
    match until {
        Some(until) => matches!(
            tokio::time::timeout_at(until, tx.send(event)).await,
            Ok(Ok(()))
        ),
        None => tx.send(event).await.is_ok(),
    }
}

/// Offers the enqueued URLs that are waiting. `Resume` and `Finish` only answer
/// an `Idle` and are handled by [`idle`], so they are not expected here.
fn drain_enqueues(ports: &mut Ports, frontier: &mut Frontier) {
    while let Ok(command) = ports.commands.try_recv() {
        if let Command::Enqueue { urls, depth } = command {
            take_enqueued(frontier, urls, depth, &ports.pending);
        }
    }
}

/// The loop has nothing queued or in flight. Reports `Idle` and serves
/// commands until the consumer answers. `true` to keep crawling (`Resume`),
/// `false` to end (`Finish`, a dropped consumer, or the time limit).
async fn idle(ports: &mut Ports, frontier: &mut Frontier, until: Option<Instant>) -> bool {
    if !send(&ports.tx, Event::Idle, until).await {
        return false;
    }
    loop {
        match ports.commands.recv().await {
            Some(Command::Enqueue { urls, depth }) => {
                take_enqueued(frontier, urls, depth, &ports.pending);
            }
            Some(Command::Resume) => return true,
            Some(Command::Finish) | None => return false,
        }
    }
}

/// `true` when a request to `url`'s host may be dispatched now. A request to a
/// stopped host is refused at once, so it is always ready (fix round 2, C).
/// Otherwise: fewer than `cap` requests of this crawl are in flight to the
/// host, no dispatched request is still waiting for its spacing point, and the
/// registry allows the host's next start (spacing Retry-After).
fn host_ready(
    url: &Url,
    in_flight: &HashMap<String, usize>,
    cap: usize,
    now: Instant,
    gate: &HostGate,
) -> bool {
    if url.host_str().and_then(|host| gate.get(host)).is_some() {
        return true;
    }
    let busy = in_flight.get(&host_key(url)).copied().unwrap_or(0);
    let waiting = url.host_str().is_some_and(|host| gate.has_unstarted(host));
    busy < cap && !waiting && limits::ready(url, now)
}

/// Why the loop's wait ended.
enum Woken {
    Task(Box<Option<Result<(Id, Done), JoinError>>>),
    Reserved,
}

/// Waits for a task to end or for a dispatched request to reserve its send.
/// Without the second, a host's requests would start one per finished task.
async fn next_task(tasks: &mut JoinSet<Done>, gate: &HostGate) -> Woken {
    let mut reserved = pin!(gate.reserved.notified());
    let mut joined = pin!(tasks.join_next_with_id());
    poll_fn(|cx| {
        if reserved.as_mut().poll(cx).is_ready() {
            return Ready(Woken::Reserved);
        }
        joined.as_mut().poll(cx).map(|t| Woken::Task(Box::new(t)))
    })
    .await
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
    ports: &mut Ports,
    frontier: &mut Frontier,
    summary: &mut CrawlSummary,
    until: Option<Instant>,
) {
    if !seed(shared, &origin, seeds, ports, frontier, summary, until).await {
        return;
    }
    let cap = usize::from(shared.guard.cfg.per_host_concurrency.max(1));
    let mut tasks: JoinSet<Done> = JoinSet::new();
    let mut task_hosts: HashMap<Id, (String, Url)> = HashMap::new();
    let mut in_flight: HashMap<String, usize> = HashMap::new();
    loop {
        drain_enqueues(ports, frontier);
        while tasks.len() < MAX_IN_FLIGHT && before(until) {
            let now = Instant::now();
            let busy = &in_flight;
            let Some((url, depth)) =
                frontier.pop_ready(|url| host_ready(url, busy, cap, now, &shared.gate))
            else {
                break;
            };
            let host = host_key(&url);
            *in_flight.entry(host.clone()).or_insert(0) += 1;
            shared.gate.queue(&url);
            let task_shared = shared.clone();
            let task_origin = Arc::clone(&origin);
            let queued = url.clone();
            let handle = tasks.spawn(async move {
                let (depth, item, links) = process(&task_shared, &task_origin, url, depth).await;
                Done { depth, item, links }
            });
            task_hosts.insert(handle.id(), (host, queued));
        }
        if tasks.is_empty() {
            if !frontier.has_pending() {
                if !idle(ports, frontier, until).await {
                    return;
                }
                continue;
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
        // Wake when a waiting URL may be ready, when enqueued URLs wait to be
        // offered (so an enqueue never waits for a task to end), or when the
        // crawl time limit passes.
        let wake = (frontier.has_pending() || ports.pending.load(Ordering::SeqCst) > 0)
            .then(|| Instant::now() + shared.gate.poll());
        let woken = next_task(&mut tasks, &shared.gate);
        let woken = match wake.into_iter().chain(until).min() {
            None => woken.await,
            Some(at) => {
                if let Ok(woken) = tokio::time::timeout_at(at, woken).await {
                    woken
                } else {
                    if !before(until) {
                        tracing::warn!("crawl time limit reached; no further requests");
                        return;
                    }
                    continue;
                }
            }
        };
        // A reservation only means there may be more to dispatch.
        let Woken::Task(joined) = woken else {
            continue;
        };
        let Some(joined) = *joined else {
            return;
        };
        let (id, done) = match joined {
            Ok((id, done)) => (id, Some(done)),
            Err(error) => (error.id(), None),
        };
        if let Some((host, url)) = task_hosts.remove(&id) {
            release(&mut in_flight, &host);
            shared.gate.start(&url);
        }
        let Some(done) = done else {
            tracing::warn!("crawl task ended unexpectedly; its page is not reported");
            continue;
        };
        for link in done.links {
            frontier.offer(link.url, done.depth.saturating_add(1));
        }
        let tally = tally(&done.item);
        if !send(
            &ports.tx,
            Event::Item(Box::new(done.item), done.depth),
            until,
        )
        .await
        {
            return;
        }
        summary.add(tally);
    }
}

/// Offers the seeds (invalid ones are error items), then the sitemap URLs when
/// `sitemaps` is set. `false` when the consumer is gone or time is up.
async fn seed(
    shared: &Shared,
    origin: &Arc<Url>,
    seeds: Vec<Url>,
    ports: &mut Ports,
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
                let item = Err(CrawlError {
                    url: frontier::without_userinfo(seed),
                    error,
                });
                let tally = tally(&item);
                if !send(&ports.tx, Event::Item(Box::new(item), 0), until).await {
                    return false;
                }
                summary.add(tally);
            }
        }
    }
    if shared.guard.cfg.sitemaps {
        seed_from_sitemaps(shared, origin, frontier, summary, until).await;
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

/// Reads `sitemap.xml` of the origin through the pipeline, under the
/// crawl time limit. Its URLs are offered to the frontier as depth 0; scope,
/// `max_pages` and host stops apply as for any URL.
async fn seed_from_sitemaps(
    shared: &Shared,
    origin: &Url,
    frontier: &mut Frontier,
    summary: &mut CrawlSummary,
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
            summary
                .sitemap_warnings
                .push("sitemap read stopped by the crawl time limit".to_owned());
            return;
        }
    } else {
        reading.await
    };
    // Candidates the sitemap reader dropped never reach the frontier, so their
    // counts are added here.
    summary.urls_dropped_by_scope += report.dropped_by_scope;
    summary.urls_dropped_by_limit += report.dropped_by_limit;
    summary.sitemap_warnings.extend(report.warnings);
    summary.sitemap_stops.extend(report.stops);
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

/// Links of a page, only for a `UseHttp` page whose final URL is in
/// scope. A page redirected out of scope yields no links. Frame links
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
