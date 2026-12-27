//! Request guard (steps 3 4).
//!
//! [`RunGuard`] holds the run's config, resolver, transport, and robots cache.
//! Call [`RunGuard::check`] immediately before each request: it validates the
//! host, consults robots, and writes the pin for the host.

mod cookies;
pub(crate) mod pinning;
mod rfc9309;
mod robots;
mod ssrf;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::OnceCell;
use url::{Host, Url};

use crate::config::{Config, RobotsMode, SsrfMode};
use crate::error::Error;
use crate::fetch::Deadline;
use crate::limits::{self, Wait};
use crate::resolver::{Resolver, SystemResolver};
use crate::runtime;
use crate::types::StopReason;

use pinning::{ReqwestTransport, Transport};

/// Warning on every result when an HTTP or HTTPS proxy is set and the guard is
/// on: the proxy connects, so the address cannot be pinned.
pub const PROXY_PINNING_WARNING: &str = "ssrf pinning unavailable with proxy";

/// Result of guarding one URL. Warnings come with the decision, not as errors.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decision {
    /// `Some` when the request must not be sent.
    pub stop: Option<StopReason>,
    /// Policy warnings and robots warnings that apply to this URL's host.
    pub warnings: Vec<String>,
    /// The host's Crawl-delay, capped at 60 s. `None` if none applies.
    pub crawl_delay: Option<Duration>,
}

/// The delay between requests to a host: the configured per-host delay, raised
/// to the host's Crawl-delay when that is longer. Never lower.
#[must_use]
pub fn effective_delay(per_host_delay: Duration, crawl_delay: Option<Duration>) -> Duration {
    crawl_delay.map_or(per_host_delay, |c| c.max(per_host_delay))
}

/// SSRF and robots check for one URL, with the system
/// resolver and the reqwest transport.
///
/// robots.txt requests take the host's slot and spacing in the process-wide
/// per-host registry, and the whole call ends within `total_timeout`, spacing
/// waits aside (at most 120 s of them). A host that a `Retry-After` holds past
/// that is `Some(StopReason::RateLimited)`, with nothing sent.
///
/// This is blocking. It builds a client and a fresh robots cache per call, so
/// the robots file is fetched on each call; use [`RunGuard`] for many URLs.
/// It never panics: called inside a Tokio runtime it returns
/// [`Error::Internal`] instead of blocking there.
///
/// robots.txt that cannot be reached is not an error: after the retry it
/// disallows the host, so the result is `Some(StopReason::RobotsDisallowed)`.
///
/// # Errors
/// [`Error::Network`] when the host does not resolve, [`Error::Timeout`] when
/// DNS takes longer than `connect_timeout`, [`Error::InvalidUrl`] for a
/// non-http(s) URL, [`Error::Internal`] when called inside an async context.
pub fn check_request(url: &Url, cfg: &Config) -> Result<Option<StopReason>, Error> {
    let guard = RunGuard::with_reqwest(cfg.clone())?;
    run_check(&guard, url)
}

/// [`check_request`] with an injected resolver and transport (tests).
#[cfg(test)]
pub(crate) fn check_request_with(
    url: &Url,
    cfg: &Config,
    resolver: Arc<dyn Resolver>,
    transport: Arc<dyn Transport>,
) -> Result<Option<StopReason>, Error> {
    let guard = RunGuard::new(cfg.clone(), resolver, transport);
    run_check(&guard, url)
}

fn require_http(url: &Url) -> Result<(), Error> {
    if matches!(url.scheme(), "http" | "https") {
        return Ok(());
    }
    Err(Error::InvalidUrl(format!(
        "scheme {} is not http or https",
        url.scheme()
    )))
}

fn run_check(guard: &RunGuard, url: &Url) -> Result<Option<StopReason>, Error> {
    let (decision, _) = runtime::block_on(guard.check_with_addresses(url))??;
    Ok(decision.stop)
}

