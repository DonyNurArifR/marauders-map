//! Fetch pipeline (steps 1 3 to 9). Steps 2 and 10
//! (the cache) come with.
//!
//! [`fetch`] is the public entry for one call: it builds one client, cookie
//! jar and robots cache, and drops them when the call ends.
//! [`fetch_with`] is the internal form that takes a guard, so crawl can share
//! one client, jar and robots cache across many URLs.
//!
//! Order per hop (review round 1): send, then decide from the status and
//! headers whether the response is a stop (403, 429, 5xx, or a challenge
//! header). No content-type, size or emptiness check applies to a stop. The one
//! body read is a short prefix of a 403 or 503 without a challenge header, only
//! to detect a challenge interstitial (4.7); it is never kept. A redirect body
//! is never read.
//! Other responses are checked for media type, then the body is read to the
//! cap, then analysis runs on the blocking pool.

mod decode;
#[cfg(test)]
mod tests;

use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;
use tokio::time::Instant;
use tracing::Instrument;
use url::Url;

use crate::cache;
use crate::classify::classify;
use crate::config::Config;
use crate::crawl::{HostGate, is_host_stop};
use crate::error::Error;
use crate::guard::pinning::{BodySource, BoxFuture, GetRequest, Head, RawResponse, read_capped};
use crate::guard::{Decision, RunGuard, effective_delay};
use crate::limits::{self, HostSlot, Sending, Wait};
use crate::measure::measure;
use crate::normalize::normalize;
use crate::plan::plan;
use crate::runtime;
use crate::types::{
    CacheEntry, FetchPlan, FetchResult, ResponseParts, Signals, SiteKind, SkipReason, StopReason,
};

/// Media types that are read as pages.
const SUPPORTED_MEDIA: [&str; 3] = ["text/html", "application/xhtml+xml", "application/json"];
/// Warning when a response has no `Content-Type`.
const MISSING_CONTENT_TYPE: &str = "missing content-type assumed text/html";
/// Largest wait taken from `Retry-After`. Also used for a `Retry-After`
/// that cannot be parsed.
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
/// Decoded bytes of a 403 or 503 body searched for a challenge interstitial.
const PROBE_BYTES: u64 = 64 * 1024;
/// The longest that search waits for the body.
const PROBE_WAIT: Duration = Duration::from_secs(5);

/// Waits between attempts and before per-host spacing. Production uses
/// [`TokioPause`]; tests record the calls.
pub(crate) trait Pause: Send + Sync {
    fn pause(&self, d: Duration) -> BoxFuture<'_, ()>;
}

/// Production pause: `tokio::time::sleep`.
pub(crate) struct TokioPause;

impl Pause for TokioPause {
    fn pause(&self, d: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(d))
    }
}

/// A redirect hop kept for stop reporting: its URL, status and headers.
type Hop = (Url, u16, Vec<(String, String)>);

/// What a pipeline call is for. `Page` classifies the body by media type
///. `Raw` reads any non-stop, non-redirect body as bytes for
/// sitemaps; guard, redirects, retries, caps and deadline are the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Page,
    Raw,
}

/// A pipeline result plus the unclassified body bytes for `Mode::Raw`.
pub(crate) struct Fetched {
    pub(crate) result: FetchResult,
    pub(crate) raw: Option<Vec<u8>>,
    /// The hop where a stop happened, for stop results only. Host-level
    /// stops (sitemaps) are recorded against this URL's host.
    pub(crate) stop_hop: Option<Url>,
    /// A request of this call carried a cookie.
    cookied: bool,
}

fn plain(result: FetchResult) -> Fetched {
    Fetched {
        result,
        raw: None,
        stop_hop: None,
        cookied: false,
    }
}

/// A stop at `hop` whose host is recorded in `gate` before the caller releases
/// the host's slot, so no request queued behind it can be sent (fix round 1).
fn stop_at(gate: &HostGate, result: FetchResult, hop: &Url) -> Fetched {
    if let FetchPlan::StopAndReport { reason } = &result.plan
        && is_host_stop(reason)
        && let Some(host) = hop.host_str()
    {
        gate.insert(host, reason.clone());
    }
    stopped(result, hop)
}

/// A 401 on a page request: a login wall that ends the host.
fn login_stop(
    gate: &HostGate,
    request_url: &Url,
    current: &Url,
    head: Head,
    warnings: Vec<String>,
) -> Fetched {
    let Head {
        status,
        headers,
        body,
    } = head;
    drop(body);
    let result = stop_result(
        request_url,
        current,
        status,
        headers,
        StopReason::LoginWall,
        warnings,
    );
    stop_at(gate, result, current)
}

/// A stop result, with the hop where it happened.
fn stopped(result: FetchResult, hop: &Url) -> Fetched {
    Fetched {
        result,
        raw: None,
        stop_hop: Some(hop.clone()),
        cookied: false,
    }
}

/// The one deadline of a fetch call: `total_timeout` from its start. It bounds
/// the slot wait, spacing, DNS, robots, every hop, retries and body reads
/// (I3). Only time spent behind a request to the host that has no response
/// head yet is not counted: see [`Deadline::excluding`].
#[derive(Debug)]
pub(crate) struct Deadline {
    total: Duration,
    state: Mutex<Clock>,
}

#[derive(Debug, Clone, Copy)]
struct Clock {
    /// When the deadline falls, not counting a pause still running.
    at: Instant,
    paused: Option<Instant>,
    /// How much longer the clock may be stopped, over all pauses.
    pause_left: Duration,
}

/// The longest one call's clock stays stopped. A request that never reports
/// its response head (a wedged browser) must not hold others for ever.
pub(crate) const PAUSE_CAP: Duration = Duration::from_secs(120);

