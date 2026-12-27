//! Per-host limits (PLAN 4.21): in-flight requests and request spacing.
//!
//! One process-wide registry keyed by scheme, host and port, in memory only
//! (G70). `fetch` and `crawl` share it, so repeated fetches to one host are
//! spaced like crawl requests. Crawl-delay (4.8.1) raises the spacing through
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

use tokio::sync::Notify;
use tokio::time::Instant;
use url::Url;

use crate::config::Config;
use crate::error::Error;
use crate::guard::effective_delay;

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
    freed: Notify,
    answered: Notify,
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
        // Registered before the state is read, so no release is missed.
        let mut freed = pin!(entry.freed.notified());
        freed.as_mut().enable();
        {
            let mut state = lock(&entry.state);
            if state.in_flight < limit {
                state.in_flight += 1;
                drop(state);
                return Ok(HostSlot {
                    entry: Arc::clone(&entry),
                });
            }
        }
        freed.await;
    }
}

/// Reads the registry only; creates nothing.
fn peek(url: &Url) -> Option<Arc<HostEntry>> {
    let key = key(url).ok()?;
    let registry = REGISTRY.get()?;
    lock(registry).get(&key).cloned()
}

/// `true` if a request to `url`'s host may start at `now`: no spaced request is
/// unanswered, and neither spacing nor Retry-After holds the host.
pub(crate) fn ready(url: &Url, now: Instant) -> bool {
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
            entry.answered.notify_waiters();
        }
    }
}

/// One request's turn at a host, for a request made outside this crate (the
/// browser adapter, 4.11 step 3). It holds the host's slot until dropped.
pub struct HostTurn {
    // Declared first, so it is dropped before the slot is freed.
    sending: Option<Sending>,
    _slot: HostSlot,
}

impl HostTurn {
    /// The request's response head has arrived, so the host's delay counts
    /// from now. Without this call it counts from the drop of the turn.
    pub fn answered(&mut self) {
        self.sending = None;
    }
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
        let turn = async {
            let slot = acquire(url, cfg.per_host_concurrency).await?;
            let sending = slot.space(delay).await;
            Ok(HostTurn {
                sending: Some(sending),
                _slot: slot,
            })
        };
        tokio::time::timeout(TURN_WAIT, turn)
            .await
            .map_err(|_| Error::Timeout(TURN_WAIT))?
    })?
}

impl HostSlot {
    /// Waits until this host's spacing allows the next request start. The
    /// caller sends at once and drops the returned [`Sending`] when the
    /// response head arrives. A zero `delay` does not space, but still honours
    /// a Retry-After deferral (4.22). The wait ends when the unanswered request
    /// ahead reaches its own timeout at the latest.
    pub(crate) async fn space(&self, delay: Duration) -> Sending {
        loop {
            // Registered before the state is read, so no answer is missed.
            let mut answered = pin!(self.entry.answered.notified());
            answered.as_mut().enable();
            let until = {
                let mut state = lock(&self.entry.state);
                let now = Instant::now();
                if !delay.is_zero() && state.unanswered > 0 {
                    None
                } else if let Some(next) = state.next_start.filter(|next| *next > now) {
                    Some(next)
                } else {
                    let held = (!delay.is_zero()).then(|| {
                        state.unanswered += 1;
                        (Arc::clone(&self.entry), delay)
                    });
                    return Sending { held };
                }
            };
            match until {
                Some(at) => tokio::time::sleep_until(at).await,
                None => answered.await,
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
        self.entry.freed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use url::Url;

    use super::acquire;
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
    fn space_waits_out_the_previous_start() {
        let url = Url::parse("http://spacing-test.invalid:8081/").unwrap();
        let elapsed = block_on(async {
            let slot = acquire(&url, 2).await.unwrap();
            let started = tokio::time::Instant::now();
            drop(slot.space(Duration::from_millis(150)).await);
            drop(slot.space(Duration::from_millis(150)).await);
            started.elapsed()
        })
        .unwrap();
        assert!(elapsed >= Duration::from_millis(150), "elapsed {elapsed:?}");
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
    use crate::runtime::block_on;

    #[test]
    fn defer_holds_host_when_spacing_is_zero() {
        let url = Url::parse("http://defer-zero.invalid:8084/").unwrap();
        let waited = block_on(async {
            defer(&url, Instant::now() + Duration::from_millis(300));
            let slot = acquire(&url, 2).await.unwrap();
            let started = Instant::now();
            drop(slot.space(Duration::ZERO).await);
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
            drop(slot.space(Duration::from_millis(1)).await);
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
    use crate::runtime::block_on;

    #[test]
    fn unanswered_request_holds_the_next_until_answered() {
        let url = Url::parse("http://unanswered.invalid:8086/").unwrap();
        let delay = Duration::from_millis(200);
        let (held, early, waited) = block_on(async {
            let slot = acquire(&url, 2).await.unwrap();
            let sending = slot.space(delay).await;
            let held = !ready(&url, tokio::time::Instant::now() + Duration::from_secs(60));
            let early = tokio::time::timeout(Duration::from_millis(400), slot.space(delay))
                .await
                .is_ok();
            let answered = tokio::time::Instant::now();
            drop(sending);
            drop(slot.space(delay).await);
            (held, early, answered.elapsed())
        })
        .unwrap();
        assert!(held && !early);
        assert!(waited >= delay, "waited {waited:?}");
    }
}
