//! URL normalization (PLAN 4.8.3).

use url::Url;

use crate::error::Error;

/// Normalizes a URL string for requests, dedup and cache keys (4.8.3).
///
/// # Errors
/// [`Error::InvalidUrl`] if `input` does not parse as an absolute URL.
pub fn normalize(input: &str) -> Result<Url, Error> {
    // The parser's message names the problem; the input is not echoed, so
    // userinfo in it never reaches an error or a log.
    let mut url = Url::parse(input).map_err(|e| Error::InvalidUrl(e.to_string()))?;

    // Steps 1, 3: the url crate lowercases scheme and host and converts the
    // host to punycode while parsing, so they need no code here.

    // Step 2: remove the default port.
    if url.port().is_some() && url.port() == default_port(url.scheme()) {
        url.set_port(None)
            .map_err(|()| Error::InvalidUrl("cannot remove port".to_owned()))?;
    }

    // Step 4: remove the fragment.
    url.set_fragment(None);

    // Steps 5 and 6 apply to hierarchical URLs only. An opaque path such as
    // `mailto:` or `data:` is kept as it is.
    if !url.cannot_be_a_base() {
        // Step 5: an empty path becomes "/".
        if url.path().is_empty() {
            url.set_path("/");
        }
        // Step 6: resolve "." and ".." segments (RFC 3986, section 5.2.4).
        let path = url.path().to_owned();
        let resolved = remove_dot_segments(&path);
        if resolved != path {
            url.set_path(&resolved);
        }
    }

    // Steps 7 to 8: drop tracking parameters, then sort the rest by decoded
    // name and value. Each parameter keeps its raw bytes, so the requested
    // resource does not change. Duplicates are kept.
    if let Some(query) = url.query().map(str::to_owned) {
        let mut kept: Vec<(Vec<u8>, Vec<u8>, &str)> = query
            .split('&')
            .filter_map(|raw| {
                let (name, value) = raw.split_once('=').unwrap_or((raw, ""));
                let name = decode_form(name);
                if is_tracking_param(&name) {
                    None
                } else {
                    Some((name, decode_form(value), raw))
                }
            })
            .collect();
        kept.sort();
        let joined = kept
            .iter()
            .map(|(_, _, raw)| *raw)
            .collect::<Vec<_>>()
            .join("&");
        if joined.is_empty() {
            url.set_query(None);
        } else if joined != query {
            url.set_query(Some(&joined));
        }
    }

    // Step 9: a trailing slash stays as given.
    Ok(url)
}