impl Deadline {
    pub(crate) fn new(total: Duration) -> Self {
        Self {
            total,
            state: Mutex::new(Clock {
                at: Instant::now() + total,
                paused: None,
                pause_left: PAUSE_CAP,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_pause_cap(self, cap: Duration) -> Self {
        self.clock().pause_left = cap;
        self
    }

    fn clock(&self) -> MutexGuard<'_, Clock> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// When it falls, as of now. It only ever moves later.
    pub(crate) fn at(&self) -> Instant {
        let clock = *self.clock();
        clock.at
            + clock.paused.map_or(Duration::ZERO, |since| {
                since.elapsed().min(clock.pause_left)
            })
    }

    /// How much longer the clock may still be stopped.
    pub(crate) fn pause_left(&self) -> Duration {
        self.clock().pause_left
    }

    /// Runs `run` until it ends or the deadline, as it then stands, passes.
    ///
    /// # Errors
    /// [`Error::Timeout`] when the deadline passes first.
    pub(crate) async fn bound<T>(&self, run: impl Future<Output = T>) -> Result<T, Error> {
        let mut run = pin!(run);
        loop {
            match tokio::time::timeout_at(self.at(), run.as_mut()).await {
                Ok(found) => return Ok(found),
                Err(_) if self.remaining().is_zero() => return Err(self.expired()),
                // The clock was stopped meanwhile.
                Err(_) => {}
            }
        }
    }

    /// Waits for `wait` with the clock stopped, and returns after at most the
    /// pause cap, so the caller looks again. Once the cap is used up the clock
    /// runs.
    ///
    /// # Errors
    /// [`Error::Timeout`] when the cap is used up and the deadline passes.
    pub(crate) async fn excluding(&self, wait: impl Future<Output = ()>) -> Result<(), Error> {
        let left = self.clock().pause_left;
        if left.is_zero() {
            return tokio::time::timeout_at(self.at(), wait)
                .await
                .map_err(|_| self.expired());
        }
        self.clock().paused = Some(Instant::now());
        // Either way the caller reads the host's state again.
        let _ = tokio::time::timeout(left, wait).await;
        let mut clock = self.clock();
        if let Some(since) = clock.paused.take() {
            let used = since.elapsed().min(clock.pause_left);
            clock.at += used;
            clock.pause_left -= used;
        }
        Ok(())
    }

    pub(crate) fn remaining(&self) -> Duration {
        self.at().saturating_duration_since(Instant::now())
    }

    /// The error for a passed deadline.
    pub(crate) fn expired(&self) -> Error {
        Error::Timeout(self.total)
    }

    /// `true` if a wait of `delay` still leaves `connect` for the next attempt
    ///.
    fn allows_sleep(&self, delay: Duration, connect: Duration) -> bool {
        self.remaining()
            .checked_sub(delay)
            .is_some_and(|left| left >= connect)
    }
}

/// Fetches one URL. Blocking.
///
/// Validates `cfg`, logs one `warn` line when the policy weakens a guard, and
/// returns a result whose `warnings` carry the same policy warnings. A stop
/// (SSRF, robots, challenge, rate limit,...) is `Ok` with `body = None`.
///
/// # Errors
/// [`Error::Config`] for an invalid config, [`Error::InvalidUrl`] for a
/// non-http(s) URL, [`Error::Network`], [`Error::Timeout`],
/// [`Error::BodyTooLarge`], [`Error::Extraction`]. [`Error::Internal`] when
/// called inside an async context (it never panics there).
pub fn fetch(url: &Url, cfg: &Config) -> Result<FetchResult, Error> {
    cfg.validate()?;
    log_run_warnings(cfg);
    let url = url.clone();
    let cfg = cfg.clone();
    runtime::block_on(async move {
        let guard = RunGuard::with_reqwest(cfg)?;
        fetch_with(&guard, &TokioPause, &url).await
    })?
}

/// Logs one `warn` line for a run whose guards are weakened.
pub(crate) fn log_run_warnings(cfg: &Config) {
    let warnings = cfg.policy_warnings();
    if !warnings.is_empty() {
        tracing::warn!(warnings = ?warnings, "run with weakened guards");
    }
}

/// Internal form: the pipeline for one URL with a shared guard. One
/// deadline covers the whole call; one span covers the request.
///
/// # Errors
/// As [`fetch`], except config validation, which the caller does.
pub(crate) async fn fetch_with(
    guard: &RunGuard,
    pause: &dyn Pause,
    url: &Url,
) -> Result<FetchResult, Error> {
    fetch_mode(guard, pause, url, Mode::Page, &HostGate::default())
        .await
        .map(|fetched| fetched.result)
}

/// The raw form used for sitemaps. Same pipeline as [`fetch_with`];
/// the body comes back as bytes in [`Fetched::raw`].
///
/// # Errors
/// As [`fetch_with`].
///
/// `gate` holds hosts already stopped in this run. A hop to one of them is
/// refused at that hop, before any request is sent.
pub(crate) async fn fetch_raw_with(
    guard: &RunGuard,
    pause: &dyn Pause,
    url: &Url,
    gate: &HostGate,
) -> Result<Fetched, Error> {
    fetch_mode(guard, pause, url, Mode::Raw, gate).await
}

/// A page fetch for crawl: the same pipeline as [`fetch_with`], with the
/// run's gate of hosts stopped so far.
///
/// # Errors
/// As [`fetch_with`].
pub(crate) async fn fetch_gated(
    guard: &RunGuard,
    pause: &dyn Pause,
    url: &Url,
    gate: &HostGate,
) -> Result<Fetched, Error> {
    fetch_mode(guard, pause, url, Mode::Page, gate).await
}

async fn fetch_mode(
    guard: &RunGuard,
    pause: &dyn Pause,
    url: &Url,
    mode: Mode,
    gate: &HostGate,
) -> Result<Fetched, Error> {
    let deadline = Deadline::new(guard.cfg.total_timeout);
    let started = Instant::now();
    let span = tracing::debug_span!(
        "request",
        url = %redact(url),
        status = tracing::field::Empty,
        kind = tracing::field::Empty,
        plan = tracing::field::Empty,
        elapsed_ms = tracing::field::Empty,
    );
    let cookied = AtomicBool::new(false);
    let run =
        fetch_inner(guard, pause, url, &deadline, mode, gate, &cookied).instrument(span.clone());
    let result = deadline.bound(run).await.and_then(|found| found);
    let result = result.map(|mut fetched: Fetched| {
        fetched.cookied = cookied.load(Ordering::Relaxed);
        fetched
    });
    // Ends the fetch's entry in the crawl's dispatch record, if it never reached
    // its spacing point (cache hit, refusal, stop, error).
    gate.start(url);
    if mode == Mode::Page
        && let Ok(fetched) = &result
        && let Some(entry) = cacheable(fetched)
    {
        cache::store(&guard.cfg, &fetched.result.url, entry).await;
    }
    if let Ok(found) = &result {
        span.record("status", found.result.status);
        span.record("kind", tracing::field::debug(&found.result.kind));
        span.record("plan", tracing::field::debug(&found.result.plan));
    }
    span.record(
        "elapsed_ms",
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    );
    result
}

#[expect(clippy::too_many_lines, reason = "one loop over a redirect chain")]
async fn fetch_inner(
    guard: &RunGuard,
    pause: &dyn Pause,
    url: &Url,
    deadline: &Deadline,
    mode: Mode,
    gate: &HostGate,
    cookied: &AtomicBool,
) -> Result<Fetched, Error> {
    let cfg = &guard.cfg;
    let mut request_url = normalize(url.as_str())?;
    strip_credentials(&mut request_url);
    require_http(&request_url)?;
    let mut warnings: Vec<String> = Vec::new();
    let mut current = request_url.clone();
    let mut redirects: u8 = 0;
    // The last redirect hop: its URL, status and headers, for stops on a later hop.
    let mut previous: Option<Hop> = None;
    loop {
        // Per-hop gate: a hop to a host stopped earlier in the run is refused
        // here, before the slot wait and before any request.
        if let Some(refused) = refusal(gate, &request_url, &current, &warnings) {
            return Ok(refused);
        }
        // Step 2: a fresh cache hit on the first hop sends nothing.
        if redirects == 0
            && mode == Mode::Page
            && let Some(hit) =
                serve_cached(guard, pause, gate, &request_url, deadline, &warnings).await?
        {
            return Ok(hit);
        }
        let slot = limits::acquire(&current, cfg.per_host_concurrency, deadline).await?;
        // The check may fetch robots.txt, which is a request to the host too.
        match clear_to_check(&current, deadline, gate).await {
            Ok(()) => {}
            Err(Wait::Deferred(left)) => {
                return Ok(deferred_stop(gate, &request_url, &current, left, warnings));
            }
            Err(Wait::Failed(error)) => return Err(error),
        }
        if let Some(refused) = refusal(gate, &request_url, &current, &warnings) {
            return Ok(refused);
        }
        let decision = check_with_retries(guard, pause, &current, deadline).await?;
        merge(&mut warnings, decision.warnings);
        if let Some(reason) = decision.stop {
            let (final_url, status, headers) = previous
                .take()
                .unwrap_or_else(|| (current.clone(), 0, Vec::new()));
            return Ok(stop_at(
                gate,
                stop_result(&request_url, &final_url, status, headers, reason, warnings),
                &current,
            ));
        }
        let delay = effective_delay(cfg.per_host_delay, decision.crawl_delay);
        // The spacing point: the crawl may now dispatch the host's next request
        // (fix round 2, A). Nothing awaits between this and the reservation.
        gate.start(url);
        let hop = Slotted {
            slot: &slot,
            url: &current,
            spacing: delay,
            cookied,
        };
        let sending = match clear_to_send(hop, deadline, gate).await {
            Ok(sending) => sending,
            Err(Wait::Deferred(left)) => {
                return Ok(deferred_stop(gate, &request_url, &current, left, warnings));
            }
            Err(Wait::Failed(error)) => return Err(error),
        };
        // The host may have stopped while this hop waited for its slot.
        if let Some(refused) = refusal(gate, &request_url, &current, &warnings) {
            return Ok(refused);
        }
        let arrived = send_with_retries(guard, pause, hop, sending, deadline, mode, gate).await?;
        // The response is in: no request starts until its verdict is recorded.
        // Held to the end of this hop.
        let _judging = gate.judging(&current).await;
        let head = match arrived {
            Arrived::Body(resp) => {
                return finish_body(gate, &request_url, &current, resp, warnings, cfg, mode).await;
            }
            Arrived::Interstitial(head) => {
                return Ok(interstitial_stop(
                    gate,
                    &request_url,
                    &current,
                    head,
                    warnings,
                ));
            }
            Arrived::Head(head) => head,
        };
        if is_stop(&current, &head) {
            let result =
                stop_response(&request_url, &current, head, warnings, cfg.max_dom_nodes).await?;
            return Ok(stop_at(gate, result, &current));
        }
        // 401 is a login wall for a page crawl (conservative ruling).
        if mode == Mode::Page && head.status == 401 {
            return Ok(login_stop(gate, &request_url, &current, head, warnings));
        }
        if let Some(location) = redirect_location(&head) {
            // A redirect body is never read (I5).
            let Head {
                status,
                headers,
                body,
            } = head;
            drop(body);
            if redirects >= cfg.max_redirects {
                let reason = StopReason::RedirectLimit;
                let result = stop_result(&request_url, &current, status, headers, reason, warnings);
                return Ok(stop_at(gate, result, &current));
            }
            let next = redirect_target(&current, &location)?;
            redirects += 1;
            previous = Some((current.clone(), status, headers));
            current = next;
            continue;
        }
        return Ok(plain(skipped_response(
            &request_url,
            &current,
            head,
            warnings,
        )));
    }
}

/// A response whose body was read as a page: kept raw for sitemaps, else
/// analysed, with a stop recorded.
async fn finish_body(
    gate: &HostGate,
    request_url: &Url,
    current: &Url,
    resp: RawResponse,
    warnings: Vec<String>,
    cfg: &Config,
    mode: Mode,
) -> Result<Fetched, Error> {
    if mode == Mode::Raw {
        return raw_body(request_url, current, resp, warnings, cfg.max_body_bytes);
    }
    let result = page_body(request_url, current, resp, warnings, cfg).await?;
    if matches!(result.plan, FetchPlan::StopAndReport { .. }) {
        return Ok(stop_at(gate, result, current));
    }
    Ok(plain(result))
}

/// A raw body (sitemaps): the bytes are kept unclassified. The kind is
/// `Unknown` and the plan is `UseHttp`, with no `body` text.
fn raw_body(
    request_url: &Url,
    current: &Url,
    resp: RawResponse,
    warnings: Vec<String>,
    max_body_bytes: u64,
) -> Result<Fetched, Error> {
    if resp.truncated {
        return Err(Error::BodyTooLarge(max_body_bytes));
    }
    let RawResponse {
        status,
        headers,
        body,
        truncated: _,
    } = resp;
    let outcome = Outcome {
        kind: SiteKind::Unknown,
        plan: FetchPlan::UseHttp,
        body: None,
        warnings: Vec::new(),
    };
    Ok(Fetched {
        result: finish(request_url, current, status, headers, outcome, warnings),
        raw: Some(body),
        stop_hop: None,
        cookied: false,
    })
}

/// Stop test from the status and headers alone (review round 1, C1): 403, 429,
/// any 5xx, or a challenge header. Decided before any body is read.
fn is_stop(url: &Url, head: &Head) -> bool {
    if matches!(head.status, 403 | 429 | 500..=599) {
        return true;
    }
    let parts = ResponseParts {
        url,
        status: head.status,
        headers: &head.headers,
        body_text: "",
        content_type: None,
    };
    let signals = measure(&parts);
    crate::challenge::detect(&parts, &signals).is_some()
}

/// A stop response: its body is not read, and it is classified with empty text.
async fn stop_response(
    request_url: &Url,
    current: &Url,
    head: Head,
    mut warnings: Vec<String>,
    max_dom_nodes: u32,
) -> Result<FetchResult, Error> {
    let Head {
        status,
        headers,
        body,
    } = head;
    drop(body);
    let content_type = header_of(&headers, "content-type").map(str::to_owned);
    let media = media_for(content_type.as_deref(), &mut warnings);
    let page = Page {
        url: current.clone(),
        status,
        headers: headers.clone(),
        content_type,
        media,
        body: Vec::new(),
        max_dom_nodes,
    };
    let outcome = analyze_blocking(page).await?;
    Ok(finish(
        request_url,
        current,
        status,
        headers,
        outcome,
        warnings,
    ))
}

/// The URL a `Location` leads to from `current`.
fn redirect_target(current: &Url, location: &str) -> Result<Url, Error> {
    let joined = current
        .join(location)
        .map_err(|e| Error::InvalidUrl(e.to_string()))?;
    let mut next = normalize(joined.as_str())?;
    // Credentials in a Location are never sent (review round 1).
    strip_credentials(&mut next);
    require_http(&next)?;
    Ok(next)
}

/// Waits until nothing holds or defers `url`'s host and no response from it
/// awaits a verdict. The caller looks for a stop next.
async fn clear_to_check(url: &Url, deadline: &Deadline, gate: &HostGate) -> Result<(), Wait> {
    loop {
        limits::released(url, deadline).await?;
        gate.judged(url).await;
        match limits::deferred(url) {
            None => return Ok(()),
            Some(until) if until <= deadline.at() => tokio::time::sleep_until(until).await,
            Some(until) => {
                let left = until.saturating_duration_since(Instant::now());
                return Err(Wait::Deferred(left));
            }
        }
    }
}

/// Reserves the hop's send once nothing holds its host and no response from it
/// awaits a verdict. The caller looks for a stop next, then sends at once.
async fn clear_to_send(
    hop: Slotted<'_>,
    deadline: &Deadline,
    gate: &HostGate,
) -> Result<Sending, Wait> {
    loop {
        limits::released(hop.url, deadline).await?;
        let sending = hop.slot.space(hop.spacing, deadline).await?;
        gate.reserved();
        gate.judged(hop.url).await;
        // Held again while this waited: give the reservation up and queue.
        if !limits::held(hop.url) {
            return Ok(sending);
        }
    }
}

/// The result for a request that is not sent because its host asked to wait
/// past the deadline. It ends the host, as any rate limit does.
fn deferred_stop(
    gate: &HostGate,
    request_url: &Url,
    current: &Url,
    left: Duration,
    mut warnings: Vec<String>,
) -> Fetched {
    merge(&mut warnings, [limits::DEFERRED_WARNING.to_owned()]);
    let reason = limits::rate_limited(left);
    let result = stop_result(request_url, current, 0, Vec::new(), reason, warnings);
    stop_at(gate, result, current)
}

/// The stop for a challenge interstitial. Its body is not kept.
fn interstitial_stop(
    gate: &HostGate,
    request_url: &Url,
    current: &Url,
    head: Head,
    mut warnings: Vec<String>,
) -> Fetched {
    let Head {
        status,
        headers,
        body,
    } = head;
    drop(body);
    let _ = media_for(header_of(&headers, "content-type"), &mut warnings);
    let outcome = Outcome {
        kind: SiteKind::Challenge,
        plan: FetchPlan::StopAndReport {
            reason: StopReason::Challenge {
                signal: crate::challenge::INTERSTITIAL_SIGNAL.to_owned(),
            },
        },
        body: None,
        warnings: Vec::new(),
    };
    let result = finish(request_url, current, status, headers, outcome, warnings);
    stop_at(gate, result, current)
}

/// The slot, URL and spacing of one hop, for the retry loop.
#[derive(Clone, Copy)]
struct Slotted<'a> {
    slot: &'a HostSlot,
    url: &'a Url,
    spacing: Duration,
    /// Set when an attempt is sent with a cookie.
    cookied: &'a AtomicBool,
}

impl Slotted<'_> {
    fn note_cookies(&self, guard: &RunGuard) {
        if guard.transport.sends_cookies(self.url) {
            self.cookied.store(true, Ordering::Relaxed);
        }
    }
}

/// Refusal for a hop to a host stopped earlier in the run: a stop
/// result with no request sent.
fn refusal(
    gate: &HostGate,
    request_url: &Url,
    current: &Url,
    warnings: &[String],
) -> Option<Fetched> {
    let reason = gate.get(current.host_str()?)?;
    let result = stop_result(
        request_url,
        current,
        0,
        Vec::new(),
        reason,
        warnings.to_vec(),
    );
    Some(stopped(result, current))
}

/// Step 2: a fresh cache hit. The hit sends nothing, but SSRF and robots
/// still apply (a review finding), so they run again here. `None` on a miss or
/// when the stored page no longer plans as `UseHttp`.
async fn serve_cached(
    guard: &RunGuard,
    pause: &dyn Pause,
    gate: &HostGate,
    request_url: &Url,
    deadline: &Deadline,
    warnings: &[String],
) -> Result<Option<Fetched>, Error> {
    // A request with a cookie asks for this session's page, not a stored one.
    if guard.transport.sends_cookies(request_url) {
        return Ok(None);
    }
    let Some(entry) = cache::lookup(&guard.cfg, request_url).await else {
        return Ok(None);
    };
    // The check may fetch robots.txt, which is a request to the host.
    match clear_to_check(request_url, deadline, gate).await {
        Ok(()) => {}
        Err(Wait::Deferred(left)) => {
            let warnings = warnings.to_vec();
            let stop = deferred_stop(gate, request_url, request_url, left, warnings);
            return Ok(Some(stop));
        }
        Err(Wait::Failed(error)) => return Err(error),
    }
    if let Some(refused) = refusal(gate, request_url, request_url, warnings) {
        return Ok(Some(refused));
    }
    let decision = check_with_retries(guard, pause, request_url, deadline).await?;
    let mut warnings = warnings.to_vec();
    merge(&mut warnings, decision.warnings);
    if let Some(reason) = decision.stop {
        let result = stop_result(request_url, request_url, 0, Vec::new(), reason, warnings);
        return Ok(Some(stop_at(gate, result, request_url)));
    }
    Ok(from_entry(request_url, entry, warnings).map(plain))
}

/// A stored page as a result: kind and plan recomputed from the stored
/// response. `None` unless the plan is `UseHttp`.
fn from_entry(url: &Url, entry: CacheEntry, warnings: Vec<String>) -> Option<FetchResult> {
    // A store may hold an entry written under older rules.
    if not_storable(&entry.headers) {
        return None;
    }
    let media = header_of(&entry.headers, "content-type")
        .map_or_else(|| "text/html".to_owned(), decode::media_type);
    let (kind, page_plan) = {
        let parts = ResponseParts {
            url,
            status: entry.status,
            headers: &entry.headers,
            body_text: &entry.body,
            content_type: Some(&media),
        };
        let signals = measure(&parts);
        let kind = classify(&parts, &signals);
        (kind, plan(kind, &parts, &signals, false))
    };
    if !matches!(page_plan, FetchPlan::UseHttp) {
        return None;
    }
    Some(FetchResult {
        url: url.clone(),
        final_url: url.clone(),
        status: entry.status,
        headers: entry.headers,
        body: Some(entry.body),
        kind,
        plan: page_plan,
        fetched_at: entry.stored_at,
        from_cache: true,
        warnings,
    })
}

/// The entry to store for a result: a 2xx `UseHttp` page
/// fetched from the network, not redirected, with no `Set-Cookie` header.
/// Stops, skips and errors are never stored.
fn cacheable(fetched: &Fetched) -> Option<CacheEntry> {
    let result = &fetched.result;
    if fetched.stop_hop.is_some()
        || fetched.cookied
        || result.from_cache
        || result.url != result.final_url
    {
        return None;
    }
    if !(200..300).contains(&result.status) || !matches!(result.plan, FetchPlan::UseHttp) {
        return None;
    }
    if result
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
    {
        return None;
    }
    if not_storable(&result.headers) {
        return None;
    }
    Some(CacheEntry {
        status: result.status,
        headers: result.headers.clone(),
        body: result.body.clone()?,
        stored_at: result.fetched_at,
    })
}

/// `Cache-Control` `no-store` or `private`, or a `Vary` naming `*`, `Cookie` or
/// `Authorization`: the response is for one client, or cannot be matched later,
/// so it is never stored or served.
fn not_storable(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        if name.eq_ignore_ascii_case("cache-control") {
            value
                .split(',')
                // A directive may carry an argument: `private="X"` is `private`.
                .map(|token| {
                    token
                        .split('=')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase()
                })
                .any(|name| name == "no-store" || name == "private")
        } else if name.eq_ignore_ascii_case("vary") {
            value.split(',').map(str::trim).any(|token| {
                token == "*"
                    || token.eq_ignore_ascii_case("cookie")
                    || token.eq_ignore_ascii_case("authorization")
            })
        } else {
            false
        }
    })
}