/// How a check's robots requests share the host with other requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    /// The caller holds the host's slot or turn, so nothing here waits for one.
    /// A deferred host is refused.
    InTurn,
    /// Nothing is held: each robots request takes the host's slot and spacing,
    /// and waits for holds and for a deferral that ends in time.
    Queued,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Outcome of the SSRF check for one URL.
pub(crate) enum Admission {
    Refused(IpAddr),
    /// Validated addresses. Empty when `ssrf = allow` (nothing was checked).
    Passed(Vec<IpAddr>),
}

/// Guard state for one run (one `fetch` call or one `crawl`).
pub struct RunGuard {
    pub(crate) cfg: Config,
    pub(crate) resolver: Arc<dyn Resolver>,
    pub(crate) transport: Arc<dyn Transport>,
    hosts: Mutex<HashMap<String, Arc<OnceCell<Arc<robots::HostRules>>>>>,
    pub(crate) retry_delay: Duration,
}

impl RunGuard {
    /// A guard with injected resolver and transport. Tests use this to avoid
    /// the network.
    #[must_use]
    pub(crate) fn new(
        cfg: Config,
        resolver: Arc<dyn Resolver>,
        transport: Arc<dyn Transport>,
    ) -> Self {
        Self {
            cfg,
            resolver,
            transport,
            hosts: Mutex::new(HashMap::new()),
            retry_delay: robots::ROBOTS_RETRY_DELAY,
        }
    }

    /// Production guard: system DNS and the reqwest transport.
    ///
    /// # Errors
    /// Errors from [`ReqwestTransport::new`].
    pub fn with_reqwest(cfg: Config) -> Result<Self, Error> {
        let transport = ReqwestTransport::new(&cfg)?;
        Ok(Self::new(
            cfg,
            Arc::new(SystemResolver),
            Arc::new(transport),
        ))
    }

