//! Request guard (PLAN 4.5 steps 3 and 4, 4.8.1, 4.9).
//!
//! [`RunGuard`] holds the run's config, resolver, transport, and robots cache.
//! Call [`RunGuard::check`] immediately before each request: it validates the
//! host, consults robots, and writes the pin for the host (4.9.3).

pub mod pinning;
pub mod robots;
pub mod ssrf;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::OnceCell;
use url::{Host, Url};

use crate::config::{Config, RobotsMode, SsrfMode};
use crate::error::Error;
use crate::resolver::{Resolver, SystemResolver};
use crate::types::StopReason;

pub use pinning::{BoxFuture, GetRequest, RawResponse, ReqwestTransport, Transport};

/// Warning on every result when a proxy is set and the guard is on (4.9.4).
pub const PROXY_PINNING_WARNING: &str = "ssrf pinning unavailable with proxy";

/// Result of guarding one URL. Warnings come with the decision, not as errors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decision {
    /// `Some` when the request must not be sent.
    pub stop: Option<StopReason>,
    /// Policy warnings and robots warnings that apply to this URL's host.
    pub warnings: Vec<String>,
    /// The host's Crawl-delay, capped at 60 s (4.8.1). `None` if none applies.
    pub crawl_delay: Option<Duration>,
}

/// The delay between requests to a host: the configured per-host delay, raised
/// to the host's Crawl-delay when that is longer (4.8.1). Never lower.
#[must_use]
pub fn effective_delay(per_host_delay: Duration, crawl_delay: Option<Duration>) -> Duration {
    crawl_delay.map_or(per_host_delay, |c| c.max(per_host_delay))
}

/// SSRF check for one URL with the system resolver (4.9.2). Blocking DNS: do
/// not call it on an async executor thread. Never panics.
///
/// # Errors
/// [`Error::Network`] when the host does not resolve. [`Error::InvalidUrl`]
/// when the URL has no host.
pub fn check_request(url: &Url, cfg: &Config) -> Result<Option<StopReason>, Error> {
    check_request_with(url, cfg, &SystemResolver)
}

