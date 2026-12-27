//! Per-host limits: in-flight requests and request spacing.
//!
//! One process-wide registry keyed by scheme, host and port, in memory only
//!. `fetch` and `crawl` share it, so repeated fetches to one host are
//! spaced like crawl requests. Crawl-delay raises the spacing through
//! the caller's `delay` argument; it never lowers it.
//!
//! The spacing is kept between request starts as the server sees them. A
//! request leaves a variable time after it is allowed to (connection setup,
//! browser work), so the delay counts from the latest moment it can have
//! arrived: its response head, or the end of the attempt. Until then no other
//! spaced request to the host starts.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use url::Url;

use crate::config::Config;
use crate::error::Error;
use crate::fetch::Deadline;
use crate::guard::effective_delay;
use crate::guard::pinning::host_key;

#[derive(Default)]
struct HostState {
    in_flight: usize,
    /// Earliest start for the next request to this host.
    next_start: Option<Instant>,
    /// Spaced requests sent and not yet answered.
    unanswered: usize,
}

#[derive(Default)]
struct HostEntry {
    state: Mutex<HostState>,
    /// A slot was freed, or a spaced request left or was answered.
    changed: Notify,
}

type Registry = Mutex<HashMap<String, Arc<HostEntry>>>;

static REGISTRY: OnceLock<Registry> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The host of `url` as every per-host rule spells it: lowercase, without a
/// trailing dot. `None` for a URL without a host.
#[must_use]
pub fn host_name(url: &Url) -> Option<String> {
    url.host_str().map(host_key)
}

/// The registry key for `url`: `scheme://host:port`, with the host spelled as
/// [`host_key`] spells it.
///
/// # Errors
/// [`Error::InvalidUrl`] if the URL has no host or no port.
pub(crate) fn key(url: &Url) -> Result<String, Error> {
    let host = url
        .host_str()
        .map(host_key)
        .ok_or_else(|| Error::InvalidUrl("URL has no host".to_owned()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| Error::InvalidUrl("URL has no port".to_owned()))?;
    Ok(format!("{}://{host}:{port}", url.scheme()))
}

fn entry(key: String) -> Arc<HostEntry> {
    let registry = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    Arc::clone(lock(registry).entry(key).or_default())
}

/// One in-flight request slot for a host. Released on drop.
pub(crate) struct HostSlot {
    entry: Arc<HostEntry>,
}

/// Waits for a free slot for `url`'s host, with at most `concurrency`
/// requests in flight. The limit is the value of the caller's config.
/// Retries of one URL keep this slot. The wait counts against
/// `deadline`, except while a request ahead has no response head yet.
///
/// # Errors
/// [`Error::InvalidUrl`] if the URL has no host or port.
pub(crate) async fn acquire(
    url: &Url,
    concurrency: u16,
    deadline: &Deadline,
) -> Result<HostSlot, Error> {
    let entry = entry(key(url)?);
    let limit = usize::from(concurrency.max(1));
    loop {
        // Registered before the state is read, so no change is missed.
        let mut changed = pin!(entry.changed.notified());
        changed.as_mut().enable();
        let unanswered = {
            let mut state = lock(&entry.state);
            if state.in_flight < limit {
                state.in_flight += 1;
                drop(state);
                return Ok(HostSlot {
                    entry: Arc::clone(&entry),
                });
            }
            state.unanswered > 0
        };
        if unanswered {
            deadline.excluding(changed).await?;
        } else {
            changed.await;
        }
    }
}

/// Hosts nothing may be sent to for now, with a count per host. By host name,
/// as stops are: every scheme and port of the host is held.
static HOLDS: OnceLock<watch::Sender<HashMap<String, usize>>> = OnceLock::new();

fn holds() -> &'static watch::Sender<HashMap<String, usize>> {
    HOLDS.get_or_init(|| watch::Sender::new(HashMap::new()))
}

/// Keeps new requests away from one host until dropped: a response is in, or on
/// its way, that may stop the host. Requests already sent are not affected.
#[must_use = "dropping this lets the host's next request start"]
pub struct HostHold {
    host: String,
}

impl Drop for HostHold {
    fn drop(&mut self) {
        holds().send_modify(|held| {
            if let Some(count) = held.get_mut(&self.host) {
                *count -= 1;
                if *count == 0 {
                    held.remove(&self.host);
                }
            }
        });
    }
}

