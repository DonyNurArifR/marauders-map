//! Fetch pipeline tests. Loopback tests run
//! against the Python test server with SSRF allowed and robots
//! ignored; that is the only place these settings are used. The rest inject
//! a fake resolver and transport, so they touch no network.

#[path = "../../../../tests/rust/server.rs"]
mod server;

use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use url::Url;

use super::{Pause, TokioPause, fetch, fetch_with, retry_after_delay};
use crate::config::{Config, ConfigBuilder, RobotsMode, SsrfMode};
use crate::crawl::HostGate;
use crate::error::Error;
use crate::guard::check_request;
use crate::guard::pinning::{BoxFuture, Transport};
use crate::guard::{PROXY_PINNING_WARNING, RunGuard};
use crate::resolver::Resolver;
use crate::runtime::block_on;
use crate::test_support::{FakeBody, FakeTransport, MapResolver};
use crate::types::{FetchPlan, FetchResult, SiteKind, SkipReason, StopReason};
use server::TestServer;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;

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
    // The 60 s cap is checked on the parser (`retry_after_delay_is_capped_at_60s`).
    // Here the budget is too short to wait, so the 503 comes back at once and
    // the host is held for the capped 60 s, read back from the host registry
    // instead of being waited out.
    let s = TestServer::start();
    let short = live()
        .total_timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let guard = RunGuard::with_reqwest(short).unwrap();
    let pause = RecordingPause::default();
    let target = url(&s, "/flaky503/?retry_after=86400");
    let started = Instant::now();
    let r = block_on(fetch_with(&guard, &pause, &target))
        .unwrap()
        .unwrap();
    assert_eq!(r.status, 503);
    assert!(pause.calls().is_empty(), "no retry is taken without budget");
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_held_for(&target, Duration::from_secs(60));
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
fn redirect_to_private_is_refused_after_hop() {
    // Two public hops succeed; the third hop points at a private address and
    // must be refused by its own check, with nothing sent to it.
    let resolver: Arc<dyn Resolver> = Arc::new(
        MapResolver::default()
            .with("public.test", &["93.184.216.34"])
            .with("second.test", &["93.184.216.35"])
            .with("internal.test", &["10.0.0.5"]),
    );
    let transport = Arc::new(FakeTransport::default());
    transport.reply(
        "https://public.test/start",
        302,
        &[("Location", "https://second.test/middle")],
        b"",
    );
    transport.reply(
        "https://second.test/middle",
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
    let urls: Vec<String> = transport.sent().into_iter().map(|s| s.url).collect();
    assert_eq!(
        urls,
        vec!["https://public.test/start", "https://second.test/middle"],
        "the private hop must not be sent"
    );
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

// ---- Review round 1 (C1, I1 to I6, minors) ----

const HTML: &[u8] = b"<html><head><title>t</title></head><body><p>hello</p></body></html>";

/// Config for fake-transport tests: robots ignored, no spacing, a 120 s budget
/// so long `Retry-After` waits are allowed.
fn fake_cfg() -> ConfigBuilder {
    Config::builder()
        .robots(RobotsMode::Ignore)
        .per_host_delay(Duration::ZERO)
        .retry_backoff(Duration::from_millis(10))
        .connect_timeout(Duration::from_secs(1))
        .total_timeout(Duration::from_secs(120))
}

fn resolver_for(host: &str, addr: &str) -> Arc<dyn Resolver> {
    Arc::new(MapResolver::default().with(host, &[addr]))
}

/// One fetch with a fresh guard over the given fake transport.
fn run_fake(
    cfg: Config,
    transport: &Arc<FakeTransport>,
    resolver: Arc<dyn Resolver>,
    pause: &dyn Pause,
    url: &str,
) -> Result<FetchResult, Error> {
    let guard = RunGuard::new(cfg, resolver, Arc::clone(transport) as Arc<dyn Transport>);
    block_on(fetch_with(&guard, pause, &Url::parse(url).unwrap())).unwrap()
}

#[test]
fn stop_429_text_plain_is_rate_limited() {
    let t = Arc::new(FakeTransport::default());
    t.reply(
        "https://cprev-t1.test/a",
        429,
        &[("Content-Type", "text/plain")],
        b"slow down",
    );
    let r = run_fake(
        fake_cfg().build().unwrap(),
        &t,
        resolver_for("cprev-t1.test", "93.184.216.50"),
        &TokioPause,
        "https://cprev-t1.test/a",
    )
    .unwrap();
    assert!(
        matches!(
            r.plan,
            FetchPlan::StopAndReport {
                reason: StopReason::RateLimited { .. }
            }
        ),
        "plan {:?}",
        r.plan
    );
    assert!(r.body.is_none());
}

type Case<'a> = (&'a str, u16, &'a [(&'a str, &'a str)]);

#[test]
fn stop_empty_body_429_403_503_retry_after() {
    let t = Arc::new(FakeTransport::default());
    let cases: [Case; 3] = [
        ("https://cprev-t2.test/429", 429, &[]),
        ("https://cprev-t2.test/403", 403, &[]),
        ("https://cprev-t2.test/503", 503, &[("Retry-After", "120")]),
    ];
    for (url, status, headers) in cases {
        t.reply(url, status, headers, b"");
        let cfg = fake_cfg().retries(0).build().unwrap();
        let r = run_fake(
            cfg,
            &t,
            resolver_for("cprev-t2.test", "93.184.216.50"),
            &TokioPause,
            url,
        )
        .unwrap();
        assert_eq!(r.status, status);
        assert!(r.body.is_none(), "{url} has a body");
        assert!(
            matches!(r.plan, FetchPlan::StopAndReport { .. }),
            "{url}: plan {:?}",
            r.plan
        );
    }
}

#[test]
fn stop_over_cap_403_is_forbidden_not_too_large() {
    let t = Arc::new(FakeTransport::default());
    t.reply_with(
        "https://cprev-t3.test/big",
        403,
        &[("Content-Type", "text/html")],
        FakeBody::Bytes(vec![b'x'; 128 * 1024]),
    );
    let cfg = fake_cfg().max_body_bytes(64 * 1024).build().unwrap();
    let r = run_fake(
        cfg,
        &t,
        resolver_for("cprev-t3.test", "93.184.216.50"),
        &TokioPause,
        "https://cprev-t3.test/big",
    )
    .unwrap();
    assert!(
        matches!(
            r.plan,
            FetchPlan::StopAndReport {
                reason: StopReason::Forbidden
            }
        ),
        "plan {:?}",
        r.plan
    );
}

#[test]
fn stop_cf_mitigated_text_plain_is_challenge() {
    let t = Arc::new(FakeTransport::default());
    t.reply(
        "https://cprev-t4.test/cf",
        403,
        &[
            ("Content-Type", "text/plain"),
            ("cf-mitigated", "challenge"),
        ],
        b"challenge",
    );
    let r = run_fake(
        fake_cfg().build().unwrap(),
        &t,
        resolver_for("cprev-t4.test", "93.184.216.50"),
        &TokioPause,
        "https://cprev-t4.test/cf",
    )
    .unwrap();
    assert!(
        matches!(
            r.plan,
            FetchPlan::StopAndReport {
                reason: StopReason::Challenge { .. }
            }
        ),
        "plan {:?}",
        r.plan
    );
    assert_eq!(r.kind, SiteKind::Challenge);
}

#[test]
fn stop_body_reset_not_retried_or_propagated() {
    let t = Arc::new(FakeTransport::default());
    let url = "https://cprev-t5.test/reset";
    t.reply_with(url, 429, &[("Content-Type", "text/html")], FakeBody::Error);
    let r = run_fake(
        fake_cfg().retries(2).build().unwrap(),
        &t,
        resolver_for("cprev-t5.test", "93.184.216.50"),
        &TokioPause,
        url,
    )
    .unwrap();
    assert!(matches!(
        r.plan,
        FetchPlan::StopAndReport {
            reason: StopReason::RateLimited { .. }
        }
    ));
    assert_eq!(t.sent().len(), 1, "a 429 must not be re-requested");
    assert!(t.body_reads().is_empty(), "a stop body is not read");
}

#[test]
fn retry_after_http_date_parsed() {
    let t = Arc::new(FakeTransport::default());
    let url = "https://cprev-t6.test/date";
    let when = (OffsetDateTime::now_utc() + time::Duration::seconds(2))
        .format(&Rfc2822)
        .unwrap()
        .replace("+0000", "GMT");
    t.reply(url, 503, &[("Retry-After", when.as_str())], b"");
    t.reply(url, 200, &[("Content-Type", "text/html")], HTML);
    let pause = RecordingPause::default();
    let r = run_fake(
        fake_cfg().build().unwrap(),
        &t,
        resolver_for("cprev-t6.test", "93.184.216.50"),
        &pause,
        url,
    )
    .unwrap();
    assert_eq!(r.status, 200);
    let calls = pause.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    // The date has whole seconds, so the wait is 1 or 2 s; a parse error would
    // give the 60 s cap instead.
    assert!(
        calls[0] >= Duration::from_secs(1) && calls[0] <= Duration::from_secs(2),
        "http-date wait {:?}",
        calls[0]
    );
}

#[test]
fn retry_after_unparseable_is_capped_at_60s() {
    // Parsed value is the cap; the host hold is read back without waiting it out.
    assert_eq!(retry_after_delay("soon"), Duration::from_secs(60));
    let t = Arc::new(FakeTransport::default());
    let url = "https://cprev-t7.test/soon";
    t.reply(url, 503, &[("Retry-After", "soon")], b"");
    t.reply(url, 200, &[("Content-Type", "text/html")], HTML);
    let pause = RecordingPause::default();
    let cfg = fake_cfg()
        .total_timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let r = run_fake(
        cfg,
        &t,
        resolver_for("cprev-t7.test", "93.184.216.50"),
        &pause,
        url,
    )
    .unwrap();
    assert_eq!(r.status, 503);
    assert!(pause.calls().is_empty());
    assert_held_for(&Url::parse(url).unwrap(), Duration::from_secs(60));
}

#[test]
fn retry_after_delay_is_capped_at_60s() {
    assert_eq!(retry_after_delay("86400"), Duration::from_secs(60));
    assert_eq!(retry_after_delay("60"), Duration::from_secs(60));
    assert_eq!(retry_after_delay("2"), Duration::from_secs(2));
    assert_eq!(retry_after_delay("0"), Duration::ZERO);
    assert_eq!(retry_after_delay("soon"), Duration::from_secs(60));
}

/// Asserts the host of `url` is held for about `want` from now (the registry
/// value, not a wait).
fn assert_held_for(url: &Url, want: Duration) {
    let held = crate::limits::deferred(url)
        .expect("a Retry-After 503 defers the host")
        .saturating_duration_since(tokio::time::Instant::now());
    assert!(
        held + Duration::from_secs(2) >= want && held <= want,
        "host held for {held:?}, want about {want:?}"
    );
}

#[test]
fn retry_zero_still_respects_per_host_delay() {
    let s = TestServer::start();
    let cfg = live()
        .per_host_delay(Duration::from_millis(300))
        .build()
        .unwrap();
    let started = Instant::now();
    let r = fetch(&url(&s, "/flaky503/?retry_after=0"), &cfg).unwrap();
    assert_eq!(r.status, 200);
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "retry ignored per_host_delay: {:?}",
        started.elapsed()
    );
}

#[test]
fn retry_respects_crawl_delay_after_retry_after() {
    let t = Arc::new(FakeTransport::default());
    t.reply(
        "https://crawl-retry.test/robots.txt",
        200,
        &[],
        b"User-agent: *\nCrawl-delay: 1\n",
    );
    let url = "https://crawl-retry.test/page";
    t.reply(url, 503, &[("Retry-After", "0")], b"");
    t.reply(url, 200, &[("Content-Type", "text/html")], HTML);
    let cfg = Config::builder()
        .per_host_delay(Duration::ZERO)
        .total_timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let started = Instant::now();
    let r = run_fake(
        cfg,
        &t,
        resolver_for("crawl-retry.test", "93.184.216.51"),
        &TokioPause,
        url,
    )
    .unwrap();
    assert_eq!(r.status, 200);
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "retry ignored Crawl-delay: {:?}",
        started.elapsed()
    );
}

