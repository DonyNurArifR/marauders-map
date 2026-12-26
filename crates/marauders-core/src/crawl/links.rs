//! Link discovery (PLAN 4.10.2). Pure: no network, no I/O.

use std::collections::HashSet;

use scraper::{ElementRef, Html, Selector};
use url::Url;

use crate::dom;
use crate::error::Error;
use crate::normalize::normalize;
use crate::types::{Link, LinkKind};

/// Most links one page yields. Later candidates are dropped.
pub const MAX_LINKS_PER_PAGE: usize = 5_000;
/// Longest URL, in bytes, that is read from a page or a sitemap.
pub const MAX_URL_LEN: usize = 2_048;

/// Finds the links of one page (PLAN 4.10.2).
///
/// Candidates: `a[href]`, `area[href]`, `link[rel=next|prev]` and
/// `iframe[src]`. Frames are returned with [`LinkKind::Frame`] and are never
/// followed by a crawl. Skipped: `javascript:`, `mailto:`, `tel:` and `data:`
/// targets, empty values, `download` links, and `rel="nofollow"` unless
/// `follow_nofollow` is set. Relative targets resolve against `<base href>`
/// when present, else against `page_url`. Results are normalized and
/// de-duplicated in document order.
///
/// # Errors
/// [`Error::Extraction`] when the document is over a parse limit (the message
/// does not echo page text). [`Error::Internal`] if a built-in selector fails
/// to parse, which is a bug.
pub fn extract_links(
    html: &str,
    page_url: &Url,
    follow_nofollow: bool,
) -> Result<Vec<Link>, Error> {
    let doc = dom::parse_bounded(html)
        .map_err(|_| Error::Extraction("document exceeds a parse limit".to_owned()))?;
    let base = base_url(&doc, page_url);
    let candidates = Selector::parse("a[href], area[href], link[href], iframe[src]")
        .map_err(|_| Error::Internal("link selector does not parse".to_owned()))?;
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for element in doc.select(&candidates) {
        if out.len() >= MAX_LINKS_PER_PAGE {
            break;
        }
        let Some(link) = candidate_link(&element, &base, follow_nofollow) else {
            continue;
        };
        if seen.insert(link.url.as_str().to_owned()) {
            out.push(link);
        }
    }
    Ok(out)
}

