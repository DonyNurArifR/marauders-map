//! Site classification (PLAN 4.6.2 rule table, first match wins). Owner: rust-extract.
//!
//! [`classify`] builds a [`Facts`] record from the response and its measured
//! signals, then [`matched_rule`] walks the table in order. The rule number
//! that matched is kept in [`Rule`], so the tests can name it.

use crate::challenge::{self, Detection};
use crate::types::{ResponseParts, Signals, SiteKind};

/// Visible text below this many characters counts as "little text" (4.6.1).
pub(crate) const LITTLE_TEXT: usize = 200;

/// Rule numbers of the 4.6.2 table. `R04b` is row 4b.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    R01,
    R02,
    R03,
    R04,
    R04b,
    R05,
    R06,
    R07,
    R08,
    R09,
    R10,
    R11,
    R12,
}

/// The inputs of the rule table. All fields are plain values, so the table
/// can be tested without a page.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Facts {
    /// Result of the 4.7 checks, run first.
    pub challenge: Option<Detection>,
    pub status: u16,
    /// A `Retry-After` header is present.
    pub retry_after: bool,
    pub little: bool,
    pub login: bool,
    /// `has_next_data`, `has_nuxt_data` or `has_sveltekit_data`.
    pub embedded: bool,
    pub mount: bool,
    pub php: bool,
    pub scripts: usize,
}

/// Returns the first row of the 4.6.2 table that matches.
pub(crate) fn matched_rule(f: &Facts) -> Rule {
    // Rule 1 and rule 2: the 4.7 checks, in their order.
    match f.challenge {
        Some(Detection::Challenge { .. }) => return Rule::R01,
        Some(Detection::Captcha { .. }) => return Rule::R02,
        None => {}
    }
    if f.status == 403 {
        return Rule::R03;
    }
    if f.status == 429 || (f.status == 503 && f.retry_after) {
        return Rule::R04;
    }
    if (500..=599).contains(&f.status) {
        return Rule::R04b;
    }
    if f.login && f.little {
        return Rule::R05;
    }
    if f.embedded {
        return Rule::R06;
    }
    if f.mount && f.little && f.scripts >= 3 {
        return Rule::R07;
    }
    if f.php && !f.little {
        return Rule::R08;
    }
    if !f.little && f.scripts >= 1 {
        return Rule::R09;
    }
    if !f.little && f.scripts == 0 {
        return Rule::R10;
    }
    if f.little {
        // Rule 7 has already returned, so this is "little text, not rule 7".
        return Rule::R11;
    }
    Rule::R12
}

/// Maps a matched rule to its [`SiteKind`].
pub(crate) fn kind_for(rule: Rule) -> SiteKind {
    match rule {
        Rule::R01 => SiteKind::Challenge,
        Rule::R02 => SiteKind::Captcha,
        Rule::R03 | Rule::R04 | Rule::R04b => SiteKind::Blocked,
        Rule::R05 => SiteKind::LoginRequired,
        Rule::R06 => SiteKind::EmbeddedJson,
        Rule::R07 => SiteKind::ClientRendered,
        Rule::R08 => SiteKind::Php,
        Rule::R09 => SiteKind::ServerRendered,
        Rule::R10 => SiteKind::Static,
        Rule::R11 | Rule::R12 => SiteKind::Unknown,
    }
}

/// Builds the rule facts from a response and its measured signals.
pub(crate) fn facts(parts: &ResponseParts, signals: &Signals) -> Facts {
    Facts {
        challenge: challenge::detect(parts, signals),
        status: parts.status,
        retry_after: header_value(parts.headers, "retry-after").is_some(),
        little: signals.visible_text_len < LITTLE_TEXT,
        login: signals.login_markers,
        embedded: signals.has_next_data || signals.has_nuxt_data || signals.has_sveltekit_data,
        mount: signals.mount_point,
        php: signals.php_markers,
        scripts: signals.script_count,
    }
}

/// Classifies a response (4.6.2). Call after `measure`.
#[must_use]
pub fn classify(parts: &ResponseParts, signals: &Signals) -> SiteKind {
    kind_for(matched_rule(&facts(parts, signals)))
}