/// [`check_request`] with an injected resolver.
pub(crate) fn check_request_with(
    url: &Url,
    cfg: &Config,
    resolver: &dyn Resolver,
) -> Result<Option<StopReason>, Error> {
    if cfg.ssrf == SsrfMode::Allow {
        return Ok(None);
    }
    match ssrf::validate(url, resolver)? {
        ssrf::Verdict::Refused(addr) => Ok(Some(StopReason::SsrfBlocked {
            address: addr.to_string(),
        })),
        ssrf::Verdict::Allowed(_) => Ok(None),
    }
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
    pub fn new(cfg: Config, resolver: Arc<dyn Resolver>, transport: Arc<dyn Transport>) -> Self {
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
    /// check (4.9.2), robots (4.8.1), then the pin for the host (4.9.3).
    ///
    /// # Errors
    /// [`Error::InvalidUrl`] for a non-http(s) URL, [`Error::Network`] when the
    /// host does not resolve.
    pub async fn check(&self, url: &Url) -> Result<Decision, Error> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::InvalidUrl(format!(
                "scheme {} is not http or https",
                url.scheme()
            )));
        }
        let mut warnings = self.cfg.policy_warnings();
        let addrs = match self.admit(url).await? {
            Admission::Refused(addr) => {
                return Ok(Decision {
                    stop: Some(StopReason::SsrfBlocked {
                        address: addr.to_string(),
                    }),
                    warnings,
                    crawl_delay: None,
                });
            }
            Admission::Passed(addrs) => addrs,
        };
        if self.cfg.ssrf == SsrfMode::Block && self.cfg.proxy.is_some() {
            warnings.push(PROXY_PINNING_WARNING.to_owned());
        }
        let mut crawl_delay = None;
        if self.cfg.robots == RobotsMode::Respect {
            let rules = self.robots_for(url).await;
            warnings.extend(rules.warnings.iter().cloned());
            crawl_delay = rules.crawl_delay;
            let agent = robots::agent_token(&self.cfg.user_agent);
            if let Some(stop) = rules.stop_for(url, agent) {
                return Ok(Decision {
                    stop: Some(stop),
                    warnings,
                    crawl_delay,
                });
            }
        }
        // Written last, so the pin is as fresh as possible before the send.
        self.pin_for(url, &addrs);
        Ok(Decision {
            stop: None,
            warnings,
            crawl_delay,
        })
    }

    /// SSRF check (4.9.2). With `ssrf = allow` nothing is resolved.
    pub(crate) async fn admit(&self, url: &Url) -> Result<Admission, Error> {
        if self.cfg.ssrf == SsrfMode::Allow {
            return Ok(Admission::Passed(Vec::new()));
        }
        let verdict = if matches!(url.host(), Some(Host::Domain(_)))
            && tokio::runtime::Handle::try_current().is_ok()
        {
            // The lookup may block, so it runs on the blocking pool.
            let resolver = Arc::clone(&self.resolver);
            let target = url.clone();
            let joined =
                tokio::task::spawn_blocking(move || ssrf::validate(&target, resolver.as_ref()))
                    .await;
            match joined {
                Ok(result) => result?,
                Err(e) => return Err(Error::Internal(format!("dns task failed: {e}"))),
            }
        } else {
            ssrf::validate(url, self.resolver.as_ref())?
        };
        Ok(match verdict {
            ssrf::Verdict::Refused(addr) => Admission::Refused(addr),
            ssrf::Verdict::Allowed(addrs) => Admission::Passed(addrs),
        })
    }

    /// Writes the pin for a domain host (4.9.3). Skipped for IP literals, with
    /// no addresses (`ssrf = allow`), and with a proxy (4.9.4).
    pub(crate) fn pin_for(&self, url: &Url, addrs: &[IpAddr]) {
        if addrs.is_empty() || self.cfg.proxy.is_some() {
            return;
        }
        if let Some(Host::Domain(host)) = url.host() {
            self.transport.pin(host, addrs);
        }
    }

    /// Rules for the origin of `url`, fetched once per run and shared by
    /// concurrent callers.
    async fn robots_for(&self, url: &Url) -> Arc<robots::HostRules> {
        let robots_url = robots::robots_url(url);
        let cell = {
            let mut hosts = lock(&self.hosts);
            Arc::clone(
                hosts
                    .entry(robots_url.as_str().to_owned())
                    .or_insert_with(|| Arc::new(OnceCell::new())),
            )
        };
        let rules = cell
            .get_or_init(|| async { Arc::new(self.fetch_rules(robots_url.clone()).await) })
            .await;
        Arc::clone(rules)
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
    use crate::guard::pinning::Transport;
    use crate::runtime::block_on;
    use crate::test_support::{FakeTransport, MapResolver};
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
            Arc::clone(r) as Arc<dyn crate::resolver::Resolver>,
            Arc::clone(t) as Arc<dyn Transport>,
        )
        .with_retry_delay(Duration::ZERO)
    }

    fn check(g: &RunGuard, url: &str) -> super::Decision {
        block_on(g.check(&Url::parse(url).unwrap()))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn check_request_allow_skips_resolution() {
        let r = MapResolver::default();
        let cfg = Config::builder().ssrf(SsrfMode::Allow).build().unwrap();
        let url = Url::parse("http://internal.test/").unwrap();
        assert_eq!(check_request_with(&url, &cfg, &r).unwrap(), None);
        assert_eq!(r.calls(), 0);
    }

    #[test]
    fn check_request_block_refuses_private_host() {
        let r = MapResolver::default().with("internal.test", &["10.0.0.5"]);
        let url = Url::parse("http://internal.test/").unwrap();
        let stop = check_request_with(&url, &Config::default(), &r).unwrap();
        assert_eq!(
            stop,
            Some(StopReason::SsrfBlocked {
                address: "10.0.0.5".to_owned()
            })
        );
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
        // Each hop was sent with the pin for its own host already in place.
        assert_eq!(sent[0].pinned, Some(vec![ip("93.184.216.34")]));
        assert_eq!(sent[1].pinned, Some(vec![ip("93.184.216.35")]));
        // The page host is pinned last, with the validated list.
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
    fn proxy_adds_pinning_warning_and_pins_nothing() {
        let t = Arc::new(FakeTransport::default());
        t.reply("https://example.test/robots.txt", 404, &[], b"");
        let r = resolver();
        let cfg = Config::builder()
            .proxy(Some(Url::parse("http://proxy.test:3128").unwrap()))
            .build()
            .unwrap();
        let d = check(&guard(cfg, &t, &r), "https://example.test/page");
        assert_eq!(d.stop, None);
        assert!(d.warnings.iter().any(|w| w == PROXY_PINNING_WARNING));
        assert!(t.pins().is_empty());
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
        let r = MapResolver::default().with("example.test", &["192.168.1.9"]);
        let d = check(
            &guard(Config::default(), &t, &Arc::new(r)),
            "https://example.test/",
        );
        assert!(matches!(d.stop, Some(StopReason::SsrfBlocked { .. })));
        assert!(t.sent().is_empty(), "no robots request to a refused host");
    }

    #[test]
    fn check_rejects_non_http_scheme() {
        let t = Arc::new(FakeTransport::default());
        let g = guard(Config::default(), &t, &resolver());
        let url = Url::parse("ftp://example.test/").unwrap();
        let err = block_on(g.check(&url)).unwrap().unwrap_err();
        assert!(matches!(err, crate::error::Error::InvalidUrl(_)));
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
