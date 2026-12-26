//! Sitemap tests (PLAN 4.8.2). They run on the fake transport: no network,
//! no loopback server, no timing assumptions.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use url::Url;

use super::{
    MAX_SITEMAP_DECODED_BYTES, MAX_SITEMAP_REQUESTS, MAX_SITEMAP_URLS, SitemapReport, read_with,
};
use crate::config::{Config, RobotsMode, Scope};
use crate::fetch::TokioPause;
use crate::guard::RunGuard;
use crate::guard::pinning::Transport;
use crate::resolver::Resolver;
use crate::runtime::block_on;
use crate::test_support::{FakeTransport, MapResolver};
use crate::types::StopReason;

const SITE: &str = "https://site.test";

fn guard(transport: &Arc<FakeTransport>) -> RunGuard {
    let cfg = Config::builder()
        .robots(RobotsMode::Ignore)
        .per_host_delay(Duration::ZERO)
        .build()
        .unwrap();
    let resolver: Arc<dyn Resolver> = Arc::new(
        MapResolver::default()
            .with("site.test", &["93.184.216.34"])
            .with("other.test", &["93.184.216.35"])
            .with("internal.test", &["10.0.0.5"])
            .with("b.site.test", &["93.184.216.36"]),
    );
    RunGuard::new(cfg, resolver, Arc::clone(transport) as Arc<dyn Transport>)
}

fn read(transport: &Arc<FakeTransport>, seeds: &[&str], scope: Scope) -> SitemapReport {
    let guard = guard(transport);
    let origin = Url::parse(SITE).unwrap();
    let seeds: Vec<Url> = seeds.iter().map(|s| Url::parse(s).unwrap()).collect();
    block_on(read_with(&guard, &TokioPause, &origin, &seeds, scope)).unwrap()
}

fn urlset(locs: &[String]) -> Vec<u8> {
    let mut out = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#,
    );
    for loc in locs {
        out.push_str("<url><loc>");
        out.push_str(loc);
        out.push_str("</loc></url>");
    }
    out.push_str("</urlset>");
    out.into_bytes()
}

fn index(children: &[String]) -> Vec<u8> {
    let mut out = String::from(r#"<?xml version="1.0"?><sitemapindex>"#);
    for child in children {
        out.push_str("<sitemap><loc>");
        out.push_str(child);
        out.push_str("</loc></sitemap>");
    }
    out.push_str("</sitemapindex>");
    out.into_bytes()
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(bytes).unwrap();
    enc.finish().unwrap()
}

fn xml_reply(transport: &FakeTransport, url: &str, body: &[u8]) {
    transport.reply(url, 200, &[("Content-Type", "application/xml")], body);
}

fn page_urls(report: &SitemapReport) -> Vec<String> {
    report.urls.iter().map(|u| u.as_str().to_owned()).collect()
}

#[test]
fn sitemap_index_followed_depth_2() {
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/sitemap.xml",
        &index(&[format!("{SITE}/part1.xml")]),
    );
    xml_reply(
        &t,
        "https://site.test/part1.xml",
        &urlset(&[format!("{SITE}/a"), format!("{SITE}/b")]),
    );
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::SameHost);
    assert_eq!(
        page_urls(&report),
        vec!["https://site.test/a", "https://site.test/b"]
    );
    assert_eq!(report.requests, 2);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

#[test]
fn sitemap_depth_3_refused() {
    // seed index (level 1) -> index (level 2) -> urlset (level 3): level 3 is not read.
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/sitemap.xml",
        &index(&[format!("{SITE}/mid.xml")]),
    );
    xml_reply(
        &t,
        "https://site.test/mid.xml",
        &index(&[format!("{SITE}/deep.xml")]),
    );
    xml_reply(
        &t,
        "https://site.test/deep.xml",
        &urlset(&[format!("{SITE}/hidden")]),
    );
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::SameHost);
    assert!(report.urls.is_empty());
    let sent: Vec<String> = t.sent().into_iter().map(|s| s.url).collect();
    assert!(!sent.contains(&format!("{SITE}/deep.xml")), "{sent:?}");
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("nested too deep"))
    );
}