/// First value of a header, by name. Names are compared ASCII
/// case-insensitively, so a caller that did not lowercase them still matches.
pub(crate) fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measure::measure;
    use crate::types::SiteKind;
    use url::Url;

    fn url_at(path: &str) -> Url {
        Url::parse("https://example.test")
            .and_then(|b| b.join(path))
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Measures and classifies a response built from inline strings.
    fn kind(status: u16, path: &str, headers: &[(&str, &str)], body: &str) -> SiteKind {
        let u = url_at(path);
        let hs: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let parts = ResponseParts {
            url: &u,
            status,
            headers: &hs,
            body_text: body,
            content_type: Some("text/html"),
        };
        let signals = measure(&parts);
        classify(&parts, &signals)
    }

    fn long_text() -> String {
        "Synthetic paragraph. ".repeat(20)
    }

    fn page(body_inner: &str) -> String {
        format!("<html><body>{body_inner}</body></html>")
    }

    #[test]
    fn rule_01_challenge() {
        let body = page("<p>x</p>");
        assert_eq!(
            kind(503, "/", &[("cf-mitigated", "challenge")], &body),
            SiteKind::Challenge
        );
    }

    #[test]
    fn rule_02_captcha() {
        let body = page(&format!(
            "<p>{}</p><script src=\"https://js.hcaptcha.com/1/api.js\"></script>",
            long_text()
        ));
        assert_eq!(kind(200, "/", &[], &body), SiteKind::Captcha);
    }

    #[test]
    fn rule_03_forbidden() {
        assert_eq!(
            kind(403, "/", &[], &page("<p>Forbidden</p>")),
            SiteKind::Blocked
        );
    }

    #[test]
    fn rule_04_rate_limited() {
        assert_eq!(
            kind(429, "/", &[], &page("<p>slow down</p>")),
            SiteKind::Blocked
        );
        assert_eq!(
            kind(503, "/", &[("retry-after", "120")], &page("<p>busy</p>")),
            SiteKind::Blocked
        );
    }

    #[test]
    fn rule_04b_server_error() {
        for status in [500, 502, 503, 504] {
            assert_eq!(
                kind(status, "/", &[], &page("<p>oops</p>")),
                SiteKind::Blocked,
                "status {status}"
            );
        }
    }

    #[test]
    fn rule_05_login() {
        let body = page("<form><input type=\"password\" name=\"pw\"></form>");
        assert_eq!(kind(200, "/", &[], &body), SiteKind::LoginRequired);
    }

    #[test]
    fn login_marker_needs_status_200() {
        let body = page("<form><input type=\"password\" name=\"pw\"></form>");
        assert_eq!(kind(200, "/", &[], &body), SiteKind::LoginRequired);
        assert_eq!(kind(404, "/", &[], &body), SiteKind::Unknown);
    }

    #[test]
    fn rule_06_embedded_json() {
        assert_eq!(
            kind(
                200,
                "/",
                &[],
                &page("<script id=\"__NEXT_DATA__\">{\"props\":{}}</script>")
            ),
            SiteKind::EmbeddedJson
        );
        assert_eq!(
            kind(200, "/", &[], &page("<script>window.__NUXT__={}</script>")),
            SiteKind::EmbeddedJson
        );
        assert_eq!(
            kind(
                200,
                "/",
                &[],
                &page("<script data-sveltekit-fetched>{}</script>")
            ),
            SiteKind::EmbeddedJson
        );
    }

    #[test]
    fn rule_07_client_rendered() {
        let body = page(
            "<div id=\"root\"></div>\
            <script src=\"/a.js\"></script><script src=\"/b.js\"></script>\
            <script src=\"/c.js\"></script>",
        );
        assert_eq!(kind(200, "/", &[], &body), SiteKind::ClientRendered);
    }

    #[test]
    fn rule_07_needs_three_scripts() {
        let body = page(
            "<div id=\"root\"></div><script src=\"/a.js\"></script><script src=\"/b.js\"></script>",
        );
        assert_eq!(kind(200, "/", &[], &body), SiteKind::Unknown);
    }

    #[test]
    fn rule_08_php() {
        let body = page(&format!(
            "<p>{}</p><form><input type=\"hidden\" name=\"_token\"></form>",
            long_text()
        ));
        assert_eq!(kind(200, "/", &[], &body), SiteKind::Php);
    }

    #[test]
    fn rule_09_server_rendered() {
        let body = page(&format!(
            "<p>{}</p><script src=\"/analytics.js\"></script>",
            long_text()
        ));
        assert_eq!(kind(200, "/", &[], &body), SiteKind::ServerRendered);
    }

    #[test]
    fn rule_10_static() {
        assert_eq!(kind(200, "/", &[], &page(&long_text())), SiteKind::Static);
    }

    #[test]
    fn rule_11_short_unknown() {
        assert_eq!(
            kind(200, "/", &[], &page("<p>hello</p>")),
            SiteKind::Unknown
        );
    }

    #[test]
    fn rule_12_fallback() {
        // Rule 12 is the fallback for "anything else". Rules 9, 10 and 11
        // split every measured page (visible text at or above 200 characters
        // with or without scripts, or below it), so no measured input reaches
        // it. This test enumerates the rule facts and checks that none does.
        let mut checked = 0usize;
        for challenge in [None] {
            for status in [200u16, 404] {
                for little in [false, true] {
                    for login in [false, true] {
                        for embedded in [false, true] {
                            for mount in [false, true] {
                                for php in [false, true] {
                                    for scripts in [0usize, 1, 3] {
                                        let f = Facts {
                                            challenge,
                                            status,
                                            retry_after: false,
                                            little,
                                            login,
                                            embedded,
                                            mount,
                                            php,
                                            scripts,
                                        };
                                        assert_ne!(matched_rule(&f), Rule::R12, "{f:?}");
                                        checked += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 2 * 2 * 2 * 2 * 2 * 2 * 3);
    }

    #[test]
    fn rule_order_first_match_wins() {
        // Matches rule 3 (403) and rule 5 (login with little text). Rule 3 wins.
        let body = page("<form><input type=\"password\"></form>");
        assert_eq!(kind(403, "/login", &[], &body), SiteKind::Blocked);
        // Matches rule 1 (challenge header) and rule 3 (403). Rule 1 wins.
        assert_eq!(
            kind(
                403,
                "/",
                &[("cf-mitigated", "challenge")],
                &page("<p>x</p>")
            ),
            SiteKind::Challenge
        );
        // Matches rule 2 (CAPTCHA) and rule 6 (embedded JSON). Rule 2 wins.
        let both = page(
            "<script id=\"__NEXT_DATA__\">{\"props\":{}}</script>\
            <script src=\"https://js.hcaptcha.com/1/api.js\"></script>",
        );
        assert_eq!(kind(200, "/", &[], &both), SiteKind::Captcha);
    }

    /// Rule that matched for a response built from strings (fix round 1).
    fn rule_of(status: u16, headers: &[(&str, &str)], body: &str) -> Rule {
        let u = url_at("/");
        let hs: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let parts = ResponseParts {
            url: &u,
            status,
            headers: &hs,
            body_text: body,
            content_type: Some("text/html"),
        };
        let signals = measure(&parts);
        matched_rule(&facts(&parts, &signals))
    }

    #[test]
    fn rule_05_needs_little_text() {
        // A 200 page with a password field and plenty of text is not a login wall.
        let body = page(&format!(
            "<p>{}</p><form><input type=\"password\"></form>",
            long_text()
        ));
        assert_eq!(rule_of(200, &[], &body), Rule::R10);
        assert_eq!(kind(200, "/", &[], &body), SiteKind::Static);
    }

    #[test]
    fn rule_05_before_rule_06() {
        // Password field and __NEXT_DATA__ on a short page: login wins.
        let body = page(
            "<form><input type=\"password\"></form>\
            <script id=\"__NEXT_DATA__\">{\"props\":{}}</script>",
        );
        assert_eq!(rule_of(200, &[], &body), Rule::R05);
    }

    #[test]
    fn rule_06_before_rule_07() {
        // __NEXT_DATA__ with an empty #root and three scripts: embedded JSON wins.
        let body = page(
            "<div id=\"root\"></div>\
            <script id=\"__NEXT_DATA__\">{\"props\":{}}</script>\
            <script src=\"/a.js\"></script><script src=\"/b.js\"></script>",
        );
        assert_eq!(rule_of(200, &[], &body), Rule::R06);
    }

    #[test]
    fn rule_07_needs_little_text() {
        // Long text, empty #root and three scripts: not a client-rendered shell.
        let body = page(&format!(
            "<p>{}</p><div id=\"root\"></div>\
            <script src=\"/a.js\"></script><script src=\"/b.js\"></script>\
            <script src=\"/c.js\"></script>",
            long_text()
        ));
        assert_eq!(rule_of(200, &[], &body), Rule::R09);
    }

    #[test]
    fn little_text_boundary_199_and_200() {
        let short = page(&format!("<p>{}</p>", "a".repeat(199)));
        assert_eq!(rule_of(200, &[], &short), Rule::R11);
        assert_eq!(kind(200, "/", &[], &short), SiteKind::Unknown);

        let at_limit = page(&format!("<p>{}</p>", "a".repeat(200)));
        assert_eq!(rule_of(200, &[], &at_limit), Rule::R10);
        assert_eq!(kind(200, "/", &[], &at_limit), SiteKind::Static);
    }

    #[test]
    fn rule_04_503_with_retry_after_and_rule_04b_for_500() {
        let body = page("<p>busy</p>");
        assert_eq!(rule_of(503, &[("retry-after", "120")], &body), Rule::R04);
        assert_eq!(rule_of(500, &[], &body), Rule::R04b);
        // 503 without Retry-After is a plain server error, row 4b.
        assert_eq!(rule_of(503, &[], &body), Rule::R04b);
    }

    #[test]
    fn header_value_is_case_insensitive_on_name() {
        let hs = vec![("Retry-After".to_owned(), "5".to_owned())];
        assert_eq!(header_value(&hs, "retry-after"), Some("5"));
        assert_eq!(header_value(&hs, "x-other"), None);
    }
}