/// What a send returns: a challenge interstitial, a response whose body was
/// read because it is a page,
/// or the head of a response whose body is not read (stop, redirect, or an
/// unsupported media type). Redirect and skipped bodies are never read (I5).
enum Arrived {
    Interstitial(Head),
    Head(Head),
    Body(RawResponse),
}

/// A skipped response (unsupported media type): no body read.
fn skipped_response(
    request_url: &Url,
    current: &Url,
    head: Head,
    mut warnings: Vec<String>,
) -> FetchResult {
    let Head {
        status,
        headers,
        body,
    } = head;
    drop(body);
    let content_type = header_of(&headers, "content-type").map(str::to_owned);
    let media = media_for(content_type.as_deref(), &mut warnings);
    let outcome = Outcome {
        kind: SiteKind::UnsupportedContent,
        plan: FetchPlan::Skip {
            reason: SkipReason::UnsupportedContent { media_type: media },
        },
        body: None,
        warnings: Vec::new(),
    };
    finish(request_url, current, status, headers, outcome, warnings)
}

/// A page whose body was read under the retry loop: size, emptiness, then
/// analysis (steps 7 to 9).
async fn page_body(
    request_url: &Url,
    current: &Url,
    resp: RawResponse,
    mut warnings: Vec<String>,
    cfg: &Config,
) -> Result<FetchResult, Error> {
    if resp.truncated {
        return Err(Error::BodyTooLarge(cfg.max_body_bytes));
    }
    let RawResponse {
        status,
        headers,
        body,
        truncated: _,
    } = resp;
    if body.is_empty() {
        let outcome = Outcome {
            kind: SiteKind::Unknown,
            plan: FetchPlan::Skip {
                reason: SkipReason::EmptyBody,
            },
            body: None,
            warnings: Vec::new(),
        };
        return Ok(finish(
            request_url,
            current,
            status,
            headers,
            outcome,
            warnings,
        ));
    }
    let content_type = header_of(&headers, "content-type").map(str::to_owned);
    let media = media_for(content_type.as_deref(), &mut warnings);
    let page = Page {
        url: current.clone(),
        status,
        headers: headers.clone(),
        content_type,
        media,
        body,
        max_dom_nodes: cfg.max_dom_nodes,
    };
    let outcome = analyze_blocking(page).await?;
    Ok(finish(
        request_url,
        current,
        status,
        headers,
        outcome,
        warnings,
    ))
}