#[test]
fn body_hang_is_bounded_by_deadline() {
    let t = Arc::new(FakeTransport::default());
    let url = "https://cprev-t8.test/hang";
    t.reply_with(url, 200, &[("Content-Type", "text/html")], FakeBody::Hang);
    let cfg = fake_cfg()
        .total_timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let started = Instant::now();
    let err = run_fake(
        cfg,
        &t,
        resolver_for("cprev-t8.test", "93.184.216.50"),
        &TokioPause,
        url,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Timeout(_)), "got {err:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn spacing_longer_than_total_timeout_is_waited_out() {
    let t = Arc::new(FakeTransport::default());
    let r = resolver_for("spacing-deadline.test", "93.184.216.52");
    let cfg = fake_cfg()
        .per_host_delay(Duration::from_secs(2))
        .total_timeout(Duration::from_millis(1500))
        .build()
        .unwrap();
    let guard = RunGuard::new(cfg, r, Arc::clone(&t) as Arc<dyn Transport>);
    let first = "https://spacing-deadline.test/one";
    let second = "https://spacing-deadline.test/two";
    t.reply(first, 200, &[("Content-Type", "text/html")], HTML);
    t.reply(second, 200, &[("Content-Type", "text/html")], HTML);
    assert!(
        block_on(fetch_with(&guard, &TokioPause, &Url::parse(first).unwrap()))
            .unwrap()
            .is_ok()
    );
    let started = Instant::now();
    let r = block_on(fetch_with(
        &guard,
        &TokioPause,
        &Url::parse(second).unwrap(),
    ))
    .unwrap()
    .unwrap();
    assert_eq!(r.status, 200);
    assert!(started.elapsed() >= Duration::from_millis(1500));
}

