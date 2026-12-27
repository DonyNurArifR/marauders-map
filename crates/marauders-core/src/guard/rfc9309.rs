//! In-house robots.txt parser and matcher, a subset of RFC 9309 (
//! fallback for the `robotstxt` crate). Pure functions, no I/O. Every loop is
//! linear in the input, and the input is bounded: a file over a bound fails
//! closed (the caller disallows the host).

use std::time::Duration;

/// Longer lines are cut at this many bytes, on a character boundary.
pub(crate) const MAX_LINE_BYTES: usize = 4096;
/// Allow and Disallow lines per file. More fails closed.
pub(crate) const MAX_RULE_LINES: usize = 1000;
/// Pattern tokens per rule (matching cost). More fails closed.
pub(crate) const MAX_PATTERN_TOKENS: usize = 512;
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
    /// Normalized pattern. A trailing `Star` is appended unless the pattern is
    /// anchored with `$`, so matching is a full-length match.
    pattern: Vec<Tok>,
    /// Encoded length without the appended `Star`, for "longest match".
    specificity: usize,
}

/// One token of a pattern or a path.
/// `Lit` is one literal byte. `Esc` is one percent-escape that is not an
/// unreserved byte, kept as its byte value (so `%2F` is never `/`). `Star` is a
/// raw `*` wildcard, present only in patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Star,
    Lit(u8),
    Esc(u8),
}

