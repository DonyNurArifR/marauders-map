//! Cache tests (steps 2 10). Temp dirs only; no network.
//! Fetch-level tests inject a fake resolver and transport.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use time::OffsetDateTime;
use url::Url;

use super::{DiskCache, MemoryCache, entry_path, key_for};
use crate::config::{Config, RobotsMode};
use crate::fetch::{TokioPause, fetch_with};
use crate::guard::RunGuard;
use crate::guard::pinning::Transport;
use crate::resolver::Resolver;
use crate::runtime::block_on;
use crate::test_support::{FakeTransport, MapResolver};
use crate::types::{Cache, CacheEntry, CacheError, CacheKey, FetchPlan};
use std::net::IpAddr;

const PAGE: &str = "https://cache.test/page";
/// A page with visible text above the 200-character "little text" line, so
/// it plans as `UseHttp`. It contains "fresh body" for the assertions.
fn html_body() -> Vec<u8> {
    let filler = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(6);
    format!("<html><body><p>fresh body. {filler}</p></body></html>").into_bytes()
}

/// A temp directory removed on drop. Uses the platform temp dir.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path =
            std::env::temp_dir().join(format!("marauders-{tag}-{}-{nanos}", std::process::id()));
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Resolves every name to a public address.
struct AnyPublic;

impl Resolver for AnyPublic {
    fn resolve(&self, _host: &str) -> Result<Vec<IpAddr>, crate::error::Error> {
        Ok(vec![IpAddr::from([93, 184, 216, 34])])
    }
}

/// Counts `put` calls and delegates to a memory cache.
struct CountingCache {
    inner: MemoryCache,
    puts: AtomicUsize,
}

impl CountingCache {
    fn new() -> Self {
        Self {
            inner: MemoryCache::new(100, 1 << 20),
            puts: AtomicUsize::new(0),
        }
    }
}

impl Cache for CountingCache {
    fn get(&self, key: &CacheKey) -> Result<Option<CacheEntry>, CacheError> {
        self.inner.get(key)
    }
    fn put(&self, key: &CacheKey, entry: CacheEntry) -> Result<(), CacheError> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.inner.put(key, entry)
    }
}

/// Every call fails.
struct FailingCache;

impl Cache for FailingCache {
    fn get(&self, _key: &CacheKey) -> Result<Option<CacheEntry>, CacheError> {
        Err(CacheError::Io("test failure".to_owned()))
    }
    fn put(&self, _key: &CacheKey, _entry: CacheEntry) -> Result<(), CacheError> {
        Err(CacheError::Io("test failure".to_owned()))
    }
}

fn cfg_with(cache: Arc<dyn Cache>) -> Config {
    Config::builder()
        .robots(RobotsMode::Ignore)
        .per_host_delay(Duration::ZERO)
        .cache(Some(cache))
        .build()
        .unwrap()
}

fn guard(cfg: Config, transport: &Arc<FakeTransport>) -> RunGuard {
    RunGuard::new(
        cfg,
        Arc::new(AnyPublic),
        Arc::clone(transport) as Arc<dyn Transport>,
    )
}

fn page_url() -> Url {
    Url::parse(PAGE).unwrap()
}

fn fetch_once(guard: &RunGuard) -> Result<crate::types::FetchResult, crate::error::Error> {
    block_on(fetch_with(guard, &TokioPause, &page_url())).unwrap()
}

fn sends_to_page(transport: &FakeTransport) -> usize {
    transport.sent().iter().filter(|s| s.url == PAGE).count()
}

fn entry(body: &str, stored_at: OffsetDateTime) -> CacheEntry {
    CacheEntry {
        status: 200,
        headers: vec![(
            "content-type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        )],
        body: body.to_owned(),
        stored_at,
    }
}

fn key() -> CacheKey {
    key_for(&page_url(), &Config::default())
}

#[test]
fn cache_hit_returns_from_cache() {
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new(100, 1 << 20));
    let transport = Arc::new(FakeTransport::default());
    transport.reply(PAGE, 200, &[("content-type", "text/html")], &html_body());
    let first = fetch_once(&guard(cfg_with(Arc::clone(&cache)), &transport)).unwrap();
    assert!(!first.from_cache);
    // The second run has no reply queued: a real send would fail.
    let second = fetch_once(&guard(cfg_with(cache), &transport)).unwrap();
    assert!(second.from_cache, "second fetch must come from the cache");
    assert_eq!(second.status, 200);
    assert!(
        second
            .body
            .as_deref()
            .is_some_and(|b| b.contains("fresh body"))
    );
    assert!(matches!(second.plan, FetchPlan::UseHttp));
    assert_eq!(sends_to_page(&transport), 1);
}

#[test]
fn ttl_expiry_is_miss() {
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new(100, 1 << 20));
    let old = OffsetDateTime::now_utc() - time::Duration::hours(2);
    cache.put(&key(), entry("<p>stale</p>", old)).unwrap();
    let transport = Arc::new(FakeTransport::default());
    transport.reply(PAGE, 200, &[("content-type", "text/html")], &html_body());
    let result = fetch_once(&guard(cfg_with(cache), &transport)).unwrap();
    assert!(!result.from_cache, "an expired entry is a miss");
    assert!(
        result
            .body
            .as_deref()
            .is_some_and(|b| b.contains("fresh body"))
    );
    assert_eq!(sends_to_page(&transport), 1);
}