/// Holds `url`'s host, whether or not it is held already. It never waits.
pub fn hold_host(url: &Url) -> HostHold {
    let host = host_name(url).unwrap_or_default();
    holds().send_modify(|held| *held.entry(host.clone()).or_insert(0) += 1);
    HostHold { host }
}

/// Holds `url`'s host only if nobody does.
fn claim_host(url: &Url) -> Option<HostHold> {
    let host = host_name(url).unwrap_or_default();
    holds()
        .send_if_modified(|held| {
            let free = !held.contains_key(&host);
            if free {
                held.insert(host.clone(), 1);
            }
            free
        })
        .then(|| HostHold { host })
}

/// `true` while `url`'s host is held.
pub(crate) fn held(url: &Url) -> bool {
    host_name(url).is_some_and(|host| holds().borrow().contains_key(&host))
}

/// Waits until `url`'s host is not held. The wait does not count against
/// `deadline`, up to its pause cap.
///
/// # Errors
/// [`Error::Timeout`] when the cap is used up and the deadline passes.
pub(crate) async fn released(url: &Url, deadline: &Deadline) -> Result<(), Error> {
    let host = host_name(url).unwrap_or_default();
    while held(url) {
        let mut changes = holds().subscribe();
        deadline
            .excluding(async {
                // The sender is static, so the wait cannot fail.
                let _ = changes.wait_for(|held| !held.contains_key(&host)).await;
            })
            .await?;
    }
    Ok(())
}

/// Reads the registry only; creates nothing.
fn peek(url: &Url) -> Option<Arc<HostEntry>> {
    let key = key(url).ok()?;
    let registry = REGISTRY.get()?;
    lock(registry).get(&key).cloned()
}

/// `true` if a request to `url`'s host may start at `now`: the host is not
/// held, no spaced request is unanswered, and neither spacing nor Retry-After
/// holds it back.
pub(crate) fn ready(url: &Url, now: Instant) -> bool {
    if held(url) {
        return false;
    }
    peek(url).is_none_or(|entry| {
        let state = lock(&entry.state);
        state.unanswered == 0 && state.next_start.is_none_or(|next| next <= now)
    })
}

/// The earliest start reserved for `url`'s host, if any.
#[cfg(test)]
pub(crate) fn next_start(url: &Url) -> Option<Instant> {
    let entry = peek(url)?;
    let state = lock(&entry.state);
    state.next_start
}

/// Pushes the host's next start to at least `until` (Retry-After). Every
/// later request to the host, queued or new, starts no earlier than that.
pub(crate) fn defer(url: &Url, until: Instant) {
    if let Ok(key) = key(url) {
        let entry = entry(key);
        let mut state = lock(&entry.state);
        state.next_start = Some(state.next_start.map_or(until, |next| next.max(until)));
    }
}

/// The longest a browser navigation waits for its host's turn.
const TURN_WAIT: Duration = Duration::from_secs(120);

/// A spaced request on its way. Dropping it says the request has been
/// answered, or will not be: the host's delay counts from that moment.
#[must_use = "dropping this starts the host's delay"]
pub(crate) struct Sending {
    /// `None` when the request is not spaced.
    held: Option<(Arc<HostEntry>, Duration)>,
}

impl Drop for Sending {
    fn drop(&mut self) {
        if let Some((entry, delay)) = self.held.take() {
            {
                let mut state = lock(&entry.state);
                state.unanswered = state.unanswered.saturating_sub(1);
                let next = Instant::now() + delay;
                state.next_start = Some(state.next_start.map_or(next, |held| held.max(next)));
            }
            entry.changed.notify_waiters();
        }
    }
}

/// One request's turn at a host, for a request made outside this crate (the
/// browser adapter, 4.11 step 3). Until it is dropped it keeps the host's slot
/// and holds the host, since what it learns may stop the host.
pub struct HostTurn {
    // Declared first, so it is dropped before the slot is freed.
    sending: Option<Sending>,
    _hold: HostHold,
    _slot: HostSlot,
}

impl HostTurn {
    /// The request's response head has arrived, so the host's delay counts
    /// from now. Without this call it counts from the drop of the turn.
    pub fn answered(&mut self) {
        self.sending = None;
    }
}

/// Blocks until `url`'s host is not held. For a send outside the registry (the
/// browser's first robots.txt fetch).
///
/// # Errors
/// As [`wait_for_turn`].
pub fn wait_unheld(url: &Url) -> Result<(), Error> {
    crate::runtime::block_on(async {
        let deadline = Deadline::new(TURN_WAIT);
        tokio::time::timeout(TURN_WAIT, released(url, &deadline))
            .await
            .map_err(|_| deadline.expired())?
    })?
}