/// Media type for the response, adding the missing-type warning.
fn media_for(content_type: Option<&str>, warnings: &mut Vec<String>) -> String {
    if let Some(value) = content_type {
        decode::media_type(value)
    } else {
        merge(warnings, [MISSING_CONTENT_TYPE.to_owned()]);
        "text/html".to_owned()
    }
}

/// What the page analysis needs, owned so it can move to the blocking pool.
struct Page {
    url: Url,
    status: u16,
    headers: Vec<(String, String)>,
    content_type: Option<String>,
    media: String,
    body: Vec<u8>,
    max_dom_nodes: u32,
}

/// Result of analysis: kind, plan and the body when it is kept.
struct Outcome {
    kind: SiteKind,
    plan: FetchPlan,
    body: Option<String>,
    warnings: Vec<String>,
}

/// Refuses a page with more elements than `max_dom_nodes`.
///
/// # Errors
/// [`Error::Extraction`] when the page is over the limit.
pub fn check_dom_nodes(signals: &Signals, max_dom_nodes: u32) -> Result<(), Error> {
    let limit = usize::try_from(max_dom_nodes).unwrap_or(usize::MAX);
    if signals.dom_nodes > limit {
        return Err(Error::Extraction(format!(
            "document has {} elements, limit is {limit}",
            signals.dom_nodes
        )));
    }
    Ok(())
}

