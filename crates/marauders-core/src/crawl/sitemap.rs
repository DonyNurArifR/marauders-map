//! Sitemaps (PLAN 4.8.2). Reads sitemap indexes and URL sets through the
//! fetch pipeline in raw mode. Every request passes the SSRF and robots
//! checks, the size caps and the deadline. Hostile input: no DTD or entity
//! expansion, bounded gzip output, capped URL count and length, fixed depth
//! and request budget, and a linear parse with no recursion on input depth.

#[cfg(test)]
mod tests;

use std::collections::{HashSet, VecDeque};
use std::io::Read;

use flate2::read::MultiGzDecoder;
use quick_xml::Reader;
use quick_xml::events::{BytesRef, Event};
use url::Url;

use crate::config::Scope;
use crate::crawl::links::MAX_URL_LEN;
use crate::crawl::scope::in_scope;
use crate::error::Error;
use crate::fetch::{Fetched, Pause, TokioPause, fetch_raw_with};
use crate::guard::RunGuard;
use crate::normalize::normalize;
use crate::types::{FetchPlan, StopReason};

/// Most entries read from one sitemap (URL entries or child sitemaps).
pub const MAX_SITEMAP_URLS: usize = 50_000;
/// Most decoded bytes read from one sitemap, after gunzip.
pub const MAX_SITEMAP_DECODED_BYTES: u64 = 50 * 1024 * 1024;
/// Deepest sitemap level read. Seeds are level 1; children of an index are
/// read only up to this level.
pub const MAX_SITEMAP_DEPTH: u8 = 2;
/// Sitemap requests per run, including seeds. Robots requests are not counted.
pub const MAX_SITEMAP_REQUESTS: u32 = 50;

/// What reading the sitemaps of one run produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SitemapReport {
    /// Normalized, in-scope page URLs, de-duplicated in first-seen order.
    pub urls: Vec<Url>,
    /// URLs and child sitemaps dropped by scope.
    pub dropped_by_scope: usize,
    /// URLs and child sitemaps dropped by a count or length cap.
    pub dropped_by_limit: usize,
    /// Sitemap requests sent through the pipeline.
    pub requests: u32,
    /// Warnings with no URL, query or page text in them.
    pub warnings: Vec<String>,
}

/// Reads the sitemaps at `seeds` and the children of any index among them
/// (PLAN 4.8.2). `origin` is the crawl's start URL; `scope` applies to every
/// URL read, including child sitemaps.
pub async fn read_sitemaps(
    guard: &RunGuard,
    origin: &Url,
    seeds: &[Url],
    scope: Scope,
) -> SitemapReport {
    read_with(guard, &TokioPause, origin, seeds, scope).await
}

/// [`read_sitemaps`] with an injected pause (tests).
pub(crate) async fn read_with(
    guard: &RunGuard,
    pause: &dyn Pause,
    origin: &Url,
    seeds: &[Url],
    scope: Scope,
) -> SitemapReport {
    let mut run = Run::new(origin, scope);
    for seed in seeds {
        match normalize(seed.as_str()) {
            Ok(url) if in_scope(origin, &url, scope) => run.enqueue(url, 1),
            Ok(_) => run.report.dropped_by_scope += 1,
            Err(_) => run.warn(MSG_INVALID_URL),
        }
    }
    while let Some((url, depth)) = run.queue.pop_front() {
        if run.report.requests >= MAX_SITEMAP_REQUESTS {
            run.warn(MSG_BUDGET);
            break;
        }
        run.report.requests += 1;
        let body = match load(guard, pause, &url).await {
            Ok(body) => body,
            Err(message) => {
                run.warn(message);
                continue;
            }
        };
        let parsed = match parse(&body) {
            Ok(parsed) => parsed,
            Err(message) => {
                run.warn(message);
                continue;
            }
        };
        if parsed.truncated {
            run.warn(MSG_TRUNCATED);
            run.report.dropped_by_limit += 1;
        }
        for raw in parsed.locs {
            run.entry(&raw, parsed.kind, depth);
        }
    }
    run.report
}

