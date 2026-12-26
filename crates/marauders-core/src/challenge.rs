//! Challenge and CAPTCHA signals (PLAN 4.7). Owner: rust-extract.
//!
//! [`detect`] checks, in this order, and the first match gives the result:
//! 1. a challenge header from [`CHALLENGE_HEADERS`];
//! 2. a challenge interstitial: status 403 or 503, little visible text, and
//!    one of [`INTERSTITIAL_WORDING`] in the body;
//! 3. a CAPTCHA marker from [`CAPTCHA_SCRIPT_HOSTS`] or [`CAPTCHA_CLASSES`].
//!
//! Rows 1 and 2 are [`Detection::Challenge`] (classification rule 1); row 3
//! is [`Detection::Captcha`] (rule 2). A match means stop and report. Nothing
//! here tries to pass a challenge.

use crate::dom::{elements_outside_template, parse_bounded};
use crate::types::{ResponseParts, Signals};

/// Result of [`detect`]. Signal and provider names come from the tables below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Detection {
    /// Header or interstitial match (4.7 items 1 and 2; rule 1).
    Challenge { signal: &'static str },
    /// CAPTCHA marker match (4.7 item 3; rule 2).
    Captcha { provider: &'static str },
}

/// One row of the challenge header table (4.7 item 1).
///
/// `name` is the lowercase header name. `value` is compared to the header
/// value after trimming, ASCII case-insensitively, and must match exactly.
pub(crate) struct HeaderRule {
    pub name: &'static str,
    pub value: &'static str,
    pub signal: &'static str,
    /// Vendor document that defines the header and value. Read by tests.
    #[allow(dead_code)]
    pub source: &'static str,
}

/// Challenge header table (4.7 item 1). Each row was checked against the
/// vendor document named in `source`, and each has one fixture.
pub(crate) const CHALLENGE_HEADERS: &[HeaderRule] = &[
    HeaderRule {
        name: "cf-mitigated",
        value: "challenge",
        signal: "cf-mitigated",
        source: "https://developers.cloudflare.com/cloudflare-challenges/challenge-types/challenge-pages/detect-response/",
    },
    HeaderRule {
        name: "x-amzn-waf-action",
        value: "challenge",
        signal: "aws-waf-challenge",
        source: "https://docs.aws.amazon.com/waf/latest/developerguide/waf-captcha-and-challenge-actions.html",
    },
    HeaderRule {
        name: "x-amzn-waf-action",
        value: "captcha",
        signal: "aws-waf-captcha",
        source: "https://docs.aws.amazon.com/waf/latest/developerguide/waf-captcha-and-challenge-actions.html",
    },
];

/// Signal name for the interstitial check (4.7 item 2).
pub(crate) const INTERSTITIAL_SIGNAL: &str = "challenge-interstitial";

/// Challenge wording for the interstitial check (4.7 item 2). Lowercase; the
/// body is lowercased before the match. Only phrases that a challenge page
/// uses are listed. Ordinary words such as "access denied" are left out,
/// because they appear on normal 403 pages.
pub(crate) const INTERSTITIAL_WORDING: &[&str] = &[
    "checking your browser before accessing",
    "just a moment...",
    "verify you are human",
    "enable javascript and cookies to continue",
    "ddos protection by",
    "pardon our interruption",
    "please complete the security check",
];

/// CAPTCHA script and iframe hosts (4.7 item 3). Each row is
/// (host, required path prefix, provider). A host matches itself and its
/// subdomains. A row with a path prefix matches only URLs under that path,
/// so an unrelated script on the same domain does not match.
pub(crate) const CAPTCHA_SCRIPT_HOSTS: &[(&str, Option<&str>, &str)] = &[
    ("google.com", Some("/recaptcha/"), "recaptcha"),
    ("gstatic.com", Some("/recaptcha/"), "recaptcha"),
    ("recaptcha.net", Some("/recaptcha/"), "recaptcha"),
    ("hcaptcha.com", None, "hcaptcha"),
    ("challenges.cloudflare.com", None, "turnstile"),
    ("geetest.com", None, "geetest"),
];

/// CAPTCHA element class names (4.7 item 3), matched as whole class tokens.
pub(crate) const CAPTCHA_CLASSES: &[(&str, &str)] = &[
    ("g-recaptcha", "recaptcha"),
    ("h-captcha", "hcaptcha"),
    ("cf-turnstile", "turnstile"),
];

/// Lowercase substrings that every CAPTCHA marker contains. A body without any
/// of them is not parsed for markers. The list must cover every entry above.
const CAPTCHA_PREFILTER: &[&str] = &[
    "recaptcha",
    "hcaptcha",
    "h-captcha",
    "turnstile",
    "challenges.cloudflare.com",
    "geetest",
];

/// Runs the 4.7 checks in order. `signals.visible_text_len` is used by the
/// interstitial check.
pub(crate) fn detect(parts: &ResponseParts, signals: &Signals) -> Option<Detection> {
    if let Some(signal) = challenge_header(parts.headers) {
        return Some(Detection::Challenge { signal });
    }
    if is_interstitial(parts, signals) {
        return Some(Detection::Challenge {
            signal: INTERSTITIAL_SIGNAL,
        });
    }
    captcha_provider(parts.body_text).map(|provider| Detection::Captcha { provider })
}

/// First challenge-table row whose name and value match a response header.
fn challenge_header(headers: &[(String, String)]) -> Option<&'static str> {
    headers.iter().find_map(|(name, value)| {
        let value = value.trim();
        CHALLENGE_HEADERS
            .iter()
            .find(|row| {
                row.name.eq_ignore_ascii_case(name) && value.eq_ignore_ascii_case(row.value)
            })
            .map(|row| row.signal)
    })
}