#[test]
fn same_host_redirect_not_failed_by_spacing_when_budget_remains() {
    let s = TestServer::start();
    let cfg = live()
        .per_host_delay(Duration::from_millis(200))
        .total_timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let r = fetch(&url(&s, "/redirect/3"), &cfg).unwrap();
    assert_eq!(r.status, 200);
}

#[test]
fn robots_fetch_cut_by_deadline_is_not_cached_as_disallow() {
    let t = Arc::new(FakeTransport::default());
    let robots = "https://robots-cut.test/robots.txt";
    let page = "https://robots-cut.test/page";
    t.reply_with(robots, 200, &[], FakeBody::Hang);
    let cfg = Config::builder()
        .connect_timeout(Duration::from_secs(1))
        .total_timeout(Duration::from_secs(1))
        .per_host_delay(Duration::ZERO)
        .build()
        .unwrap();
    let guard = RunGuard::new(
        cfg,
        resolver_for("robots-cut.test", "93.184.216.53"),
        Arc::clone(&t) as Arc<dyn Transport>,
    );
    let first = block_on(fetch_with(&guard, &TokioPause, &Url::parse(page).unwrap())).unwrap();
    assert!(matches!(first, Err(Error::Timeout(_))), "first: {first:?}");
    t.reply(robots, 200, &[], b"User-agent: *\n");
    t.reply(page, 200, &[("Content-Type", "text/html")], HTML);
    let second = block_on(fetch_with(&guard, &TokioPause, &Url::parse(page).unwrap()))
        .unwrap()
        .unwrap();
    assert_eq!(second.status, 200);
    let robots_sends = t.sent().iter().filter(|s| s.url == robots).count();
    assert_eq!(robots_sends, 2, "the cut robots fetch must not be cached");
}

#[test]
fn dns_failure_is_retried_per_4_22() {
    struct FlakyResolver {
        calls: Mutex<usize>,
    }
    impl Resolver for FlakyResolver {
        fn resolve(&self, _host: &str) -> Result<Vec<std::net::IpAddr>, Error> {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            if *calls == 1 {
                Err(Error::Network("transient dns failure".to_owned()))
            } else {
                Ok(vec!["93.184.216.54".parse().unwrap()])
            }
        }
    }
    let t = Arc::new(FakeTransport::default());
    let url = "https://dns-flaky.test/page";
    t.reply(url, 200, &[("Content-Type", "text/html")], HTML);
    let resolver = Arc::new(FlakyResolver {
        calls: Mutex::new(0),
    });
    let guard = RunGuard::new(
        fake_cfg().build().unwrap(),
        Arc::clone(&resolver) as Arc<dyn Resolver>,
        Arc::clone(&t) as Arc<dyn Transport>,
    );
    let r = block_on(fetch_with(&guard, &TokioPause, &Url::parse(url).unwrap()))
        .unwrap()
        .unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(*resolver.calls.lock().unwrap(), 2);
}

#[test]
fn redirect_body_is_never_read() {
    let t = Arc::new(FakeTransport::default());
    let start = "https://redir-body.test/start";
    t.reply_with(
        start,
        302,
        &[("Location", "https://redir-body.test/final")],
        FakeBody::Error,
    );
    t.reply(
        "https://redir-body.test/final",
        200,
        &[("Content-Type", "text/html")],
        HTML,
    );
    let r = run_fake(
        fake_cfg().build().unwrap(),
        &t,
        resolver_for("redir-body.test", "93.184.216.55"),
        &TokioPause,
        start,
    )
    .unwrap();
    assert_eq!(r.status, 200);
    assert!(
        !t.body_reads().iter().any(|u| u == start),
        "redirect body read"
    );
}

#[test]
fn skipped_body_is_never_read() {
    let t = Arc::new(FakeTransport::default());
    let url = "https://skip-body.test/doc.pdf";
    t.reply_with(
        url,
        200,
        &[("Content-Type", "application/pdf")],
        FakeBody::Hang,
    );
    let r = run_fake(
        fake_cfg()
            .total_timeout(Duration::from_secs(2))
            .build()
            .unwrap(),
        &t,
        resolver_for("skip-body.test", "93.184.216.56"),
        &TokioPause,
        url,
    )
    .unwrap();
    assert!(matches!(
        r.plan,
        FetchPlan::Skip {
            reason: SkipReason::UnsupportedContent { .. }
        }
    ));
    assert!(t.body_reads().is_empty());
}

#[test]
fn credentials_in_url_and_location_are_not_sent() {
    let t = Arc::new(FakeTransport::default());
    t.reply(
        "https://cred.test/start",
        302,
        &[("Location", "https://tester:secret@cred.test/final")],
        b"",
    );
    t.reply(
        "https://cred.test/final",
        200,
        &[("Content-Type", "text/html")],
        HTML,
    );
    let r = run_fake(
        fake_cfg().build().unwrap(),
        &t,
        resolver_for("cred.test", "93.184.216.57"),
        &TokioPause,
        "https://user:pw@cred.test/start",
    )
    .unwrap();
    assert_eq!(r.url.username(), "");
    assert_eq!(r.final_url.as_str(), "https://cred.test/final");
    let sent: Vec<String> = t.sent().into_iter().map(|s| s.url).collect();
    assert_eq!(sent, ["https://cred.test/start", "https://cred.test/final"]);
}