impl Tok {
    /// Length in the encoded form: an escape is three bytes (rule B).
    fn encoded_len(self) -> usize {
        match self {
            Tok::Star | Tok::Lit(_) => 1,
            Tok::Esc(_) => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    UserAgent,
    Allow,
    Disallow,
    CrawlDelay,
    Other,
}

/// Product token of a User-agent value or configured user agent: the leading
/// run of `[A-Za-z0-9_-]`, lowercased. Empty if there is none.
pub(crate) fn product_token(user_agent: &str) -> String {
    let trimmed = user_agent.trim_start();
    if trimmed.starts_with('*') {
        return "*".to_owned();
    }
    trimmed
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect::<String>()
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
                    // The appended `Star` is one token over the written pattern.
                    let appended = usize::from(!value.ends_with('$') && !value.ends_with('*'));
                    if pattern.len() - appended > MAX_PATTERN_TOKENS {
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
                    // Non-agent, non-rule records do not end an agent list (N3).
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
        let path = tokenize(path_and_query, false);
        if path == tokenize(b"/robots.txt", false) {
            return true;
        }
        let selected = select(&self.groups, token);
        // N6: the path bound applies only when the selected group has rules.
        if selected.iter().all(|g| g.rules.is_empty()) {
            return true;
        }
        if path.len() > MAX_MATCH_PATH_BYTES {
            return false;
        }
        let mut best: Option<(usize, bool)> = None;
        for group in selected {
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

/// Key of a directive name: whitespace removed, lowercased. Accepts
/// `User agent`, `Useragent` and the common Disallow typos (N2).
fn key_of(raw: &str) -> Key {
    let name: String = raw
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    match name.as_str() {
        "useragent" | "user-agent" => Key::UserAgent,
        "allow" => Key::Allow,
        "disallow" | "disalow" | "dissallow" | "dissalow" | "diasllow" | "disallaw" => {
            Key::Disallow
        }
        "crawl-delay" => Key::CrawlDelay,
        _ => Key::Other,
    }
}

/// Key and value of one line, or `None` for blank lines. A `:` separates key
/// and value whenever the text before it is a directive name, even with
/// whitespace before the colon (N1). Otherwise the first whitespace separates
/// them, and `User agent <value>` is read as a two-word key.
fn directive(line: &str) -> Option<(Key, &str)> {
    let line = line.split('#').next().unwrap_or("").trim();
    if line.is_empty() {
        return None;
    }
    if let Some(c) = line.find(':')
        && key_of(&line[..c]) != Key::Other
    {
        return Some((key_of(&line[..c]), line[c + 1..].trim()));
    }
    let (first, rest) = line.split_once(char::is_whitespace)?;
    if first.eq_ignore_ascii_case("user")
        && let Some((second, value)) = rest.trim_start().split_once(char::is_whitespace)
        && second.eq_ignore_ascii_case("agent")
    {
        return Some((Key::UserAgent, value.trim()));
    }
    Some((key_of(first), rest.trim()))
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Printable bytes that `url::Url` escapes in a path or query. Raw and
/// escaped forms of these are the same token. `#`, `?` and other reserved
/// bytes are not listed: they stay distinct from their escapes.
fn url_escapes(c: u8) -> bool {
    matches!(c, b'"' | b'\'' | b'<' | b'>' | b'^' | b'`' | b'{' | b'}')
}

/// Tokens of a path or pattern body. Unreserved escapes decode to `Lit`;
/// other escapes and raw bytes that must be escaped (space, controls,
/// non-ASCII, `url_escapes`) become `Esc`, so both sides compare the same encoded form.
/// `*` is a wildcard only when `star_is_wildcard` (patterns).
fn tokenize(bytes: &[u8], star_is_wildcard: bool) -> Vec<Tok> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            let v = h * 16 + l;
            out.push(
                if v.is_ascii_alphanumeric() || matches!(v, b'-' | b'.' | b'_' | b'~') {
                    Tok::Lit(v)
                } else {
                    Tok::Esc(v)
                },
            );
            i += 3;
            continue;
        }
        out.push(if c == b'*' && star_is_wildcard {
            Tok::Star
        } else if c <= 0x20 || c >= 0x7f || url_escapes(c) {
            Tok::Esc(c)
        } else {
            Tok::Lit(c)
        });
        i += 1;
    }
    out
}

/// Normal form of a pattern: its tokens, its specificity in encoded bytes
/// (rule B), and whether it is anchored. A raw trailing `$` anchors the end
/// and is not a token. Consecutive `Star` collapse. A `Star` is appended
/// unless anchored, so matching is a full-length match.
fn normalize_pattern(value: &str) -> (Vec<Tok>, usize) {
    let (body, anchored) = match value.strip_suffix('$') {
        Some(body) => (body, true),
        None => (value, false),
    };
    let mut out: Vec<Tok> = Vec::with_capacity(body.len());
    for tok in tokenize(body.as_bytes(), true) {
        if tok == Tok::Star && out.last() == Some(&Tok::Star) {
            continue;
        }
        out.push(tok);
    }
    let specificity = out.iter().map(|t| t.encoded_len()).sum();
    if !anchored && out.last() != Some(&Tok::Star) {
        out.push(Tok::Star);
    }
    (out, specificity)
}

/// Pattern token against path token. An escaped `*` or `$` in a pattern
/// (N4) matches the literal byte in the path, or the same escape.
fn same(pat: Tok, text: Tok) -> bool {
    match (pat, text) {
        (Tok::Lit(a), Tok::Lit(b)) | (Tok::Esc(a), Tok::Esc(b)) => a == b,
        (Tok::Esc(a), Tok::Lit(b)) => a == b && (a == b'*' || a == b'$'),
        _ => false,
    }
}

/// Full-length glob match over tokens. Single backtrack point (classic
/// two-pointer), so no recursion and no exponential case.
fn glob_match(pat: &[Tok], text: &[Tok]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while t < text.len() {
        match pat.get(p) {
            Some(Tok::Star) => {
                star = Some(p);
                p += 1;
                mark = t;
            }
            Some(&tok) if same(tok, text[t]) => {
                p += 1;
                t += 1;
            }
            _ => match star {
                Some(s) => {
                    p = s + 1;
                    mark += 1;
                    t = mark;
                }
                None => return false,
            },
        }
    }
    while pat.get(p) == Some(&Tok::Star) {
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

    use super::{Parsed, RobotsTxt, glob_match, normalize_pattern, product_token};

    fn rules(body: &str) -> RobotsTxt {
        match RobotsTxt::parse(body) {
            Parsed::Rules(r) => r,
            Parsed::TooComplex(reason) => panic!("unexpected bound: {reason}"),
        }
    }

    const UA: &str = "marauders-scrape";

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
        assert_eq!(
            product_token("marauders-scrape/1.0 (+x)"),
            "marauders-scrape"
        );
        let r = rules("User-agent: bot2\nDisallow: /x\n");
        assert!(!r.allows(b"/x", &product_token("bot2/1.0")));
        let r = rules("User-agent: marauders-scrape/1.0\nDisallow: /x\n");
        assert!(!r.allows(b"/x", &product_token("marauders-scrape/2.0")));
    }

    #[test]
    fn split_groups_for_one_agent_are_merged() {
        let body = "User-agent: bot2\nUser-agent: marauders-scrape\nDisallow: /x\n\nUser-agent: bot2\nDisallow: /y\n";
        let r = rules(body);
        assert!(!r.allows(b"/x", "bot2"));
        assert!(!r.allows(b"/y", "bot2"));
        assert!(!r.allows(b"/x", UA));
        assert!(r.allows(b"/y", UA));
    }

    #[test]
    fn unknown_line_does_not_split_a_group() {
        let body = "User-agent: other\nSitemap: https://x.test/s.xml\nUser-agent: marauders-scrape\nFoo: bar\nDisallow: /z\n";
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
        // A Disallow ends the first group; Crawl-delay alone would not (N3).
        let body = "User-agent: marauders-scrape\nCrawl-delay: 7\nDisallow: /m\n\nUser-agent: *\nCrawl-delay: 3\n";
        let r = rules(body);
        assert_eq!(r.crawl_delay(UA), Some(Duration::from_secs(7)));
        assert_eq!(r.crawl_delay("other"), Some(Duration::from_secs(3)));
        let named_without =
            rules("User-agent: marauders-scrape\nDisallow: /x\n\nUser-agent: *\nCrawl-delay: 3\n");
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
    fn space_before_colon_is_still_a_separator() {
        let r = rules("User-agent : *\nDisallow : /x\n");
        assert!(!r.allows(b"/x", UA));
        assert!(r.allows(b"/y", UA));
    }

    #[test]
    fn user_agent_and_typo_variants_are_accepted() {
        for body in [
            "Useragent: *\nDisalow: /a\n",
            "User agent: *\ndissalow: /b\n",
            "User agent *\ndiasllow /c\n",
            "User-agent: *\ndisallaw: /d\n",
            "User-agent: *\ndissalow /e\n",
        ] {
            let r = rules(body);
            assert!(
                !r.allows(b"/a", UA)
                    || !r.allows(b"/b", UA)
                    || !r.allows(b"/c", UA)
                    || !r.allows(b"/d", UA)
                    || !r.allows(b"/e", UA),
                "{body:?}"
            );
        }
        assert!(!rules("User agent *\ndiasllow /c\n").allows(b"/c", UA));
        assert!(!rules("User-agent: *\ndisallaw: /d\n").allows(b"/d", UA));
        assert!(!rules("Useragent: *\nDisalow: /a\n").allows(b"/a", UA));
        assert!(!rules("User agent: *\ndissalow: /b\n").allows(b"/b", UA));
        assert!(!rules("User-agent: *\ndissalow /e\n").allows(b"/e", UA));
    }

    #[test]
    fn crawl_delay_does_not_end_agent_list() {
        let r = rules(
            "User-agent: marauders-scrape\nCrawl-delay: 7\nUser-agent: other\nDisallow: /x\n",
        );
        assert!(!r.allows(b"/x", UA));
        assert!(!r.allows(b"/x", "other"));
    }

    #[test]
    fn escaped_wildcards_are_literal() {
        let r = rules("User-agent: *\nDisallow: /a%2A\nDisallow: /b%24\nDisallow: /c*d$\n");
        assert!(!r.allows(b"/a*", UA));
        assert!(r.allows(b"/abc", UA));
        assert!(!r.allows(b"/b$", UA));
        assert!(!r.allows(b"/cxxd", UA));
        assert!(r.allows(b"/cxxd/e", UA));
    }

    #[test]
    fn product_token_stops_at_first_invalid_char() {
        assert_eq!(
            product_token("marauders-scrape (+https://x)"),
            "marauders-scrape"
        );
        assert_eq!(product_token("bot2/1.0"), "bot2");
        assert_eq!(product_token("bot 2"), "bot");
        let r = rules("User-agent: bot2 (contact)\nDisallow: /x\n");
        assert!(!r.allows(b"/x", "bot2"));
    }

    #[test]
    fn long_path_is_disallowed_only_when_selected_group_has_rules() {
        let long = format!("/{}", "a".repeat(3000));
        let other_only = rules("User-agent: other\nDisallow: /x\n");
        assert!(other_only.allows(long.as_bytes(), UA));
        let with_rules = rules("User-agent: marauders-scrape\nDisallow: /x\n");
        assert!(!with_rules.allows(long.as_bytes(), UA));
    }

    #[test]
    fn escaped_reserved_slash_does_not_match_allow_slash() {
        let r = rules("User-agent: *\nDisallow: /\nAllow: /public/\n");
        assert!(r.allows(b"/public/x", UA));
        assert!(!r.allows(b"/public%2Fsecret", UA));
    }

    #[test]
    fn escaped_question_mark_does_not_match_allow_query() {
        let r = rules("User-agent: *\nDisallow: /search\nAllow: /search?q=\n");
        assert!(r.allows(b"/search?q=x", UA));
        assert!(!r.allows(b"/search%3Fq=x", UA));
    }

    #[test]
    fn escaped_star_is_literal_and_matches_escape_or_literal() {
        let r = rules("User-agent: *\nDisallow: /a%2A\n");
        assert!(!r.allows(b"/a*", UA));
        assert!(!r.allows(b"/a%2A", UA));
        assert!(r.allows(b"/abc", UA));
    }

    #[test]
    fn non_ascii_counts_encoded_length_for_specificity() {
        let r = rules("User-agent: *\nAllow: /page\nDisallow: /*\u{e9}\n");
        assert!(!r.allows(b"/page/%C3%A9", UA));
        assert!(!r.allows(b"/page/\xc3\xa9", UA));
        assert!(r.allows(b"/page/other", UA));
    }

    /// `path_and_query` exactly as the transport would pass it.
    fn via_url(suffix: &str) -> String {
        let url = url::Url::parse(&format!("http://x.test{suffix}")).unwrap();
        match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_owned(),
        }
    }

    #[test]
    fn url_escaped_bytes_match_raw_and_escaped_rules() {
        let mut failed = Vec::new();
        for c in ['"', '<', '>', '^', '{', '}', '`', '\'', '|', '[', ']'] {
            let escaped = format!("%{:02X}", u32::from(c));
            for prefix in ["/a", "/s?q="] {
                for written in [c.to_string(), escaped.clone()] {
                    let r = rules(&format!("User-agent: *\nDisallow: {prefix}{written}\n"));
                    for request in [c.to_string(), escaped.clone()] {
                        let path = via_url(&format!("{prefix}{request}"));
                        // `|[]` are never escaped by Url and stay distinct.
                        let distinct = "|[]".contains(c) && written != request;
                        if r.allows(path.as_bytes(), UA) != distinct {
                            failed.push(format!("rule {prefix}{written} path {path}"));
                        }
                    }
                }
            }
        }
        assert!(failed.is_empty(), "{failed:#?}");
    }

    #[test]
    fn every_printable_byte_matches_as_url_emits_it() {
        // `#` starts a comment, `%` an escape, `\` becomes `/` in Url.
        for c in (0x21u8..0x7f)
            .map(char::from)
            .filter(|c| !"#%\\".contains(*c))
        {
            for prefix in ["/a", "/s?q="] {
                // The trailing `z` keeps `*` and `$` from being operators.
                let r = rules(&format!("User-agent: *\nDisallow: {prefix}{c}z\n"));
                let path = via_url(&format!("{prefix}{c}z"));
                assert!(!r.allows(path.as_bytes(), UA), "{c:?} {path}");
            }
        }
    }

    #[test]
    fn reserved_bytes_stay_distinct_from_their_escapes() {
        for c in ['/', '?', '&', '=', ':', '@', '!', '(', ')', '+', ',', ';'] {
            let escaped = format!("%{:02X}", u32::from(c));
            let raw_rule = rules(&format!("User-agent: *\nDisallow: /a{c}\n"));
            assert!(
                raw_rule.allows(via_url(&format!("/a{escaped}")).as_bytes(), UA),
                "{c}"
            );
            let esc_rule = rules(&format!("User-agent: *\nDisallow: /a{escaped}\n"));
            assert!(
                esc_rule.allows(via_url(&format!("/a{c}")).as_bytes(), UA),
                "{c}"
            );
        }
        let r = rules("User-agent: *\nDisallow: /a%23\n");
        assert!(r.allows(b"/a#", UA));
    }

    #[test]
    fn pattern_bound_counts_tokens_not_encoded_length() {
        // 100 Cyrillic letters: 200 tokens, 600 encoded bytes.
        let word = "\u{436}".repeat(100);
        let r = rules(&format!("User-agent: *\nDisallow: /{word}\n"));
        assert!(!r.allows(via_url(&format!("/{word}")).as_bytes(), UA));
        assert!(r.allows(b"/other", UA));
    }

    #[test]
    fn glob_match_basics() {
        let pat = |v: &str| normalize_pattern(v).0;
        let txt = |v: &str| super::tokenize(v.as_bytes(), false);
        assert!(glob_match(&pat("/a*"), &txt("/abc")));
        assert!(glob_match(&pat("*"), &txt("")));
        assert!(
            glob_match(&pat("/a"), &txt("/ab")),
            "unanchored pattern is a prefix match"
        );
        assert!(glob_match(&pat("/a$"), &txt("/a")));
        assert!(!glob_match(&pat("/a$"), &txt("/ab")));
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
                let _ = r.allows(&path, "marauders-scrape");
                let _ = r.crawl_delay("marauders-scrape");
            }
        }
    }
}
