//! In-house robots.txt parser and matcher, a subset of RFC 9309 (PLAN 3
//! fallback for the `robotstxt` crate). Pure functions, no I/O. Every loop is
//! linear in the input, and the input is bounded: a file over a bound fails
//! closed (the caller disallows the host).

use std::time::Duration;

/// Longer lines are cut at this many bytes, on a character boundary.
pub(crate) const MAX_LINE_BYTES: usize = 4096;
/// Allow and Disallow lines per file. More fails closed.
pub(crate) const MAX_RULE_LINES: usize = 1000;
/// Normalized pattern bytes per rule. Longer fails closed.
pub(crate) const MAX_PATTERN_BYTES: usize = 512;
/// Path bytes matched at most. Longer paths are disallowed.
pub(crate) const MAX_MATCH_PATH_BYTES: usize = 2048;
/// Upper bound for a Crawl-delay.
const CRAWL_DELAY_CAP: Duration = Duration::from_secs(60);

/// Result of [`RobotsTxt::parse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Parsed {
    Rules(RobotsTxt),
    /// A bound was exceeded; the reason names it.
    TooComplex(&'static str),
}

/// A parsed robots.txt file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RobotsTxt {
    groups: Vec<Group>,
    rule_lines: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Group {
    agents: Vec<String>,
    rules: Vec<Rule>,
    crawl_delay: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    allow: bool,
    /// Normalized pattern. A trailing `*` is appended unless the pattern is
    /// anchored with `$`, so matching is a full-length match.
    pattern: Vec<u8>,
    /// Normalized pattern length without the appended `*`, for "longest match".
    specificity: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    UserAgent,
    Allow,
    Disallow,
    CrawlDelay,
    Other,
}

/// Product token of a User-agent value or configured user agent: the text
/// before the first `/`, trimmed, lowercased. Empty if there is none.
pub(crate) fn product_token(user_agent: &str) -> String {
    user_agent
        .split('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Groups selected for `token`: the groups that name it, or else the `*` groups.
fn select<'a>(groups: &'a [Group], token: &str) -> Vec<&'a Group> {
    let named: Vec<&Group> = groups
        .iter()
        .filter(|g| g.agents.iter().any(|a| a == token))
        .collect();
    if !named.is_empty() {
        return named;
    }
    groups
        .iter()
        .filter(|g| g.agents.iter().any(|a| a == "*"))
        .collect()
}

impl RobotsTxt {
    /// Parses a body. Lenient: unknown and malformed lines are ignored.
    #[must_use]
    pub(crate) fn parse(text: &str) -> Parsed {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut groups: Vec<Group> = Vec::new();
        let mut in_agents = false;
        let mut rule_lines = 0usize;
        // CR, LF and CRLF all end a line; the empty piece between CR and LF is skipped.
        for raw in text.split(['\r', '\n']) {
            let line = truncate_on_char_boundary(raw, MAX_LINE_BYTES);
            let Some((key, value)) = directive(line) else {
                continue;
            };
            match key {
                Key::UserAgent => {
                    if !in_agents {
                        groups.push(Group::default());
                    }
                    in_agents = true;
                    if let Some(group) = groups.last_mut() {
                        group.agents.push(product_token(value));
                    }
                }
                Key::Allow | Key::Disallow => {
                    in_agents = false;
                    rule_lines += 1;
                    if rule_lines > MAX_RULE_LINES {
                        return Parsed::TooComplex("too many robots.txt rules");
                    }
                    // An empty Disallow allows everything: it adds no rule.
                    if value.is_empty() {
                        continue;
                    }
                    let (pattern, specificity) = normalize_pattern(value);
                    if specificity > MAX_PATTERN_BYTES {
                        return Parsed::TooComplex("robots.txt pattern too long");
                    }
                    // A rule before any User-agent line has no group and is ignored.
                    if let Some(group) = groups.last_mut() {
                        group.rules.push(Rule {
                            allow: key == Key::Allow,
                            pattern,
                            specificity,
                        });
                    }
                }
                Key::CrawlDelay => {
                    // A rule-type line: it ends the agent list, like Allow and Disallow.
                    in_agents = false;
                    if let Some(group) = groups.last_mut()
                        && group.crawl_delay.is_none()
                    {
                        group.crawl_delay = parse_delay(value);
                    }
                }
                Key::Other => {}
            }
        }
        Parsed::Rules(RobotsTxt { groups, rule_lines })
    }