#[test]
fn sitemap_over_50000_urls_truncated_with_warning() {
    let t = Arc::new(FakeTransport::default());
    let locs: Vec<String> = (0..=MAX_SITEMAP_URLS)
        .map(|i| format!("{SITE}/p{i}"))
        .collect();
    xml_reply(&t, "https://site.test/big.xml", &urlset(&locs));
    let report = read(&t, &["https://site.test/big.xml"], Scope::SameHost);
    assert_eq!(report.urls.len(), MAX_SITEMAP_URLS);
    assert_eq!(report.urls[0].as_str(), "https://site.test/p0");
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("truncated at 50000"))
    );
    assert!(report.dropped_by_limit >= 1);
}

#[test]
fn sitemap_gz_read() {
    let t = Arc::new(FakeTransport::default());
    let body = gzip(&urlset(&[format!("{SITE}/zipped")]));
    t.reply(
        "https://site.test/sitemap.xml.gz",
        200,
        &[("Content-Type", "application/gzip")],
        &body,
    );
    let report = read(&t, &["https://site.test/sitemap.xml.gz"], Scope::SameHost);
    assert_eq!(page_urls(&report), vec!["https://site.test/zipped"]);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

#[test]
fn sitemap_gzip_bomb_refused() {
    // 51 MiB of zeros gzips to a few tens of KiB; decoded output must stop at the cap.
    let t = Arc::new(FakeTransport::default());
    let zeros = vec![0u8; usize::try_from(MAX_SITEMAP_DECODED_BYTES).unwrap() + 1024 * 1024];
    let body = gzip(&zeros);
    assert!(body.len() < 1024 * 1024, "bomb fixture stays small");
    t.reply(
        "https://site.test/bomb.xml.gz",
        200,
        &[("Content-Type", "application/gzip")],
        &body,
    );
    let report = read(&t, &["https://site.test/bomb.xml.gz"], Scope::SameHost);
    assert!(report.urls.is_empty());
    assert!(
        report.warnings.iter().any(|w| w.contains("50 MiB")),
        "{:?}",
        report.warnings
    );
}

#[test]
fn sitemap_request_budget_50() {
    let t = Arc::new(FakeTransport::default());
    let children: Vec<String> = (0..60).map(|i| format!("{SITE}/c{i}.xml")).collect();
    xml_reply(&t, "https://site.test/sitemap.xml", &index(&children));
    for i in 0..60 {
        xml_reply(
            &t,
            &format!("https://site.test/c{i}.xml"),
            &urlset(&[format!("{SITE}/x{i}")]),
        );
    }
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::SameHost);
    assert_eq!(
        t.sent().len(),
        usize::try_from(MAX_SITEMAP_REQUESTS).unwrap()
    );
    assert_eq!(report.requests, MAX_SITEMAP_REQUESTS);
    assert_eq!(
        report.urls.len(),
        usize::try_from(MAX_SITEMAP_REQUESTS).unwrap() - 1
    );
    assert!(report.warnings.iter().any(|w| w.contains("request budget")));
}

#[test]
fn sitemap_child_out_of_scope_not_requested() {
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/sitemap.xml",
        &index(&["https://other.test/elsewhere.xml".to_owned()]),
    );
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::SameHost);
    assert_eq!(report.requests, 1);
    assert_eq!(report.dropped_by_scope, 1);
    assert_eq!(t.sent().len(), 1);
}

#[test]
fn sitemap_child_ssrf_refused_by_pipeline() {
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/sitemap.xml",
        &index(&["https://internal.test/private.xml".to_owned()]),
    );
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::Any);
    assert_eq!(t.sent().len(), 1, "the private child must not be sent");
    assert!(report.urls.is_empty());
}

#[test]
fn sitemap_doctype_refused() {
    let t = Arc::new(FakeTransport::default());
    let body = format!(
        r#"<?xml version="1.0"?><!DOCTYPE urlset [<!ENTITY e "{SITE}/x">]><urlset><url><loc>&e;</loc></url></urlset>"#
    );
    xml_reply(&t, "https://site.test/dtd.xml", body.as_bytes());
    let report = read(&t, &["https://site.test/dtd.xml"], Scope::SameHost);
    assert!(report.urls.is_empty());
    assert!(report.warnings.iter().any(|w| w.contains("DOCTYPE")));
}