/// The `<base href>` of the document, resolved against the page URL. Falls
/// back to the page URL when there is no usable base.
fn base_url(doc: &Html, page_url: &Url) -> Url {
    let Ok(base_selector) = Selector::parse("base[href]") else {
        return page_url.clone();
    };
    doc.select(&base_selector)
        .next()
        .and_then(|el| el.value().attr("href"))
        .map(str::trim)
        .filter(|href| href.len() <= MAX_URL_LEN)
        .and_then(|href| page_url.join(href).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .unwrap_or_else(|| page_url.clone())
}

/// One candidate element as a link, or `None` when it is skipped (4.10.2).
fn candidate_link(element: &ElementRef<'_>, base: &Url, follow_nofollow: bool) -> Option<Link> {
    let value = element.value();
    let name = value.name();
    let attr = if name == "iframe" { "src" } else { "href" };
    let raw = value.attr(attr)?.trim();
    if raw.is_empty() || raw.len() > MAX_URL_LEN || value.attr("download").is_some() {
        return None;
    }
    let rel = value.attr("rel").unwrap_or("").to_ascii_lowercase();
    let tokens: Vec<&str> = rel.split_ascii_whitespace().collect();
    if !follow_nofollow && tokens.contains(&"nofollow") {
        return None;
    }
    let kind = match name {
        "iframe" => LinkKind::Frame,
        "link" if tokens.contains(&"next") => LinkKind::Next,
        "link" if tokens.contains(&"prev") => LinkKind::Prev,
        "link" => return None,
        _ => LinkKind::Anchor,
    };
    if has_skipped_scheme(raw) {
        return None;
    }
    // A join keeps the base's userinfo, so it is stripped here.
    let mut joined = base.join(raw).ok()?;
    let _ = joined.set_username("");
    let _ = joined.set_password(None);
    let url = normalize(joined.as_str()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.as_str().len() > MAX_URL_LEN {
        return None;
    }
    Some(Link { url, kind })
}

/// `javascript:`, `mailto:`, `tel:` and `data:` targets (case-insensitive).
fn has_skipped_scheme(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    ["javascript:", "mailto:", "tel:", "data:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
}

#[cfg(test)]
mod tests {
    use url::Url;

    use std::fmt::Write as _;

    use super::extract_links;
    use crate::types::LinkKind;

    fn page() -> Url {
        Url::parse("https://www.example.test/dir/page.html").unwrap()
    }

    fn urls(html: &str, nofollow: bool) -> Vec<String> {
        extract_links(html, &page(), nofollow)
            .unwrap()
            .into_iter()
            .map(|l| l.url.as_str().to_owned())
            .collect()
    }

    #[test]
    fn skips_javascript_and_mailto() {
        let html = r#"
            <a href="javascript:void(0)">x</a>
            <a href="JavaScript:alert(1)">x</a>
            <a href="java&#x09;script:alert(1)">x</a>
            <a href="mailto:someone@example.test">x</a>
            <a href="tel:+15550100">x</a>
            <a href="data:text/html,hi">x</a>
            <a href="">empty</a>
            <a href="/keep">keep</a>
        "#;
        assert_eq!(urls(html, false), vec!["https://www.example.test/keep"]);
    }

    #[test]
    fn honors_base_href() {
        let html = r#"<html><head><base href="https://cdn.example.test/root/"></head>
            <body><a href="item">item</a><a href="../up">up</a></body></html>"#;
        assert_eq!(
            urls(html, false),
            vec![
                "https://cdn.example.test/root/item",
                "https://cdn.example.test/up",
            ]
        );
    }

    #[test]
    fn nofollow_skipped_by_default() {
        let html = r#"<a href="/a" rel="nofollow">a</a><a href="/b" rel="external NoFollow">b</a><a href="/c">c</a>"#;
        assert_eq!(urls(html, false), vec!["https://www.example.test/c"]);
    }

    #[test]
    fn nofollow_followed_when_enabled() {
        let html = r#"<a href="/a" rel="nofollow">a</a><a href="/c">c</a>"#;
        assert_eq!(
            urls(html, true),
            vec!["https://www.example.test/a", "https://www.example.test/c"]
        );
    }

    #[test]
    fn iframe_flagged_not_followed() {
        let html = r#"<iframe src="/embed"></iframe><a href="/a">a</a>"#;
        let links = extract_links(html, &page(), false).unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].kind, LinkKind::Frame);
        assert_eq!(links[0].url.as_str(), "https://www.example.test/embed");
        assert_eq!(links[1].kind, LinkKind::Anchor);
    }

    #[test]
    fn dedup_per_page() {
        let html = r#"<a href="/x">1</a><a href="/x#frag">2</a><a href="/x">3</a>
            <area href="/x"><link rel="next" href="/x">"#;
        let links = extract_links(html, &page(), false).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url.as_str(), "https://www.example.test/x");
    }

    #[test]
    fn download_and_long_urls_skipped_and_count_bounded() {
        let long = format!("/{}", "a".repeat(3_000));
        let html =
            format!(r#"<a href="/d" download>d</a><a href="{long}">l</a><a href="/ok">ok</a>"#);
        assert_eq!(urls(&html, false), vec!["https://www.example.test/ok"]);

        let many = (0..6_000).fold(String::new(), |mut acc, i| {
            let _ = write!(acc, r#"<a href="/p{i}">x</a>"#);
            acc
        });
        let got = extract_links(&many, &page(), false).unwrap();
        assert_eq!(got.len(), super::MAX_LINKS_PER_PAGE);
    }

    #[test]
    fn links_strip_userinfo() {
        let html = r#"<a href="https://user:secret@www.example.test/a">a</a>"#;
        assert_eq!(urls(html, false), vec!["https://www.example.test/a"]);
    }
}
