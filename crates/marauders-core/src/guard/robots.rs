//! robots.txt fetch and rules (PLAN 4.8.1).

use std::net::IpAddr;
use std::time::Duration;

use robotstxt::DefaultMatcher;
use url::Url;

use super::pinning::{GetRequest, RawResponse};
use super::{Admission, RunGuard};
use crate::error::Error;
use crate::types::StopReason;

/// Bytes of robots.txt read at most (4.8.1). RFC 9309 allows crawlers to stop
/// at 500 KiB; the rest is ignored.
pub(crate) const ROBOTS_MAX_BYTES: u64 = 500 * 1024;
/// Upper bound for a Crawl-delay (4.8.1).
const CRAWL_DELAY_CAP: Duration = Duration::from_secs(60);
/// Redirects followed for robots.txt (4.8.1).
const MAX_REDIRECTS: u8 = 5;
/// Wait before the single retry of an unavailable robots.txt (4.8.1).
pub(crate) const ROBOTS_RETRY_DELAY: Duration = Duration::from_secs(5);
const ROBOTS_ACCEPT: &str = "text/plain, */*;q=0.1";

/// `/robots.txt` on the same scheme, host and port as `url`, without
/// credentials, query or fragment.
pub(crate) fn robots_url(url: &Url) -> Url {
    let mut robots = url.clone();
    robots.set_path("/robots.txt");
    robots.set_query(None);
    robots.set_fragment(None);
    // Credentials never reach a robots request.
    let _ = robots.set_username("");
    let _ = robots.set_password(None);
    robots
}