    /// `true` if the file has at least one Allow or Disallow line.
    #[must_use]
    pub(crate) fn has_rules(&self) -> bool {
        self.rule_lines > 0
    }

    /// Crawl-delay of the first selected group that sets one, capped at 60 s.
    #[must_use]
    pub(crate) fn crawl_delay(&self, token: &str) -> Option<Duration> {
        select(&self.groups, token)
            .into_iter()
            .find_map(|g| g.crawl_delay)
    }

    /// `true` if `token` may fetch `path_and_query` (raw, as in the URL).
    /// `/robots.txt` is always allowed. Longest match wins; Allow wins ties.
    #[must_use]
    pub(crate) fn allows(&self, path_and_query: &[u8], token: &str) -> bool {
        let path = percent_normalize(path_and_query);
        if path == b"/robots.txt" {
            return true;
        }
        if path.len() > MAX_MATCH_PATH_BYTES {
            return false;
        }
        let mut best: Option<(usize, bool)> = None;
        for group in select(&self.groups, token) {
            for rule in &group.rules {
                if !glob_match(&rule.pattern, &path) {
                    continue;
                }
                best = match best {
                    None => Some((rule.specificity, rule.allow)),
                    Some((len, allow)) => {
                        if rule.specificity > len || (rule.specificity == len && rule.allow) {
                            Some((rule.specificity, rule.allow))
                        } else {
                            Some((len, allow))
                        }
                    }
                };
            }
        }
        best.is_none_or(|(_, allow)| allow)
    }
}

