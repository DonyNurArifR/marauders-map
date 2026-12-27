//! robots.txt fetch and rules. Parsing and matching live in
//! `rfc9309`.

use std::net::IpAddr;
use std::time::Duration;

use tokio::time::Instant;
use url::Url;

use super::pinning::{GetRequest, RawResponse, read_capped};
use super::rfc9309::{Parsed, RobotsTxt, product_token};
use super::{Access, Admission, RunGuard};
use crate::error::Error;
use crate::fetch::{Deadline, MAX_RETRY_AFTER, retry_after_value};
use crate::limits::{self, Wait};
use crate::normalize::normalize;
use crate::types::StopReason;

/// Bytes of robots.txt read at most. RFC 9309 allows crawlers to stop
/// at 500 KiB; the rest is ignored.
pub(crate) const ROBOTS_MAX_BYTES: u64 = 500 * 1024;
/// Redirects followed for robots.txt.
const MAX_REDIRECTS: u8 = 5;
/// Wait before the single retry of an unavailable robots.txt.
pub(crate) const ROBOTS_RETRY_DELAY: Duration = Duration::from_secs(5);
const ROBOTS_ACCEPT: &str = "text/plain, */*;q=0.1";

/// `/robots.txt` on the same scheme, host and port as `url`, without
/// credentials, query or fragment. A trailing dot on the host is dropped, so
/// `host.` and `host` share one cache entry and one pin.
pub(crate) fn robots_url(url: &Url) -> Url {
    let mut robots = url.clone();
    if let Some(host) = url.host_str() {
        let trimmed = host.trim_end_matches('.');
        if trimmed != host {
            let _ = robots.set_host(Some(trimmed));
        }
    }
    robots.set_path("/robots.txt");
    robots.set_query(None);
    robots.set_fragment(None);
    // Credentials never reach a robots request.
    let _ = robots.set_username("");
    let _ = robots.set_password(None);
    robots
}

/// Token used to select robots groups: the product token of the configured
/// user agent, or `*` if empty.
pub(crate) fn agent_token(user_agent: &str) -> String {
    let token = product_token(user_agent);
    if token.is_empty() {
        "*".to_owned()
    } else {
        token
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Policy {
    AllowAll,
    DisallowAll,
    Rules(RobotsTxt),
}

/// Parsed rules for one origin, cached for the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostRules {
    pub(crate) warnings: Vec<String>,
    pub(crate) crawl_delay: Option<Duration>,
    policy: Policy,
}

impl HostRules {
    fn allow_all(warnings: Vec<String>) -> Self {
        Self {
            warnings,
            crawl_delay: None,
            policy: Policy::AllowAll,
        }
    }

    fn disallow_all(warnings: Vec<String>) -> Self {
        Self {
            warnings,
            crawl_delay: None,
            policy: Policy::DisallowAll,
        }
    }

    /// `true` if the agent with `token` may fetch `url` under these rules.
    pub(crate) fn allows(&self, url: &Url, token: &str) -> bool {
        match &self.policy {
            Policy::AllowAll => true,
            Policy::DisallowAll => false,
            Policy::Rules(rules) => rules.allows(path_and_query(url).as_bytes(), token),
        }
    }

    /// The stop for a disallowed URL, or `None` if it may be fetched.
    pub(crate) fn stop_for(&self, url: &Url, token: &str) -> Option<StopReason> {
        (!self.allows(url, token)).then_some(StopReason::RobotsDisallowed)
    }
}

fn path_and_query(url: &Url) -> String {
    match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    }
}

/// Outcome of one robots.txt fetch, before the retry rule.
enum Fetched {
    Rules(HostRules),
    Refused(IpAddr),
    Unavailable(String),
    /// A 429 or 503 with `Retry-After`, and the URL that sent it.
    RetryAfter {
        status: u16,
        url: Url,
        wait: Duration,
    },
}