#[test]
fn corrupt_file_deleted_and_missed() {
    let dir = TempDir::new("corrupt");
    let cache = DiskCache::open(dir.path(), 1 << 20).unwrap();
    cache
        .put(&key(), entry("<p>ok</p>", OffsetDateTime::now_utc()))
        .unwrap();
    let path = entry_path(dir.path(), &key());
    std::fs::write(&path, b"\x00not a header\nbody").unwrap();
    assert!(
        matches!(cache.get(&key()), Ok(None)),
        "corrupt file is a miss"
    );
    assert!(!path.exists(), "corrupt file must be deleted");
}

#[test]
fn stop_not_cached() {
    let cache = Arc::new(CountingCache::new());
    let transport = Arc::new(FakeTransport::default());
    transport.reply(PAGE, 429, &[("retry-after", "30")], b"slow down");
    let result = fetch_once(&guard(cfg_with(cache.clone()), &transport)).unwrap();
    assert!(matches!(result.plan, FetchPlan::StopAndReport { .. }));
    assert_eq!(
        cache.puts.load(Ordering::SeqCst),
        0,
        "a stop is never stored"
    );
}

#[test]
fn skip_not_cached() {
    let cache = Arc::new(CountingCache::new());
    let transport = Arc::new(FakeTransport::default());
    transport.reply(PAGE, 200, &[("content-type", "image/png")], b"\x89PNG");
    let result = fetch_once(&guard(cfg_with(cache.clone()), &transport)).unwrap();
    assert!(matches!(result.plan, FetchPlan::Skip { .. }));
    assert_eq!(
        cache.puts.load(Ordering::SeqCst),
        0,
        "a skip is never stored"
    );
}

#[test]
fn set_cookie_response_not_cached() {
    let cache = Arc::new(CountingCache::new());
    let transport = Arc::new(FakeTransport::default());
    transport.reply(
        PAGE,
        200,
        &[
            ("content-type", "text/html"),
            ("set-cookie", "sid=1; Path=/"),
        ],
        &html_body(),
    );
    let result = fetch_once(&guard(cfg_with(cache.clone()), &transport)).unwrap();
    assert!(matches!(result.plan, FetchPlan::UseHttp));
    assert_eq!(
        cache.puts.load(Ordering::SeqCst),
        0,
        "Set-Cookie responses are never stored"
    );
}

#[test]
fn cache_error_is_miss_not_failure() {
    let cache: Arc<dyn Cache> = Arc::new(FailingCache);
    let transport = Arc::new(FakeTransport::default());
    transport.reply(PAGE, 200, &[("content-type", "text/html")], &html_body());
    let result = fetch_once(&guard(cfg_with(cache), &transport)).unwrap();
    assert!(!result.from_cache);
    assert!(
        result
            .body
            .as_deref()
            .is_some_and(|b| b.contains("fresh body"))
    );
}

#[test]
fn cache_max_bytes_evicts_lru() {
    // Each body is 1000 bytes; the cap holds two entries and not three.
    let cache = MemoryCache::new(100, 2_500);
    let body = "x".repeat(1000);
    let a = key_for(
        &Url::parse("https://cache.test/a").unwrap(),
        &Config::default(),
    );
    let b = key_for(
        &Url::parse("https://cache.test/b").unwrap(),
        &Config::default(),
    );
    let c = key_for(
        &Url::parse("https://cache.test/c").unwrap(),
        &Config::default(),
    );
    let now = OffsetDateTime::now_utc();
    cache.put(&a, entry(&body, now)).unwrap();
    cache.put(&b, entry(&body, now)).unwrap();
    // Touching `a` makes `b` the least recently used.
    assert!(cache.get(&a).unwrap().is_some());
    cache.put(&c, entry(&body, now)).unwrap();
    assert!(
        cache.get(&b).unwrap().is_none(),
        "least recently used entry is evicted"
    );
    assert!(cache.get(&a).unwrap().is_some());
    assert!(cache.get(&c).unwrap().is_some());
}

