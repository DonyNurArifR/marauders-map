//! Fetch pipeline tests (PLAN 4.5, 4.9.5, 4.21, 4.22). Loopback tests run
//! against the Python test server (PLAN 9.5) with SSRF allowed and robots
//! ignored; that is the only place these settings are used. The rest inject
//! a fake resolver and transport, so they touch no network.

#[path = "../../../../tests/rust/server.rs"]
mod server;

use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use url::Url;

use super::{Pause, TokioPause, fetch, fetch_with};
use crate::config::{Config, ConfigBuilder, RobotsMode, SsrfMode};
use crate::error::Error;
use crate::guard::RunGuard;
use crate::guard::pinning::{BoxFuture, Transport};
use crate::resolver::Resolver;
use crate::runtime::block_on;
use crate::test_support::{FakeTransport, MapResolver};
use crate::types::{FetchPlan, SiteKind, SkipReason, StopReason};
use server::TestServer;

/// Config for loopback tests: SSRF allowed, robots ignored, no per-host
/// spacing, short retry backoff.
fn live() -> ConfigBuilder {
    Config::builder()
        .robots(RobotsMode::Ignore)
        .ssrf(SsrfMode::Allow)
        .per_host_delay(Duration::ZERO)
        .retry_backoff(Duration::from_millis(10))
        .connect_timeout(Duration::from_secs(1))
}

fn live_cfg() -> Config {
    live().build().unwrap()
}

fn url(s: &TestServer, path: &str) -> Url {
    Url::parse(&s.url(path)).unwrap()
}

/// Records every requested pause and returns at once.
#[derive(Default)]
struct RecordingPause {
    calls: Mutex<Vec<Duration>>,
}

impl RecordingPause {
    fn calls(&self) -> Vec<Duration> {
        self.calls.lock().unwrap().clone()
    }
}

impl Pause for RecordingPause {
    fn pause(&self, d: Duration) -> BoxFuture<'_, ()> {
        self.calls.lock().unwrap().push(d);
        Box::pin(async {})
    }
}

fn hits(s: &TestServer) -> String {
    s.get("/__hits").text()
}

#[test]
fn fetch_returns_body_and_status() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/static/"), &live_cfg()).unwrap();
    assert_eq!(r.status, 200);
    assert!(
        r.body
            .as_deref()
            .is_some_and(|b| b.contains("Placeholder article"))
    );
    assert!(matches!(r.plan, FetchPlan::UseHttp));
    assert!(!r.from_cache);
}

#[test]
fn timeout_returns_timeout_error() {
    let s = TestServer::start();
    let cfg = live()
        .total_timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let err = fetch(&url(&s, "/slow?ms=3000"), &cfg).unwrap_err();
    assert!(matches!(err, Error::Timeout(_)), "got {err:?}");
}

#[test]
fn body_over_cap_returns_error() {
    let s = TestServer::start();
    let cfg = live().max_body_bytes(64 * 1024).build().unwrap();
    let err = fetch(&url(&s, "/oversize"), &cfg).unwrap_err();
    assert!(matches!(err, Error::BodyTooLarge(65_536)), "got {err:?}");
}

#[test]
fn redirect_chain_followed_up_to_limit() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/redirect/5"), &live_cfg()).unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(r.final_url.path(), "/f/static/");
    assert!(r.body.is_some());
}

#[test]
fn redirect_over_limit_returns_redirect_limit_stop() {
    let s = TestServer::start();
    let cfg = live().max_redirects(4).build().unwrap();
    let r = fetch(&url(&s, "/redirect/5"), &cfg).unwrap();
    assert!(
        matches!(
            r.plan,
            FetchPlan::StopAndReport {
                reason: StopReason::RedirectLimit
            }
        ),
        "plan {:?}",
        r.plan
    );
    assert!(r.body.is_none());
}

#[test]
fn cookie_set_by_first_response_sent_on_second() {
    let s = TestServer::start();
    let guard = RunGuard::with_reqwest(live_cfg()).unwrap();
    let first = block_on(fetch_with(&guard, &TokioPause, &url(&s, "/cookie/set")))
        .unwrap()
        .unwrap();
    assert_eq!(first.status, 200);
    let second = block_on(fetch_with(
        &guard,
        &TokioPause,
        &url(&s, "/cookie/check?name=sid&value=synthetic"),
    ))
    .unwrap()
    .unwrap();
    assert_eq!(
        second.status, 200,
        "cookie was not sent on the second request"
    );
}

#[test]
fn cookies_not_shared_across_fetch_calls() {
    let s = TestServer::start();
    let _ = fetch(&url(&s, "/cookie/set"), &live_cfg()).unwrap();
    let r = fetch(
        &url(&s, "/cookie/check?name=sid&value=synthetic"),
        &live_cfg(),
    )
    .unwrap();
    assert_eq!(
        r.status, 403,
        "cookie leaked into an independent fetch call"
    );
}

