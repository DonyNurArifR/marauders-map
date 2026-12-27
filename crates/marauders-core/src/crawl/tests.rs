//! Crawl loop tests. Fake resolver and transport only; no
//! network. Hosts are unique per test because the per-host registry is
//! process-wide.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use url::Url;

use super::frontier::{Frontier, Offer};
use super::{CrawlItem, CrawlSummary, HostGate, crawl_with};
use crate::config::{Config, ConfigBuilder, RobotsMode, Scope};
use crate::error::Error;
use crate::fetch::TokioPause;
use crate::fetch::fetch_gated;
use crate::guard::RunGuard;
use crate::guard::pinning::{BoxFuture, GetRequest, Head, Transport};
use crate::resolver::Resolver;
use crate::runtime;
use crate::runtime::block_on;
use crate::test_support::FakeTransport;
use crate::types::FetchResult;
use crate::types::{FetchPlan, StopReason};

const HTML: &[(&str, &str)] = &[("content-type", "text/html; charset=utf-8")];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Resolves every name to a public address.
struct AnyPublic;

impl Resolver for AnyPublic {
    fn resolve(&self, _host: &str) -> Result<Vec<IpAddr>, Error> {
        Ok(vec![IpAddr::from([93, 184, 216, 34])])
    }
}

/// Wraps the fake transport: counts concurrent `get` calls per host, records
/// when each request started, and holds each `get` for `delay`.
struct Probe {
    inner: Arc<FakeTransport>,
    delay: Duration,
    live: Mutex<HashMap<String, usize>>,
    peak: Mutex<HashMap<String, usize>>,
    starts: Mutex<Vec<(String, Instant)>>,
}

impl Probe {
    fn new(inner: Arc<FakeTransport>, delay: Duration) -> Self {
        Self {
            inner,
            delay,
            live: Mutex::new(HashMap::new()),
            peak: Mutex::new(HashMap::new()),
            starts: Mutex::new(Vec::new()),
        }
    }

    fn peak(&self, host: &str) -> usize {
        lock(&self.peak).get(host).copied().unwrap_or(0)
    }

    fn starts_for(&self, host: &str) -> Vec<Instant> {
        lock(&self.starts)
            .iter()
            .filter(|(h, _)| h == host)
            .map(|(_, at)| *at)
            .collect()
    }

    fn requests(&self) -> usize {
        lock(&self.starts).len()
    }
}

impl Transport for Probe {
    fn get(&self, req: GetRequest) -> BoxFuture<'_, Result<Head, Error>> {
        Box::pin(async move {
            let host = req.url.host_str().unwrap_or_default().to_owned();
            lock(&self.starts).push((host.clone(), Instant::now()));
            {
                let mut live = lock(&self.live);
                let now = live.entry(host.clone()).or_insert(0);
                *now += 1;
                let current = *now;
                let mut peak = lock(&self.peak);
                let top = peak.entry(host.clone()).or_insert(0);
                *top = (*top).max(current);
            }
            tokio::time::sleep(self.delay).await;
            if let Some(n) = lock(&self.live).get_mut(&host) {
                *n = n.saturating_sub(1);
            }
            self.inner.get(req).await
        })
    }

    fn pin(&self, host: &str, addrs: &[IpAddr]) {
        self.inner.pin(host, addrs);
    }
}

/// Visible text above the 200-character "little text" line (classify.rs), so
/// the page plans as `UseHttp` and its links are read.
fn html(links: &[&str]) -> Vec<u8> {
    let mut anchors = String::new();
    for href in links {
        let _ = write!(anchors, "<a href=\"{href}\">link</a>");
    }
    let filler = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(6);
    format!("<html><body><p>{filler}</p>{anchors}</body></html>").into_bytes()
}

fn page(fake: &FakeTransport, url: &str, links: &[&str]) {
    fake.reply(url, 200, HTML, &html(links));
}

fn cfg() -> ConfigBuilder {
    Config::builder()
        .robots(RobotsMode::Ignore)
        .per_host_delay(Duration::ZERO)
        .retry_backoff(Duration::ZERO)
}

/// Runs a crawl to the end and returns its items and summary.
fn run(
    builder: ConfigBuilder,
    transport: Arc<dyn Transport>,
    seeds: &[&str],
    gate: Arc<HostGate>,
) -> (Vec<CrawlItem>, CrawlSummary) {
    let cfg = builder.build().unwrap();
    let guard = Arc::new(RunGuard::new(cfg, Arc::new(AnyPublic), transport));
    let seeds: Vec<Url> = seeds.iter().map(|s| Url::parse(s).unwrap()).collect();
    let mut stream = crawl_with(guard, Arc::new(TokioPause), gate, seeds).unwrap();
    let items: Vec<CrawlItem> = stream.by_ref().collect();
    let summary = stream.summary().cloned().unwrap();
    (items, summary)
}

fn urls_ok(items: &[CrawlItem]) -> BTreeSet<String> {
    items
        .iter()
        .filter_map(|i| i.as_ref().ok())
        .map(|r| r.url.as_str().to_owned())
        .collect()
}

fn sent_urls(transport: &FakeTransport) -> Vec<String> {
    transport.sent().into_iter().map(|s| s.url).collect()
}

#[test]
fn per_host_concurrency_never_exceeded() {
    let fake = Arc::new(FakeTransport::default());
    let kids: Vec<String> = (0..10).map(|i| format!("/k{i}")).collect();
    let refs: Vec<&str> = kids.iter().map(String::as_str).collect();
    page(&fake, "https://conc-probe.test/", &refs);
    for kid in &kids {
        page(&fake, &format!("https://conc-probe.test{kid}"), &[]);
    }
    let probe = Arc::new(Probe::new(fake, Duration::from_millis(30)));
    let (items, _) = run(
        cfg().per_host_concurrency(2),
        Arc::clone(&probe) as Arc<dyn Transport>,
        &["https://conc-probe.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 11);
    let peak = probe.peak("conc-probe.test");
    assert!(peak <= 2, "peak concurrency {peak} exceeds the limit of 2");
    assert!(
        peak >= 2,
        "the test never ran two requests at once (peak {peak})"
    );
}

/// Holds every `get` until `want` of them are live, so the crawl only gets past
/// it if it dispatches up to the limit without any request finishing first.
struct Rendezvous {
    inner: Arc<FakeTransport>,
    want: usize,
    live: tokio::sync::watch::Sender<usize>,
    peak: AtomicUsize,
}

impl Transport for Rendezvous {
    fn get(&self, req: GetRequest) -> BoxFuture<'_, Result<Head, Error>> {
        Box::pin(async move {
            let mut seen = self.live.subscribe();
            self.live.send_modify(|n| {
                *n += 1;
                self.peak.fetch_max(*n, Ordering::SeqCst);
            });
            // The timeout only ends a failing run.
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                seen.wait_for(|_| self.peak.load(Ordering::SeqCst) >= self.want),
            )
            .await;
            self.live.send_modify(|n| *n -= 1);
            self.inner.get(req).await
        })
    }

    fn pin(&self, host: &str, addrs: &[IpAddr]) {
        self.inner.pin(host, addrs);
    }
}