impl RunGuard {
    /// Fetches and parses robots.txt for the origin of `robots`, with one retry
    /// for an unavailable file. Never fails: a file that stays
    /// unavailable disallows the host for the run.
    ///
    /// A `Retry-After` defers that host, and the retry never comes before it:
    /// one over 60 s, or past the deadline, is not retried.
    ///
    /// Only a wait the caller may not sit out is an error.
    pub(crate) async fn fetch_rules(
        &self,
        robots: Url,
        deadline: &Deadline,
        access: Access,
    ) -> Result<HostRules, Wait> {
        let mut warnings = Vec::new();
        let mut delay = self.retry_delay;
        for attempt in 0..2u8 {
            if attempt == 1 {
                tokio::time::sleep(delay).await;
            }
            match self.fetch_robots_once(&robots, deadline, access).await {
                Ok(Fetched::Rules(mut rules)) => {
                    let mut all = warnings;
                    all.append(&mut rules.warnings);
                    rules.warnings = all;
                    return Ok(rules);
                }
                Ok(Fetched::Refused(addr)) => {
                    warnings.push(format!("robots.txt fetch refused by ssrf guard: {addr}"));
                    return Ok(HostRules::disallow_all(warnings));
                }
                Ok(Fetched::RetryAfter { status, url, wait }) => {
                    warnings.push(format!("robots.txt unavailable (status {status})"));
                    limits::defer(&url, Instant::now() + wait.min(MAX_RETRY_AFTER));
                    if wait > MAX_RETRY_AFTER || wait >= deadline.remaining() {
                        break;
                    }
                    delay = delay.max(wait);
                }
                Ok(Fetched::Unavailable(reason)) => {
                    warnings.push(format!("robots.txt unavailable ({reason})"));
                }
                Err(Wait::Failed(e @ Error::SpacingLimit(_))) => return Err(e.into()),
                Err(Wait::Failed(e)) => warnings.push(format!("robots.txt unavailable ({e})")),
                Err(deferred) => return Err(deferred),
            }
        }
        warnings.push("robots.txt still unavailable; host disallowed for this run".to_owned());
        Ok(HostRules::disallow_all(warnings))
    }

    /// The host's slot and start, for one robots request made with nothing held.
    async fn queue(
        &self,
        url: &Url,
        deadline: &Deadline,
    ) -> Result<(limits::HostSlot, limits::Sending), Wait> {
        let slot = limits::acquire(url, self.cfg.per_host_concurrency, deadline).await?;
        loop {
            limits::released(url, deadline).await?;
            let sending = slot.space(self.cfg.per_host_delay, deadline).await?;
            if !limits::held(url) {
                return Ok((slot, sending));
            }
        }
    }

    /// One fetch with its redirect hops. Each hop is normalized, validated and
    /// pinned before it is sent.
    async fn fetch_robots_once(
        &self,
        robots: &Url,
        deadline: &Deadline,
        access: Access,
    ) -> Result<Fetched, Wait> {
        let mut url = robots.clone();
        let mut redirects: u8 = 0;
        loop {
            let addrs = match self.admit(&url).await? {
                Admission::Refused(addr) => return Ok(Fetched::Refused(addr)),
                Admission::Passed(addrs) => addrs,
            };
            // The slot lasts for this hop only, so no hop waits while holding one.
            let turn = match access {
                Access::Queued => Some(self.queue(&url, deadline).await?),
                Access::InTurn => {
                    if let Some(left) = limits::deferred_for(&url) {
                        return Err(Wait::Deferred(left));
                    }
                    None
                }
            };
            self.pin_for(&url, &addrs);
            let head = self
                .transport
                .get(GetRequest {
                    url: url.clone(),
                    accept: ROBOTS_ACCEPT.to_owned(),
                    timeout: self.cfg.total_timeout,
                    max_body_bytes: ROBOTS_MAX_BYTES,
                })
                .await?;
            // The head is here: the host's delay counts from now.
            let _slot = turn.map(|(slot, sending)| {
                drop(sending);
                slot
            });
            if matches!(head.status, 429 | 503)
                && let Some(value) = head.header("retry-after")
            {
                return Ok(Fetched::RetryAfter {
                    status: head.status,
                    wait: retry_after_value(value),
                    url,
                });
            }
            if (300..400).contains(&head.status) {
                // A redirect body is never read (I5).
                if redirects >= MAX_REDIRECTS {
                    return Ok(Fetched::Unavailable("too many redirects".to_owned()));
                }
                let next = head
                    .header("location")
                    .and_then(|loc| url.join(loc).ok())
                    .and_then(|joined| normalize(joined.as_str()).ok())
                    .filter(|u| matches!(u.scheme(), "http" | "https"));
                let Some(next) = next else {
                    return Ok(Fetched::Unavailable(format!(
                        "status {} without a usable location",
                        head.status
                    )));
                };
                redirects += 1;
                url = next;
                continue;
            }
            // Only a 2xx body is parsed; other statuses are classified from
            // the status alone, so their bodies are not read.
            let resp = if (200..300).contains(&head.status) {
                read_capped(head, ROBOTS_MAX_BYTES).await?
            } else {
                RawResponse {
                    status: head.status,
                    headers: head.headers,
                    body: Vec::new(),
                    truncated: false,
                }
            };
            let agent = agent_token(&self.cfg.user_agent);
            return Ok(classify(&resp, &agent));
        }
    }
}

