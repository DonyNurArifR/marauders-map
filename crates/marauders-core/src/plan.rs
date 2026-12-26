//! Fetch plan from a classified response (PLAN 4.6.2, plan column). Owner: rust-extract.
//!
//! The kind comes from [`crate::classify`]. This module turns it into the
//! next step. A stop never returns a body (4.7), and a body the browser
//! rendered is never sent to the browser again (G67).

use crate::challenge::{self, Detection};
use crate::classify::{LITTLE_TEXT, header_value};
use crate::types::{FetchPlan, ResponseParts, Signals, SiteKind, StopReason};

/// Warning added when the browser's rendered page still has little text.
#[allow(dead_code)] // used by the fetch pipeline (T2.3)
pub(crate) const LITTLE_TEXT_WARNING: &str = "page has little text after rendering";

/// Returns the next step for a response of `kind`.
///
/// `rendered` is true when the body came from the browser. Then rules 7 and
/// 11 do not send the body back to the browser, so the plan is `UseHttp`.
#[must_use]
pub fn plan(kind: SiteKind, parts: &ResponseParts, signals: &Signals, rendered: bool) -> FetchPlan {
    let little = signals.visible_text_len < LITTLE_TEXT;
    match kind {
        SiteKind::Challenge => FetchPlan::StopAndReport {
            reason: StopReason::Challenge {
                signal: challenge_signal(parts, signals),
            },
        },
        SiteKind::Captcha => FetchPlan::StopAndReport {
            reason: StopReason::Captcha {
                provider: captcha_provider(parts, signals),
            },
        },
        SiteKind::Blocked => FetchPlan::StopAndReport {
            reason: blocked_reason(parts),
        },
        SiteKind::LoginRequired => FetchPlan::StopAndReport {
            reason: StopReason::LoginWall,
        },
        SiteKind::ClientRendered if !rendered => FetchPlan::NeedsBrowser {
            reason: "empty mount point with several scripts".to_owned(),
        },
        SiteKind::Unknown if little && !rendered => FetchPlan::NeedsBrowser {
            reason: "little visible text".to_owned(),
        },
        _ => FetchPlan::UseHttp,
    }
}

/// Warning for a page the browser rendered that still has little text. The
/// caller adds it to the result (rule 11, 4.6.2).
#[allow(dead_code)] // used by the fetch pipeline (T2.3)
pub(crate) fn little_text_warning(
    kind: SiteKind,
    signals: &Signals,
    rendered: bool,
) -> Option<&'static str> {
    (rendered && kind == SiteKind::Unknown && signals.visible_text_len < LITTLE_TEXT)
        .then_some(LITTLE_TEXT_WARNING)
}

fn challenge_signal(parts: &ResponseParts, signals: &Signals) -> String {
    match challenge::detect(parts, signals) {
        Some(Detection::Challenge { signal }) => signal.to_owned(),
        _ => "challenge".to_owned(),
    }
}

fn captcha_provider(parts: &ResponseParts, signals: &Signals) -> Option<String> {
    match challenge::detect(parts, signals) {
        Some(Detection::Captcha { provider }) => Some(provider.to_owned()),
        _ => None,
    }
}

/// Reason for a `Blocked` kind, from the status (rules 3, 4 and 4b).
fn blocked_reason(parts: &ResponseParts) -> StopReason {
    let retry_after = header_value(parts.headers, "retry-after");
    match parts.status {
        403 => StopReason::Forbidden,
        429 => StopReason::RateLimited {
            retry_after_secs: retry_after.and_then(parse_seconds),
        },
        503 if retry_after.is_some() => StopReason::RateLimited {
            retry_after_secs: retry_after.and_then(parse_seconds),
        },
        status => StopReason::ServerError { status },
    }
}