/// Cuts `s` to at most `max` bytes without splitting a character.
fn truncate_on_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Key and value of one line, or `None` for blank and unparseable lines. A
/// `:` separates key and value; without one, the first whitespace does.
fn directive(line: &str) -> Option<(Key, &str)> {
    let line = line.split('#').next().unwrap_or("").trim();
    if line.is_empty() {
        return None;
    }
    let colon = line.find(':');
    let space = line.find(char::is_whitespace);
    let (raw_key, value) = match (colon, space) {
        (Some(c), s) if s.is_none_or(|s| c < s) => (&line[..c], line[c + 1..].trim()),
        _ => {
            let (k, v) = line.split_once(char::is_whitespace)?;
            (k, v.trim())
        }
    };
    let key = match raw_key.trim().to_ascii_lowercase().as_str() {
        "user-agent" => Key::UserAgent,
        "allow" => Key::Allow,
        // Common typos, read as disallow.
        "disallow" | "disalow" | "dissallow" => Key::Disallow,
        "crawl-delay" => Key::CrawlDelay,
        _ => Key::Other,
    };
    Some((key, value))
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex_digit(n: u8) -> u8 {
    b"0123456789ABCDEF"[usize::from(n & 0x0f)]
}

/// Percent-encoding normal form, applied to both patterns and paths: escapes of
/// unreserved bytes are decoded, other escapes use upper-case hex, and bytes
/// that must be escaped (space, controls, non-ASCII) are escaped.
fn percent_normalize(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            let v = h * 16 + l;
            if v.is_ascii_alphanumeric() || matches!(v, b'-' | b'.' | b'_' | b'~') {
                out.push(v);
            } else {
                out.extend_from_slice(&[b'%', hex_digit(h), hex_digit(l)]);
            }
            i += 3;
            continue;
        }
        if c <= 0x20 || c >= 0x7f {
            out.extend_from_slice(&[b'%', hex_digit(c >> 4), hex_digit(c)]);
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// Normal form of a pattern, and its specificity. A trailing `$` anchors the
/// end; without it a `*` is appended. Consecutive `*` collapse to one.
fn normalize_pattern(value: &str) -> (Vec<u8>, usize) {
    let (body, anchored) = match value.strip_suffix('$') {
        Some(body) => (body, true),
        None => (value, false),
    };
    let mut out = Vec::new();
    let mut prev_star = false;
    for b in percent_normalize(body.as_bytes()) {
        if b == b'*' {
            if prev_star {
                continue;
            }
            prev_star = true;
        } else {
            prev_star = false;
        }
        out.push(b);
    }
    let specificity = out.len();
    if !anchored && !prev_star {
        out.push(b'*');
    }
    (out, specificity)
}

/// Full-length glob match, `*` matching any run of bytes. Single backtrack
/// point (classic two-pointer), so no exponential blow-up.
fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while t < text.len() {
        if p < pat.len() && pat[p] == b'*' {
            star = Some(p);
            p += 1;
            mark = t;
        } else if p < pat.len() && pat[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some(s) = star {
            p = s + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// Seconds, capped at 60 s. Negative and NaN values are ignored.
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
    use std::fmt::Write;
    use std::time::{Duration, Instant};

    use proptest::prelude::*;

    use super::{Parsed, RobotsTxt, glob_match, product_token};

    fn rules(body: &str) -> RobotsTxt {
        match RobotsTxt::parse(body) {
            Parsed::Rules(r) => r,
            Parsed::TooComplex(reason) => panic!("unexpected bound: {reason}"),
        }
    }

    const UA: &str = "marauders-map";

    #[test]
    fn bom_is_stripped() {
        let r = rules("\u{feff}User-agent: *\nDisallow: /x\n");
        assert!(!r.allows(b"/x", UA));
        assert!(r.allows(b"/y", UA));
    }

    #[test]
    fn cr_only_and_crlf_line_endings() {
        let cr = rules("User-agent: *\rDisallow: /x\r");
        assert!(!cr.allows(b"/x", UA));
        let crlf = rules("User-agent: *\r\nDisallow: /x\r\n");
        assert!(!crlf.allows(b"/x", UA));
        assert!(crlf.allows(b"/y", UA));
    }

    #[test]
    fn missing_colon_uses_whitespace_separator() {
        let r = rules("User-agent *\nDisallow /x\n");
        assert!(!r.allows(b"/x", UA));
    }

    #[test]
    fn common_typos_read_as_disallow() {
        let r = rules("User-agent: *\ndisalow: /x\ndissallow: /y\n");
        assert!(!r.allows(b"/x", UA));
        assert!(!r.allows(b"/y", UA));
    }

    #[test]
    fn long_multibyte_line_then_more_lines_still_parse() {
        // 17 KB of 2-byte characters in a comment, then real rules.
        let long = "é".repeat(8500);
        let body = format!("# {long}\nUser-agent: *\nDisallow: /after\n");
        let r = rules(&body);
        assert!(!r.allows(b"/after", UA));
        assert!(r.allows(b"/before", UA));
    }

    #[test]
    fn hostile_wildcards_over_500kib_fail_closed_fast() {
        let mut body = String::from("User-agent: *\n");
        while body.len() < 500 * 1024 {
            body.push_str("Disallow: /*a*a*a*a*a*a*a*a*b\n");
        }
        let start = Instant::now();
        let parsed = RobotsTxt::parse(&body);
        assert!(matches!(parsed, Parsed::TooComplex(_)));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn wildcard_matching_is_fast_on_hostile_patterns() {
        // Under the rule bound, each rule is a long run of `*a` against a long path.
        let mut body = String::from("User-agent: *\n");
        for _ in 0..200 {
            let _ = writeln!(body, "Disallow: /{}b", "*a".repeat(100));
        }
        let r = rules(&body);
        let path = format!("/{}", "a".repeat(2000));
        let start = Instant::now();
        assert!(r.allows(path.as_bytes(), UA));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn bot2_token_cut_the_same_way_as_configured_agent() {
        assert_eq!(product_token("bot2/1.0"), "bot2");
        assert_eq!(product_token("marauders-map/1.0 (+x)"), "marauders-map");
        let r = rules("User-agent: bot2\nDisallow: /x\n");
        assert!(!r.allows(b"/x", &product_token("bot2/1.0")));
        let r = rules("User-agent: marauders-map/1.0\nDisallow: /x\n");
        assert!(!r.allows(b"/x", &product_token("marauders-map/2.0")));
    }

    #[test]
    fn split_groups_for_one_agent_are_merged() {
        let body = "User-agent: bot2\nUser-agent: marauders-map\nDisallow: /x\n\nUser-agent: bot2\nDisallow: /y\n";
        let r = rules(body);
        assert!(!r.allows(b"/x", "bot2"));
        assert!(!r.allows(b"/y", "bot2"));
        assert!(!r.allows(b"/x", UA));
        assert!(r.allows(b"/y", UA));
    }

    #[test]
    fn unknown_line_does_not_split_a_group() {
        let body = "User-agent: other\nSitemap: https://x.test/s.xml\nUser-agent: marauders-map\nFoo: bar\nDisallow: /z\n";
        let r = rules(body);
        assert!(!r.allows(b"/z", UA));
    }

    #[test]
    fn longest_match_wins_and_allow_wins_ties() {
        let r = rules("User-agent: *\nDisallow: /a\nAllow: /a/b\n");
        assert!(r.allows(b"/a/b/c", UA));
        assert!(!r.allows(b"/a/c", UA));
        let tie = rules("User-agent: *\nAllow: /x\nDisallow: /x\n");
        assert!(tie.allows(b"/x", UA));
    }

    #[test]
    fn wildcard_and_end_anchor() {
        let r = rules("User-agent: *\nDisallow: /*.pdf$\n");
        assert!(!r.allows(b"/a/b.pdf", UA));
        assert!(r.allows(b"/a/b.pdf?x=1", UA));
    }

    #[test]
    fn robots_txt_is_always_allowed() {
        let r = rules("User-agent: *\nDisallow: /\n");
        assert!(r.allows(b"/robots.txt", UA));
        assert!(!r.allows(b"/other", UA));
    }

    #[test]
    fn percent_encoding_is_compared_consistently() {
        let r = rules("User-agent: *\nDisallow: /%7Efoo\nDisallow: /caf\u{e9}\n");
        assert!(!r.allows(b"/~foo", UA));
        assert!(!r.allows(b"/%7efoo/x", UA));
        assert!(!r.allows(b"/caf%C3%A9", UA));
    }

    #[test]
    fn crawl_delay_uses_group_selection() {
        let body = "User-agent: marauders-map\nCrawl-delay: 7\n\nUser-agent: *\nCrawl-delay: 3\n";
        let r = rules(body);
        assert_eq!(r.crawl_delay(UA), Some(Duration::from_secs(7)));
        assert_eq!(r.crawl_delay("other"), Some(Duration::from_secs(3)));
        let named_without =
            rules("User-agent: marauders-map\nDisallow: /x\n\nUser-agent: *\nCrawl-delay: 3\n");
        assert_eq!(named_without.crawl_delay(UA), None);
        assert_eq!(
            rules("User-agent: *\nCrawl-delay: nan\n").crawl_delay("x"),
            None
        );
        assert_eq!(
            rules("User-agent: *\nCrawl-delay: 3600\n").crawl_delay("x"),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn empty_disallow_allows_all_and_rule_before_agent_is_ignored() {
        let r = rules("Disallow: /ignored\nUser-agent: *\nDisallow:\n");
        assert!(r.allows(b"/ignored", UA));
        assert!(r.has_rules());
    }

    #[test]
    fn rule_count_bound_fails_closed() {
        let mut body = String::from("User-agent: *\n");
        for i in 0..=1000 {
            let _ = writeln!(body, "Disallow: /p{i}");
        }
        assert!(matches!(RobotsTxt::parse(&body), Parsed::TooComplex(_)));
    }

    #[test]
    fn pattern_length_bound_fails_closed() {
        let body = format!("User-agent: *\nDisallow: /{}\n", "x".repeat(600));
        assert!(matches!(RobotsTxt::parse(&body), Parsed::TooComplex(_)));
    }

    #[test]
    fn glob_match_basics() {
        assert!(glob_match(b"/a*", b"/abc*"));
        assert!(glob_match(b"*", b""));
        assert!(!glob_match(b"/a", b"/ab"));
    }

    proptest! {
        #[test]
        fn arbitrary_text_never_panics(text in any::<String>(), path in any::<String>()) {
            if let Parsed::Rules(r) = RobotsTxt::parse(&text) {
                let _ = r.allows(path.as_bytes(), "bot");
                let _ = r.crawl_delay("bot");
                let _ = r.has_rules();
            }
        }

        #[test]
        fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..4096), path in proptest::collection::vec(any::<u8>(), 0..512)) {
            let text = String::from_utf8_lossy(&bytes);
            if let Parsed::Rules(r) = RobotsTxt::parse(&text) {
                let _ = r.allows(&path, "marauders-map");
                let _ = r.crawl_delay("marauders-map");
            }
        }
    }
}