/// Decodes a query component to bytes: `+` is a space and `%XX` is one byte.
/// A malformed escape stays as it is. The result is never lossy, so two
/// different escapes never compare equal.
fn decode_form(raw: &str) -> Vec<u8> {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len()
                && hex(bytes[i + 1]).is_some()
                && hex(bytes[i + 2]).is_some() =>
            {
                // Both digits were checked above, so the unwraps cannot fail.
                let hi = hex(bytes[i + 1]).unwrap_or(0);
                let lo = hex(bytes[i + 2]).unwrap_or(0);
                out.push(hi * 16 + lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// `utm_*`, `fbclid`, `gclid`, `mc_cid`, `mc_eid` (PLAN 4.8.3). The match is
/// case-sensitive, as the plan states the names in lowercase.
fn is_tracking_param(decoded_name: &[u8]) -> bool {
    decoded_name.starts_with(b"utm_")
        || matches!(decoded_name, b"fbclid" | b"gclid" | b"mc_cid" | b"mc_eid")
}

/// RFC 3986 section 5.2.4 on an absolute path (which starts with "/").
fn remove_dot_segments(path: &str) -> String {
    let segments: Vec<&str> = path.split('/').collect();
    let last = segments.len() - 1;
    let mut out: Vec<&str> = vec![""];
    for (i, seg) in segments.iter().enumerate().skip(1) {
        match *seg {
            "." => {
                if i == last {
                    out.push("");
                }
            }
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
                if i == last {
                    out.push("");
                }
            }
            s => out.push(s),
        }
    }
    out.join("/")
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn norm(s: &str) -> String {
        normalize(s).unwrap().to_string()
    }

    #[test]
    fn lowercases_scheme_and_host() {
        assert_eq!(norm("HTTP://Example.COM/Path"), "http://example.com/Path");
    }

    #[test]
    fn strips_default_port() {
        assert_eq!(norm("http://example.com:80/a"), "http://example.com/a");
        assert_eq!(norm("https://example.com:443/a"), "https://example.com/a");
        assert_eq!(
            norm("http://example.com:8080/a"),
            "http://example.com:8080/a"
        );
    }

    #[test]
    fn strips_fragment() {
        assert_eq!(norm("https://example.com/a#frag"), "https://example.com/a");
    }

    #[test]
    fn root_path_when_empty() {
        assert_eq!(norm("https://example.com"), "https://example.com/");
        assert_eq!(norm("https://example.com/a/"), "https://example.com/a/");
    }

    #[test]
    fn resolves_dot_segments() {
        assert_eq!(
            norm("https://example.com/a/b/../c/./d"),
            "https://example.com/a/c/d"
        );
        assert_eq!(norm("https://example.com/a/b/.."), "https://example.com/a/");
        assert_eq!(norm("https://example.com/../.."), "https://example.com/");
    }

    #[test]
    fn drops_tracking_params() {
        assert_eq!(
            norm(
                "https://e.com/?utm_source=x&id=1&fbclid=abc&gclid=g&mc_cid=c&mc_eid=e&utm_medium=m"
            ),
            "https://e.com/?id=1"
        );
        assert_eq!(norm("https://e.com/?utm_source=x"), "https://e.com/");
    }

    #[test]
    fn sorts_query_keeps_duplicates() {
        assert_eq!(
            norm("https://e.com/?b=2&a=2&a=1&a=1"),
            "https://e.com/?a=1&a=1&a=2&b=2"
        );
    }

    #[test]
    fn rejects_invalid_input_without_panic() {
        assert!(matches!(normalize("not a url"), Err(Error::InvalidUrl(_))));
        assert!(matches!(normalize(""), Err(Error::InvalidUrl(_))));
    }

    #[test]
    fn keeps_query_bytes_exactly() {
        for s in [
            "https://e.com/?q=%FF",
            "https://e.com/?a=%80&a=%81",
            "https://e.com/?flag",
            "https://e.com/?a=1;b=2",
            "https://e.com/?q=%20x",
            "https://e.com/?q=a+b",
            "https://e.com/?%zz",
            "https://e.com/?u=http://x.com/a,b:c@d~e",
        ] {
            assert_eq!(norm(s), s);
        }
    }

    #[test]
    fn sorts_raw_segments_by_decoded_name_and_value() {
        assert_eq!(norm("https://e.com/?b=2&a=2"), "https://e.com/?a=2&b=2");
        assert_eq!(norm("https://e.com/?q=A&q=%41"), "https://e.com/?q=%41&q=A");
    }

    #[test]
    fn leaves_opaque_urls_unchanged() {
        assert_eq!(norm("mailto:john@example.com"), "mailto:john@example.com");
        assert_eq!(norm("data:text/plain,a/b"), "data:text/plain,a/b");
    }

    #[test]
    fn invalid_url_error_hides_userinfo() {
        let err = normalize("http://user:hunter2@exa mple.com/").unwrap_err();
        assert!(matches!(err, Error::InvalidUrl(_)));
        let shown = err.to_string();
        assert!(!shown.contains("hunter2"));
        assert!(!shown.contains("user"));
    }

    #[test]
    fn tracking_match_is_case_sensitive() {
        assert_eq!(
            norm("https://e.com/?UTM_source=x&a=1"),
            "https://e.com/?UTM_source=x&a=1"
        );
        assert_eq!(norm("https://e.com/?Fbclid=1"), "https://e.com/?Fbclid=1");
    }

    fn raw_segments(query: Option<&str>) -> Vec<String> {
        match query {
            None | Some("") => Vec::new(),
            Some(q) => q.split('&').map(str::to_owned).collect(),
        }
    }

    fn is_tracking_raw(segment: &str) -> bool {
        let name = segment.split('=').next().unwrap_or("");
        name.starts_with("utm_") || matches!(name, "fbclid" | "gclid" | "mc_cid" | "mc_eid")
    }

    fn query_segment() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-zA-Z_]{1,8}",
            "[a-zA-Z_]{1,8}=[a-z0-9]{0,4}",
            "(utm_|UTM_|fbclid|gclid|mc_cid|mc_eid)[a-z]{0,4}(=[a-z0-9]{0,3})?",
            "[a-z]{1,3}=%(FF|80|81|zz|20|2B)[a-z0-9%]{0,3}",
            "[a-z]{1,3}=[a-z0-9:,;@~]{0,4}",
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn idempotent_on_100_random_urls(
            scheme in prop_oneof!["http", "https", "HTTP"],
            host in "[a-z]{1,8}\\.(com|org)",
            port in "(:[0-9]{1,5})?",
            path in "(/[a-zA-Z0-9._~-]{0,6}|/\\.\\.|/\\.|/%2e%2e){0,4}",
            segments in prop::collection::vec(query_segment(), 0..5),
            frag in "(#[a-z0-9]{0,4})?",
        ) {
            let query = if segments.is_empty() {
                String::new()
            } else {
                format!("?{}", segments.join("&"))
            };
            let s = format!("{scheme}://{host}{port}{path}{query}{frag}");
            // Inputs the parser rejects are not URLs, so there is nothing to check.
            if let Ok(once) = normalize(&s) {
                let twice = normalize(once.as_str()).unwrap();
                prop_assert_eq!(&twice, &once);

                // Non-tracking raw segments survive as a multiset.
                let parsed = Url::parse(&s).unwrap();
                let mut expected: Vec<String> = raw_segments(parsed.query())
                    .into_iter()
                    .filter(|seg| !is_tracking_raw(seg))
                    .collect();
                let mut got = raw_segments(once.query());
                expected.sort();
                got.sort();
                prop_assert_eq!(got, expected);
            }
        }
    }
}