#[test]
fn sitemap_entities_decoded_and_overlong_urls_dropped() {
    let t = Arc::new(FakeTransport::default());
    let long = format!("{SITE}/{}", "a".repeat(3000));
    let body = urlset(&[format!("{SITE}/q?b=2&amp;a=1"), long, format!("{SITE}/ok")]);
    xml_reply(&t, "https://site.test/entities.xml", &body);
    let report = read(&t, &["https://site.test/entities.xml"], Scope::SameHost);
    assert_eq!(
        page_urls(&report),
        vec!["https://site.test/q?a=1&b=2", "https://site.test/ok"]
    );
    assert_eq!(report.dropped_by_limit, 1);
}

#[test]
fn sitemap_undefined_entity_is_malformed() {
    let t = Arc::new(FakeTransport::default());
    let body = format!("<urlset><url><loc>{SITE}/&nbsp;x</loc></url></urlset>");
    xml_reply(&t, "https://site.test/bad.xml", body.as_bytes());
    let report = read(&t, &["https://site.test/bad.xml"], Scope::SameHost);
    assert!(report.urls.is_empty());
    assert!(report.warnings.iter().any(|w| w.contains("malformed")));
}

#[test]
fn sitemap_total_url_cap_across_run() {
    // Two sitemaps of 30,000 distinct URLs each: the run keeps 50,000 in total.
    let t = Arc::new(FakeTransport::default());
    let half = |offset: usize| -> Vec<String> {
        (offset..offset + 30_000)
            .map(|i| format!("{SITE}/q{i}"))
            .collect()
    };
    xml_reply(
        &t,
        "https://site.test/sitemap.xml",
        &index(&[format!("{SITE}/a.xml"), format!("{SITE}/b.xml")]),
    );
    xml_reply(&t, "https://site.test/a.xml", &urlset(&half(0)));
    xml_reply(&t, "https://site.test/b.xml", &urlset(&half(30_000)));
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::SameHost);
    assert_eq!(report.urls.len(), MAX_SITEMAP_URLS);
    assert!(
        report.warnings.iter().any(|w| w.contains("50000")),
        "{:?}",
        report.warnings
    );
}

#[test]
fn sitemap_stop_ends_host_requests_and_is_returned() {
    // A 429 on the first child stops the host: the other children are not requested.
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/sitemap.xml",
        &index(&[
            format!("{SITE}/a.xml"),
            format!("{SITE}/b.xml"),
            format!("{SITE}/c.xml"),
        ]),
    );
    t.reply("https://site.test/a.xml", 429, &[], b"");
    xml_reply(
        &t,
        "https://site.test/b.xml",
        &urlset(&[format!("{SITE}/b")]),
    );
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::SameHost);
    let sent: Vec<String> = t.sent().into_iter().map(|s| s.url).collect();
    assert_eq!(
        sent,
        vec!["https://site.test/sitemap.xml", "https://site.test/a.xml"]
    );
    assert_eq!(
        report.stops,
        vec![StopReason::RateLimited {
            retry_after_secs: None
        }]
    );
    assert!(report.urls.is_empty());
}

#[test]
fn sitemap_401_is_login_wall_stop() {
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/sitemap.xml",
        &index(&[format!("{SITE}/a.xml"), format!("{SITE}/b.xml")]),
    );
    t.reply("https://site.test/a.xml", 401, &[], b"");
    xml_reply(
        &t,
        "https://site.test/b.xml",
        &urlset(&[format!("{SITE}/b")]),
    );
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::SameHost);
    assert_eq!(t.sent().len(), 2);
    assert_eq!(report.stops, vec![StopReason::LoginWall]);
}

#[test]
fn sitemap_gz_magic_only() {
    // A `.gz` name with plain XML is read as XML: the decision is by magic bytes.
    // A gzip body under a plain name is gunzipped.
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/plain.xml.gz",
        &urlset(&[format!("{SITE}/plain")]),
    );
    t.reply(
        "https://site.test/zipped.xml",
        200,
        &[("Content-Type", "application/xml")],
        &gzip(&urlset(&[format!("{SITE}/zipped")])),
    );
    let report = read(
        &t,
        &[
            "https://site.test/plain.xml.gz",
            "https://site.test/zipped.xml",
        ],
        Scope::SameHost,
    );
    assert_eq!(
        page_urls(&report),
        vec!["https://site.test/plain", "https://site.test/zipped"]
    );
}

