//! Per-host limits (PLAN 4.21): in-flight requests and request spacing.
//!
//! One process-wide registry keyed by scheme, host and port, in memory only
//! (G70). `fetch` and `crawl` share it, so repeated fetches to one host are
//! spaced like crawl requests. Crawl-delay (4.8.1) raises the spacing through
//! the caller's `delay` argument; it never lowers it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;
use url::Url;

use crate::config::Config;
use crate::error::Error;
use crate::fetch::Deadline;
use crate::guard::effective_delay;

#[derive(Default)]
struct HostState {
    in_flight: usize,
    /// Earliest start for the next request to this host.
    next_start: Option<Instant>,
}

#[derive(Default)]
struct HostEntry {
    state: Mutex<HostState>,
    freed: Notify,
}

type Registry = Mutex<HashMap<String, Arc<HostEntry>>>;

static REGISTRY: OnceLock<Registry> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The registry key for `url`: `scheme://host:port`.
///
/// # Errors
/// [`Error::InvalidUrl`] if the URL has no host or no port.
pub(crate) fn key(url: &Url) -> Result<String, Error> {
    let host = url
        .host_str()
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
/// requests in flight (4.21). The limit is the value of the caller's config.
/// Retries of one URL keep this slot (4.22).
///
/// # Errors
/// [`Error::InvalidUrl`] if the URL has no host or port.
pub(crate) async fn acquire(url: &Url, concurrency: u16) -> Result<HostSlot, Error> {
    let entry = entry(key(url)?);
    let limit = usize::from(concurrency.max(1));
    loop {
        {
            let mut state = lock(&entry.state);
            if state.in_flight < limit {
                state.in_flight += 1;
                drop(state);
                return Ok(HostSlot { entry });
            }
        }
        entry.freed.notified().await;
    }
}

/// The earliest time the next request to `url`'s host may start, or `None`
/// when nothing is reserved for it. Reads the registry only; creates nothing.
pub(crate) fn next_start(url: &Url) -> Option<Instant> {
    let key = key(url).ok()?;
    let registry = REGISTRY.get()?;
    let entry = lock(registry).get(&key).cloned()?;
    let state = lock(&entry.state);
    state.next_start
}

/// Pushes the host's next start to at least `until` (Retry-After, 4.22). Every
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

/// One request's turn at a host, for a request made outside this crate (the
/// browser adapter, 4.11 step 3). It holds the host's slot until dropped.
pub struct HostTurn {
    _slot: HostSlot,
}

/// Blocks until `url`'s host has a free slot and its spacing allows a start,
/// in the same process-wide registry as `fetch` and `crawl`. The spacing is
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
        let slot = tokio::time::timeout(TURN_WAIT, acquire(url, cfg.per_host_concurrency))
            .await
            .map_err(|_| deadline.expired())??;
        slot.space(delay, deadline).await?;
        Ok(HostTurn { _slot: slot })
    })?
}

impl HostSlot {
    /// Waits until this host's spacing allows the next request start. Starts
    /// are reserved in order, `delay` apart, so concurrent callers queue.
    ///
    /// # Errors
    /// [`Error::Timeout`] without waiting or reserving when the start would
    /// fall after `deadline` (I3).
    pub(crate) async fn space(&self, delay: Duration, deadline: Deadline) -> Result<(), Error> {
        // Honours `next_start` even when `delay` is zero, so a Retry-After
        // deferral (4.22) holds the host; only a nonzero delay reserves a start.
        let at = {
            let mut state = lock(&self.entry.state);
            let now = Instant::now();
            let at = state.next_start.map_or(now, |next| next.max(now));
            if at > deadline.at() {
                return Err(deadline.expired());
            }
            if !delay.is_zero() {
                state.next_start = Some(at + delay);
            }
            at
        };
        tokio::time::sleep_until(at).await;
        Ok(())
    }
}

impl Drop for HostSlot {
    fn drop(&mut self) {
        {
            let mut state = lock(&self.entry.state);
            state.in_flight = state.in_flight.saturating_sub(1);
        }
        self.entry.freed.notify_one();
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
            let first = acquire(&url, 1).await.unwrap();
            let blocked = tokio::time::timeout(Duration::from_millis(100), acquire(&url, 1)).await;
            drop(first);
            let second = tokio::time::timeout(Duration::from_secs(5), acquire(&url, 1)).await;
            (blocked.is_err(), second.is_ok())
        })
        .unwrap();
        assert_eq!(outcome, (true, true));
    }

    #[test]
    fn space_reserves_start_times_in_order() {
        let url = Url::parse("http://spacing-test.invalid:8081/").unwrap();
        let elapsed = block_on(async {
            let slot = acquire(&url, 2).await.unwrap();
            let started = tokio::time::Instant::now();
            let deadline = Deadline::new(Duration::from_secs(10));
            slot.space(Duration::from_millis(150), deadline)
                .await
                .unwrap();
            slot.space(Duration::from_millis(150), deadline)
                .await
                .unwrap();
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
            let slot = acquire(&url, 2).await.unwrap();
            // First start is immediate and reserves 400 ms ahead.
            slot.space(
                Duration::from_millis(400),
                Deadline::new(Duration::from_secs(10)),
            )
            .await
            .unwrap();
            // Next start would be at +400 ms, past a 300 ms deadline: refused.
            let refused = slot
                .space(
                    Duration::from_secs(10),
                    Deadline::new(Duration::from_millis(300)),
                )
                .await;
            // If the refusal had reserved +10 s, this would be refused too.
            let started = tokio::time::Instant::now();
            let later = slot
                .space(
                    Duration::from_secs(1),
                    Deadline::new(Duration::from_secs(2)),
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
            let slot = acquire(&url, 2).await.unwrap();
            let started = Instant::now();
            slot.space(Duration::ZERO, Deadline::new(Duration::from_secs(10)))
                .await
                .unwrap();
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
            let slot = acquire(&url, 2).await.unwrap();
            let started = Instant::now();
            slot.space(
                Duration::from_millis(1),
                Deadline::new(Duration::from_secs(10)),
            )
            .await
            .unwrap();
            started.elapsed()
        })
        .unwrap();
        assert!(
            waited >= Duration::from_millis(250),
            "waited only {waited:?}"
        );
    }
}