/// Steps 8 and 9: decode, measure, classify, plan. Runs on the blocking
/// pool (I6).
fn analyze(page: &Page) -> Result<Outcome, Error> {
    let mut warnings = Vec::new();
    let decoded = decode::decode(&page.body, page.content_type.as_deref());
    merge(&mut warnings, decoded.warnings);
    let parts = ResponseParts {
        url: &page.url,
        status: page.status,
        headers: &page.headers,
        body_text: &decoded.text,
        content_type: Some(&page.media),
    };
    let signals = measure(&parts);
    check_dom_nodes(&signals, page.max_dom_nodes)?;
    let kind = classify(&parts, &signals);
    let page_plan = plan(kind, &parts, &signals, false);
    let body = match page_plan {
        FetchPlan::Skip { .. } | FetchPlan::StopAndReport { .. } => None,
        FetchPlan::UseHttp | FetchPlan::NeedsBrowser { .. } => Some(decoded.text),
    };
    Ok(Outcome {
        kind,
        plan: page_plan,
        body,
        warnings,
    })
}

async fn analyze_blocking(page: Page) -> Result<Outcome, Error> {
    tokio::task::spawn_blocking(move || analyze(&page))
        .await
        .map_err(|e| Error::Internal(format!("analysis task failed: {e}")))?
}