#[test]
fn non_ascii_location_is_percent_encoded() {
    let t = Arc::new(FakeTransport::default());
    t.reply(
        "https://nonascii.test/start",
        302,
        &[("Location", "/caf\u{e9}")],
        b"",
    );
    t.reply(
        "https://nonascii.test/caf%C3%A9",
        200,
        &[("Content-Type", "text/html")],
        HTML,
    );
    let r = run_fake(
        fake_cfg().build().unwrap(),
        &t,
        resolver_for("nonascii.test", "93.184.216.58"),
        &TokioPause,
        "https://nonascii.test/start",
    )
    .unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(r.final_url.path(), "/caf%C3%A9");
}

#[test]
fn proxy_warning_on_ssrf_refusal() {
    let t = Arc::new(FakeTransport::default());
    let cfg = Config::builder()
        .robots(RobotsMode::Ignore)
        .proxy(Some(Url::parse("http://proxy.test:3128").unwrap()))
        .build()
        .unwrap();
    let r = run_fake(
        cfg,
        &t,
        resolver_for("proxy-refused.test", "10.0.0.9"),
        &TokioPause,
        "https://proxy-refused.test/",
    )
    .unwrap();
    assert!(matches!(
        r.plan,
        FetchPlan::StopAndReport {
            reason: StopReason::SsrfBlocked { .. }
        }
    ));
    assert!(
        r.warnings.iter().any(|w| w == PROXY_PINNING_WARNING),
        "{:?}",
        r.warnings
    );
}

// ---- Review round 2 ----

#[test]
fn challenge_503_is_not_retried() {
    let t = Arc::new(FakeTransport::default());
    let url = "https://r2-challenge.test/page";
    for _ in 0..3 {
        t.reply(
            url,
            503,
            &[("Retry-After", "0"), ("cf-mitigated", "challenge")],
            b"",
        );
    }
    let r = run_fake(
        fake_cfg().retries(2).build().unwrap(),
        &t,
        resolver_for("r2-challenge.test", "93.184.216.70"),
        &TokioPause,
        url,
    )
    .unwrap();
    assert_eq!(
        t.sent().len(),
        1,
        "a challenge response must not be retried"
    );
    assert_eq!(r.kind, SiteKind::Challenge);
}

#[test]
fn retry_waits_for_spacing_outside_the_deadline() {
    let t = Arc::new(FakeTransport::default());
    t.reply(
        "https://crawl60.test/robots.txt",
        200,
        &[],
        b"User-agent: *\nCrawl-delay: 2\n",
    );
    let url = "https://crawl60.test/page";
    t.reply(url, 503, &[("Retry-After", "0")], b"");
    t.reply(url, 200, &[("Content-Type", "text/html")], HTML);
    let cfg = Config::builder()
        .connect_timeout(Duration::from_secs(1))
        .total_timeout(Duration::from_millis(1500))
        .per_host_delay(Duration::ZERO)
        .build()
        .unwrap();
    let started = Instant::now();
    let r = run_fake(
        cfg,
        &t,
        resolver_for("crawl60.test", "93.184.216.71"),
        &TokioPause,
        url,
    );
    let r = r.expect("a spacing wait is not part of the deadline");
    assert_eq!(r.status, 200);
    assert_eq!(t.sent().iter().filter(|s| s.url == url).count(), 2);
    assert!(started.elapsed() >= Duration::from_secs(2));
}

#[test]
fn connection_reset_while_reading_200_body_is_retried() {
    let t = Arc::new(FakeTransport::default());
    let url = "https://reset-body.test/page";
    t.reply_with(url, 200, &[("Content-Type", "text/html")], FakeBody::Error);
    t.reply(url, 200, &[("Content-Type", "text/html")], HTML);
    let r = run_fake(
        fake_cfg().build().unwrap(),
        &t,
        resolver_for("reset-body.test", "93.184.216.72"),
        &TokioPause,
        url,
    )
    .expect("a reset while reading a 200 body must be retried per 4.22");
    assert_eq!(r.status, 200);
    assert!(r.body.is_some());
    assert_eq!(t.sent().len(), 2);
}

#[test]
fn header_challenge_on_200_and_202_stops_without_body_read() {
    for status in [200u16, 202] {
        let t = Arc::new(FakeTransport::default());
        let url = "https://r2-hdr.test/page";
        t.reply_with(
            url,
            status,
            &[("Content-Type", "text/html"), ("cf-mitigated", "challenge")],
            FakeBody::Hang,
        );
        let cfg = fake_cfg()
            .total_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let r = run_fake(
            cfg,
            &t,
            resolver_for("r2-hdr.test", "93.184.216.73"),
            &TokioPause,
            url,
        )
        .unwrap();
        assert_eq!(r.status, status);
        assert_eq!(r.kind, SiteKind::Challenge, "status {status}");
        assert!(r.body.is_none(), "status {status}");
        assert!(t.body_reads().is_empty(), "status {status}: body read");
    }
}

/// Holds the first page request back before it "reaches the server", as a
/// cold connection does, and records when each page request arrives.
struct SlowFirstSend {
    inner: Arc<FakeTransport>,
    lag: Duration,
    lagged: Mutex<bool>,
    arrivals: Mutex<Vec<Instant>>,
}

impl SlowFirstSend {
    fn new(inner: Arc<FakeTransport>, lag: Duration) -> Self {
        Self {
            inner,
            lag,
            lagged: Mutex::new(false),
            arrivals: Mutex::new(Vec::new()),
        }
    }

    fn gap(&self) -> Duration {
        let mut at = self.arrivals.lock().unwrap().clone();
        at.sort();
        assert_eq!(at.len(), 2, "two page requests");
        at[1] - at[0]
    }
}

impl Transport for SlowFirstSend {
    fn get(
        &self,
        req: crate::guard::pinning::GetRequest,
    ) -> BoxFuture<'_, Result<crate::guard::pinning::Head, Error>> {
        Box::pin(async move {
            if req.url.path() != "/robots.txt" {
                let first = !std::mem::replace(&mut *self.lagged.lock().unwrap(), true);
                if first {
                    tokio::time::sleep(self.lag).await;
                }
                self.arrivals.lock().unwrap().push(Instant::now());
            }
            self.inner.get(req).await
        })
    }

    fn pin(&self, host: &str, addrs: &[std::net::IpAddr]) {
        self.inner.pin(host, addrs);
    }
}