/// `Retry-After` as a whole number of seconds. An HTTP date gives `None`.
fn parse_seconds(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::classify;
    use crate::measure::measure;
    use crate::test_fixtures::load;
    use url::Url;

    fn url() -> Url {
        Url::parse("https://example.test/").unwrap_or_else(|e| panic!("{e}"))
    }

    /// Measure, classify and plan a response built from strings.
    fn run(
        status: u16,
        headers: &[(&str, &str)],
        body: &str,
        rendered: bool,
    ) -> (SiteKind, FetchPlan) {
        let u = url();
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
        let kind = classify(&parts, &signals);
        let p = plan(kind, &parts, &signals, rendered);
        (kind, p)
    }

    fn stop(reason: StopReason) -> FetchPlan {
        FetchPlan::StopAndReport { reason }
    }

    fn plan_tag(p: &FetchPlan) -> String {
        match p {
            FetchPlan::UseHttp => "UseHttp".to_owned(),
            FetchPlan::NeedsBrowser { .. } => "NeedsBrowser".to_owned(),
            FetchPlan::Skip { .. } => "Skip".to_owned(),
            FetchPlan::StopAndReport { reason } => {
                let name = match reason {
                    StopReason::Challenge { .. } => "Challenge",
                    StopReason::Captcha { .. } => "Captcha",
                    StopReason::LoginWall => "LoginWall",
                    StopReason::RateLimited { .. } => "RateLimited",
                    StopReason::Forbidden => "Forbidden",
                    StopReason::RobotsDisallowed => "RobotsDisallowed",
                    StopReason::SsrfBlocked { .. } => "SsrfBlocked",
                    StopReason::RedirectLimit => "RedirectLimit",
                    StopReason::ServerError { .. } => "ServerError",
                };
                format!("StopAndReport:{name}")
            }
        }
    }

    #[test]
    fn plan_challenge_carries_signal() {
        let (kind, p) = run(503, &[("cf-mitigated", "challenge")], "<p>x</p>", false);
        assert_eq!(kind, SiteKind::Challenge);
        assert_eq!(
            p,
            stop(StopReason::Challenge {
                signal: "cf-mitigated".to_owned()
            })
        );
    }

    #[test]
    fn plan_captcha_carries_provider() {
        let body = "<script src=\"https://js.hcaptcha.com/1/api.js\"></script>";
        let (kind, p) = run(200, &[], body, false);
        assert_eq!(kind, SiteKind::Captcha);
        assert_eq!(
            p,
            stop(StopReason::Captcha {
                provider: Some("hcaptcha".to_owned())
            })
        );
    }

    #[test]
    fn plan_forbidden_for_403() {
        let (_, p) = run(403, &[], "<p>Forbidden</p>", false);
        assert_eq!(p, stop(StopReason::Forbidden));
    }

    #[test]
    fn plan_rate_limited_for_429_and_503_retry_after() {
        let (_, p) = run(429, &[("retry-after", "30")], "<p>slow</p>", false);
        assert_eq!(
            p,
            stop(StopReason::RateLimited {
                retry_after_secs: Some(30)
            })
        );
        let (_, q) = run(503, &[("retry-after", " 7 ")], "<p>busy</p>", false);
        assert_eq!(
            q,
            stop(StopReason::RateLimited {
                retry_after_secs: Some(7)
            })
        );
    }

    #[test]
    fn plan_rate_limited_http_date_gives_no_seconds() {
        let (_, p) = run(
            429,
            &[("retry-after", "Wed, 21 Oct 2026 07:28:00 GMT")],
            "<p>slow</p>",
            false,
        );
        assert_eq!(
            p,
            stop(StopReason::RateLimited {
                retry_after_secs: None
            })
        );
    }

    #[test]
    fn plan_server_error_keeps_status() {
        let (kind, p) = run(503, &[], "<p>oops</p>", false);
        assert_eq!(kind, SiteKind::Blocked);
        assert_eq!(p, stop(StopReason::ServerError { status: 503 }));
    }

    #[test]
    fn plan_login_wall() {
        let body = "<form><input type=\"password\"></form>";
        let (_, p) = run(200, &[], body, false);
        assert_eq!(p, stop(StopReason::LoginWall));
    }

    #[test]
    fn plan_client_rendered_needs_browser_unless_rendered() {
        let body = "<div id=\"root\"></div><script src=\"/a.js\"></script>\
            <script src=\"/b.js\"></script><script src=\"/c.js\"></script>";
        let (kind, p) = run(200, &[], body, false);
        assert_eq!(kind, SiteKind::ClientRendered);
        assert!(matches!(p, FetchPlan::NeedsBrowser { .. }));
        let (_, q) = run(200, &[], body, true);
        assert_eq!(q, FetchPlan::UseHttp);
    }

    #[test]
    fn short_page_goes_to_browser_then_unknown_warning() {
        let body = "<p>hello</p>";
        let (kind, p) = run(200, &[], body, false);
        assert_eq!(kind, SiteKind::Unknown);
        assert!(matches!(p, FetchPlan::NeedsBrowser { .. }));

        // After the browser renders it, the same short page is not sent back.
        let (kind2, q) = run(200, &[], body, true);
        assert_eq!(kind2, SiteKind::Unknown);
        assert_eq!(q, FetchPlan::UseHttp);

        let u = url();
        let parts = ResponseParts {
            url: &u,
            status: 200,
            headers: &[],
            body_text: body,
            content_type: Some("text/html"),
        };
        let signals = measure(&parts);
        assert_eq!(
            little_text_warning(kind2, &signals, true),
            Some("page has little text after rendering")
        );
        assert_eq!(little_text_warning(kind, &signals, false), None);
    }

    #[test]
    fn other_kinds_use_http() {
        let long = "word ".repeat(100);
        let (kind, p) = run(200, &[], &format!("<p>{long}</p>"), false);
        assert_eq!(kind, SiteKind::Static);
        assert_eq!(p, FetchPlan::UseHttp);
    }

    #[test]
    fn fixtures_match_expected_kind_and_plan() {
        let names = [
            "challenge_header_cf_mitigated",
            "challenge_header_aws_waf_challenge",
            "challenge_header_aws_waf_captcha",
            "interstitial_403_challenge_wording",
            "captcha_script_recaptcha",
            "captcha_script_hcaptcha",
            "captcha_script_turnstile",
            "no_false_positive_on_normal_page",
            "static",
            "server_rendered",
            "php_form",
            "nextjs_pages",
            "nuxt",
            "sveltekit",
            "spa_shell",
            "short_unknown",
            "login_wall",
            "forbidden_403",
            "rate_limited_429",
            "always_503",
            "wordpress_like",
            "nextjs_app_streaming",
            "challenge_header",
            "interstitial_403",
            "captcha_widget",
        ];
        for name in names {
            let fx = load(name);
            let parts = fx.parts();
            let signals = measure(&parts);
            let kind = classify(&parts, &signals);
            let p = plan(kind, &parts, &signals, false);
            assert_eq!(format!("{kind:?}"), fx.expected.kind, "kind of {name}");
            assert_eq!(plan_tag(&p), fx.expected.plan, "plan of {name}");
            match &p {
                FetchPlan::StopAndReport {
                    reason: StopReason::Challenge { signal },
                } => {
                    if let Some(expected) = &fx.expected.signal {
                        assert_eq!(signal, expected, "signal of {name}");
                    }
                }
                FetchPlan::StopAndReport {
                    reason: StopReason::Captcha { provider },
                } => {
                    if let Some(expected) = &fx.expected.provider {
                        assert_eq!(
                            provider.as_deref(),
                            Some(expected.as_str()),
                            "provider of {name}"
                        );
                    }
                }
                _ => {}
            }
        }
    }
}