/// 4.7 item 2: status 403 or 503, under 200 visible characters, and challenge
/// wording in the body (lowercase match).
fn is_interstitial(parts: &ResponseParts, signals: &Signals) -> bool {
    if !matches!(parts.status, 403 | 503) || signals.visible_text_len >= 200 {
        return false;
    }
    let lower = parts.body_text.to_ascii_lowercase();
    INTERSTITIAL_WORDING.iter().any(|w| lower.contains(w))
}

/// 4.7 item 3. Returns the provider of the first CAPTCHA marker in document
/// order. The walk is iterative over the parsed arena, so deep nesting does
/// not recurse.
fn captcha_provider(body: &str) -> Option<&'static str> {
    let lower = body.to_ascii_lowercase();
    // `&#` marks a numeric character reference, which can spell a token in
    // the raw bytes. Named references never spell an ASCII letter run.
    if !CAPTCHA_PREFILTER.iter().any(|f| lower.contains(f)) && !lower.contains("&#") {
        return None;
    }
    let Ok(doc) = parse_bounded(body) else {
        return None;
    };
    for element in elements_outside_template(&doc) {
        let element = element.value();
        if matches!(element.name(), "script" | "iframe")
            && let Some(provider) = element.attr("src").and_then(script_src_provider)
        {
            return Some(provider);
        }
        if let Some(provider) = element.attr("class").and_then(class_provider) {
            return Some(provider);
        }
    }
    None
}

fn class_provider(class: &str) -> Option<&'static str> {
    class.split_ascii_whitespace().find_map(|token| {
        CAPTCHA_CLASSES
            .iter()
            .find(|(name, _)| token == *name)
            .map(|(_, provider)| *provider)
    })
}

/// Matches an absolute `src` against [`CAPTCHA_SCRIPT_HOSTS`]. Relative URLs
/// do not match, because their host is not known here.
fn script_src_provider(src: &str) -> Option<&'static str> {
    let (host, path) = split_absolute_url(src)?;
    CAPTCHA_SCRIPT_HOSTS
        .iter()
        .find(|(domain, prefix, _)| {
            host_matches(&host, domain) && prefix.is_none_or(|p| path.starts_with(p))
        })
        .map(|(_, _, provider)| *provider)
}

/// True when `host` is `domain` or a subdomain of it.
fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|pre| pre.ends_with('.'))
}