/// Blocks until `url`'s host is not held, has a free slot and its spacing
/// allows a start, in the same process-wide registry as `fetch` and `crawl`. The spacing is
/// `per_host_delay`, raised to `crawl_delay` when that is longer.
///
/// # Errors
/// [`Error::Timeout`] when no turn comes within two minutes,
/// [`Error::InvalidUrl`] for a URL without host or port, [`Error::Internal`]
/// inside an async context or in a forked child.
pub fn wait_for_turn(
    url: &Url,
    cfg: &Config,
    crawl_delay: Option<Duration>,
) -> Result<HostTurn, Error> {
    let delay = effective_delay(cfg.per_host_delay, crawl_delay);
    crate::runtime::block_on(async {
        let deadline = Deadline::new(TURN_WAIT);
        let slot =
            tokio::time::timeout(TURN_WAIT, acquire(url, cfg.per_host_concurrency, &deadline))
                .await
                .map_err(|_| deadline.expired())??;
        loop {
            released(url, &deadline).await?;
            let sending = slot.space(delay, &deadline).await?;
            // Claimed only now: a waiter on a hold never keeps others waiting
            // for its response.
            if let Some(hold) = claim_host(url) {
                return Ok(HostTurn {
                    sending: Some(sending),
                    _hold: hold,
                    _slot: slot,
                });
            }
        }
    })?
}

impl HostSlot {
    /// Waits until this host's spacing allows the next request start. The
    /// caller sends at once and drops the returned [`Sending`] when the
    /// response head arrives. A zero `delay` does not space, but still honours
    /// a Retry-After deferral. Time spent behind a request that has no
    /// response head yet does not count against `deadline`; spacing and
    /// deferral do (I3).
    ///
    /// # Errors
    /// [`Error::Timeout`], with nothing held, as soon as the start cannot come
    /// before `deadline`.
    pub(crate) async fn space(
        &self,
        delay: Duration,
        deadline: &Deadline,
    ) -> Result<Sending, Error> {
        loop {
            // Registered before the state is read, so no change is missed.
            let mut changed = pin!(self.entry.changed.notified());
            changed.as_mut().enable();
            let until = {
                let mut state = lock(&self.entry.state);
                let now = Instant::now();
                if !delay.is_zero() && state.unanswered > 0 {
                    // The delay still follows that request's response head.
                    if delay > deadline.remaining() {
                        return Err(deadline.expired());
                    }
                    None
                } else {
                    let at = state.next_start.map_or(now, |next| next.max(now));
                    if at > deadline.at() {
                        return Err(deadline.expired());
                    }
                    if at <= now {
                        let held = (!delay.is_zero()).then(|| {
                            state.unanswered += 1;
                            (Arc::clone(&self.entry), delay)
                        });
                        drop(state);
                        // Slot waiters behind this request stop their clocks.
                        if held.is_some() {
                            self.entry.changed.notify_waiters();
                        }
                        return Ok(Sending { held });
                    }
                    Some(at)
                }
            };
            match until {
                Some(at) => tokio::time::sleep_until(at).await,
                None => deadline.excluding(changed).await?,
            }
        }
    }
}

impl Drop for HostSlot {
    fn drop(&mut self) {
        {
            let mut state = lock(&self.entry.state);
            state.in_flight = state.in_flight.saturating_sub(1);
        }
        self.entry.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use url::Url;

    use super::acquire;
    use crate::fetch::Deadline;
    use crate::runtime::block_on;

    #[test]
    fn concurrency_limit_blocks_second_slot_until_release() {
        let url = Url::parse("http://limit-test.invalid:8080/").unwrap();
        let outcome = block_on(async {
            let first = acquire(&url, 1, &Deadline::new(Duration::from_secs(10)))
                .await
                .unwrap();
            let blocked = tokio::time::timeout(
                Duration::from_millis(100),
                acquire(&url, 1, &Deadline::new(Duration::from_secs(10))),
            )
            .await;
            drop(first);
            let second = tokio::time::timeout(
                Duration::from_secs(5),
                acquire(&url, 1, &Deadline::new(Duration::from_secs(10))),
            )
            .await;
            (blocked.is_err(), second.is_ok())
        })
        .unwrap();
        assert_eq!(outcome, (true, true));
    }

    #[test]
    fn space_waits_out_the_previous_start() {
        let url = Url::parse("http://spacing-test.invalid:8081/").unwrap();
        let elapsed = block_on(async {
            let slot = acquire(&url, 2, &Deadline::new(Duration::from_secs(10)))
                .await
                .unwrap();
            let started = tokio::time::Instant::now();
            let deadline = Deadline::new(Duration::from_secs(10));
            drop(
                slot.space(Duration::from_millis(150), &deadline)
                    .await
                    .unwrap(),
            );
            drop(
                slot.space(Duration::from_millis(150), &deadline)
                    .await
                    .unwrap(),
            );
            started.elapsed()
        })
        .unwrap();
        assert!(elapsed >= Duration::from_millis(150), "elapsed {elapsed:?}");
    }
}

#[cfg(test)]
mod deadline_tests {
    use std::time::Duration;