/// Two fetches of one host, the first one slow to leave. Returns the gap
/// between their arrivals. The first fetch also fetches robots.txt.
fn arrival_gap(host: &str, robots: &str, delay: Duration, concurrent: bool) -> Duration {
    let fake = Arc::new(FakeTransport::default());
    fake.reply(
        &format!("https://{host}/robots.txt"),
        200,
        &[("content-type", "text/plain")],
        robots.as_bytes(),
    );
    let page = format!("https://{host}/p");
    for _ in 0..2 {
        fake.reply(
            &page,
            200,
            &[("content-type", "text/html")],
            b"<p>hello</p>",
        );
    }
    let slow = Arc::new(SlowFirstSend::new(fake, Duration::from_millis(500)));
    let guard = RunGuard::new(
        Config::builder().per_host_delay(delay).build().unwrap(),
        Arc::new(MapResolver::default().with(host, &["93.184.216.34"])),
        Arc::clone(&slow) as Arc<dyn Transport>,
    );
    let url = Url::parse(&page).unwrap();
    let run = || {
        block_on(fetch_with(&guard, &TokioPause, &url))
            .unwrap()
            .unwrap()
    };
    if concurrent {
        std::thread::scope(|scope| {
            scope.spawn(run);
            scope.spawn(run);
        });
    } else {
        run();
        run();
    }
    slow.gap()
}

#[test]
fn slow_first_send_does_not_shrink_the_gap() {
    let delay = Duration::from_millis(400);
    let gap = arrival_gap("slow-send.test", "", delay, false);
    assert!(gap >= delay, "arrived {gap:?} apart");
}

#[test]
fn slow_first_send_does_not_shrink_the_crawl_delay() {
    let robots = "User-agent: *\nCrawl-delay: 1\n";
    let gap = arrival_gap("slow-crawl-delay.test", robots, Duration::ZERO, false);
    assert!(gap >= Duration::from_secs(1), "arrived {gap:?} apart");
}

#[test]
fn request_on_its_way_holds_back_the_next_one() {
    // The first send takes longer than the delay, with a free second slot.
    let delay = Duration::from_millis(400);
    let gap = arrival_gap("slow-concurrent.test", "", delay, true);
    assert!(gap >= delay, "arrived {gap:?} apart");
}

/// Never answers the first page request; answers the others from `inner`.
struct FirstSendHangs {
    inner: Arc<FakeTransport>,
    sends: Mutex<Vec<Instant>>,
}

impl Transport for FirstSendHangs {
    fn get(
        &self,
        req: crate::guard::pinning::GetRequest,
    ) -> BoxFuture<'_, Result<crate::guard::pinning::Head, Error>> {
        Box::pin(async move {
            let first = {
                let mut sends = self.sends.lock().unwrap();
                sends.push(Instant::now());
                sends.len() == 1
            };
            if first {
                std::future::pending::<()>().await;
            }
            self.inner.get(req).await
        })
    }

    fn pin(&self, host: &str, addrs: &[std::net::IpAddr]) {
        self.inner.pin(host, addrs);
    }
}

/// A fetch queued behind one that is never answered. The wait for the host's
/// turn is not part of its `total_timeout`, so it is still sent.
fn queued_behind_a_hung_fetch(host: &str, concurrency: u16) {
    let (delay, total) = (Duration::from_millis(500), Duration::from_secs(10));
    let fake = Arc::new(FakeTransport::default());
    let page = format!("https://{host}/p");
    fake.reply(
        &page,
        200,
        &[("content-type", "text/html")],
        b"<p>hello</p>",
    );
    let hung = Arc::new(FirstSendHangs {
        inner: fake,
        sends: Mutex::new(Vec::new()),
    });
    let guard = RunGuard::new(
        Config::builder()
            .robots(RobotsMode::Ignore)
            .per_host_delay(delay)
            .per_host_concurrency(concurrency)
            .total_timeout(total)
            .retries(0)
            .build()
            .unwrap(),
        Arc::new(MapResolver::default().with(host, &["93.184.216.34"])),
        Arc::clone(&hung) as Arc<dyn Transport>,
    );
    let url = Url::parse(&page).unwrap();
    let run = || block_on(fetch_with(&guard, &TokioPause, &url)).unwrap();
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(run);
        std::thread::sleep(Duration::from_millis(100));
        let second = run();
        (first.join().unwrap(), second)
    });
    assert!(matches!(first, Err(Error::Timeout(_))), "{first:?}");
    assert_eq!(second.map(|r| r.status).ok(), Some(200), "queued fetch");
    let sends = hung.sends.lock().unwrap();
    let gap = sends[1] - sends[0];
    assert!(gap + Duration::from_millis(50) >= total + delay, "{gap:?}");
}

#[test]
fn waiting_for_an_unanswered_request_is_not_timed() {
    queued_behind_a_hung_fetch("hung-head.test", 2);
}

#[test]
fn waiting_for_a_host_slot_is_not_timed() {
    queued_behind_a_hung_fetch("hung-slot.test", 1);
}

// ---- 4.7 interstitials over HTTP ----

const INTERSTITIAL: &[u8] =
    b"<html><head><title>Just a moment...</title></head><body>wait</body></html>";
const HTML_TYPE: &[(&str, &str)] = &[("Content-Type", "text/html")];

/// Fetches `url` once over `t`, with two retries allowed and no real sleeps.
fn probe(t: &Arc<FakeTransport>, host: &str) -> FetchResult {
    run_fake(
        fake_cfg().retries(2).build().unwrap(),
        t,
        resolver_for(host, "93.184.216.80"),
        &RecordingPause::default(),
        &format!("https://{host}/p"),
    )
    .unwrap()
}

fn queue(t: &FakeTransport, host: &str, status: u16, headers: &[(&str, &str)], body: &FakeBody) {
    for _ in 0..3 {
        t.reply_with(&format!("https://{host}/p"), status, headers, body.clone());
    }
}

fn assert_interstitial(r: &FetchResult) {
    assert!(
        matches!(
            &r.plan,
            FetchPlan::StopAndReport {
                reason: StopReason::Challenge { signal }
            } if signal == "challenge-interstitial"
        ),
        "plan {:?}",
        r.plan
    );
    assert_eq!(r.kind, SiteKind::Challenge);
    assert!(r.body.is_none());
}

fn reason_of(r: &FetchResult) -> &StopReason {
    let FetchPlan::StopAndReport { reason } = &r.plan else {
        panic!("not a stop: {:?}", r.plan);
    };
    assert!(r.body.is_none());
    reason
}

