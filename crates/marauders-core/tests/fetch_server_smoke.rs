//! Checks that the Python test server (PLAN 9.5) starts from `cargo test` and
//! serves the fixtures. The helper is `tests/rust/server.rs`.

#[path = "../../../tests/rust/server.rs"]
mod server;

use server::TestServer;

#[test]
fn server_starts_from_cargo_test() {
    let s = TestServer::start();
    assert_ne!(s.port(), 0);
    let r = s.get("/f/static/");
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("text/html"));
    assert!(r.text().contains("Placeholder article"));
}

#[test]
fn server_flaky_fixture_fails_once_after_reset() {
    let s = TestServer::start();
    s.reset();
    assert_eq!(s.get("/f/flaky_503_then_200/").status, 503);
    assert_eq!(s.get("/f/flaky_503_then_200/").status, 200);
    s.reset();
    assert_eq!(s.get("/f/flaky_503_then_200/").status, 503);
}

#[test]
fn server_robots_are_set_and_reset_per_server() {
    let s = TestServer::start();
    s.reset();
    assert_eq!(s.get("/robots.txt").status, 404);
    s.set_robots_fixture("robots_disallow");
    let r = s.get("/robots.txt");
    assert_eq!(r.status, 200);
    assert!(r.text().contains("Disallow: /private/"));
    s.reset();
    assert_eq!(s.get("/robots.txt").status, 404);
}

#[test]
fn server_redirects_exactly_n_times() {
    let s = TestServer::start();
    let r = s.get("/redirect/2");
    assert_eq!((r.status, r.header("location")), (302, Some("/redirect/1")));
    let r = s.get("/redirect/1");
    assert_eq!((r.status, r.header("location")), (302, Some("/f/static/")));
}

#[test]
fn server_ignores_query_string_on_fixtures() {
    let s = TestServer::start();
    assert_eq!(s.get("/f/static/?n=1").body, s.get("/f/static/?n=2").body);
}

#[test]
fn server_hits_counts_per_path_and_reset_clears() {
    let s = TestServer::start();
    s.reset();
    let _ = s.get("/f/static/");
    let _ = s.get("/f/static/?n=2");
    let hits = s.get("/__hits").text();
    assert!(hits.contains("\"/f/static/\": 2"), "hits: {hits}");
    s.reset();
    assert_eq!(s.get("/__hits").text().trim(), "{}");
}

#[test]
fn server_retry_after_is_controllable() {
    let s = TestServer::start();
    s.reset();
    let r = s.get("/flaky503/?retry_after=86400");
    assert_eq!((r.status, r.header("retry-after")), (503, Some("86400")));
    assert_eq!(s.get("/flaky503/?retry_after=86400").status, 200);
}