#[cfg(unix)]
#[test]
fn disk_store_user_only_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("perms");
    let cache = DiskCache::open(dir.path().join("store"), 1 << 20).unwrap();
    cache
        .put(&key(), entry("<p>ok</p>", OffsetDateTime::now_utc()))
        .unwrap();
    let dir_mode = std::fs::metadata(dir.path().join("store"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(dir_mode & 0o777, 0o700);
    let file_mode = std::fs::metadata(entry_path(&dir.path().join("store"), &key()))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(file_mode & 0o777, 0o600);
}

#[test]
fn atomic_write_no_partial_file() {
    let dir = TempDir::new("atomic");
    let cache = DiskCache::open(dir.path(), 1 << 20).unwrap();
    cache.fail_next_put();
    let failed = cache.put(&key(), entry("<p>half</p>", OffsetDateTime::now_utc()));
    assert!(failed.is_err(), "the injected failure must surface");
    assert!(
        !entry_path(dir.path(), &key()).exists(),
        "no entry file may appear before a complete write"
    );
    let leftovers = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(leftovers, 0, "a failed write leaves no temp file behind");
    assert!(matches!(cache.get(&key()), Ok(None)));
}

#[cfg(unix)]
#[test]
fn symlink_entry_not_followed() {
    let dir = TempDir::new("symlink");
    let outside = TempDir::new("outside");
    std::fs::create_dir_all(outside.path()).unwrap();
    let target = outside.path().join("target.txt");
    std::fs::write(&target, b"untouched").unwrap();
    let store = dir.path().join("store");
    let cache = DiskCache::open(&store, 1 << 20).unwrap();
    std::os::unix::fs::symlink(&target, entry_path(&store, &key())).unwrap();
    assert!(matches!(cache.get(&key()), Ok(None)), "a symlink is a miss");
    assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
}

#[test]
fn key_outside_dir_rejected() {
    let dir = TempDir::new("traversal");
    let cache = DiskCache::open(dir.path(), 1 << 20).unwrap();
    let evil = CacheKey("../escape".to_owned());
    assert!(
        cache
            .put(&evil, entry("x", OffsetDateTime::now_utc()))
            .is_err()
    );
    assert!(matches!(cache.get(&evil), Err(_) | Ok(None)));
    assert!(!dir.path().parent().unwrap().join("escape.entry").exists());
}

#[test]
fn disk_cache_respects_max_bytes() {
    let dir = TempDir::new("cap");
    let cache = DiskCache::open(dir.path(), 2_500).unwrap();
    let body = "y".repeat(1000);
    for path in ["a", "b", "c", "d"] {
        let url = Url::parse(&format!("https://cache.test/{path}")).unwrap();
        cache
            .put(
                &key_for(&url, &Config::default()),
                entry(&body, OffsetDateTime::now_utc()),
            )
            .unwrap();
    }
    let files = std::fs::read_dir(dir.path()).unwrap().count();
    assert!(files <= 2, "at most two entries fit, found {files}");
}

#[test]
fn key_differs_by_config_that_changes_result() {
    let url = page_url();
    let base = key_for(&url, &Config::default());
    let other_ua = Config::builder()
        .user_agent("other-agent/1.0".to_owned())
        .build()
        .unwrap();
    let other_accept = Config::builder()
        .accept("text/plain".to_owned())
        .build()
        .unwrap();
    assert_ne!(base, key_for(&url, &other_ua));
    assert_ne!(base, key_for(&url, &other_accept));
    assert_ne!(
        base,
        key_for(
            &Url::parse("https://cache.test/other").unwrap(),
            &Config::default()
        )
    );
    assert_eq!(base.0.len(), 64, "key is sha256 hex");
}

#[test]
fn cache_hit_still_passes_ssrf() {
    // A stored page for a private host must not be served once SSRF blocks it.
    let private = Url::parse("https://internal.test/page").unwrap();
    let resolver = MapResolver::default().with("internal.test", &["10.0.0.5"]);
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new(100, 1 << 20));
    let cfg = cfg_with(Arc::clone(&cache));
    cache
        .put(
            &key_for(&private, &cfg),
            entry("<p>secret</p>", OffsetDateTime::now_utc()),
        )
        .unwrap();
    let transport = Arc::new(FakeTransport::default());
    let guard = RunGuard::new(
        cfg,
        Arc::new(resolver),
        Arc::clone(&transport) as Arc<dyn Transport>,
    );
    let result = block_on(fetch_with(&guard, &TokioPause, &private))
        .unwrap()
        .unwrap();
    assert!(!result.from_cache);
    assert!(result.body.is_none(), "a blocked host returns no body");
    assert!(matches!(result.plan, FetchPlan::StopAndReport { .. }));
    assert!(transport.sent().is_empty());
}