#[test]
fn interstitial_403_and_503_are_challenges_sent_once() {
    let cases: [Case; 3] = [
        ("inter-403.test", 403, HTML_TYPE),
        ("inter-503.test", 503, HTML_TYPE),
        ("inter-503-after.test", 503, &[("Retry-After", "0")]),
    ];
    for (host, status, headers) in cases {
        let t = Arc::new(FakeTransport::default());
        queue(
            &t,
            host,
            status,
            headers,
            &FakeBody::Bytes(INTERSTITIAL.to_vec()),
        );
        let r = probe(&t, host);
        assert_interstitial(&r);
        assert_eq!(r.status, status);
        assert_eq!(t.sent().len(), 1, "{host}: a challenge is never retried");
    }
}

#[test]
fn plain_403_and_503_keep_their_status_stop() {
    let t = Arc::new(FakeTransport::default());
    queue(
        &t,
        "plain-403.test",
        403,
        HTML_TYPE,
        &FakeBody::Bytes(b"no".to_vec()),
    );
    assert_eq!(
        reason_of(&probe(&t, "plain-403.test")),
        &StopReason::Forbidden
    );
    assert_eq!(t.sent().len(), 1);

    let t = Arc::new(FakeTransport::default());
    queue(
        &t,
        "plain-503.test",
        503,
        HTML_TYPE,
        &FakeBody::Bytes(b"down".to_vec()),
    );
    assert_eq!(
        reason_of(&probe(&t, "plain-503.test")),
        &StopReason::ServerError { status: 503 }
    );
    assert_eq!(t.sent().len(), 3);
}

#[test]
fn probe_body_error_keeps_status_behaviour() {
    for (host, body) in [
        ("err-403.test", FakeBody::Error),
        ("hang-403.test", FakeBody::Hang),
    ] {
        let t = Arc::new(FakeTransport::default());
        queue(&t, host, 403, HTML_TYPE, &body);
        let cfg = fake_cfg()
            .total_timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let r = run_fake(
            cfg,
            &t,
            resolver_for(host, "93.184.216.80"),
            &TokioPause,
            &format!("https://{host}/p"),
        )
        .unwrap();
        assert_eq!(reason_of(&r), &StopReason::Forbidden, "{host}");
    }
    let t = Arc::new(FakeTransport::default());
    queue(&t, "err-503.test", 503, HTML_TYPE, &FakeBody::Error);
    assert_eq!(
        reason_of(&probe(&t, "err-503.test")),
        &StopReason::ServerError { status: 503 }
    );
    assert_eq!(t.sent().len(), 3);
}

#[test]
fn probe_reads_only_a_bounded_prefix() {
    // Wording past the bound is not seen, and a page of many elements neither
    // errors nor hides the stop.
    let mut late = b"<html><body><!--".to_vec();
    late.resize(200 * 1024, b'x');
    late.extend_from_slice(b"-->just a moment...</body></html>");
    let t = Arc::new(FakeTransport::default());
    queue(&t, "late-403.test", 403, HTML_TYPE, &FakeBody::Bytes(late));
    assert_eq!(
        reason_of(&probe(&t, "late-403.test")),
        &StopReason::Forbidden
    );

    let crowded = "<b></b>".repeat(2_000) + "<p>verify you are human</p>";
    let t = Arc::new(FakeTransport::default());
    queue(
        &t,
        "crowded-403.test",
        403,
        HTML_TYPE,
        &FakeBody::Bytes(crowded.into_bytes()),
    );
    let r = run_fake(
        fake_cfg().max_dom_nodes(100).build().unwrap(),
        &t,
        resolver_for("crowded-403.test", "93.184.216.80"),
        &TokioPause,
        "https://crowded-403.test/p",
    )
    .unwrap();
    assert_interstitial(&r);
}

#[test]
fn probe_never_reads_429_or_header_challenge() {
    let t = Arc::new(FakeTransport::default());
    queue(
        &t,
        "quiet-429.test",
        429,
        HTML_TYPE,
        &FakeBody::Bytes(INTERSTITIAL.to_vec()),
    );
    assert!(matches!(
        reason_of(&probe(&t, "quiet-429.test")),
        StopReason::RateLimited { .. }
    ));
    let cf = [("cf-mitigated", "challenge")];
    queue(&t, "quiet-cf.test", 403, &cf, &FakeBody::Hang);
    probe(&t, "quiet-cf.test");
    assert!(t.body_reads().is_empty(), "{:?}", t.body_reads());
}

// ---- Stops over plain HTTP carry no body ----

#[test]
fn stop_fixtures_over_http_have_the_right_reason_and_no_body() {
    let s = TestServer::start();
    let cases = [
        ("interstitial_403", "Challenge"),
        ("interstitial_403_challenge_wording", "Challenge"),
        ("captcha_widget", "Captcha"),
        ("captcha_script_recaptcha", "Captcha"),
        ("captcha_script_hcaptcha", "Captcha"),
        ("captcha_script_turnstile", "Captcha"),
        ("login_wall", "LoginWall"),
        ("always_503", "ServerError"),
    ];
    for (name, expected) in cases {
        let r = fetch(&url(&s, &format!("/f/{name}/")), &live_cfg()).unwrap();
        assert_eq!(reason_of(&r).name(), expected, "{name}");
    }
}

// ---- Retry backoff ----

#[test]
fn retry_waits_double_within_twenty_percent_jitter() {
    let base = Duration::from_millis(1000);
    for _ in 0..20 {
        let t = Arc::new(FakeTransport::default());
        for _ in 0..5 {
            t.reply("https://backoff.test/p", 500, HTML_TYPE, b"");
        }
        let pause = RecordingPause::default();
        run_fake(
            fake_cfg().retries(4).retry_backoff(base).build().unwrap(),
            &t,
            resolver_for("backoff.test", "93.184.216.81"),
            &pause,
            "https://backoff.test/p",
        )
        .unwrap();
        let waits = pause.calls();
        assert_eq!(waits.len(), 4, "{waits:?}");
        for (n, wait) in waits.iter().enumerate() {
            let nominal = base * (1 << n);
            assert!(
                *wait >= nominal.mul_f64(0.8) && *wait <= nominal.mul_f64(1.2),
                "retry {}: {wait:?} around {nominal:?}",
                n + 1
            );
        }
    }
}