/// Warnings. Fixed text only: no URL, query, userinfo or page content.
const MSG_INVALID_URL: &str = "sitemap url invalid; skipped";
const MSG_BUDGET: &str = "sitemap request budget reached; remaining sitemaps not read";
const MSG_TRUNCATED: &str = "sitemap truncated at 50000 entries";
const MSG_TOO_DEEP: &str = "sitemap index nested too deep; not followed";
const MSG_MALFORMED: &str = "sitemap is malformed; skipped";
const MSG_DOCTYPE: &str = "sitemap refused: DOCTYPE declarations are not read";
const MSG_ROOT: &str = "sitemap root is neither urlset nor sitemapindex; skipped";
const MSG_GZIP: &str = "sitemap gzip could not be read; skipped";
const MSG_GZIP_CAP: &str = "sitemap over 50 MiB decoded; skipped";
const MSG_SSRF: &str = "sitemap address refused by SSRF guard; skipped";
const MSG_ROBOTS: &str = "sitemap disallowed by robots.txt; skipped";
const MSG_STOPPED: &str = "sitemap request stopped; skipped";
const MSG_STATUS: &str = "sitemap status not successful; skipped";
const MSG_TIMEOUT: &str = "sitemap request timed out; skipped";
const MSG_NETWORK: &str = "sitemap network error; skipped";
const MSG_FAILED: &str = "sitemap request failed; skipped";
const MSG_BODY_LARGE: &str = "sitemap body too large; skipped";

/// State of one read: the queue, what was seen, and the report.
struct Run<'a> {
    origin: &'a Url,
    scope: Scope,
    queue: VecDeque<(Url, u8)>,
    visited: HashSet<String>,
    seen_urls: HashSet<String>,
    report: SitemapReport,
}

impl<'a> Run<'a> {
    fn new(origin: &'a Url, scope: Scope) -> Self {
        Self {
            origin,
            scope,
            queue: VecDeque::new(),
            visited: HashSet::new(),
            seen_urls: HashSet::new(),
            report: SitemapReport::default(),
        }
    }

    fn warn(&mut self, message: &str) {
        if !self.report.warnings.iter().any(|w| w == message) {
            self.report.warnings.push(message.to_owned());
        }
    }

    /// Queues a sitemap once, at `depth`.
    fn enqueue(&mut self, url: Url, depth: u8) {
        if self.visited.insert(url.as_str().to_owned()) {
            self.queue.push_back((url, depth));
        }
    }

    /// Handles one `<loc>` of a sitemap at `depth` (PLAN 4.8.2, 4.10.3).
    fn entry(&mut self, raw: &str, kind: Kind, depth: u8) {
        let trimmed = raw.trim();
        if trimmed.len() > MAX_URL_LEN {
            self.report.dropped_by_limit += 1;
            return;
        }
        let Ok(url) = normalize(trimmed) else {
            return;
        };
        if !matches!(url.scheme(), "http" | "https") {
            return;
        }
        if !in_scope(self.origin, &url, self.scope) {
            self.report.dropped_by_scope += 1;
            return;
        }
        match kind {
            Kind::UrlSet => {
                if self.seen_urls.insert(url.as_str().to_owned()) {
                    self.report.urls.push(url);
                }
            }
            Kind::Index => {
                if depth >= MAX_SITEMAP_DEPTH {
                    self.warn(MSG_TOO_DEEP);
                } else {
                    self.enqueue(url, depth + 1);
                }
            }
        }
    }
}

/// Sends one sitemap request through the pipeline and returns its decoded
/// bytes. A stop, a non-success status or a failed request is a warning.
async fn load(guard: &RunGuard, pause: &dyn Pause, url: &Url) -> Result<Vec<u8>, &'static str> {
    let Fetched { result, raw } = fetch_raw_with(guard, pause, url)
        .await
        .map_err(|e| error_message(&e))?;
    if let FetchPlan::StopAndReport { reason } = &result.plan {
        return Err(match reason {
            StopReason::SsrfBlocked { .. } => MSG_SSRF,
            StopReason::RobotsDisallowed => MSG_ROBOTS,
            _ => MSG_STOPPED,
        });
    }
    if !(200..300).contains(&result.status) {
        return Err(MSG_STATUS);
    }
    let bytes = raw.ok_or(MSG_FAILED)?;
    decode(bytes, url)
}

fn error_message(error: &Error) -> &'static str {
    match error {
        Error::Timeout(_) => MSG_TIMEOUT,
        Error::Network(_) => MSG_NETWORK,
        Error::BodyTooLarge(_) => MSG_BODY_LARGE,
        Error::InvalidUrl(_) => MSG_INVALID_URL,
        _ => MSG_FAILED,
    }
}