    use url::Url;

    use super::acquire;
    use crate::fetch::Deadline;
    use crate::runtime::block_on;

    #[test]
    fn nothing_reserved_past_deadline() {
        let url = Url::parse("http://reserve-test.invalid:8082/").unwrap();
        let (refused, later) = block_on(async {
            let slot = acquire(&url, 2, &Deadline::new(Duration::from_secs(10)))
                .await
                .unwrap();
            // First start is immediate and reserves 400 ms ahead.
            drop(
                slot.space(
                    Duration::from_millis(400),
                    &Deadline::new(Duration::from_secs(10)),
                )
                .await
                .unwrap(),
            );
            // Next start would be at +400 ms, past a 300 ms deadline: refused.
            let refused = slot
                .space(
                    Duration::from_secs(10),
                    &Deadline::new(Duration::from_millis(300)),
                )
                .await;
            // If the refusal had reserved +10 s, this would be refused too.
            let started = tokio::time::Instant::now();
            let later = slot
                .space(
                    Duration::from_secs(1),
                    &Deadline::new(Duration::from_secs(2)),
                )
                .await;
            (refused.is_err(), (later.is_ok(), started.elapsed()))
        })
        .unwrap();
        assert!(refused, "a start past the deadline must be refused");
        assert!(later.0, "the refused call must not reserve time");
        assert!(later.1 < Duration::from_secs(1), "waited {:?}", later.1);
    }
}

#[cfg(test)]
mod turn_tests {
    use std::time::{Duration, Instant};

    use url::Url;

    use super::wait_for_turn;
    use crate::config::Config;

    #[test]
    fn turns_are_spaced_by_the_longer_delay() {
        let url = Url::parse("http://turn-test.invalid:8085/").unwrap();
        let cfg = Config::builder()
            .per_host_delay(Duration::from_millis(50))
            .build()
            .unwrap();
        let started = Instant::now();
        drop(wait_for_turn(&url, &cfg, Some(Duration::from_millis(250))).unwrap());
        drop(wait_for_turn(&url, &cfg, None).unwrap());
        assert!(started.elapsed() >= Duration::from_millis(230));
    }
}

#[cfg(test)]
mod defer_tests {
    use std::time::Duration;

    use tokio::time::Instant;
    use url::Url;

    use super::{acquire, defer};
    use crate::fetch::Deadline;
    use crate::runtime::block_on;

    #[test]
    fn defer_holds_host_when_spacing_is_zero() {
        let url = Url::parse("http://defer-zero.invalid:8084/").unwrap();
        let waited = block_on(async {
            defer(&url, Instant::now() + Duration::from_millis(300));
            let slot = acquire(&url, 2, &Deadline::new(Duration::from_secs(10)))
                .await
                .unwrap();
            let started = Instant::now();
            drop(
                slot.space(Duration::ZERO, &Deadline::new(Duration::from_secs(10)))
                    .await
                    .unwrap(),
            );
            started.elapsed()
        })
        .unwrap();
        assert!(
            waited >= Duration::from_millis(250),
            "waited only {waited:?} with zero spacing"
        );
    }

    #[test]
    fn retry_after_delays_whole_host() {
        let url = Url::parse("http://defer-test.invalid:8083/").unwrap();
        let waited = block_on(async {
            defer(&url, Instant::now() + Duration::from_millis(300));
            let slot = acquire(&url, 2, &Deadline::new(Duration::from_secs(10)))
                .await
                .unwrap();
            let started = Instant::now();
            drop(
                slot.space(
                    Duration::from_millis(1),
                    &Deadline::new(Duration::from_secs(10)),
                )
                .await
                .unwrap(),
            );
            started.elapsed()
        })
        .unwrap();
        assert!(
            waited >= Duration::from_millis(250),
            "waited only {waited:?}"
        );
    }
}

#[cfg(test)]
mod unanswered_tests {
    use std::time::Duration;