/// Stores made for one 200 response with the given extra headers.
fn stores_for(extra: &[(&str, &str)]) -> usize {
    let cache = Arc::new(CountingCache::new());
    let transport = Arc::new(FakeTransport::default());
    let mut headers = vec![("content-type", "text/html")];
    headers.extend_from_slice(extra);
    transport.reply(PAGE, 200, &headers, &html_body());
    let _ = fetch_once(&guard(cfg_with(cache.clone()), &transport)).unwrap();
    cache.puts.load(Ordering::SeqCst)
}

#[test]
fn no_store_private_and_vary_star_not_cached() {
    assert_eq!(stores_for(&[("cache-control", "no-store")]), 0, "no-store");
    assert_eq!(
        stores_for(&[("cache-control", "max-age=60, private")]),
        0,
        "private"
    );
    assert_eq!(stores_for(&[("vary", "Accept-Language, *")]), 0, "Vary: *");
    // Directives with arguments are still the directive (fix round 2, D).
    assert_eq!(
        stores_for(&[("cache-control", "private=\"Set-Cookie\"")]),
        0,
        "private with a field name"
    );
    assert_eq!(
        stores_for(&[("cache-control", "max-age=60, no-store=1")]),
        0,
        "no-store with an argument"
    );
    assert_eq!(
        stores_for(&[("cache-control", "PRIVATE=\"x\"")]),
        0,
        "upper case directive with an argument"
    );
    assert_eq!(
        stores_for(&[("cache-control", "public, max-age=60")]),
        1,
        "a public response is stored"
    );
}

#[cfg(unix)]
#[test]
fn open_does_not_chmod_existing_dir() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("nochmod");
    std::fs::create_dir_all(dir.path()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let _cache = DiskCache::open(dir.path(), 1 << 20).unwrap();
    let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755, "an existing directory keeps its permissions");
}

#[test]
fn stale_temp_removed_and_fresh_temp_counted() {
    let dir = TempDir::new("temps");
    let cache = DiskCache::open(dir.path(), 2_000).unwrap();
    // A fresh temp file counts toward the cap: 1000 + the new entry is over 2000.
    let fresh = dir.path().join(".tmp-fresh");
    std::fs::write(&fresh, vec![b'f'; 1000]).unwrap();
    let body = "z".repeat(1100);
    cache
        .put(&key(), entry(&body, OffsetDateTime::now_utc()))
        .unwrap();
    assert!(matches!(cache.get(&key()), Ok(None)), "no room: not stored");
    assert!(fresh.exists(), "a fresh temp file is not removed");
    // A stale temp file (left by a crash) is removed, which frees its bytes.
    std::fs::remove_file(&fresh).unwrap();
    let stale = dir.path().join(".tmp-stale");
    std::fs::write(&stale, vec![b's'; 1000]).unwrap();
    let old = SystemTime::now() - Duration::from_hours(2);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(old)
        .unwrap();
    cache
        .put(&key(), entry(&body, OffsetDateTime::now_utc()))
        .unwrap();
    assert!(!stale.exists(), "a stale temp file is removed");
    assert!(
        matches!(cache.get(&key()), Ok(Some(_))),
        "the entry now fits"
    );
}

#[test]
fn a_cache_hit_asks_for_robots_only_when_the_host_is_free() {
    // The robots check of a hit is a request to the host.
    let robots = "https://held-cache.test/robots.txt";
    let url = Url::parse("https://held-cache.test/p").unwrap();
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new(100, 1 << 20));
    let transport = Arc::new(FakeTransport::default());
    for _ in 0..2 {
        transport.reply(robots, 404, &[], b"");
    }
    transport.reply(
        url.as_str(),
        200,
        &[("content-type", "text/html")],
        &html_body(),
    );
    let cfg = || {
        Config::builder()
            .per_host_delay(Duration::ZERO)
            .cache(Some(Arc::clone(&cache)))
            .build()
            .unwrap()
    };
    let fetch = |guard: RunGuard, url: Url| {
        block_on(fetch_with(&guard, &TokioPause, &url))
            .unwrap()
            .unwrap()
    };
    fetch(guard(cfg(), &transport), url.clone());
    let sent = transport.sent().len();
    let hold = crate::limits::hold_host(&url);
    let next = guard(cfg(), &transport);
    let run = std::thread::spawn(move || fetch(next, url));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(transport.sent().len(), sent, "{:?}", transport.sent());
    drop(hold);
    assert!(run.join().unwrap().from_cache);
}