#[test]
fn sitemap_image_loc_ignored() {
    let t = Arc::new(FakeTransport::default());
    let body = format!(
        r#"<urlset xmlns:image="http://www.google.com/schemas/sitemap-image/1.1"><url><loc>{SITE}/page</loc><image:image><image:loc>{SITE}/img.png</image:loc></image:image></url></urlset>"#
    );
    xml_reply(&t, "https://site.test/img.xml", body.as_bytes());
    let report = read(&t, &["https://site.test/img.xml"], Scope::SameHost);
    assert_eq!(page_urls(&report), vec!["https://site.test/page"]);
}

#[test]
fn sitemap_userinfo_stripped() {
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/creds.xml",
        &urlset(&["https://user:secret@site.test/x".to_owned()]),
    );
    let report = read(&t, &["https://site.test/creds.xml"], Scope::SameHost);
    assert_eq!(page_urls(&report), vec!["https://site.test/x"]);
}

#[test]
fn sitemap_stop_applies_to_final_host() {
    // a.xml redirects to b.site.test, which answers 429. The stop belongs to
    // b.site.test, so site.test/c.xml is still requested.
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/sitemap.xml",
        &index(&[format!("{SITE}/a.xml"), format!("{SITE}/c.xml")]),
    );
    t.reply(
        "https://site.test/a.xml",
        302,
        &[("Location", "https://b.site.test/direct.xml")],
        b"",
    );
    t.reply("https://b.site.test/direct.xml", 429, &[], b"");
    xml_reply(
        &t,
        "https://site.test/c.xml",
        &urlset(&[format!("{SITE}/c")]),
    );
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::Any);
    let sent: Vec<String> = t.sent().into_iter().map(|s| s.url).collect();
    assert!(sent.contains(&format!("{SITE}/c.xml")), "{sent:?}");
    assert_eq!(
        report.stops,
        vec![StopReason::RateLimited {
            retry_after_secs: None
        }]
    );
    assert_eq!(page_urls(&report), vec!["https://site.test/c"]);
}

#[test]
fn sitemap_redirect_into_stopped_host_refused() {
    // b.site.test is stopped by its first child; a redirect into it is refused
    // at its hop, so b.site.test/second.xml is never sent.
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/sitemap.xml",
        &index(&[
            "https://b.site.test/first.xml".to_owned(),
            format!("{SITE}/a.xml"),
        ]),
    );
    t.reply("https://b.site.test/first.xml", 429, &[], b"");
    t.reply(
        "https://site.test/a.xml",
        302,
        &[("Location", "https://b.site.test/second.xml")],
        b"",
    );
    xml_reply(
        &t,
        "https://b.site.test/second.xml",
        &urlset(&["https://b.site.test/p".to_owned()]),
    );
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::Any);
    let sent: Vec<String> = t.sent().into_iter().map(|s| s.url).collect();
    assert!(
        !sent.contains(&"https://b.site.test/second.xml".to_owned()),
        "{sent:?}"
    );
    assert_eq!(
        report.stops,
        vec![StopReason::RateLimited {
            retry_after_secs: None
        }]
    );
    assert!(report.urls.is_empty());
}

#[test]
fn sitemap_401_at_final_host_stops_that_host() {
    // a.xml redirects to b.site.test/x.xml, which answers 401: b.site.test gets
    // no further sitemap request; site.test/c.xml still does.
    let t = Arc::new(FakeTransport::default());
    xml_reply(
        &t,
        "https://site.test/sitemap.xml",
        &index(&[
            format!("{SITE}/a.xml"),
            "https://b.site.test/y.xml".to_owned(),
            format!("{SITE}/c.xml"),
        ]),
    );
    t.reply(
        "https://site.test/a.xml",
        302,
        &[("Location", "https://b.site.test/x.xml")],
        b"",
    );
    t.reply("https://b.site.test/x.xml", 401, &[], b"");
    xml_reply(
        &t,
        "https://b.site.test/y.xml",
        &urlset(&["https://b.site.test/p".to_owned()]),
    );
    xml_reply(
        &t,
        "https://site.test/c.xml",
        &urlset(&[format!("{SITE}/c")]),
    );
    let report = read(&t, &["https://site.test/sitemap.xml"], Scope::Any);
    let sent: Vec<String> = t.sent().into_iter().map(|s| s.url).collect();
    assert!(
        !sent.contains(&"https://b.site.test/y.xml".to_owned()),
        "{sent:?}"
    );
    assert!(sent.contains(&format!("{SITE}/c.xml")), "{sent:?}");
    assert_eq!(report.stops, vec![StopReason::LoginWall]);
}