/// Lowercase (host, path) of an absolute `http`, `https` or protocol-relative
/// URL. The path is the part before `?` or `#`, and it starts with `/` when
/// the URL has no path.
fn split_absolute_url(src: &str) -> Option<(String, String)> {
    let s = src.trim();
    let rest = ["https://", "http://", "//"].iter().find_map(|scheme| {
        let head = s.get(..scheme.len())?;
        head.eq_ignore_ascii_case(scheme)
            .then(|| s.get(scheme.len()..))
            .flatten()
    })?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, after) = rest.split_at(end);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port
        .split(':')
        .next()
        .unwrap_or(host_port)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let path_end = after.find(['?', '#']).unwrap_or(after.len());
    let path = after.get(..path_end).unwrap_or("");
    let path = if path.is_empty() { "/" } else { path };
    Some((host, path.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::load;
    use url::Url;

    fn signals(visible: usize) -> Signals {
        Signals {
            visible_text_len: visible,
            script_count: 0,
            script_bytes: 0,
            has_next_data: false,
            has_nuxt_data: false,
            has_sveltekit_data: false,
            mount_point: false,
            php_markers: false,
            login_markers: false,
            dom_nodes: 0,
        }
    }

    fn url() -> Url {
        Url::parse("https://example.test/").unwrap_or_else(|e| panic!("{e}"))
    }

    fn parts<'a>(
        url: &'a Url,
        status: u16,
        headers: &'a [(String, String)],
        body: &'a str,
    ) -> ResponseParts<'a> {
        ResponseParts {
            url,
            status,
            headers,
            body_text: body,
            content_type: Some("text/html"),
        }
    }

    /// Runs `detect` on a fixture. Visible text is passed in directly: the
    /// fixtures used here have short bodies, so the interstitial check sees
    /// fewer than 200 characters.
    fn detect_fixture(name: &str) -> Option<Detection> {
        let fx = load(name);
        let parts = fx.parts();
        detect(&parts, &signals(0))
    }

    fn expected_signal(name: &str) -> Option<String> {
        load(name).expected.signal
    }

    fn expected_provider(name: &str) -> Option<String> {
        load(name).expected.provider
    }

    #[test]
    fn challenge_header_cf_mitigated() {
        let name = "challenge_header_cf_mitigated";
        assert_eq!(
            detect_fixture(name),
            Some(Detection::Challenge {
                signal: "cf-mitigated"
            })
        );
        assert_eq!(expected_signal(name).as_deref(), Some("cf-mitigated"));
    }

    #[test]
    fn challenge_header_aws_waf_challenge() {
        assert_eq!(
            detect_fixture("challenge_header_aws_waf_challenge"),
            Some(Detection::Challenge {
                signal: "aws-waf-challenge"
            })
        );
    }

    #[test]
    fn challenge_header_aws_waf_captcha() {
        assert_eq!(
            detect_fixture("challenge_header_aws_waf_captcha"),
            Some(Detection::Challenge {
                signal: "aws-waf-captcha"
            })
        );
    }

    #[test]
    fn challenge_header_value_must_match_exactly() {
        let u = url();
        let headers = vec![("cf-mitigated".to_owned(), "challenged".to_owned())];
        let p = parts(&u, 503, &headers, "<p>x</p>");
        assert_eq!(detect(&p, &signals(0)), None);
    }

    #[test]
    fn challenge_header_value_ignores_case_and_space() {
        let u = url();
        let headers = vec![("cf-mitigated".to_owned(), " Challenge ".to_owned())];
        let p = parts(&u, 503, &headers, "<p>x</p>");
        assert_eq!(
            detect(&p, &signals(0)),
            Some(Detection::Challenge {
                signal: "cf-mitigated"
            })
        );
    }

    #[test]
    fn interstitial_403_challenge_wording() {
        assert_eq!(
            detect_fixture("interstitial_403_challenge_wording"),
            Some(Detection::Challenge {
                signal: INTERSTITIAL_SIGNAL
            })
        );
    }

    #[test]
    fn interstitial_403_without_wording_is_not_a_challenge() {
        let u = url();
        let p = parts(&u, 403, &[], "<h1>Forbidden</h1><p>no challenge here</p>");
        assert_eq!(detect(&p, &signals(20)), None);
    }

    #[test]
    fn interstitial_wording_needs_status_403_or_503() {
        let u = url();
        let p = parts(&u, 200, &[], "<h1>Just a moment...</h1>");
        assert_eq!(detect(&p, &signals(20)), None);
    }

    #[test]
    fn interstitial_limit_is_199_and_200() {
        let u = url();
        let p = parts(&u, 403, &[], "<p>Just a moment...</p>");
        assert_eq!(
            detect(&p, &signals(199)),
            Some(Detection::Challenge {
                signal: INTERSTITIAL_SIGNAL
            })
        );
        assert_eq!(detect(&p, &signals(200)), None);
    }

    #[test]
    fn interstitial_wording_needs_little_visible_text() {
        let u = url();
        let p = parts(&u, 403, &[], "<p>Just a moment...</p>");
        assert_eq!(detect(&p, &signals(200)), None);
    }

    #[test]
    fn interstitial_503_with_wording_is_a_challenge() {
        let u = url();
        let p = parts(
            &u,
            503,
            &[],
            "<p>Checking your browser before accessing</p>",
        );
        assert_eq!(
            detect(&p, &signals(10)),
            Some(Detection::Challenge {
                signal: INTERSTITIAL_SIGNAL
            })
        );
    }

    #[test]
    fn captcha_script_recaptcha() {
        let name = "captcha_script_recaptcha";
        assert_eq!(
            detect_fixture(name),
            Some(Detection::Captcha {
                provider: "recaptcha"
            })
        );
        assert_eq!(expected_provider(name).as_deref(), Some("recaptcha"));
    }

    #[test]
    fn captcha_script_hcaptcha() {
        assert_eq!(
            detect_fixture("captcha_script_hcaptcha"),
            Some(Detection::Captcha {
                provider: "hcaptcha"
            })
        );
    }

    #[test]
    fn captcha_script_turnstile() {
        assert_eq!(
            detect_fixture("captcha_script_turnstile"),
            Some(Detection::Captcha {
                provider: "turnstile"
            })
        );
    }

    #[test]
    fn captcha_class_marker_matches_whole_token() {
        let u = url();
        let body = "<div class=\"form g-recaptcha\"></div>";
        let p = parts(&u, 200, &[], body);
        assert_eq!(
            detect(&p, &signals(300)),
            Some(Detection::Captcha {
                provider: "recaptcha"
            })
        );
        let near = "<div class=\"g-recaptcha-wrapper\"></div>";
        let q = parts(&u, 200, &[], near);
        assert_eq!(detect(&q, &signals(300)), None);
    }

    #[test]
    fn captcha_inside_template_is_ignored() {
        // Template content is inert and is never loaded.
        let u = url();
        let body = "<template><script src=\"https://js.hcaptcha.com/x.js\"></script>\
            <div class=\"g-recaptcha\"></div></template><p>plain</p>";
        let p = parts(&u, 200, &[], body);
        assert_eq!(detect(&p, &signals(300)), None);
    }

    #[test]
    fn class_name_match_is_exact_case() {
        let u = url();
        let body = "<div class=\"G-RECAPTCHA\"></div>";
        let p = parts(&u, 200, &[], body);
        assert_eq!(detect(&p, &signals(300)), None);
    }

    #[test]
    fn entity_encoded_captcha_src_is_detected() {
        // The raw bytes do not contain the host, but the decoded src does.
        let u = url();
        let numeric =
            "<script src=\"https:&#x2F;&#x2F;js.hcaptcha.com&#x2F;1&#x2F;api.js\"></script>";
        let p = parts(&u, 200, &[], numeric);
        assert_eq!(
            detect(&p, &signals(300)),
            Some(Detection::Captcha {
                provider: "hcaptcha"
            })
        );
        let spelled = "<script src=\"https://js.&#104;captcha.com/1/api.js\"></script>";
        let q = parts(&u, 200, &[], spelled);
        assert_eq!(
            detect(&q, &signals(300)),
            Some(Detection::Captcha {
                provider: "hcaptcha"
            })
        );
    }

    #[test]
    fn captcha_script_path_prefix_required() {
        let u = url();
        let body = "<script src=\"https://www.google.com/analytics.js\"></script>";
        let p = parts(&u, 200, &[], body);
        assert_eq!(detect(&p, &signals(300)), None);
    }

    #[test]
    fn captcha_relative_src_does_not_match() {
        let u = url();
        let body = "<script src=\"/recaptcha/api.js\"></script>";
        let p = parts(&u, 200, &[], body);
        assert_eq!(detect(&p, &signals(300)), None);
    }

    #[test]
    fn no_false_positive_on_normal_page() {
        let name = "no_false_positive_on_normal_page";
        let fx = load(name);
        let parts = fx.parts();
        assert_eq!(detect(&parts, &signals(400)), None, "fixture {name}");
    }

    #[test]
    fn recaptcha_on_contact_form_stops_by_spec() {
        // Spec consequence (4.7 item 3): a normal page with a reCAPTCHA
        // widget on its form matches and stops. This documents the rule.
        let u = url();
        let body = "<article><p>Contact us.</p>\
            <form><script src=\"https://www.recaptcha.net/recaptcha/api.js\"></script></form></article>";
        let p = parts(&u, 200, &[], body);
        assert_eq!(
            detect(&p, &signals(300)),
            Some(Detection::Captcha {
                provider: "recaptcha"
            })
        );
    }

    #[test]
    fn hostile_input_no_panic() {
        let u = url();
        let huge = "a".repeat(2_000_000);
        let p = parts(&u, 403, &[], &huge);
        assert_eq!(detect(&p, &signals(0)), None);

        let deep = format!(
            "{}<script src=\"https://js.hcaptcha.com/x.js\"></script>",
            "<div>".repeat(5_000)
        );
        // Over the depth cap: the parse is refused, so no marker is found and nothing panics.
        let q = parts(&u, 200, &[], &deep);
        assert_eq!(detect(&q, &signals(0)), None);
        // Inside the cap the marker is found.
        let shallow = format!(
            "{}<script src=\"https://js.hcaptcha.com/x.js\"></script>",
            "<div>".repeat(100)
        );
        let r0 = parts(&u, 200, &[], &shallow);
        assert_eq!(
            detect(&r0, &signals(0)),
            Some(Detection::Captcha {
                provider: "hcaptcha"
            })
        );

        let odd = "<script src=\"https://[::1\"></script><p>é 日本 \u{0}</p>\
            <script src=\"//recaptcha.net/recaptcha/\u{fffd}\"></script>";
        let r = parts(&u, 200, &[], odd);
        assert_eq!(
            detect(&r, &signals(0)),
            Some(Detection::Captcha {
                provider: "recaptcha"
            })
        );
    }

    #[test]
    fn fixture_expectations_name_a_challenge_or_captcha() {
        for name in [
            "challenge_header_cf_mitigated",
            "challenge_header_aws_waf_challenge",
            "challenge_header_aws_waf_captcha",
            "interstitial_403_challenge_wording",
        ] {
            let fx = load(name);
            assert_eq!(fx.expected.kind, "Challenge", "fixture {name}");
            assert_eq!(
                fx.expected.plan, "StopAndReport:Challenge",
                "fixture {name}"
            );
        }
        for name in [
            "captcha_script_recaptcha",
            "captcha_script_hcaptcha",
            "captcha_script_turnstile",
        ] {
            let fx = load(name);
            assert_eq!(fx.expected.kind, "Captcha", "fixture {name}");
            assert_eq!(fx.expected.plan, "StopAndReport:Captcha", "fixture {name}");
        }
    }

    #[test]
    fn tables_are_consistent() {
        for row in CHALLENGE_HEADERS {
            assert_eq!(row.name, row.name.to_ascii_lowercase());
            assert!(row.source.starts_with("https://"));
        }
        for (host, path, _) in CAPTCHA_SCRIPT_HOSTS {
            let src = format!("https://{host}{}x.js", path.unwrap_or("/"));
            assert!(
                CAPTCHA_PREFILTER.iter().any(|f| src.contains(f)),
                "{src} not covered by prefilter"
            );
        }
        for w in INTERSTITIAL_WORDING {
            assert_eq!(*w, w.to_ascii_lowercase());
        }
    }
}