    /// Sets the wait before the robots retry. Tests use zero.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_retry_delay(mut self, delay: Duration) -> Self {
        self.retry_delay = delay;
        self
    }

    /// Guards one URL right before it is sent. Steps: policy warnings, SSRF
    /// check, robots, then the pin for the host. A robots request takes its
    /// host's slot and spacing and waits for holds, so the caller must hold no
    /// slot, turn or hold of the host.
    ///
    /// Needs a Tokio runtime with time and blocking-pool support (the
    /// `runtime` module provides one).
    ///
    /// # Errors
    /// [`Error::InvalidUrl`] for a non-http(s) URL, [`Error::Network`] when the
    /// host does not resolve, [`Error::Timeout`] when the check runs past
    /// `total_timeout` or DNS past `connect_timeout`, and
    /// [`Error::SpacingLimit`].
    pub async fn check(&self, url: &Url) -> Result<Decision, Error> {
        Ok(self.check_with_addresses(url).await?.0)
    }

    /// [`check`](Self::check) for a caller that opens its own connection (the
    /// browser adapter's proxy): also returns the validated addresses, which
    /// the caller must connect to. The list is empty when the URL is refused,
    /// and when `ssrf = allow` (nothing was resolved).
    ///
    /// # Errors
    /// As [`check`](Self::check).
    pub async fn check_with_addresses(&self, url: &Url) -> Result<(Decision, Vec<IpAddr>), Error> {
        let deadline = Deadline::new(self.cfg.total_timeout);
        deadline
            .bound(self.check_as(url, &deadline, Access::Queued))
            .await?
    }

    /// [`check_with_addresses`](Self::check_with_addresses) for the browser
    /// adapter while a render holds the host's turn: nothing waits, and a
    /// deferred host is refused. Not for any other caller.
    ///
    /// # Errors
    /// As [`check`](Self::check).
    #[doc(hidden)]
    pub async fn check_while_holding(&self, url: &Url) -> Result<(Decision, Vec<IpAddr>), Error> {
        let deadline = Deadline::new(self.cfg.total_timeout);
        deadline.bound(self.check_in_turn(url, &deadline)).await?
    }

    pub(crate) async fn check_in_turn(
        &self,
        url: &Url,
        deadline: &Deadline,
    ) -> Result<(Decision, Vec<IpAddr>), Error> {
        self.check_as(url, deadline, Access::InTurn).await
    }

    async fn check_as(
        &self,
        url: &Url,
        deadline: &Deadline,
        access: Access,
    ) -> Result<(Decision, Vec<IpAddr>), Error> {
        require_http(url)?;
        let mut warnings = self.cfg.policy_warnings();
        // 4.9.4: every result carries this, including SSRF refusals.
        if self.cfg.ssrf == SsrfMode::Block && !pinning::proxy_pins(&self.cfg) {
            warnings.push(PROXY_PINNING_WARNING.to_owned());
        }
        let addrs = match self.admit(url).await? {
            Admission::Refused(addr) => {
                let refused = Decision {
                    stop: Some(StopReason::SsrfBlocked {
                        address: addr.to_string(),
                    }),
                    warnings,
                    crawl_delay: None,
                };
                return Ok((refused, Vec::new()));
            }
            Admission::Passed(addrs) => addrs,
        };
        let mut crawl_delay = None;
        if self.cfg.robots == RobotsMode::Respect {
            let rules = match self.robots_for(url, deadline, access).await {
                Ok(rules) => rules,
                Err(Wait::Failed(error)) => return Err(error),
                Err(Wait::Deferred(left)) => {
                    warnings.push(limits::DEFERRED_WARNING.to_owned());
                    let refused = Decision {
                        stop: Some(limits::rate_limited(left)),
                        warnings,
                        crawl_delay: None,
                    };
                    return Ok((refused, Vec::new()));
                }
            };
            warnings.extend(rules.warnings.iter().cloned());
            crawl_delay = rules.crawl_delay;
            let token = robots::agent_token(&self.cfg.user_agent);
            if let Some(stop) = rules.stop_for(url, &token) {
                let refused = Decision {
                    stop: Some(stop),
                    warnings,
                    crawl_delay,
                };
                return Ok((refused, Vec::new()));
            }
        }
        // Written last, so the pin is as fresh as possible before the send.
        self.pin_for(url, &addrs);
        let passed = Decision {
            stop: None,
            warnings,
            crawl_delay,
        };
        Ok((passed, addrs))
    }

    /// The SSRF check alone, without robots: for a connection whose
    /// path is not visible (a TLS tunnel). The robots check for the URLs sent
    /// through it is the caller's job.
    ///
    /// # Errors
    /// As [`check`](Self::check).
    pub async fn check_address(&self, url: &Url) -> Result<(Decision, Vec<IpAddr>), Error> {
        require_http(url)?;
        let mut decision = Decision {
            warnings: self.cfg.policy_warnings(),
            ..Decision::default()
        };
        Ok(match self.admit(url).await? {
            Admission::Refused(addr) => {
                decision.stop = Some(StopReason::SsrfBlocked {
                    address: addr.to_string(),
                });
                (decision, Vec::new())
            }
            Admission::Passed(addrs) => (decision, addrs),
        })
    }

    /// SSRF check. With `ssrf = allow` nothing is resolved. The lookup
    /// runs on the blocking pool and is bounded by `connect_timeout`.
    pub(crate) async fn admit(&self, url: &Url) -> Result<Admission, Error> {
        if self.cfg.ssrf == SsrfMode::Allow {
            return Ok(Admission::Passed(Vec::new()));
        }
        let verdict = if matches!(url.host(), Some(Host::Domain(_)))
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let resolver = Arc::clone(&self.resolver);
            let target = url.clone();
            let task =
                tokio::task::spawn_blocking(move || ssrf::validate(&target, resolver.as_ref()));
            match tokio::time::timeout(self.cfg.connect_timeout, task).await {
                Ok(Ok(result)) => result?,
                Ok(Err(e)) => return Err(Error::Internal(format!("dns task failed: {e}"))),
                Err(_) => return Err(Error::Timeout(self.cfg.connect_timeout)),
            }
        } else {
            // No runtime to bound the lookup with; the caller accepts blocking here.
            ssrf::validate(url, self.resolver.as_ref())?
        };
        Ok(match verdict {
            ssrf::Verdict::Refused(addr) => Admission::Refused(addr),
            ssrf::Verdict::Allowed(addrs) => Admission::Passed(addrs),
        })
    }

    /// Writes the pin for a domain host. Skipped for IP literals, with
    /// no addresses (`ssrf = allow`), and with an HTTP or HTTPS proxy.
    pub(crate) fn pin_for(&self, url: &Url, addrs: &[IpAddr]) {
        if addrs.is_empty() || !pinning::proxy_pins(&self.cfg) {
            return;
        }
        if let Some(Host::Domain(host)) = url.host() {
            self.transport.pin(host.trim_end_matches('.'), addrs);
        }
    }

    /// Rules for the origin of `url`, fetched once per run and shared by
    /// concurrent callers.
    async fn robots_for(
        &self,
        url: &Url,
        deadline: &Deadline,
        access: Access,
    ) -> Result<Arc<robots::HostRules>, Wait> {
        let robots_url = robots::robots_url(url);
        let cell = {
            let mut hosts = lock(&self.hosts);
            Arc::clone(
                hosts
                    .entry(robots_url.as_str().to_owned())
                    .or_insert_with(|| Arc::new(OnceCell::new())),
            )
        };
        // A deferral is not an answer about the rules: nothing is kept for it.
        let rules = cell
            .get_or_try_init(|| async {
                let rules = self
                    .fetch_rules(robots_url.clone(), deadline, access)
                    .await?;
                Ok::<_, Wait>(Arc::new(rules))
            })
            .await?;
        Ok(Arc::clone(rules))
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use url::Url;

    use super::{PROXY_PINNING_WARNING, RunGuard, check_request_with, effective_delay};
    use crate::config::{Config, RobotsMode, SsrfMode};
    use crate::error::Error;
    use crate::guard::pinning::Transport;
    use crate::resolver::Resolver;
    use crate::runtime::block_on;
    use crate::test_support::{FakeTransport, MapResolver, SlowResolver};
    use crate::types::StopReason;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn resolver() -> Arc<MapResolver> {
        Arc::new(
            MapResolver::default()
                .with("example.test", &["93.184.216.34"])
                .with("other.test", &["93.184.216.35"]),
        )
    }

    fn guard(cfg: Config, t: &Arc<FakeTransport>, r: &Arc<MapResolver>) -> RunGuard {
        RunGuard::new(
            cfg,
            Arc::clone(r) as Arc<dyn Resolver>,
            Arc::clone(t) as Arc<dyn Transport>,
        )
        .with_retry_delay(Duration::ZERO)
    }

    fn check(g: &RunGuard, url: &str) -> super::Decision {
        block_on(g.check(&Url::parse(url).unwrap()))
            .unwrap()
            .unwrap()
    }

    fn proxy(s: &str) -> Config {
        Config::builder()
            .proxy(Some(Url::parse(s).unwrap()))
            .build()
            .unwrap()
    }

    #[test]
    fn check_request_allow_skips_resolution() {
        let r = Arc::new(MapResolver::default());
        let t = Arc::new(FakeTransport::default());
        let cfg = Config::builder()
            .ssrf(SsrfMode::Allow)
            .robots(RobotsMode::Ignore)
            .build()
            .unwrap();
        let url = Url::parse("http://internal.test/").unwrap();
        assert_eq!(
            check_request_with(
                &url,
                &cfg,
                Arc::clone(&r) as Arc<dyn Resolver>,
                Arc::clone(&t) as Arc<dyn Transport>
            )
            .unwrap(),
            None
        );
        assert_eq!(r.calls(), 0);
    }

    #[test]
    fn check_request_block_refuses_private_host() {
        let r: Arc<dyn Resolver> =
            Arc::new(MapResolver::default().with("internal.test", &["10.0.0.5"]));
        let t: Arc<dyn Transport> = Arc::new(FakeTransport::default());
        let url = Url::parse("http://internal.test/").unwrap();
        let stop = check_request_with(&url, &Config::default(), r, t).unwrap();
        assert_eq!(
            stop,
            Some(StopReason::SsrfBlocked {
                address: "10.0.0.5".to_owned()
            })
        );
    }

    #[test]
    fn check_request_includes_robots() {
        let r: Arc<dyn Resolver> =
            Arc::new(MapResolver::default().with("example.test", &["93.184.216.34"]));
        let t = Arc::new(FakeTransport::default());
        t.reply(
            "https://example.test/robots.txt",
            200,
            &[],
            b"User-agent: *\nDisallow: /x\n",
        );
        let url = Url::parse("https://example.test/x").unwrap();
        let stop = check_request_with(
            &url,
            &Config::default(),
            r,
            Arc::clone(&t) as Arc<dyn Transport>,
        )
        .unwrap();
        assert_eq!(stop, Some(StopReason::RobotsDisallowed));
    }

    #[test]
    fn check_request_inside_async_context_is_an_error_not_a_panic() {
        let outer = block_on(async {
            let url = Url::parse("https://example.test/").unwrap();
            super::check_request(&url, &Config::default())
        });
        assert!(matches!(outer, Ok(Err(Error::Internal(_)))));
    }

    #[test]
    fn pins_written_before_each_request_including_robots_redirect() {
        let t = Arc::new(FakeTransport::default());
        t.reply(
            "https://example.test/robots.txt",
            302,
            &[("Location", "https://other.test/robots.txt")],
            b"",
        );
        t.reply(
            "https://other.test/robots.txt",
            200,
            &[],
            b"User-agent: *\n",
        );
        let r = resolver();
        let g = guard(Config::default(), &t, &r);
        let d = check(&g, "https://example.test/page");
        assert_eq!(d.stop, None);
        let sent = t.sent();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].pinned, Some(vec![ip("93.184.216.34")]));
        assert_eq!(sent[1].pinned, Some(vec![ip("93.184.216.35")]));
        assert_eq!(
            t.pins().last(),
            Some(&("example.test".to_owned(), vec![ip("93.184.216.34")]))
        );
    }

    #[test]
    fn ssrf_allow_resolves_nothing_and_pins_nothing() {
        let t = Arc::new(FakeTransport::default());
        t.reply("https://example.test/robots.txt", 404, &[], b"");
        let r = resolver();
        let cfg = Config::builder().ssrf(SsrfMode::Allow).build().unwrap();
        let d = check(&guard(cfg, &t, &r), "https://example.test/page");
        assert_eq!(d.stop, None);
        assert_eq!(r.calls(), 0);
        assert!(t.pins().is_empty());
        assert!(
            d.warnings
                .iter()
                .any(|w| w.contains("SSRF guard is disabled"))
        );
    }

    #[test]
    fn http_proxy_adds_pinning_warning_and_pins_nothing() {
        let t = Arc::new(FakeTransport::default());
        t.reply("https://example.test/robots.txt", 404, &[], b"");
        let r = resolver();
        let d = check(
            &guard(proxy("http://proxy.test:3128"), &t, &r),
            "https://example.test/page",
        );
        assert_eq!(d.stop, None);
        assert!(d.warnings.iter().any(|w| w == PROXY_PINNING_WARNING));
        assert!(t.pins().is_empty());
    }

    #[test]
    fn socks5_proxy_keeps_pinning_and_has_no_pinning_warning() {
        let t = Arc::new(FakeTransport::default());
        t.reply("https://example.test/robots.txt", 404, &[], b"");
        let r = resolver();
        let d = check(
            &guard(proxy("socks5://proxy.test:1080"), &t, &r),
            "https://example.test/page",
        );
        assert_eq!(d.stop, None);
        assert!(!d.warnings.iter().any(|w| w == PROXY_PINNING_WARNING));
        assert_eq!(
            t.pins().last(),
            Some(&("example.test".to_owned(), vec![ip("93.184.216.34")]))
        );
    }

    #[test]
    fn dns_lookup_is_bounded_by_connect_timeout() {
        let t = Arc::new(FakeTransport::default());
        let slow: Arc<dyn Resolver> = Arc::new(SlowResolver {
            delay: Duration::from_secs(3),
        });
        let cfg = Config::builder()
            .connect_timeout(Duration::from_secs(1))
            .total_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let g = RunGuard::new(cfg, slow, Arc::clone(&t) as Arc<dyn Transport>);
        let started = std::time::Instant::now();
        let result = block_on(g.check(&Url::parse("https://slow.test/").unwrap())).unwrap();
        assert!(matches!(result, Err(Error::Timeout(_))));
        assert!(started.elapsed() < Duration::from_millis(2500));
        assert!(t.sent().is_empty());
    }

    #[test]
    fn robots_ignore_skips_robots_fetch() {
        let t = Arc::new(FakeTransport::default());
        let r = resolver();
        let cfg = Config::builder()
            .robots(RobotsMode::Ignore)
            .build()
            .unwrap();
        let d = check(&guard(cfg, &t, &r), "https://example.test/anything");
        assert_eq!(d.stop, None);
        assert!(t.sent().is_empty());
    }

    #[test]
    fn check_refuses_private_page_host_before_robots() {
        let t = Arc::new(FakeTransport::default());
        let r = Arc::new(MapResolver::default().with("example.test", &["192.168.1.9"]));
        let d = check(&guard(Config::default(), &t, &r), "https://example.test/");
        assert!(matches!(d.stop, Some(StopReason::SsrfBlocked { .. })));
        assert!(t.sent().is_empty(), "no robots request to a refused host");
    }

    #[test]
    fn check_rejects_non_http_scheme() {
        let t = Arc::new(FakeTransport::default());
        let g = guard(Config::default(), &t, &resolver());
        let url = Url::parse("ftp://example.test/").unwrap();
        let err = block_on(g.check(&url)).unwrap().unwrap_err();
        assert!(matches!(err, Error::InvalidUrl(_)));
    }

    #[test]
    fn check_with_addresses_returns_the_validated_list() {
        let t = Arc::new(FakeTransport::default());
        t.reply("https://example.test/robots.txt", 404, &[], b"");
        let g = guard(Config::default(), &t, &resolver());
        let url = Url::parse("https://example.test/page").unwrap();
        let (d, addrs) = block_on(g.check_with_addresses(&url)).unwrap().unwrap();
        assert_eq!(d.stop, None);
        assert_eq!(addrs, vec![ip("93.184.216.34")]);
    }

    #[test]
    fn check_address_ignores_robots_and_refuses_private() {
        let t = Arc::new(FakeTransport::default());
        let r = Arc::new(
            MapResolver::default()
                .with("internal.test", &["10.0.0.5"])
                .with("example.test", &["93.184.216.34"]),
        );
        let g = guard(Config::default(), &t, &r);
        let url = Url::parse("https://example.test/").unwrap();
        let (d, addrs) = block_on(g.check_address(&url)).unwrap().unwrap();
        assert_eq!((d.stop, addrs), (None, vec![ip("93.184.216.34")]));
        assert!(t.sent().is_empty(), "no robots request");
        let url = Url::parse("https://internal.test/").unwrap();
        let (d, addrs) = block_on(g.check_address(&url)).unwrap().unwrap();
        assert!(matches!(d.stop, Some(StopReason::SsrfBlocked { .. })));
        assert!(addrs.is_empty());
    }

    #[test]
    fn effective_delay_is_never_lower_than_per_host() {
        assert_eq!(
            effective_delay(Duration::from_secs(1), None),
            Duration::from_secs(1)
        );
        assert_eq!(
            effective_delay(Duration::from_secs(1), Some(Duration::from_secs(4))),
            Duration::from_secs(4)
        );
    }
}