#[test]
fn gzip_body_decodes() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/gzip/static"), &live_cfg()).unwrap();
    assert_eq!(r.status, 200);
    assert!(
        r.body
            .as_deref()
            .is_some_and(|b| b.contains("Placeholder article"))
    );
}

#[test]
fn charset_from_header_used() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/charset_header_cp1252/"), &live_cfg()).unwrap();
    let body = r.body.unwrap_or_default();
    assert!(body.contains("€12.50"), "body: {body}");
    assert!(body.contains("“like this”"), "body: {body}");
    assert!(r.warnings.iter().all(|w| !w.contains("lossy")));
}

#[test]
fn charset_from_meta_used() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/charset_meta/"), &live_cfg()).unwrap();
    let body = r.body.unwrap_or_default();
    assert!(body.contains("€12.50"), "body: {body}");
    assert!(body.contains("“like this”"), "body: {body}");
}

#[test]
fn invalid_utf8_sets_warning() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/invalid_utf8/"), &live_cfg()).unwrap();
    assert!(
        r.warnings
            .iter()
            .any(|w| w == "charset fell back to lossy UTF-8"),
        "warnings: {:?}",
        r.warnings
    );
    assert!(r.body.unwrap_or_default().contains('\u{FFFD}'));
}

#[test]
fn retries_on_503_then_success() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/flaky_503_then_200/"), &live_cfg()).unwrap();
    assert_eq!(r.status, 200);
    assert!(
        hits(&s).contains("\"/f/flaky_503_then_200/\": 2"),
        "{}",
        hits(&s)
    );
}

#[test]
fn no_retry_on_403() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/forbidden_403/"), &live_cfg()).unwrap();
    assert_eq!(r.status, 403);
    assert!(matches!(
        r.plan,
        FetchPlan::StopAndReport {
            reason: StopReason::Forbidden
        }
    ));
    assert!(
        hits(&s).contains("\"/f/forbidden_403/\": 1"),
        "{}",
        hits(&s)
    );
}

#[test]
fn no_retry_on_429() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/rate_limited_429/"), &live_cfg()).unwrap();
    assert_eq!(r.status, 429);
    assert!(matches!(
        r.plan,
        FetchPlan::StopAndReport {
            reason: StopReason::RateLimited { .. }
        }
    ));
    assert!(
        hits(&s).contains("\"/f/rate_limited_429/\": 1"),
        "{}",
        hits(&s)
    );
}

#[test]
fn retry_after_honored_capped_at_60s() {
    let s = TestServer::start();
    // A 60 s wait needs more than 60 s of budget to be taken (4.22).
    let long = live()
        .total_timeout(Duration::from_secs(120))
        .build()
        .unwrap();
    let guard = RunGuard::with_reqwest(long.clone()).unwrap();
    let pause = RecordingPause::default();
    let r = block_on(fetch_with(
        &guard,
        &pause,
        &url(&s, "/flaky503/?retry_after=86400"),
    ))
    .unwrap()
    .unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(pause.calls(), vec![Duration::from_secs(60)]);

    let s2 = TestServer::start();
    let pause2 = RecordingPause::default();
    let guard2 = RunGuard::with_reqwest(long).unwrap();
    let r2 = block_on(fetch_with(
        &guard2,
        &pause2,
        &url(&s2, "/flaky503/?retry_after=2"),
    ))
    .unwrap()
    .unwrap();
    assert_eq!(r2.status, 200);
    assert_eq!(pause2.calls(), vec![Duration::from_secs(2)]);
}

#[test]
fn retries_within_attempt_budget() {
    let s = TestServer::start();
    let cfg = live().retries(2).build().unwrap();
    let r = fetch(&url(&s, "/f/always_503/"), &cfg).unwrap();
    assert_eq!(r.status, 503);
    assert!(
        matches!(
            r.plan,
            FetchPlan::StopAndReport {
                reason: StopReason::ServerError { status: 503 }
            }
        ),
        "plan {:?}",
        r.plan
    );
    assert!(hits(&s).contains("\"/f/always_503/\": 3"), "{}", hits(&s));
}

#[test]
fn total_timeout_spans_retries() {
    let s = TestServer::start();
    let cfg = live()
        .connect_timeout(Duration::from_secs(1))
        .total_timeout(Duration::from_millis(1500))
        .retries(5)
        .build()
        .unwrap();
    let started = Instant::now();
    let r = fetch(&url(&s, "/delayed503?ms=400"), &cfg).unwrap();
    assert_eq!(r.status, 503);
    // Attempt 1 ends near 0.4 s; attempt 2 is allowed, leaving under one
    // connect_timeout for attempt 3, so exactly two attempts are sent.
    assert!(hits(&s).contains("\"/delayed503\": 2"), "{}", hits(&s));
    assert!(started.elapsed() < Duration::from_millis(2500));
}