    use url::Url;

    use super::{acquire, ready};
    use crate::error::Error;
    use crate::fetch::Deadline;
    use crate::runtime::block_on;

    #[test]
    fn unanswered_request_refuses_a_start_that_cannot_fit() {
        let url = Url::parse("http://unanswered.invalid:8086/").unwrap();
        let (held, refused, waited) = block_on(async {
            let slot = acquire(&url, 2, &Deadline::new(Duration::from_secs(10)))
                .await
                .unwrap();
            let deadline = Deadline::new(Duration::from_secs(10));
            let sending = slot.space(Duration::from_secs(1), &deadline).await.unwrap();
            let held = !ready(&url, tokio::time::Instant::now() + Duration::from_secs(60));
            let started = tokio::time::Instant::now();
            // The 1 s delay after the answer cannot fit in 800 ms.
            let refused = slot
                .space(
                    Duration::from_secs(1),
                    &Deadline::new(Duration::from_millis(800)),
                )
                .await
                .is_err();
            drop(sending);
            (held, refused, started.elapsed())
        })
        .unwrap();
        assert!(held && refused);
        assert!(waited < Duration::from_millis(600), "waited {waited:?}");
    }

    #[test]
    fn a_request_never_answered_does_not_hold_others_for_ever() {
        for concurrency in [1, 2] {
            let url = Url::parse(&format!("http://wedged{concurrency}.invalid:8087/")).unwrap();
            let delay = Duration::from_millis(10);
            let waited = block_on(async {
                let slot = acquire(&url, concurrency, &Deadline::new(Duration::from_secs(1)))
                    .await
                    .unwrap();
                let _sending = slot
                    .space(delay, &Deadline::new(Duration::from_secs(1)))
                    .await
                    .unwrap();
                let deadline = Deadline::new(Duration::from_millis(200))
                    .with_pause_cap(Duration::from_millis(300));
                let started = tokio::time::Instant::now();
                let next = async {
                    let other = acquire(&url, concurrency, &deadline).await?;
                    other.space(delay, &deadline).await.map(drop)
                };
                let ended = tokio::time::timeout(Duration::from_secs(5), next).await;
                assert!(
                    matches!(ended, Ok(Err(Error::Timeout(_)))),
                    "concurrency {concurrency} did not time out"
                );
                started.elapsed()
            })
            .unwrap();
            assert!(waited >= Duration::from_millis(500), "waited {waited:?}");
        }
    }
}

#[cfg(test)]
mod hold_tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use url::Url;

    use super::{hold_host, ready, wait_for_turn};
    use crate::config::Config;

    fn cfg() -> Config {
        Config::builder()
            .per_host_delay(Duration::ZERO)
            .per_host_concurrency(2)
            .build()
            .unwrap()
    }

    fn url(raw: &str) -> Url {
        Url::parse(raw).unwrap()
    }

    #[test]
    fn a_turn_holds_its_host_until_dropped() {
        let first = url("http://held-turn.invalid:8088/");
        let other_port = url("https://held-turn.invalid/");
        let turn = wait_for_turn(&first, &cfg(), None).unwrap();
        assert!(!ready(&first, tokio::time::Instant::now()));
        assert!(!ready(&other_port, tokio::time::Instant::now()));
        let (done, seen) = mpsc::channel();
        let second = std::thread::spawn(move || {
            drop(wait_for_turn(&first, &cfg(), None).unwrap());
            done.send(()).unwrap();
        });
        assert!(seen.recv_timeout(Duration::from_millis(200)).is_err());
        drop(turn);
        seen.recv_timeout(Duration::from_secs(5)).unwrap();
        second.join().unwrap();
        assert!(ready(&other_port, tokio::time::Instant::now()));
    }

    #[test]
    fn holds_are_counted_and_answered_does_not_release_a_turn() {
        let target = url("http://held-count.invalid:8089/");
        let mut turn = wait_for_turn(&target, &cfg(), None).unwrap();
        let extra = hold_host(&target);
        turn.answered();
        assert!(!ready(&target, tokio::time::Instant::now()));
        drop(turn);
        assert!(!ready(&target, tokio::time::Instant::now()));
        drop(extra);
        assert!(ready(&target, tokio::time::Instant::now()));
    }
}