/// Product token of `user_agent` (the text before the first `/`), or `*` if
/// that is empty.
pub(crate) fn agent_token(user_agent: &str) -> &str {
    user_agent
        .split('/')
        .next()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("*")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Policy {
    AllowAll,
    DisallowAll,
    Rules(String),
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

    /// `true` if `agent` may fetch `url` under these rules.
    pub(crate) fn allows(&self, url: &Url, agent: &str) -> bool {
        match &self.policy {
            Policy::AllowAll => true,
            Policy::DisallowAll => false,
            Policy::Rules(body) => {
                let mut matcher = DefaultMatcher::default();
                matcher.one_agent_allowed_by_robots(body, agent, url.as_str())
            }
        }
    }

    /// The stop for a disallowed URL, or `None` if it may be fetched.
    pub(crate) fn stop_for(&self, url: &Url, agent: &str) -> Option<StopReason> {
        (!self.allows(url, agent)).then_some(StopReason::RobotsDisallowed)
    }
}

/// Outcome of one robots.txt fetch, before the retry rule.
enum Fetched {
    Rules(HostRules),
    Refused(IpAddr),
    Unavailable(String),
}

impl RunGuard {
    /// Fetches and parses robots.txt for the origin of `robots`, with one retry
    /// for an unavailable file (4.8.1). Never fails: a file that stays
    /// unavailable disallows the host for the run.
    pub(crate) async fn fetch_rules(&self, robots: Url) -> HostRules {
        let mut warnings = Vec::new();
        for attempt in 0..2u8 {
            if attempt == 1 {
                tokio::time::sleep(self.retry_delay).await;
            }
            match self.fetch_robots_once(&robots).await {
                Ok(Fetched::Rules(mut rules)) => {
                    let mut all = warnings;
                    all.append(&mut rules.warnings);
                    rules.warnings = all;
                    return rules;
                }
                Ok(Fetched::Refused(addr)) => {
                    warnings.push(format!("robots.txt fetch refused by ssrf guard: {addr}"));
                    return HostRules::disallow_all(warnings);
                }
                Ok(Fetched::Unavailable(reason)) => {
                    warnings.push(format!("robots.txt unavailable ({reason})"));
                }
                Err(e) => warnings.push(format!("robots.txt unavailable ({e})")),
            }
        }
        warnings.push("robots.txt still unavailable; host disallowed for this run".to_owned());
        HostRules::disallow_all(warnings)
    }

    /// One fetch with its redirect hops. Each hop is validated and pinned
    /// before it is sent (4.5 step 5, 4.9.3).
    async fn fetch_robots_once(&self, robots: &Url) -> Result<Fetched, Error> {
        let mut url = robots.clone();
        let mut redirects: u8 = 0;
        loop {
            let addrs = match self.admit(&url).await? {
                Admission::Refused(addr) => return Ok(Fetched::Refused(addr)),
                Admission::Passed(addrs) => addrs,
            };
            self.pin_for(&url, &addrs);
            let resp = self
                .transport
                .get(GetRequest {
                    url: url.clone(),
                    accept: ROBOTS_ACCEPT.to_owned(),
                    timeout: self.cfg.total_timeout,
                    max_body_bytes: ROBOTS_MAX_BYTES,
                })
                .await?;
            if (300..400).contains(&resp.status) {
                if redirects >= MAX_REDIRECTS {
                    return Ok(Fetched::Unavailable("too many redirects".to_owned()));
                }
                let next = resp
                    .header("location")
                    .and_then(|loc| url.join(loc).ok())
                    .filter(|u| matches!(u.scheme(), "http" | "https"));
                let Some(next) = next else {
                    return Ok(Fetched::Unavailable(format!(
                        "status {} without a usable location",
                        resp.status
                    )));
                };
                redirects += 1;
                url = next;
                continue;
            }
            let agent = agent_token(&self.cfg.user_agent);
            return Ok(classify(&resp, agent));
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
    if !has_rule_lines(text) {
        warnings.push("robots.txt has no rules; all URLs allowed".to_owned());
        return Fetched::Rules(HostRules {
            warnings,
            crawl_delay: crawl_delay_for(text, agent),
            policy: Policy::AllowAll,
        });
    }
    Fetched::Rules(HostRules {
        warnings,
        crawl_delay: crawl_delay_for(text, agent),
        policy: Policy::Rules(text.to_owned()),
    })
}

/// Splits a robots line into a lowercase key and a trimmed value, ignoring
/// comments. `None` for lines without a `:`.
fn directive(line: &str) -> Option<(String, &str)> {
    let line = line.split('#').next().unwrap_or("");
    let (key, value) = line.split_once(':')?;
    Some((key.trim().to_ascii_lowercase(), value.trim()))
}

fn has_rule_lines(text: &str) -> bool {
    text.lines()
        .filter_map(directive)
        .any(|(key, _)| key == "allow" || key == "disallow")
}

struct Group {
    agents: Vec<String>,
    delay: Option<Duration>,
}

/// Crawl-delay of the group that names `agent`, or else of the `*` group.
/// Only the first valid Crawl-delay in a group counts. A group that names
/// `agent` without a delay gives `None`, even if `*` has one.
fn crawl_delay_for(text: &str, agent: &str) -> Option<Duration> {
    let mut groups: Vec<Group> = Vec::new();
    let mut in_agent_lines = false;
    for (key, value) in text.lines().filter_map(directive) {
        match key.as_str() {
            "user-agent" => {
                if !in_agent_lines {
                    groups.push(Group {
                        agents: Vec::new(),
                        delay: None,
                    });
                }
                in_agent_lines = true;
                if let Some(group) = groups.last_mut() {
                    group.agents.push(value.to_ascii_lowercase());
                }
            }
            "crawl-delay" => {
                in_agent_lines = false;
                if let Some(group) = groups.last_mut().filter(|g| g.delay.is_none()) {
                    group.delay = parse_delay(value);
                }
            }
            _ => in_agent_lines = false,
        }
    }
    let token = agent.to_ascii_lowercase();
    let named = groups.iter().find(|g| g.agents.contains(&token));
    match named {
        Some(group) => group.delay,
        None => groups
            .iter()
            .find(|g| g.agents.iter().any(|a| a == "*"))
            .and_then(|g| g.delay),
    }
}

/// Seconds, capped at [`CRAWL_DELAY_CAP`]. Negative and NaN values are ignored.
fn parse_delay(value: &str) -> Option<Duration> {
    let secs: f64 = value.parse().ok()?;
    if secs.is_nan() || secs < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(
        secs.min(CRAWL_DELAY_CAP.as_secs_f64()),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use url::Url;

    use super::{ROBOTS_MAX_BYTES, crawl_delay_for};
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
    fn crawl_delay_group_rules() {
        let body = "User-agent: marauders-map\nCrawl-delay: 7\n\nUser-agent: *\nCrawl-delay: 3\n";
        assert_eq!(
            crawl_delay_for(body, "marauders-map"),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            crawl_delay_for(body, "other-bot"),
            Some(Duration::from_secs(3))
        );
        let named_without =
            "User-agent: marauders-map\nDisallow: /x\n\nUser-agent: *\nCrawl-delay: 3\n";
        assert_eq!(crawl_delay_for(named_without, "marauders-map"), None);
        assert_eq!(
            crawl_delay_for("User-agent: *\nCrawl-delay: nan\n", "x"),
            None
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
}