#[test]
fn redirect_to_private_refused_via_transport_seam() {
    let resolver: Arc<dyn Resolver> = Arc::new(
        MapResolver::default()
            .with("public.test", &["93.184.216.34"])
            .with("internal.test", &["10.0.0.5"]),
    );
    let transport = Arc::new(FakeTransport::default());
    transport.reply(
        "https://public.test/start",
        302,
        &[("Location", "https://internal.test/secret")],
        b"",
    );
    let cfg = Config::builder()
        .robots(RobotsMode::Ignore)
        .build()
        .unwrap();
    let guard = RunGuard::new(cfg, resolver, Arc::clone(&transport) as Arc<dyn Transport>);
    let u = Url::parse("https://public.test/start").unwrap();
    let r = block_on(fetch_with(&guard, &TokioPause, &u))
        .unwrap()
        .unwrap();
    assert_eq!(
        r.plan,
        FetchPlan::StopAndReport {
            reason: StopReason::SsrfBlocked {
                address: "10.0.0.5".to_owned()
            }
        }
    );
    let sent = transport.sent();
    assert_eq!(sent.len(), 1, "the private hop must not be sent: {sent:?}");
    assert_eq!(sent[0].url, "https://public.test/start");
}

#[test]
fn no_env_proxy_used() {
    const CHILD: &str = "MARAUDERS_T23_PROXY_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let s = TestServer::start();
        let r = fetch(&url(&s, "/f/static/"), &live_cfg()).unwrap();
        assert_eq!(r.status, 200);
        return;
    }
    // The environment is set per child process, so no test mutates it.
    let exe = std::env::current_exe().unwrap();
    let dead = "http://127.0.0.1:9";
    let out = Command::new(exe)
        .args(["--exact", "fetch::tests::no_env_proxy_used", "--nocapture"])
        .env(CHILD, "1")
        .env("HTTP_PROXY", dead)
        .env("HTTPS_PROXY", dead)
        .env("ALL_PROXY", dead)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "child failed: {stdout}");
    assert!(stdout.contains("1 passed"), "child did not run: {stdout}");
}

#[test]
fn missing_content_type_warns() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/no_content_type/"), &live_cfg()).unwrap();
    assert!(
        r.warnings
            .iter()
            .any(|w| w == "missing content-type assumed text/html"),
        "warnings: {:?}",
        r.warnings
    );
}

#[test]
fn stream_cap_stops_compression_bomb() {
    let s = TestServer::start();
    let cfg = live().max_body_bytes(64 * 1024).build().unwrap();
    let err = fetch(&url(&s, "/bomb/gzip"), &cfg).unwrap_err();
    assert!(matches!(err, Error::BodyTooLarge(_)), "got {err:?}");
}

#[test]
fn dom_over_limit_returns_extraction_error() {
    let s = TestServer::start();
    let cfg = live().max_dom_nodes(1000).build().unwrap();
    let err = fetch(&url(&s, "/f/dom_bomb/"), &cfg).unwrap_err();
    assert!(matches!(err, Error::Extraction(_)), "got {err:?}");
}

#[test]
fn empty_body_skips_with_no_body() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/empty_body/"), &live_cfg()).unwrap();
    assert!(r.body.is_none());
    assert!(matches!(
        r.plan,
        FetchPlan::Skip {
            reason: SkipReason::EmptyBody
        }
    ));
}

#[test]
fn unsupported_content_type_skips_without_body() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/binary_pdf/"), &live_cfg()).unwrap();
    assert!(r.body.is_none());
    assert_eq!(r.kind, SiteKind::UnsupportedContent);
    assert!(matches!(
        r.plan,
        FetchPlan::Skip {
            reason: SkipReason::UnsupportedContent { ref media_type }
        } if media_type == "application/pdf"
    ));
}

#[test]
fn policy_warning_on_every_result() {
    let s = TestServer::start();
    let r = fetch(&url(&s, "/f/static/"), &live_cfg()).unwrap();
    assert!(
        r.warnings
            .iter()
            .any(|w| w == "robots.txt is ignored (robots = ignore)"),
        "warnings: {:?}",
        r.warnings
    );
    assert!(
        r.warnings
            .iter()
            .any(|w| w == "SSRF guard is disabled (ssrf = allow)")
    );
}

#[test]
fn fetch_inside_runtime_returns_error_not_panic() {
    let u = Url::parse("http://127.0.0.1:1/").unwrap();
    let outer = block_on(async { fetch(&u, &live_cfg()) }).unwrap();
    assert!(matches!(outer, Err(Error::Internal(_))));
}

#[test]
fn non_http_scheme_is_invalid_url() {
    let u = Url::parse("ftp://example.test/").unwrap();
    let err = fetch(&u, &live_cfg()).unwrap_err();
    assert!(matches!(err, Error::InvalidUrl(_)), "got {err:?}");
}

#[test]
fn same_host_fetches_spaced_by_per_host_delay() {
    let s = TestServer::start();
    let cfg = live()
        .per_host_delay(Duration::from_millis(300))
        .build()
        .unwrap();
    let started = Instant::now();
    let _ = fetch(&url(&s, "/f/static/"), &cfg).unwrap();
    let _ = fetch(&url(&s, "/f/static/"), &cfg).unwrap();
    assert!(started.elapsed() >= Duration::from_millis(300));
}