/// Gunzips when the URL ends in `.gz` or the bytes start with the gzip magic,
/// with the decoded size capped (PLAN 4.8.2). Plain bodies get the same cap.
fn decode(bytes: Vec<u8>, url: &Url) -> Result<Vec<u8>, &'static str> {
    let gzipped =
        bytes.starts_with(&[0x1f, 0x8b]) || url.path().to_ascii_lowercase().ends_with(".gz");
    let cap = MAX_SITEMAP_DECODED_BYTES;
    if !gzipped {
        return if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > cap {
            Err(MSG_GZIP_CAP)
        } else {
            Ok(bytes)
        };
    }
    let mut out = Vec::new();
    MultiGzDecoder::new(bytes.as_slice())
        .take(cap + 1)
        .read_to_end(&mut out)
        .map_err(|_| MSG_GZIP)?;
    if u64::try_from(out.len()).unwrap_or(u64::MAX) > cap {
        return Err(MSG_GZIP_CAP);
    }
    Ok(out)
}

/// Which kind of sitemap a document is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    UrlSet,
    Index,
}

/// The `<loc>` values of one sitemap, read in order and capped.
struct Parsed {
    kind: Kind,
    locs: Vec<String>,
    truncated: bool,
}

/// Parses one sitemap (PLAN 4.8.2). Linear: one pass over events, no
/// recursion, and no DTD or entity expansion. A DOCTYPE, an unknown entity or
/// malformed XML rejects the whole document.
fn parse(xml: &[u8]) -> Result<Parsed, &'static str> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut kind: Option<Kind> = None;
    let mut in_entry = false;
    let mut in_loc = false;
    let mut text = String::new();
    let mut locs = Vec::new();
    let mut truncated = false;
    loop {
        let event = reader
            .read_event_into(&mut buf)
            .map_err(|_| MSG_MALFORMED)?;
        match event {
            Event::Eof => break,
            Event::DocType(_) => return Err(MSG_DOCTYPE),
            Event::Start(start) => {
                let name = start.local_name();
                match kind {
                    None => {
                        kind = Some(match name.as_ref() {
                            "urlset" => Kind::UrlSet,
                            "sitemapindex" => Kind::Index,
                            _ => return Err(MSG_ROOT),
                        });
                    }
                    Some(_) if name.as_ref() == "url" || name.as_ref() == "sitemap" => {
                        in_entry = true;
                    }
                    Some(_) if name.as_ref() == "loc" && in_entry => {
                        in_loc = true;
                        text.clear();
                    }
                    Some(_) => {}
                }
            }
            Event::End(end) => match end.local_name().as_ref() {
                "loc" if in_loc => {
                    in_loc = false;
                    if locs.len() >= MAX_SITEMAP_URLS {
                        truncated = true;
                        break;
                    }
                    locs.push(std::mem::take(&mut text));
                }
                "url" | "sitemap" => in_entry = false,
                _ => {}
            },
            Event::Text(content) if in_loc => {
                let piece = {
                    let piece: &str = &content;
                    piece
                };
                append_bounded(&mut text, piece);
            }
            Event::CData(content) if in_loc => {
                let piece = {
                    let piece: &str = &content;
                    piece
                };
                append_bounded(&mut text, piece);
            }
            Event::GeneralRef(reference) if in_loc => {
                let piece = resolve_reference(&reference)?;
                append_bounded(&mut text, piece.encode_utf8(&mut [0u8; 4]));
            }
            _ => {}
        }
        buf.clear();
    }
    let kind = kind.ok_or(MSG_ROOT)?;
    Ok(Parsed {
        kind,
        locs,
        truncated,
    })
}

/// Appends `piece` to `text` until the text is one byte past the URL cap.
/// Longer values stay over the cap, so the length check drops them.
fn append_bounded(text: &mut String, piece: &str) {
    let room = (MAX_URL_LEN + 1).saturating_sub(text.len());
    let mut end = piece.len().min(room);
    while !piece.is_char_boundary(end) {
        end -= 1;
    }
    text.push_str(&piece[..end]);
}

/// The character for an entity reference: the five predefined entities and
/// numeric character references. Any other name is malformed.
fn resolve_reference(reference: &BytesRef<'_>) -> Result<char, &'static str> {
    if reference.is_char_ref() {
        return reference
            .resolve_char_ref()
            .ok()
            .flatten()
            .ok_or(MSG_MALFORMED);
    }
    match reference.as_ref() {
        "amp" => Ok('&'),
        "lt" => Ok('<'),
        "gt" => Ok('>'),
        "quot" => Ok('"'),
        "apos" => Ok('\''),
        _ => Err(MSG_MALFORMED),
    }
}