#[test]
fn zero_delay_fills_the_host_limit() {
    let fake = Arc::new(FakeTransport::default());
    let seeds: Vec<String> = (0..8)
        .map(|i| format!("https://fill-probe.test/s{i}"))
        .collect();
    for seed in &seeds {
        page(&fake, seed, &[]);
    }
    let transport = Arc::new(Rendezvous {
        inner: fake,
        want: 4,
        live: tokio::sync::watch::Sender::new(0),
        peak: AtomicUsize::new(0),
    });
    let refs: Vec<&str> = seeds.iter().map(String::as_str).collect();
    // With the loop's poll out of reach, only the dispatch signal can fill it.
    let (items, _) = run(
        cfg().per_host_concurrency(4),
        Arc::clone(&transport) as Arc<dyn Transport>,
        &refs,
        Arc::new(HostGate::with_poll(Duration::from_secs(600))),
    );
    assert_eq!(items.len(), 8);
    assert_eq!(transport.peak.load(Ordering::SeqCst), 4);
}

#[test]
fn per_host_delay_respected() {
    let fake = Arc::new(FakeTransport::default());
    let kids = ["/d0", "/d1", "/d2", "/d3"];
    page(&fake, "https://delay-probe.test/", &kids);
    for kid in kids {
        page(&fake, &format!("https://delay-probe.test{kid}"), &[]);
    }
    let probe = Arc::new(Probe::new(fake, Duration::ZERO));
    let delay = Duration::from_millis(200);
    let (items, _) = run(
        cfg().per_host_delay(delay).per_host_concurrency(2),
        Arc::clone(&probe) as Arc<dyn Transport>,
        &["https://delay-probe.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 5);
    let mut starts = probe.starts_for("delay-probe.test");
    starts.sort();
    assert_eq!(starts.len(), 5);
    let floor = delay.mul_f64(0.8);
    for pair in starts.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(
            gap >= floor,
            "gap {gap:?} is under the 20% tolerance of {delay:?}"
        );
    }
}

#[test]
fn max_pages_respected_under_concurrency() {
    let fake = Arc::new(FakeTransport::default());
    let kids: Vec<String> = (0..50).map(|i| format!("/m{i}")).collect();
    let refs: Vec<&str> = kids.iter().map(String::as_str).collect();
    page(&fake, "https://pages-cap.test/", &refs);
    for kid in &kids {
        page(&fake, &format!("https://pages-cap.test{kid}"), &[]);
    }
    let probe = Arc::new(Probe::new(fake, Duration::from_millis(5)));
    let (items, summary) = run(
        cfg().max_pages(5).per_host_concurrency(8),
        Arc::clone(&probe) as Arc<dyn Transport>,
        &["https://pages-cap.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 5, "no more than max_pages items");
    assert_eq!(probe.requests(), 5, "no more than max_pages requests");
    assert_eq!(summary.urls_dropped_by_limit, 46);
}

#[test]
fn max_depth_respected() {
    let fake = Arc::new(FakeTransport::default());
    let chain = ["https://depth.test/", "/c1", "/c2", "/c3", "/c4"];
    page(&fake, chain[0], &["/c1"]);
    page(&fake, "https://depth.test/c1", &["/c2"]);
    page(&fake, "https://depth.test/c2", &["/c3"]);
    page(&fake, "https://depth.test/c3", &["/c4"]);
    page(&fake, "https://depth.test/c4", &[]);
    let (items, _) = run(
        cfg().max_depth(2),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://depth.test/"],
        Arc::new(HostGate::default()),
    );
    let got = urls_ok(&items);
    let want: BTreeSet<String> = [
        "https://depth.test/",
        "https://depth.test/c1",
        "https://depth.test/c2",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    assert_eq!(got, want);
}

#[test]
fn dedup_prevents_refetch() {
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://dedup.test/", &["/a", "/a", "/b"]);
    page(&fake, "https://dedup.test/a", &["/b", "/"]);
    page(&fake, "https://dedup.test/b", &["/a", "/"]);
    let fake_arc = Arc::clone(&fake);
    let (items, summary) = run(
        cfg(),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://dedup.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 3);
    let sent = sent_urls(&fake_arc);
    let unique: BTreeSet<&String> = sent.iter().collect();
    assert_eq!(sent.len(), 3, "each URL is requested once: {sent:?}");
    assert_eq!(unique.len(), sent.len());
    assert_eq!(summary.pages_ok, 3);
}

#[test]
fn summary_counts_match_items() {
    // Each outcome sits on its own host, so the order of concurrent requests
    // cannot change the counts. A stop ends its host's requests for the run;
    // the stop host here has one URL, so nothing else is refused.
    let fake = Arc::new(FakeTransport::default());
    page(
        &fake,
        "https://summary.test/",
        &[
            "/ok",
            "https://summary-stop.test/stop",
            "https://summary-skip.test/skip",
            "https://summary-err.test/err",
        ],
    );
    page(&fake, "https://summary.test/ok", &[]);
    fake.reply(
        "https://summary-stop.test/stop",
        429,
        &[("retry-after", "30")],
        b"slow",
    );
    fake.reply(
        "https://summary-skip.test/skip",
        200,
        &[("content-type", "image/png")],
        b"\x89PNG",
    );
    fake.fail("https://summary-err.test/err");
    let (items, summary) = run(
        cfg().follow_scope(Scope::Any),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://summary.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 5);
    let mut ok = 0;
    let mut stopped = 0;
    let mut skipped = 0;
    let mut errors = 0;
    for item in &items {
        match item {
            Ok(r) => match &r.plan {
                FetchPlan::UseHttp => ok += 1,
                FetchPlan::StopAndReport { .. } => stopped += 1,
                FetchPlan::Skip { .. } => skipped += 1,
                FetchPlan::NeedsBrowser { .. } => {}
            },
            Err(_) => errors += 1,
        }
    }
    assert_eq!(summary.pages_ok, ok);
    assert_eq!(summary.pages_stopped.values().sum::<usize>(), stopped);
    assert_eq!(summary.pages_skipped, skipped);
    assert_eq!(summary.errors, errors);
    assert_eq!(summary.pages_stopped.get("RateLimited"), Some(&1));
    assert_eq!((ok, stopped, skipped, errors), (2, 1, 1, 1));
    assert_eq!(summary.urls_discovered, 5, "seed plus four links");
}

#[test]
fn stopped_pages_not_followed() {
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://stop-links.test/", &["/blocked"]);
    fake.reply(
        "https://stop-links.test/blocked",
        429,
        &[("retry-after", "10")],
        &html(&["/after"]),
    );
    let (items, _) = run(
        cfg(),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://stop-links.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 2);
    let sent = sent_urls(&fake);
    assert!(
        !sent.iter().any(|u| u.ends_with("/after")),
        "links of a stopped page are not followed: {sent:?}"
    );
}

#[test]
fn scope_applies_to_final_url() {
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://scope-final.test/", &["/go"]);
    fake.reply(
        "https://scope-final.test/go",
        302,
        &[("location", "https://other-final.test/landing")],
        b"",
    );
    page(
        &fake,
        "https://other-final.test/landing",
        &["https://scope-final.test/inside"],
    );
    page(&fake, "https://scope-final.test/inside", &[]);
    let (items, _) = run(
        cfg().follow_scope(Scope::SameHost),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://scope-final.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(
        items.len(),
        2,
        "the redirected page itself is still yielded"
    );
    let sent = sent_urls(&fake);
    assert!(
        !sent.iter().any(|u| u.ends_with("/inside")),
        "links from a page redirected out of scope are not followed: {sent:?}"
    );
}

#[test]
fn dropping_stream_cancels_work() {
    let fake = Arc::new(FakeTransport::default());
    let kids: Vec<String> = (0..40).map(|i| format!("/x{i}")).collect();
    let refs: Vec<&str> = kids.iter().map(String::as_str).collect();
    page(&fake, "https://cancel.test/", &refs);
    for kid in &kids {
        page(&fake, &format!("https://cancel.test{kid}"), &[]);
    }
    let probe = Arc::new(Probe::new(fake, Duration::from_millis(20)));
    let cfg = cfg().per_host_concurrency(2).build().unwrap();
    let guard = Arc::new(RunGuard::new(
        cfg,
        Arc::new(AnyPublic),
        Arc::clone(&probe) as Arc<dyn Transport>,
    ));
    let seeds = vec![Url::parse("https://cancel.test/").unwrap()];
    let mut stream = crawl_with(
        guard,
        Arc::new(TokioPause),
        Arc::new(HostGate::default()),
        seeds,
    )
    .unwrap();
    let first = stream.next();
    assert!(first.is_some());
    drop(stream);
    std::thread::sleep(Duration::from_millis(300));
    let before = probe.requests();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        probe.requests(),
        before,
        "no new requests after the stream is dropped"
    );
}

#[test]
fn frontier_is_bounded_regardless_of_links() {
    let origin = Url::parse("https://frontier.test/").unwrap();
    let mut frontier = Frontier::new(origin.clone(), Scope::SameHost, 10, 5);
    assert_eq!(frontier.offer(origin, 0), Offer::Enqueued);
    for i in 0..10_000 {
        let url = Url::parse(&format!("https://frontier.test/f{i}")).unwrap();
        let _ = frontier.offer(url, 1);
    }
    assert!(
        frontier.queued() <= 5,
        "queue holds {} URLs",
        frontier.queued()
    );
    assert!(
        frontier.seen() <= 5,
        "seen set holds {} URLs",
        frontier.seen()
    );
}

#[test]
fn frontier_limits_depth_and_scope() {
    let origin = Url::parse("https://frontier-rules.test/").unwrap();
    let mut frontier = Frontier::new(origin, Scope::SameHost, 1, 100);
    let inside = Url::parse("https://frontier-rules.test/a").unwrap();
    let outside = Url::parse("https://elsewhere.test/a").unwrap();
    assert_eq!(frontier.offer(inside.clone(), 2), Offer::Limit);
    assert_eq!(frontier.offer(outside, 1), Offer::OutOfScope);
    assert_eq!(frontier.offer(inside.clone(), 1), Offer::Enqueued);
    assert_eq!(frontier.offer(inside, 1), Offer::Known);
}

/// One fetch through the gated pipeline, sequentially, with real responses.
fn fetch_one(guard: &RunGuard, gate: &HostGate, url: &str) -> FetchResult {
    let url = Url::parse(url).unwrap();
    block_on(fetch_gated(guard, &TokioPause, &url, gate))
        .unwrap()
        .unwrap()
        .result
}

fn guard_for(builder: ConfigBuilder, transport: &Arc<FakeTransport>) -> RunGuard {
    RunGuard::new(
        builder.build().unwrap(),
        Arc::new(AnyPublic),
        Arc::clone(transport) as Arc<dyn Transport>,
    )
}

const LOGIN_PAGE: &[u8] =
    b"<html><body><form><input type=\"password\" name=\"pw\"></form></body></html>";

#[test]
fn stopped_host_gets_no_request() {
    // A real 429 on one URL ends the host; the next URL of that host is refused.
    let fake = Arc::new(FakeTransport::default());
    fake.reply(
        "https://gated-seed.test/a",
        429,
        &[("retry-after", "30")],
        b"slow",
    );
    fake.reply("https://gated-seed.test/b", 200, HTML, &html(&[]));
    let guard = guard_for(cfg(), &fake);
    let gate = HostGate::default();
    let first = fetch_one(&guard, &gate, "https://gated-seed.test/a");
    assert!(matches!(first.plan, FetchPlan::StopAndReport { .. }));
    let second = fetch_one(&guard, &gate, "https://gated-seed.test/b");
    assert!(matches!(
        second.plan,
        FetchPlan::StopAndReport {
            reason: StopReason::RateLimited { .. }
        }
    ));
    assert_eq!(
        sent_urls(&fake),
        vec!["https://gated-seed.test/a".to_owned()]
    );
}

#[test]
fn a_trailing_dot_does_not_escape_a_host_stop() {
    let fake = Arc::new(FakeTransport::default());
    fake.reply("https://dotted-gate.test./a", 429, &[], b"slow");
    fake.reply("https://dotted-gate.test/b", 200, HTML, &html(&[]));
    let guard = guard_for(cfg(), &fake);
    let gate = HostGate::default();
    fetch_one(&guard, &gate, "https://dotted-gate.test./a");
    let second = fetch_one(&guard, &gate, "https://dotted-gate.test/b");
    assert!(matches!(second.plan, FetchPlan::StopAndReport { .. }));
    assert_eq!(sent_urls(&fake).len(), 1);
}

#[test]
fn a_trailing_dot_shares_the_host_spacing() {
    let dotted = Url::parse("https://dotted-spacing.test./").unwrap();
    let plain = Url::parse("https://dotted-spacing.test/").unwrap();
    crate::limits::defer(
        &dotted,
        tokio::time::Instant::now() + Duration::from_secs(60),
    );
    assert!(!crate::limits::ready(&plain, tokio::time::Instant::now()));
}

#[test]
fn redirect_into_stopped_host_refused() {
    // A real 403 stops the target host; a redirect into it is refused at that hop.
    let fake = Arc::new(FakeTransport::default());
    fake.reply("https://gated-target.test/first", 403, &[], b"no");
    fake.reply(
        "https://gate-redirect.test/x",
        302,
        &[("location", "https://gated-target.test/y")],
        b"",
    );
    page(&fake, "https://gated-target.test/y", &[]);
    let guard = guard_for(cfg(), &fake);
    let gate = HostGate::default();
    fetch_one(&guard, &gate, "https://gated-target.test/first");
    let hop = fetch_one(&guard, &gate, "https://gate-redirect.test/x");
    assert!(matches!(
        hop.plan,
        FetchPlan::StopAndReport {
            reason: StopReason::Forbidden
        }
    ));
    let sent = sent_urls(&fake);
    assert!(
        !sent.iter().any(|u| u.ends_with("/y")),
        "redirect target must not be sent: {sent:?}"
    );
}

#[test]
fn body_detected_stop_ends_host_concurrency_one() {
    // A login page is a stop found in the body. Its host gets nothing more.
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://login-host.test/", &["/login", "/next"]);
    fake.reply("https://login-host.test/login", 200, HTML, LOGIN_PAGE);
    page(&fake, "https://login-host.test/next", &[]);
    let (items, summary) = run(
        cfg().per_host_concurrency(1),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://login-host.test/"],
        Arc::new(HostGate::default()),
    );
    let sent = sent_urls(&fake);
    assert!(
        !sent.iter().any(|u| u.ends_with("/next")),
        "host must be ended by the login wall: {sent:?}"
    );
    assert_eq!(items.len(), 3);
    assert_eq!(summary.pages_stopped.get("LoginWall"), Some(&2));
}

#[test]
fn body_detected_stop_limits_sends_concurrency_two() {
    // With two slots, requests already started may finish; none start after the stop.
    let fake = Arc::new(FakeTransport::default());
    let kids = ["/login", "/a", "/b", "/c", "/d"];
    page(&fake, "https://login-two.test/", &kids);
    fake.reply("https://login-two.test/login", 200, HTML, LOGIN_PAGE);
    for kid in ["/a", "/b", "/c", "/d"] {
        page(&fake, &format!("https://login-two.test{kid}"), &[]);
    }
    let probe = Arc::new(Probe::new(Arc::clone(&fake), Duration::from_millis(30)));
    let (items, _) = run(
        cfg().per_host_concurrency(2),
        Arc::clone(&probe) as Arc<dyn Transport>,
        &["https://login-two.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 6);
    let sent = probe.requests();
    assert!(
        sent <= 3,
        "root plus at most two in flight before the stop, sent {sent}"
    );
}

/// Orders two requests of one host: `/login` answers once `/a` is in flight, and
/// `/a` answers once `/login` is in, so `/a`'s slot frees, or its retry falls
/// due, while the verdict on `/login` is still pending.
struct Overlap {
    inner: Arc<FakeTransport>,
    a_sent: tokio::sync::watch::Sender<bool>,
    arrived: tokio::sync::watch::Receiver<bool>,
}

impl Transport for Overlap {
    fn get(&self, req: GetRequest) -> BoxFuture<'_, Result<Head, Error>> {
        Box::pin(async move {
            // The timeouts only end a failing run.
            let limit = Duration::from_secs(5);
            match req.url.path() {
                "/login" => {
                    let mut a_sent = self.a_sent.subscribe();
                    let _ = tokio::time::timeout(limit, a_sent.wait_for(|sent| *sent)).await;
                }
                "/a" => {
                    self.a_sent.send_replace(true);
                    let mut arrived = self.arrived.clone();
                    let _ = tokio::time::timeout(limit, arrived.wait_for(|arrived| *arrived)).await;
                }
                _ => {}
            }
            self.inner.get(req).await
        })
    }

    fn pin(&self, host: &str, addrs: &[IpAddr]) {
        self.inner.pin(host, addrs);
    }
}

#[test]
fn nothing_is_sent_while_a_stop_verdict_is_pending() {
    // The stop in the body, the stop in the status, and a retry that falls due
    // while the verdict is pending.
    let cases: [(&str, u16, &[u8], u16); 3] = [
        ("verdict-body.test", 200, LOGIN_PAGE, 200),
        ("verdict-status.test", 403, b"no", 200),
        ("verdict-retry.test", 200, LOGIN_PAGE, 503),
    ];
    for (host, status, body, a_status) in cases {
        let fake = Arc::new(FakeTransport::default());
        let root = format!("https://{host}/");
        page(&fake, &root, &["/login", "/a", "/b", "/c"]);
        fake.reply(&format!("{root}login"), status, HTML, body);
        fake.reply(&format!("{root}a"), a_status, HTML, &html(&[]));
        for kid in ["a", "b", "c"] {
            page(&fake, &format!("{root}{kid}"), &[]);
        }
        let (arrived, seen) = tokio::sync::watch::channel(false);
        let transport = Arc::new(Overlap {
            inner: Arc::clone(&fake),
            a_sent: tokio::sync::watch::Sender::new(false),
            arrived: seen,
        });
        let (items, _) = run(
            cfg().per_host_concurrency(2),
            transport as Arc<dyn Transport>,
            &[&root],
            Arc::new(HostGate::with_slow_verdict("/login", arrived)),
        );
        assert_eq!(items.len(), 5, "{host}");
        // The root and the two requests already in flight: nothing after them.
        let sent = sent_urls(&fake);
        assert_eq!(sent.len(), 3, "{host}: sent {sent:?}");
    }
}

#[test]
fn unauthorized_401_ends_host() {
    // A 401 ends the host in a crawl, reported as a login wall.
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://auth-host.test/", &["/locked", "/open"]);
    fake.reply(
        "https://auth-host.test/locked",
        401,
        &[("www-authenticate", "Basic")],
        b"no",
    );
    page(&fake, "https://auth-host.test/open", &[]);
    let (items, summary) = run(
        cfg().per_host_concurrency(1),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://auth-host.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 3);
    assert_eq!(summary.pages_stopped.get("LoginWall"), Some(&2));
    assert!(!sent_urls(&fake).iter().any(|u| u.ends_with("/open")));
}

#[test]
fn gate_rechecked_after_slot_wait() {
    // A holds the only slot while it is answered 429. B waits for that slot; its
    // check before the slot passed, so only the recheck after the wait refuses it.
    let fake = Arc::new(FakeTransport::default());
    fake.reply(
        "https://recheck.test/a",
        429,
        &[("retry-after", "30")],
        b"slow",
    );
    fake.reply("https://recheck.test/b", 200, HTML, &html(&[]));
    let slow = Arc::new(Probe::new(Arc::clone(&fake), Duration::from_millis(150)));
    let guard_slow = Arc::new(RunGuard::new(
        cfg().per_host_concurrency(1).build().unwrap(),
        Arc::new(AnyPublic),
        Arc::clone(&slow) as Arc<dyn Transport>,
    ));
    let gate = Arc::new(HostGate::default());
    let a_guard = Arc::clone(&guard_slow);
    let a_gate = Arc::clone(&gate);
    let a = runtime::runtime().unwrap().spawn(async move {
        let url = Url::parse("https://recheck.test/a").unwrap();
        fetch_gated(&a_guard, &TokioPause, &url, &a_gate).await
    });
    std::thread::sleep(Duration::from_millis(40));
    let b = fetch_one(&guard_slow, &gate, "https://recheck.test/b");
    assert!(
        matches!(b.plan, FetchPlan::StopAndReport { .. }),
        "B must be refused: {:?}",
        b.plan
    );
    let _ = block_on(a);
    let sent = sent_urls(&fake);
    assert!(
        !sent.iter().any(|u| u.ends_with("/b")),
        "B was sent after the host stopped: {sent:?}"
    );
}

#[test]
fn gate_checked_before_retry() {
    // A gets a 503 and waits out its backoff. B's 429 lands during that wait, so
    // A's retry is never sent.
    let fake = Arc::new(FakeTransport::default());
    fake.reply("https://retry-gate.test/a", 503, &[], b"busy");
    fake.reply("https://retry-gate.test/a", 200, HTML, &html(&[]));
    fake.reply(
        "https://retry-gate.test/b",
        429,
        &[("retry-after", "30")],
        b"slow",
    );
    let guard = Arc::new(guard_for(
        cfg()
            .per_host_concurrency(2)
            .retry_backoff(Duration::from_millis(400)),
        &fake,
    ));
    let gate = Arc::new(HostGate::default());
    let a_guard = Arc::clone(&guard);
    let a_gate = Arc::clone(&gate);
    let a = runtime::runtime().unwrap().spawn(async move {
        let url = Url::parse("https://retry-gate.test/a").unwrap();
        fetch_gated(&a_guard, &TokioPause, &url, &a_gate).await
    });
    std::thread::sleep(Duration::from_millis(60));
    let b = fetch_one(&guard, &gate, "https://retry-gate.test/b");
    assert!(matches!(b.plan, FetchPlan::StopAndReport { .. }));
    let _ = block_on(a);
    let a_sends = sent_urls(&fake)
        .iter()
        .filter(|u| u.ends_with("/a"))
        .count();
    assert_eq!(
        a_sends, 1,
        "the retry of A must not be sent once the host stopped"
    );
}

#[test]
fn max_crawl_duration_stops_crawl() {
    // 30 pages at 100 ms each, one slot: the 400 ms limit ends the crawl early.
    let fake = Arc::new(FakeTransport::default());
    let kids: Vec<String> = (0..30).map(|i| format!("/t{i}")).collect();
    let refs: Vec<&str> = kids.iter().map(String::as_str).collect();
    page(&fake, "https://time-limit.test/", &refs);
    for kid in &kids {
        page(&fake, &format!("https://time-limit.test{kid}"), &[]);
    }
    let probe = Arc::new(Probe::new(fake, Duration::from_millis(100)));
    let started = Instant::now();
    let (items, _) = run(
        cfg()
            .per_host_concurrency(1)
            .max_crawl_duration(Duration::from_millis(400)),
        Arc::clone(&probe) as Arc<dyn Transport>,
        &["https://time-limit.test/"],
        Arc::new(HostGate::default()),
    );
    assert!(
        items.len() < 31,
        "the time limit must stop the crawl, got {} items",
        items.len()
    );
    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "crawl ran {:?}",
        started.elapsed()
    );
}

#[test]
fn frame_links_not_followed() {
    // An iframe is reported as a frame link and never fetched.
    let fake = Arc::new(FakeTransport::default());
    let body = format!(
        "<html><body><p>{}</p><iframe src=\"/frame\"></iframe><a href=\"/ok\">ok</a></body></html>",
        "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(6)
    );
    fake.reply("https://frames.test/", 200, HTML, body.as_bytes());
    page(&fake, "https://frames.test/ok", &[]);
    let (items, _) = run(
        cfg(),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://frames.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 2);
    assert!(!sent_urls(&fake).iter().any(|u| u.ends_with("/frame")));
}

#[test]
fn queued_tasks_do_not_burn_deadline() {
    // 20 links on one host at 100 ms spacing with a 1 s request limit, plus one
    // link on another host. No queued request may time out, and the other host
    // is served early, not after the first host's queue.
    let fake = Arc::new(FakeTransport::default());
    let kids: Vec<String> = (0..20)
        .map(|i| format!("https://queue-a.test/q{i}"))
        .collect();
    let mut refs: Vec<&str> = kids.iter().map(String::as_str).collect();
    refs.push("https://queue-b.test/b");
    page(&fake, "https://queue-a.test/", &refs);
    for kid in &kids {
        page(&fake, kid, &[]);
    }
    page(&fake, "https://queue-b.test/b", &[]);
    let (items, summary) = run(
        cfg()
            .follow_scope(Scope::Any)
            .per_host_delay(Duration::from_millis(100))
            .connect_timeout(Duration::from_secs(1))
            .total_timeout(Duration::from_secs(1))
            .per_host_concurrency(2),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://queue-a.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 22);
    assert_eq!(summary.errors, 0, "no queued request may time out");
    let b_position = items
        .iter()
        .position(|i| {
            i.as_ref()
                .is_ok_and(|r| r.url.host_str() == Some("queue-b.test"))
        })
        .unwrap();
    assert!(b_position < 10, "queue-b served at position {b_position}");
}

#[test]
fn sitemaps_seed_the_frontier() {
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://sm-seed.test/", &[]);
    fake.reply(
        "https://sm-seed.test/sitemap.xml",
        200,
        &[("content-type", "application/xml")],
        b"<?xml version=\"1.0\"?><urlset><url><loc>https://sm-seed.test/s1</loc></url><url><loc>https://sm-seed.test/s2</loc></url></urlset>",
    );
    page(&fake, "https://sm-seed.test/s1", &[]);
    page(&fake, "https://sm-seed.test/s2", &[]);
    let (items, _) = run(
        cfg().sitemaps(true),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://sm-seed.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 3, "seed plus the two sitemap URLs");
    let urls = urls_ok(&items);
    assert!(urls.contains("https://sm-seed.test/s1") && urls.contains("https://sm-seed.test/s2"));
}

/// Delays the reply to chosen URLs, and records when each URL is sent, so a
/// test can order responses on one host.
struct Timed {
    inner: Arc<FakeTransport>,
    delays: HashMap<String, Duration>,
    starts: Mutex<Vec<(String, Instant)>>,
}

impl Timed {
    fn new(inner: Arc<FakeTransport>, delays: &[(&str, Duration)]) -> Self {
        Self {
            inner,
            delays: delays.iter().map(|(u, d)| ((*u).to_owned(), *d)).collect(),
            starts: Mutex::new(Vec::new()),
        }
    }

    fn first_start(&self, url: &str) -> Instant {
        lock(&self.starts)
            .iter()
            .find(|(u, _)| u == url)
            .map(|(_, at)| *at)
            .unwrap()
    }
}

impl Transport for Timed {
    fn get(&self, req: GetRequest) -> BoxFuture<'_, Result<Head, Error>> {
        Box::pin(async move {
            let url = req.url.to_string();
            lock(&self.starts).push((url.clone(), Instant::now()));
            if let Some(delay) = self.delays.get(&url) {
                tokio::time::sleep(*delay).await;
            }
            self.inner.get(req).await
        })
    }

    fn pin(&self, host: &str, addrs: &[IpAddr]) {
        self.inner.pin(host, addrs);
    }
}

#[test]
fn request_deadline_excludes_spacing_wait() {
    // Two links are queued at once on one host, 1.5 s apart, with a 1 s request
    // limit. The second must wait for its spacing, not inside its own deadline.
    let fake = Arc::new(FakeTransport::default());
    page(
        &fake,
        "https://spacing-a.test/",
        &["https://spacing-a.test/b", "https://spacing-a.test/c"],
    );
    page(&fake, "https://spacing-a.test/b", &[]);
    page(&fake, "https://spacing-a.test/c", &[]);
    let (items, summary) = run(
        cfg()
            .per_host_delay(Duration::from_millis(1500))
            .connect_timeout(Duration::from_secs(1))
            .total_timeout(Duration::from_secs(1))
            .per_host_concurrency(2),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://spacing-a.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 3);
    assert_eq!(
        summary.errors, 0,
        "a spacing wait must not time a request out"
    );
}

#[test]
fn crawl_delay_excludes_spacing_wait() {
    // Same as above with the spacing from robots.txt Crawl-delay: 3 and a 2 s limit.
    let fake = Arc::new(FakeTransport::default());
    fake.reply(
        "https://crawl-delay.test/robots.txt",
        200,
        &[("content-type", "text/plain")],
        b"User-agent: *\nCrawl-delay: 3\n",
    );
    page(
        &fake,
        "https://crawl-delay.test/",
        &["https://crawl-delay.test/b", "https://crawl-delay.test/c"],
    );
    page(&fake, "https://crawl-delay.test/b", &[]);
    page(&fake, "https://crawl-delay.test/c", &[]);
    let (items, summary) = run(
        cfg()
            .robots(RobotsMode::Respect)
            .connect_timeout(Duration::from_secs(1))
            .total_timeout(Duration::from_secs(2))
            .per_host_concurrency(2),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://crawl-delay.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 3);
    assert_eq!(summary.errors, 0, "Crawl-delay must not time a request out");
}

#[test]
fn retry_after_defers_host_without_spacing() {
    // Per-host delay is zero. /a answers 503 with Retry-After: 1 and then 200 on
    // its retry. /b (slow) links to /c, which is queued while /a's Retry-After
    // defers the host: /c must not start before that deferral ends.
    let fake = Arc::new(FakeTransport::default());
    let retry_after = [("retry-after", "1")];
    fake.reply("https://retry-after.test/a", 503, &retry_after, b"busy");
    page(&fake, "https://retry-after.test/a", &[]);
    page(&fake, "https://retry-after.test/", &[]);
    page(
        &fake,
        "https://retry-after.test/b",
        &["https://retry-after.test/c"],
    );
    page(&fake, "https://retry-after.test/c", &[]);
    let timed = Arc::new(Timed::new(
        Arc::clone(&fake),
        &[("https://retry-after.test/b", Duration::from_millis(300))],
    ));
    let (items, _) = run(
        cfg()
            .per_host_concurrency(2)
            .retries(1)
            .connect_timeout(Duration::from_secs(1))
            .total_timeout(Duration::from_secs(5)),
        Arc::clone(&timed) as Arc<dyn Transport>,
        &["https://retry-after.test/a", "https://retry-after.test/b"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 3, "a, b and c are all reported");
    let gap = timed
        .first_start("https://retry-after.test/c")
        .duration_since(timed.first_start("https://retry-after.test/a"));
    assert!(
        gap >= Duration::from_millis(900),
        "c started {gap:?} after a; Retry-After must defer the host"
    );
}

#[test]
fn stopped_host_queue_refused_without_retry_after_wait() {
    // Both links answer 503 with Retry-After: 5 and no retries. The first stops
    // the host; the second is queued behind it and must be refused at once, not
    // after the 5 s deferral.
    let fake = Arc::new(FakeTransport::default());
    let retry_after = [("retry-after", "5")];
    page(
        &fake,
        "https://stop-idle.test/",
        &["https://stop-idle.test/b", "https://stop-idle.test/c"],
    );
    for path in ["b", "c"] {
        fake.reply(
            &format!("https://stop-idle.test/{path}"),
            503,
            &retry_after,
            b"busy",
        );
    }
    let started = Instant::now();
    let (items, summary) = run(
        cfg()
            .per_host_concurrency(1)
            .retries(0)
            .total_timeout(Duration::from_secs(10)),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://stop-idle.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 3);
    assert_eq!(summary.pages_stopped.values().sum::<usize>(), 2);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "a stopped host's queue waited {:?}",
        started.elapsed()
    );
}

#[test]
fn stalled_consumer_ends_crawl_at_time_limit() {
    // 100 links, a 800 ms crawl limit, and a consumer that reads nothing for
    // 1.5 s. The send bound ends the crawl at the limit, and an item that was not
    // delivered is not counted.
    let fake = Arc::new(FakeTransport::default());
    let kids: Vec<String> = (0..100).map(|i| format!("/s{i}")).collect();
    let refs: Vec<&str> = kids.iter().map(String::as_str).collect();
    page(&fake, "https://stall.test/", &refs);
    for kid in &kids {
        page(&fake, &format!("https://stall.test{kid}"), &[]);
    }
    let guard = Arc::new(RunGuard::new(
        cfg()
            .follow_scope(Scope::Any)
            .per_host_concurrency(4)
            .max_crawl_duration(Duration::from_millis(800))
            .build()
            .unwrap(),
        Arc::new(AnyPublic),
        Arc::clone(&fake) as Arc<dyn Transport>,
    ));
    let seed = Url::parse("https://stall.test/").unwrap();
    let mut stream = crawl_with(
        guard,
        Arc::new(TokioPause),
        Arc::new(HostGate::default()),
        vec![seed],
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let items: Vec<CrawlItem> = stream.by_ref().collect();
    let summary = stream.summary().cloned().unwrap();
    assert!(items.len() < 101, "got {} items", items.len());
    let counted = summary.pages_ok
        + summary.errors
        + summary.pages_skipped
        + summary.pages_needs_browser
        + summary.pages_stopped.values().sum::<usize>();
    assert_eq!(counted, items.len(), "only delivered items are counted");
    assert!(
        summary.elapsed < Duration::from_millis(1400),
        "the crawl ran {:?} against a 800 ms limit",
        summary.elapsed
    );
}

#[test]
fn sitemap_drops_reach_the_summary() {
    // One sitemap URL is out of scope: it is dropped before the frontier and must
    // still be counted in the summary.
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://sm-drop.test/", &[]);
    fake.reply(
        "https://sm-drop.test/sitemap.xml",
        200,
        &[("content-type", "application/xml")],
        b"<?xml version=\"1.0\"?><urlset><url><loc>https://sm-drop.test/s1</loc></url><url><loc>https://elsewhere.test/x</loc></url></urlset>",
    );
    page(&fake, "https://sm-drop.test/s1", &[]);
    let (_, summary) = run(
        cfg().sitemaps(true),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://sm-drop.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(summary.urls_dropped_by_scope, 1);
}

#[test]
fn enqueue_after_first_item_is_fetched_before_end() {
    // The loop has no work left after the seed, so it goes idle. An enqueue made
    // while the consumer holds the seed must still be fetched.
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://enqueue.test/", &[]);
    page(&fake, "https://enqueue.test/late", &[]);
    let cfg = cfg().max_pages(10).build().unwrap();
    let guard = Arc::new(RunGuard::new(cfg, Arc::new(AnyPublic), fake.clone()));
    let seed = vec![Url::parse("https://enqueue.test/").unwrap()];
    let mut stream = crawl_with(
        guard,
        Arc::new(TokioPause),
        Arc::new(HostGate::default()),
        seed,
    )
    .unwrap();
    let first = stream.next().unwrap();
    assert!(first.is_ok());
    assert_eq!(
        stream.enqueue(&["https://enqueue.test/late"], 1).unwrap(),
        1
    );
    let rest: Vec<CrawlItem> = stream.by_ref().collect();
    assert_eq!(
        urls_ok(&rest),
        BTreeSet::from(["https://enqueue.test/late".to_owned()])
    );
    assert_eq!(stream.summary().unwrap().pages_ok, 2);
    assert!(stream.enqueue(&["https://enqueue.test/late"], 1).is_err());
}

#[test]
fn stop_host_from_the_consumer_refuses_later_urls() {
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://consumer-stop.test/", &[]);
    page(&fake, "https://consumer-stop.test/next", &[]);
    let cfg = cfg().max_pages(10).build().unwrap();
    let guard = Arc::new(RunGuard::new(cfg, Arc::new(AnyPublic), fake.clone()));
    let seed = vec![Url::parse("https://consumer-stop.test/").unwrap()];
    let mut stream = crawl_with(
        guard,
        Arc::new(TokioPause),
        Arc::new(HostGate::default()),
        seed,
    )
    .unwrap();
    let first = stream.next().unwrap().unwrap();
    // A path-only stop leaves the host alone.
    stream.stop_host(&first.url, StopReason::RobotsDisallowed);
    assert_eq!(stream.host_stop(&first.url), None);
    stream.stop_host(&first.url, StopReason::Captcha { provider: None });
    assert_eq!(
        stream.host_stop(&first.url),
        Some(StopReason::Captcha { provider: None })
    );
    stream
        .enqueue(&["https://consumer-stop.test/next"], 1)
        .unwrap();
    let second = stream.next().unwrap().unwrap();
    assert!(matches!(
        second.plan,
        FetchPlan::StopAndReport {
            reason: StopReason::Captcha { .. }
        }
    ));
    assert_eq!(
        sent_urls(&fake),
        vec!["https://consumer-stop.test/".to_owned()]
    );
}

#[test]
fn enqueue_respects_max_pages_and_skips_bad_input() {
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://enqueue-limit.test/", &[]);
    page(&fake, "https://enqueue-limit.test/a", &[]);
    let cfg = cfg().max_pages(1).build().unwrap();
    let guard = Arc::new(RunGuard::new(cfg, Arc::new(AnyPublic), fake.clone()));
    let seed = vec![Url::parse("https://enqueue-limit.test/").unwrap()];
    let mut stream = crawl_with(
        guard,
        Arc::new(TokioPause),
        Arc::new(HostGate::default()),
        seed,
    )
    .unwrap();
    let _first = stream.next().unwrap();
    // One valid, one unparseable, one over the length limit: two are parsed.
    let long = format!("https://enqueue-limit.test/{}", "x".repeat(3_000));
    let parsed = stream
        .enqueue(
            &["https://enqueue-limit.test/a", "not a url", long.as_str()],
            1,
        )
        .unwrap();
    assert_eq!(parsed, 1);
    let rest: Vec<CrawlItem> = stream.by_ref().collect();
    assert!(rest.is_empty(), "max_pages=1 leaves no room for /a");
    assert_eq!(stream.summary().unwrap().urls_dropped_by_limit, 1);
    let too_many: Vec<&str> = vec!["https://enqueue-limit.test/z"; 1_001];
    assert!(stream.enqueue(&too_many, 1).is_err());
}

#[test]
fn enqueue_strips_credentials_so_variants_are_one_page() {
    // `user:pw@` variants of one page are one page: they are deduplicated and
    // the request never carries the credentials.
    let fake = Arc::new(FakeTransport::default());
    page(&fake, "https://enqueue-cred.test/", &[]);
    page(&fake, "https://enqueue-cred.test/a", &[]);
    let cfg = cfg().max_pages(10).build().unwrap();
    let guard = Arc::new(RunGuard::new(cfg, Arc::new(AnyPublic), fake.clone()));
    let seed = vec![Url::parse("https://enqueue-cred.test/").unwrap()];
    let mut stream = crawl_with(
        guard,
        Arc::new(TokioPause),
        Arc::new(HostGate::default()),
        seed,
    )
    .unwrap();
    let _first = stream.next().unwrap();
    let accepted = stream
        .enqueue(
            &[
                "https://u1:pw-one@enqueue-cred.test/a",
                "https://u2:pw-two@enqueue-cred.test/a",
            ],
            1,
        )
        .unwrap();
    assert_eq!(accepted, 2);
    let rest: Vec<CrawlItem> = stream.by_ref().collect();
    assert_eq!(rest.len(), 1, "the two variants are one page");
    let sent = sent_urls(&fake);
    assert!(sent.iter().all(|u| !u.contains('@')), "{sent:?}");
    assert_eq!(sent.iter().filter(|u| u.ends_with("/a")).count(), 1);
}

#[test]
fn interstitial_ends_the_host_in_crawl_and_sitemap_paths() {
    let wall = b"<html><body>just a moment...</body></html>";
    for (host, sitemaps) in [("wall-page.test", false), ("wall-map.test", true)] {
        let fake = Arc::new(FakeTransport::default());
        let root = format!("https://{host}/");
        let walled = if sitemaps { "sitemap.xml" } else { "wall" };
        page(&fake, &root, &["/wall", "/a"]);
        fake.reply(&format!("{root}{walled}"), 503, HTML, wall);
        page(&fake, &format!("{root}a"), &[]);
        let (items, summary) = run(
            cfg().sitemaps(sitemaps).per_host_concurrency(1),
            Arc::clone(&fake) as Arc<dyn Transport>,
            &[&root],
            Arc::new(HostGate::default()),
        );
        let sent = sent_urls(&fake);
        let after = sent.iter().position(|u| u.ends_with(walled)).unwrap();
        assert_eq!(sent.len(), after + 1, "{host}: sent {sent:?}");
        assert!(summary.pages_stopped["Challenge"] >= 1, "{host}: {items:?}");
    }
}

// ---- Sitemap stops that do not stop the host ----

#[test]
fn a_robots_disallowed_sitemap_does_not_end_the_host() {
    let fake = Arc::new(FakeTransport::default());
    fake.reply(
        "https://sm-robots.test/robots.txt",
        200,
        &[("content-type", "text/plain")],
        b"User-agent: *\nDisallow: /sitemap.xml\n",
    );
    page(&fake, "https://sm-robots.test/", &["/a"]);
    page(&fake, "https://sm-robots.test/a", &[]);
    let (items, summary) = run(
        cfg().robots(RobotsMode::Respect).sitemaps(true),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://sm-robots.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 2);
    assert_eq!(summary.pages_ok, 2, "stopped: {:?}", summary.pages_stopped);
    assert!(!sent_urls(&fake).contains(&"https://sm-robots.test/sitemap.xml".to_owned()));
}

#[test]
fn a_sitemap_redirect_loop_does_not_end_the_host() {
    let fake = Arc::new(FakeTransport::default());
    for _ in 0..3 {
        fake.reply(
            "https://sm-loop.test/sitemap.xml",
            302,
            &[("location", "/sitemap.xml")],
            b"",
        );
    }
    page(&fake, "https://sm-loop.test/", &[]);
    let (items, summary) = run(
        cfg().sitemaps(true).max_redirects(2),
        Arc::clone(&fake) as Arc<dyn Transport>,
        &["https://sm-loop.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(items.len(), 1);
    assert_eq!(summary.pages_ok, 1, "stopped: {:?}", summary.pages_stopped);
}

#[test]
fn sitemap_warnings_and_stops_reach_the_summary() {
    let fake = Arc::new(FakeTransport::default());
    fake.reply(
        "https://sm-report.test/robots.txt",
        200,
        &[("content-type", "text/plain")],
        b"User-agent: *\nDisallow: /sitemap.xml\n",
    );
    page(&fake, "https://sm-report.test/", &[]);
    let (_, summary) = run(
        cfg().robots(RobotsMode::Respect).sitemaps(true),
        fake as Arc<dyn Transport>,
        &["https://sm-report.test/"],
        Arc::new(HostGate::default()),
    );
    assert_eq!(summary.sitemap_stops, [StopReason::RobotsDisallowed]);
    assert!(
        summary
            .sitemap_warnings
            .iter()
            .any(|w| w.contains("sitemap")),
        "{:?}",
        summary.sitemap_warnings
    );
}