fn finish(
    request_url: &Url,
    final_url: &Url,
    status: u16,
    headers: Vec<(String, String)>,
    outcome: Outcome,
    mut warnings: Vec<String>,
) -> FetchResult {
    merge(&mut warnings, outcome.warnings);
    FetchResult {
        url: request_url.clone(),
        final_url: final_url.clone(),
        status,
        headers,
        body: outcome.body,
        kind: outcome.kind,
        plan: outcome.plan,
        fetched_at: OffsetDateTime::now_utc(),
        from_cache: false,
        warnings,
    }
}

/// Result for a stop before classification. The kind is `Unknown`: no rule
/// ran for these stops.
fn stop_result(
    request_url: &Url,
    final_url: &Url,
    status: u16,
    headers: Vec<(String, String)>,
    reason: StopReason,
    warnings: Vec<String>,
) -> FetchResult {
    FetchResult {
        url: request_url.clone(),
        final_url: final_url.clone(),
        status,
        headers,
        body: None,
        kind: SiteKind::Unknown,
        plan: FetchPlan::StopAndReport { reason },
        fetched_at: OffsetDateTime::now_utc(),
        from_cache: false,
        warnings,
    }
}

/// Runs the SSRF and robots check, retrying a transient DNS failure 4.22.
/// A refusal is a stop, not an error, so it is never retried.
async fn check_with_retries(
    guard: &RunGuard,
    pause: &dyn Pause,
    url: &Url,
    deadline: &Deadline,
) -> Result<Decision, Error> {
    let cfg = &guard.cfg;
    let allowed = 1 + u32::from(cfg.retries);
    let mut attempt: u32 = 1;
    loop {
        match guard
            .check_in_turn(url, deadline)
            .await
            .map(|found| found.0)
        {
            Err(e @ Error::Network(_)) if attempt < allowed => {
                let delay = backoff(cfg.retry_backoff, attempt);
                if !deadline.allows_sleep(delay, cfg.connect_timeout) {
                    return Err(e);
                }
                tracing::debug!(attempt, "dns lookup failed; retrying");
                pause.pause(delay).await;
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// One attempt's outcome before the retry decision.
enum Attempt {
    /// A retryable status (5xx, no challenge header). The body is not read.
    Retry(Head),
    Done(Arrived),
}

/// Sends one hop, retrying 4.22. Each attempt is sent only with a
/// non-zero remaining budget. Retries cover retryable statuses and network
/// errors, including a reset while the body of a page is read. Every
/// retry waits its backoff or `Retry-After`, then the host spacing again, so
/// `per_host_delay` and Crawl-delay still apply. When a retry cannot run (the
/// budget or the spacing would pass the deadline), the last response or error
/// is returned, as 4.22 says; spacing never turns it into `Timeout` (review
/// round 2).
async fn send_with_retries(
    guard: &RunGuard,
    pause: &dyn Pause,
    hop: Slotted<'_>,
    mut sending: Sending,
    deadline: &Deadline,
    mode: Mode,
    gate: &HostGate,
) -> Result<Arrived, Error> {
    let cfg = &guard.cfg;
    let url = hop.url;
    let allowed = 1 + u32::from(cfg.retries);
    let mut attempt: u32 = 1;
    loop {
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(deadline.expired());
        }
        // Read before and after: another request may set a cookie meanwhile.
        hop.note_cookies(guard);
        let sent = guard
            .transport
            .get(GetRequest {
                url: url.clone(),
                accept: cfg.accept.clone(),
                timeout: remaining,
                max_body_bytes: cfg.max_body_bytes,
            })
            .await;
        hop.note_cookies(guard);
        // The head is here, or never will be: the host's delay counts from now.
        drop(sending);
        let result = match sent {
            Err(e) => Err(e),
            Ok(head) if needs_probe(url, &head) => {
                // Nothing else starts while the body is searched. A challenge
                // is in the gate before the hold ends; a plain status is
                // recorded by the caller, or retried.
                let _judging = gate.judging(url).await;
                let (head, challenged) = probe(url, head, deadline).await?;
                if challenged {
                    Ok(Attempt::Done(Arrived::Interstitial(head)))
                } else {
                    arrive(url, head, cfg, mode).await
                }
            }
            Ok(head) => arrive(url, head, cfg, mode).await,
        };
        let delay = match &result {
            Ok(Attempt::Retry(head)) => retry_delay(head, cfg, attempt),
            Err(Error::Network(_)) => backoff(cfg.retry_backoff, attempt),
            _ => return settle(result),
        };
        // Retry-After delays the whole host, not only this request.
        if let Ok(Attempt::Retry(head)) = &result
            && head.status == 503
            && head.header("retry-after").is_some()
        {
            limits::defer(url, Instant::now() + delay);
        }
        if attempt >= allowed || !deadline.allows_sleep(delay, cfg.connect_timeout) {
            return settle(result);
        }
        tracing::debug!(attempt, delay_ms = delay.as_millis(), "retrying");
        pause.pause(delay).await;
        let Ok(next) = clear_to_send(hop, deadline, gate).await else {
            return settle(result);
        };
        sending = next;
        // A retry is a request to the host: not sent once the host has stopped.
        if url.host_str().and_then(|host| gate.get(host)).is_some() {
            return settle(result);
        }
        attempt += 1;
    }
}

/// A body that was read, or given up on.
struct Spent;

impl BodySource for Spent {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, Error>> {
        Box::pin(async { Ok(None) })
    }
}

/// A 403 or 503 whose headers do not already say it is a challenge.
fn needs_probe(url: &Url, head: &Head) -> bool {
    matches!(head.status, 403 | 503) && !challenge_headers(url, head)
}

/// What arrives of the first [`PROBE_BYTES`] of the body within `wait`. An
/// error or the end of the wait keeps the part already read.
async fn prefix(head: Head, wait: Duration) -> Vec<u8> {
    let cap = usize::try_from(PROBE_BYTES).unwrap_or(usize::MAX);
    let mut source = head.body;
    let mut body = Vec::new();
    let read = async {
        while body.len() < cap
            && let Ok(Some(chunk)) = source.next_chunk().await
        {
            body.extend_from_slice(&chunk[..chunk.len().min(cap - body.len())]);
        }
    };
    // Cut off or not, `body` holds what came.
    let _ = tokio::time::timeout(wait, read).await;
    body
}

/// Searches the first [`PROBE_BYTES`] of the body for a challenge interstitial
/// and drops them. A body that fails or is slow is searched as far as it got.
/// The wait leaves half the budget, so the status stop is still reported.
async fn probe(url: &Url, head: Head, deadline: &Deadline) -> Result<(Head, bool), Error> {
    let status = head.status;
    let headers = head.headers.clone();
    let wait = (deadline.remaining() / 2).min(PROBE_WAIT);
    let body = prefix(head, wait).await;
    let url = url.clone();
    let (headers, challenged) = tokio::task::spawn_blocking(move || {
        let content_type = header_of(&headers, "content-type").map(str::to_owned);
        let decoded = decode::decode(&body, content_type.as_deref());
        let parts = ResponseParts {
            url: &url,
            status,
            headers: &headers,
            body_text: &decoded.text,
            content_type: None,
        };
        let signals = measure(&parts);
        let challenged = matches!(
            crate::challenge::detect(&parts, &signals),
            Some(crate::challenge::Detection::Challenge { .. })
        );
        (headers, challenged)
    })
    .await
    .map_err(|e| Error::Internal(format!("analysis task failed: {e}")))?;
    let head = Head {
        status,
        headers,
        body: Box::new(Spent),
    };
    Ok((head, challenged))
}

/// Decides what a received head becomes: a retry, or a response whose body is
/// read only when it is a page (steps 5 6 I5).
async fn arrive(url: &Url, head: Head, cfg: &Config, mode: Mode) -> Result<Attempt, Error> {
    if is_retryable_status(head.status) && !challenge_headers(url, &head) {
        return Ok(Attempt::Retry(head));
    }
    let unsupported = mode == Mode::Page && !media_supported(&head);
    let login = mode == Mode::Page && head.status == 401;
    if is_stop(url, &head) || redirect_location(&head).is_some() || unsupported || login {
        return Ok(Attempt::Done(Arrived::Head(head)));
    }
    let resp = read_capped(head, cfg.max_body_bytes).await?;
    Ok(Attempt::Done(Arrived::Body(resp)))
}

fn settle(result: Result<Attempt, Error>) -> Result<Arrived, Error> {
    match result {
        Ok(Attempt::Retry(head)) => Ok(Arrived::Head(head)),
        Ok(Attempt::Done(arrived)) => Ok(arrived),
        Err(e) => Err(e),
    }
}

/// `true` when the head carries a challenge (item 1): such a response is
/// a stop and is never retried (review round 2).
fn challenge_headers(url: &Url, head: &Head) -> bool {
    let parts = ResponseParts {
        url,
        status: head.status,
        headers: &head.headers,
        body_text: "",
        content_type: None,
    };
    let signals = measure(&parts);
    crate::challenge::detect(&parts, &signals).is_some()
}

/// The supported media types of 4.5 step 6, a missing type counting as HTML.
fn media_supported(head: &Head) -> bool {
    let media = head
        .header("content-type")
        .map_or_else(|| "text/html".to_owned(), decode::media_type);
    SUPPORTED_MEDIA.contains(&media.as_str())
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 500 | 502 | 503 | 504)
}

/// The wait before a retry of `head`: `Retry-After` on a 503 when present,
/// otherwise backoff.
fn retry_delay(head: &Head, cfg: &Config, attempt: u32) -> Duration {
    if let Some(value) = head.header("retry-after").filter(|_| head.status == 503) {
        return retry_after_delay(value);
    }
    backoff(cfg.retry_backoff, attempt)
}

/// `Retry-After` as delay-seconds or as an HTTP-date (IMF-fixdate), capped at
/// 60 s. A date in the past is 0. A value that parses as neither is treated as
/// 60 s, never as a short retry (review round 1).
fn retry_after_delay(value: &str) -> Duration {
    retry_after_value(value).min(MAX_RETRY_AFTER)
}

/// [`retry_after_delay`] without the cap, for a caller that must not ask early.
pub(crate) fn retry_after_value(value: &str) -> Duration {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Duration::from_secs(secs);
    }
    if let Ok(when) = OffsetDateTime::parse(value, &Rfc2822) {
        let delta = when - OffsetDateTime::now_utc();
        return Duration::try_from(delta).unwrap_or(Duration::ZERO);
    }
    MAX_RETRY_AFTER
}

/// `retry_backoff × 2^(attempt−1)` with ±20% jitter.
fn backoff(base: Duration, attempt: u32) -> Duration {
    let exp = attempt.saturating_sub(1).min(16);
    let raw = base.saturating_mul(1u32 << exp);
    let jitter = 0.8 + 0.4 * unit_random();
    Duration::try_from_secs_f64(raw.as_secs_f64() * jitter).unwrap_or(raw)
}

/// A value in `[0, 1]` from the process's random hash seed. Not used for
/// anything security-sensitive; it only spreads retry times.
fn unit_random() -> f64 {
    let bits = RandomState::new().build_hasher().finish();
    let high = u32::try_from(bits >> 32).unwrap_or(0);
    f64::from(high) / f64::from(u32::MAX)
}

/// The location of a redirect that the pipeline follows.
fn redirect_location(head: &Head) -> Option<String> {
    if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
        head.header("location").map(str::to_owned)
    } else {
        None
    }
}

fn header_of<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn strip_credentials(url: &mut Url) {
    let _ = url.set_username("");
    let _ = url.set_password(None);
}

fn require_http(url: &Url) -> Result<(), Error> {
    if matches!(url.scheme(), "http" | "https") {
        Ok(())
    } else {
        Err(Error::InvalidUrl(format!(
            "scheme {} is not http or https",
            url.scheme()
        )))
    }
}

fn merge(into: &mut Vec<String>, more: impl IntoIterator<Item = String>) {
    for warning in more {
        if !into.contains(&warning) {
            into.push(warning);
        }
    }
}

/// URL for logs: scheme, host, port and path. Credentials and query are left
/// out.
fn redact(url: &Url) -> String {
    let mut out = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));
    if let Some(port) = url.port() {
        let _ = write!(out, ":{port}");
    }
    out.push_str(url.path());
    out
}