fn classify(resp: &RawResponse, agent: &str) -> Fetched {
    match resp.status {
        200..=299 => parse_body(resp, agent),
        404 | 410 => Fetched::Rules(HostRules::allow_all(Vec::new())),
        401 | 403 => Fetched::Rules(HostRules::disallow_all(Vec::new())),
        status => Fetched::Unavailable(format!("status {status}")),
    }
}

fn parse_body(resp: &RawResponse, agent: &str) -> Fetched {
    let cap = usize::try_from(ROBOTS_MAX_BYTES).unwrap_or(usize::MAX);
    let truncated = resp.truncated || resp.body.len() > cap;
    let slice = &resp.body[..resp.body.len().min(cap)];
    let text = match std::str::from_utf8(slice) {
        Ok(text) => text,
        // The cap can split a character; the partial tail is dropped.
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&slice[..e.valid_up_to()]).unwrap_or("")
        }
        Err(_) => return Fetched::Unavailable("body is not text".to_owned()),
    };
    let mut warnings = Vec::new();
    if truncated {
        warnings.push("robots.txt truncated at 500 KiB".to_owned());
    }
    let rules = match RobotsTxt::parse(text) {
        Parsed::Rules(rules) => rules,
        Parsed::TooComplex(reason) => {
            warnings.push(format!("robots.txt exceeds parser bounds ({reason})"));
            return Fetched::Rules(HostRules::disallow_all(warnings));
        }
    };
    let crawl_delay = rules.crawl_delay(agent);
    if !rules.has_rules() {
        warnings.push("robots.txt has no rules; all URLs allowed".to_owned());
        return Fetched::Rules(HostRules {
            warnings,
            crawl_delay,
            policy: Policy::AllowAll,
        });
    }
    Fetched::Rules(HostRules {
        warnings,
        crawl_delay,
        policy: Policy::Rules(rules),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use url::Url;

    use super::ROBOTS_MAX_BYTES;
    use crate::config::Config;
    use crate::guard::RunGuard;
    use crate::guard::pinning::Transport;
    use crate::runtime::block_on;
    use crate::test_support::{FakeTransport, MapResolver};
    use crate::types::StopReason;

    const PAGE: &str = "https://example.test/page";
    const ROBOTS: &str = "https://example.test/robots.txt";

    fn resolver() -> MapResolver {
        MapResolver::default()
            .with("example.test", &["93.184.216.34"])
            .with("other.test", &["93.184.216.35"])
            .with("internal.test", &["10.0.0.5"])
    }

    fn guard(transport: &Arc<FakeTransport>) -> RunGuard {
        RunGuard::new(
            Config::default(),
            Arc::new(resolver()),
            Arc::clone(transport) as Arc<dyn Transport>,
        )
        .with_retry_delay(Duration::ZERO)
    }

    fn check(g: &RunGuard, url: &str) -> crate::guard::Decision {
        block_on(g.check(&Url::parse(url).unwrap()))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn robots_allowed() {
        let t = Arc::new(FakeTransport::default());
        t.reply(ROBOTS, 200, &[], b"User-agent: *\nDisallow: /private\n");
        let g = guard(&t);
        let d = check(&g, "https://example.test/public");
        assert_eq!(d.stop, None);
    }

    #[test]
    fn robots_disallowed_returns_stop() {
        let t = Arc::new(FakeTransport::default());
        t.reply(ROBOTS, 200, &[], b"User-agent: *\nDisallow: /private\n");
        let g = guard(&t);
        let d = check(&g, "https://example.test/private/x");
        assert_eq!(d.stop, Some(StopReason::RobotsDisallowed));
    }

    #[test]
    fn robots_404_allows() {
        let t = Arc::new(FakeTransport::default());
        t.reply(ROBOTS, 404, &[], b"");
        let d = check(&guard(&t), PAGE);
        assert_eq!(d.stop, None);
        assert!(d.warnings.is_empty());
    }

    #[test]
    fn robots_401_disallows_all() {
        let t = Arc::new(FakeTransport::default());
        t.reply(ROBOTS, 401, &[], b"");
        let d = check(&guard(&t), PAGE);
        assert_eq!(d.stop, Some(StopReason::RobotsDisallowed));
    }

    #[test]
    fn robots_5xx_disallows_host_for_run() {
        let t = Arc::new(FakeTransport::default());
        t.reply(ROBOTS, 503, &[], b"");
        t.reply(ROBOTS, 503, &[], b"");
        let g = guard(&t);
        let first = check(&g, PAGE);
        assert_eq!(first.stop, Some(StopReason::RobotsDisallowed));
        assert!(first.warnings.iter().any(|w| w.contains("unavailable")));
        // Cached for the run: no further robots request, still disallowed.
        let second = check(&g, "https://example.test/other");
        assert_eq!(second.stop, Some(StopReason::RobotsDisallowed));
        let robots_sends = t.sent().iter().filter(|s| s.url == ROBOTS).count();
        assert_eq!(robots_sends, 2, "one fetch plus one retry");
    }

    #[test]
    fn robots_malformed_lenient() {
        let t = Arc::new(FakeTransport::default());
        t.reply(
            ROBOTS,
            200,
            &[],
            b"!!! not a rule\n<html>\x01\x02\nUser-agent: *\nDisallow: /secret\n:::\n",
        );
        let g = guard(&t);
        assert_eq!(
            check(&g, "https://example.test/secret").stop,
            Some(StopReason::RobotsDisallowed)
        );
        let open = check(&g, "https://example.test/open");
        assert_eq!(open.stop, None);
        assert!(open.warnings.is_empty());
    }

    #[test]
    fn robots_cached_per_host_per_run() {
        let t = Arc::new(FakeTransport::default());
        t.reply(ROBOTS, 200, &[], b"User-agent: *\nDisallow: /a\n");
        let g = guard(&t);
        check(&g, "https://example.test/a");
        check(&g, "https://example.test/b");
        check(&g, "https://example.test/c");
        assert_eq!(t.sent().iter().filter(|s| s.url == ROBOTS).count(), 1);
    }

    #[test]
    fn robots_crawl_delay_capped_at_60s() {
        let t = Arc::new(FakeTransport::default());
        t.reply(ROBOTS, 200, &[], b"User-agent: *\nCrawl-delay: 3600\n");
        let d = check(&guard(&t), PAGE);
        assert_eq!(d.crawl_delay, Some(Duration::from_secs(60)));

        let small = Arc::new(FakeTransport::default());
        small.reply(ROBOTS, 200, &[], b"User-agent: *\nCrawl-delay: 2.5\n");
        let d = check(&guard(&small), PAGE);
        assert_eq!(d.crawl_delay, Some(Duration::from_millis(2500)));
        assert_eq!(
            crate::guard::effective_delay(Duration::from_secs(1), d.crawl_delay),
            Duration::from_millis(2500)
        );
        // Crawl-delay never lowers per_host_delay.
        assert_eq!(
            crate::guard::effective_delay(Duration::from_secs(5), d.crawl_delay),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn robots_body_capped_500kib() {
        // A rule placed after the cap must not apply.
        let mut body = b"User-agent: *\n".to_vec();
        let filler = b"# padding line padding line padding line\n";
        while body.len() < usize::try_from(ROBOTS_MAX_BYTES).unwrap() + 4096 {
            body.extend_from_slice(filler);
        }
        body.extend_from_slice(b"Disallow: /late\n");
        let t = Arc::new(FakeTransport::default());
        // The fake returns the full body, so the guard must enforce the cap.
        t.reply(ROBOTS, 200, &[], &body);
        let d = check(&guard(&t), "https://example.test/late");
        assert_eq!(d.stop, None);
        assert!(d.warnings.iter().any(|w| w.contains("truncated")));
    }

    #[test]
    fn robots_fetch_is_ssrf_checked() {
        let t = Arc::new(FakeTransport::default());
        t.reply(
            ROBOTS,
            302,
            &[("Location", "https://internal.test/robots.txt")],
            b"",
        );
        let d = check(&guard(&t), PAGE);
        assert_eq!(d.stop, Some(StopReason::RobotsDisallowed));
        assert!(d.warnings.iter().any(|w| w.contains("refused")));
        assert!(
            t.sent().iter().all(|s| !s.url.contains("internal.test")),
            "the private hop must never be sent"
        );
    }

    #[test]
    fn robots_network_error_retries_once() {
        let t = Arc::new(FakeTransport::default());
        t.fail(ROBOTS);
        t.reply(ROBOTS, 200, &[], b"User-agent: *\nDisallow: /x\n");
        let g = guard(&t);
        assert_eq!(
            check(&g, "https://example.test/x").stop,
            Some(StopReason::RobotsDisallowed)
        );
        let d = check(&g, "https://example.test/y");
        assert_eq!(d.stop, None);
        assert_eq!(t.sent().iter().filter(|s| s.url == ROBOTS).count(), 2);
    }

    #[test]
    fn robots_other_4xx_disallows_host() {
        let t = Arc::new(FakeTransport::default());
        t.reply(ROBOTS, 429, &[], b"");
        t.reply(ROBOTS, 400, &[], b"");
        let d = check(&guard(&t), PAGE);
        assert_eq!(d.stop, Some(StopReason::RobotsDisallowed));
    }

    #[test]
    fn robots_no_rules_allows_with_warning() {
        let t = Arc::new(FakeTransport::default());
        t.reply(ROBOTS, 200, &[], b"# nothing to see here\n");
        let d = check(&guard(&t), PAGE);
        assert_eq!(d.stop, None);
        assert!(d.warnings.iter().any(|w| w.contains("no rules")));
    }

    #[test]
    fn trailing_dot_host_shares_robots_cache_entry() {
        let t = Arc::new(FakeTransport::default());
        t.reply(ROBOTS, 200, &[], b"User-agent: *\nDisallow: /a\n");
        let g = guard(&t);
        check(&g, "https://example.test./a");
        let d = check(&g, "https://example.test/b");
        assert_eq!(d.stop, None);
        assert_eq!(t.sent().iter().filter(|s| s.url == ROBOTS).count(), 1);
        assert!(t.sent().iter().all(|s| !s.url.contains("test.")));
    }

    #[test]
    fn robots_redirect_target_is_normalized() {
        let t = Arc::new(FakeTransport::default());
        t.reply(
            ROBOTS,
            302,
            &[("Location", "HTTPS://Other.TEST:443/robots.txt#frag")],
            b"",
        );
        t.reply("https://other.test/robots.txt", 404, &[], b"");
        check(&guard(&t), PAGE);
        let urls: Vec<String> = t.sent().into_iter().map(|s| s.url).collect();
        assert_eq!(
            urls,
            vec![
                ROBOTS.to_owned(),
                "https://other.test/robots.txt".to_owned()
            ]
        );
    }
}