#[test]
fn backoff_jitter_varies_and_stays_in_bounds() {
    let base = Duration::from_secs(10);
    let waits: Vec<Duration> = (0..2_000).map(|_| super::backoff(base, 1)).collect();
    let low = *waits.iter().min().unwrap();
    let high = *waits.iter().max().unwrap();
    assert!(
        low >= base.mul_f64(0.8) && high <= base.mul_f64(1.2),
        "{low:?} {high:?}"
    );
    // Both halves of the band are used.
    assert!(
        low < base.mul_f64(0.9) && high > base.mul_f64(1.1),
        "{low:?} {high:?}"
    );
}

// ---- Holds and pending verdicts ----

/// Fetches `url` on another thread over `t`.
fn fetch_in_thread(
    t: &Arc<FakeTransport>,
    host: &str,
    url: &str,
    gate: Arc<HostGate>,
) -> std::thread::JoinHandle<FetchResult> {
    let cfg = fake_cfg().robots(RobotsMode::Respect).build().unwrap();
    let guard = RunGuard::new(
        cfg,
        resolver_for(host, "93.184.216.82"),
        Arc::clone(t) as Arc<dyn Transport>,
    );
    let url = Url::parse(url).unwrap();
    std::thread::spawn(move || {
        block_on(super::fetch_gated(&guard, &TokioPause, &url, &gate))
            .unwrap()
            .unwrap()
            .result
    })
}

#[test]
fn nothing_not_even_robots_is_sent_to_a_held_host() {
    let t = Arc::new(FakeTransport::default());
    let url = "https://held-fetch.test/a";
    t.reply("https://held-fetch.test/robots.txt", 404, &[], b"");
    t.reply(url, 200, HTML_TYPE, HTML);
    let hold = crate::limits::hold_host(&Url::parse("http://held-fetch.test:81/").unwrap());
    let run = fetch_in_thread(&t, "held-fetch.test", url, Arc::default());
    std::thread::sleep(Duration::from_millis(200));
    assert!(t.sent().is_empty(), "{:?}", t.sent());
    drop(hold);
    assert_eq!(run.join().unwrap().status, 200);
}

#[test]
fn robots_waits_for_a_pending_verdict_on_the_host() {
    let t = Arc::new(FakeTransport::default());
    let gate = Arc::new(HostGate::default());
    let judged = Url::parse("http://judged-robots.test:81/x").unwrap();
    let judging = block_on(gate.judging(&judged)).unwrap();
    let run = fetch_in_thread(
        &t,
        "judged-robots.test",
        "https://judged-robots.test/a",
        Arc::clone(&gate),
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(t.sent().is_empty(), "{:?}", t.sent());
    gate.insert("judged-robots.test", StopReason::Forbidden);
    drop(judging);
    let r = run.join().unwrap();
    assert_eq!(reason_of(&r), &StopReason::Forbidden);
    assert!(t.sent().is_empty(), "{:?}", t.sent());
}

#[test]
fn probe_searches_what_arrived_before_an_error_or_a_stall() {
    let cases = [
        ("cut-403.test", 403, false),
        ("stall-403.test", 403, true),
        ("cut-503.test", 503, false),
    ];
    for (host, status, hang) in cases {
        let t = Arc::new(FakeTransport::default());
        let body = FakeBody::Cut {
            bytes: INTERSTITIAL.to_vec(),
            hang,
        };
        queue(&t, host, status, HTML_TYPE, &body);
        let cfg = fake_cfg()
            .total_timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let r = run_fake(
            cfg,
            &t,
            resolver_for(host, "93.184.216.80"),
            &TokioPause,
            &format!("https://{host}/p"),
        )
        .unwrap();
        assert_interstitial(&r);
        assert_eq!(t.sent().len(), 1, "{host}");
    }
}

// ---- The cache never crosses a session ----

/// A loopback site: `/login` sets a session cookie and links to `/acct`, whose
/// body names the cookie it was sent. `/vary?X` answers with `Vary: X`.
fn session_site() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let target = request.split(' ').nth(1).unwrap_or("/");
                let filler = "Lorem ipsum dolor sit amet, consectetur. ".repeat(8);
                let mut extra = String::new();
                let mut body = format!("<p>{filler}</p>");
                if target == "/login" {
                    extra.push_str("Set-Cookie: sid=ONE; Path=/\r\n");
                    body.push_str("<a href=\"/acct\">account</a>");
                } else if let Some(vary) = target.strip_prefix("/vary?") {
                    extra = format!("Vary: {vary}\r\n");
                } else if request.to_ascii_lowercase().contains("sid=one") {
                    body.push_str("<b>signed in</b>");
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    base
}

fn cached_cfg() -> Config {
    live()
        .per_host_delay(Duration::ZERO)
        .cache(Some(Arc::new(crate::cache::MemoryCache::new(64, 1 << 20))))
        .build()
        .unwrap()
}

fn crawl_all(seed: &str, cfg: &Config) -> Vec<FetchResult> {
    crate::crawl::crawl(vec![Url::parse(seed).unwrap()], cfg)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn a_page_fetched_with_a_cookie_is_not_cached() {
    let base = session_site();
    let cfg = cached_cfg();
    let first = crawl_all(&format!("{base}/login"), &cfg);
    assert!(
        first
            .iter()
            .any(|r| r.body.as_deref().unwrap().contains("signed in"))
    );
    let second = fetch(&Url::parse(&format!("{base}/acct")).unwrap(), &cfg).unwrap();
    assert!(
        !second.from_cache,
        "a session's page was served to another run"
    );
    assert!(!second.body.unwrap().contains("signed in"));
}

#[test]
fn a_cached_page_is_not_served_to_a_request_with_a_cookie() {
    let base = session_site();
    let cfg = cached_cfg();
    fetch(&Url::parse(&format!("{base}/acct")).unwrap(), &cfg).unwrap();
    let run = crawl_all(&format!("{base}/login"), &cfg);
    let acct = run.iter().find(|r| r.url.path() == "/acct").unwrap();
    assert!(!acct.from_cache);
    assert!(acct.body.as_deref().unwrap().contains("signed in"));
}

#[test]
fn a_response_that_varies_by_credentials_is_not_cached() {
    let base = session_site();
    let cfg = cached_cfg();
    for vary in ["Cookie", "Accept-Encoding,%20authorization", "*"] {
        let target = Url::parse(&format!("{base}/vary?{}", vary.replace("%20", ""))).unwrap();
        fetch(&target, &cfg).unwrap();
        assert!(!fetch(&target, &cfg).unwrap().from_cache, "Vary: {vary}");
    }
}

// ---- Public check, deferred hosts and spacing waits ----

/// A loopback site that records each path and the most requests in flight.
/// `answer` gives the status line, extra headers and body for a path.
struct Recorder {
    base: String,
    paths: Arc<Mutex<Vec<String>>>,
    peak: Arc<std::sync::atomic::AtomicUsize>,
}

impl Recorder {
    fn hits(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }
}

fn recorder(delay: Duration, answer: fn(&str) -> (&'static str, &'static str)) -> Recorder {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let paths = Arc::new(Mutex::new(Vec::new()));
    let peak = Arc::new(AtomicUsize::new(0));
    let live = Arc::new(AtomicUsize::new(0));
    let (seen, top) = (Arc::clone(&paths), Arc::clone(&peak));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (seen, top, live) = (Arc::clone(&seen), Arc::clone(&top), Arc::clone(&live));
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let target = request.split(' ').nth(1).unwrap_or("/").to_owned();
                seen.lock().unwrap().push(target.clone());
                top.fetch_max(live.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(delay);
                live.fetch_sub(1, Ordering::SeqCst);
                let (status, extra) = answer(&target);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\n{extra}Content-Length: 2\r\nConnection: close\r\n\r\nok"
                );
            });
        }
    });
    Recorder { base, paths, peak }
}

fn page_url(site: &Recorder, path: &str) -> Url {
    Url::parse(&format!("{}{path}", site.base)).unwrap()
}

fn respect() -> ConfigBuilder {
    live()
        .robots(RobotsMode::Respect)
        .per_host_delay(Duration::ZERO)
}

#[test]
fn check_request_takes_the_host_slot_and_spacing() {
    let site = recorder(Duration::from_millis(100), |_| ("404 Not Found", ""));
    let cfg = respect()
        .per_host_concurrency(1)
        .per_host_delay(Duration::from_millis(200))
        .build()
        .unwrap();
    let started = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| check_request(&page_url(&site, "/a"), &cfg).unwrap());
        }
    });
    assert_eq!(site.hits().len(), 4);
    assert_eq!(site.peak.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(started.elapsed() >= Duration::from_millis(900));
}

#[test]
fn check_request_waits_for_a_held_host() {
    let site = recorder(Duration::ZERO, |_| ("404 Not Found", ""));
    let target = page_url(&site, "/a");
    let hold = crate::limits::try_hold_host(&target).unwrap();
    let cfg = respect().build().unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| check_request(&target, &cfg).unwrap());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(site.hits().len(), 0, "sent to a held host");
        drop(hold);
    });
    assert_eq!(site.hits(), ["/robots.txt"]);
}

#[test]
fn check_request_has_one_overall_deadline() {
    let site = recorder(Duration::from_millis(800), |_| {
        ("302 Found", "Location: /robots.txt\r\n")
    });
    let cfg = respect()
        .connect_timeout(Duration::from_secs(1))
        .total_timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let started = Instant::now();
    let got = check_request(&page_url(&site, "/"), &cfg);
    assert!(matches!(got, Err(Error::Timeout(_))), "{got:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn a_deferred_host_gets_no_request_and_a_rate_limited_result() {
    for robots in [RobotsMode::Ignore, RobotsMode::Respect] {
        let site = recorder(Duration::ZERO, |path| {
            if path == "/robots.txt" {
                ("404 Not Found", "")
            } else {
                ("503 Service Unavailable", "Retry-After: 60\r\n")
            }
        });
        let cfg = respect().robots(robots).build().unwrap();
        fetch(&page_url(&site, "/"), &cfg).unwrap();
        let sent = site.hits().len();
        let next = fetch(&page_url(&site, "/other"), &cfg).unwrap();
        assert!(
            matches!(
                next.plan,
                FetchPlan::StopAndReport {
                    reason: StopReason::RateLimited {
                        retry_after_secs: Some(50..=60)
                    }
                }
            ),
            "{:?}",
            next.plan
        );
        assert_eq!(next.status, 0);
        assert!(matches!(
            check_request(&page_url(&site, "/"), &cfg).unwrap(),
            Some(StopReason::RateLimited { .. }) | None
        ));
        assert_eq!(site.hits().len(), sent, "sent to a deferred host");
    }
}

#[test]
fn robots_429_retry_after_is_not_retried_early() {
    let site = recorder(Duration::ZERO, |_| {
        ("429 Too Many Requests", "Retry-After: 60\r\n")
    });
    let cfg = respect().build().unwrap();
    let got = check_request(&page_url(&site, "/"), &cfg).unwrap();
    assert_eq!(got, Some(StopReason::RobotsDisallowed));
    assert_eq!(site.hits(), ["/robots.txt"]);
}

#[test]
fn robots_429_short_retry_after_is_waited_out() {
    let site = recorder(Duration::ZERO, |_| {
        ("429 Too Many Requests", "Retry-After: 6\r\n")
    });
    let cfg = respect().build().unwrap();
    let started = Instant::now();
    check_request(&page_url(&site, "/"), &cfg).unwrap();
    assert!(started.elapsed() >= Duration::from_secs(6));
    assert_eq!(site.hits().len(), 2);
}

#[test]
fn crawl_delay_above_total_timeout_still_follows_a_redirect() {
    let site = recorder(Duration::ZERO, |path| match path {
        "/robots.txt" => ("404 Not Found", ""),
        "/" => ("302 Found", "Location: /en\r\n"),
        _ => ("200 OK", ""),
    });
    let cfg = respect()
        .per_host_delay(Duration::from_secs(2))
        .connect_timeout(Duration::from_secs(1))
        .total_timeout(Duration::from_millis(1500))
        .build()
        .unwrap();
    assert_eq!(fetch(&page_url(&site, "/"), &cfg).unwrap().status, 200);
}

#[test]
fn a_public_guard_check_waits_for_a_held_host() {
    let site = recorder(Duration::ZERO, |_| ("404 Not Found", ""));
    let target = page_url(&site, "/a");
    let cfg = respect().build().unwrap();
    for with_addresses in [false, true] {
        let guard = block_on({
            let cfg = cfg.clone();
            async move { RunGuard::with_reqwest(cfg).unwrap() }
        })
        .unwrap();
        let before = site.hits().len();
        let hold = crate::limits::try_hold_host(&target).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                block_on(async {
                    if with_addresses {
                        guard.check_with_addresses(&target).await.unwrap();
                    } else {
                        guard.check(&target).await.unwrap();
                    }
                })
                .unwrap();
            });
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(site.hits().len(), before, "sent to a held host");
            drop(hold);
        });
        assert_eq!(site.hits().len(), before + 1);
    }
}
