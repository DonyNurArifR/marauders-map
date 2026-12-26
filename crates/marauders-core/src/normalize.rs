//! URL normalization (PLAN 4.8.3).

use url::Url;

use crate::error::Error;

/// Normalizes a URL string for requests, dedup and cache keys (4.8.3).
///
/// # Errors
/// [`Error::InvalidUrl`] if `input` does not parse as an absolute URL.
pub fn normalize(input: &str) -> Result<Url, Error> {
    let invalid = |why: &dyn std::fmt::Display| Error::InvalidUrl(format!("{input}: {why}"));
    let mut url = Url::parse(input).map_err(|e| invalid(&e))?;

    // Steps 1, 3: the url crate lowercases scheme and host and converts the
    // host to punycode while parsing, so they need no code here.

    // Step 2: remove the default port.
    if url.port().is_some() && url.port() == default_port(url.scheme()) {
        url.set_port(None)
            .map_err(|()| invalid(&"cannot remove port"))?;
    }

    // Step 4: remove the fragment.
    url.set_fragment(None);

    // Step 5: an empty path becomes "/" (not for URLs that cannot have a path).
    if url.path().is_empty() && !url.cannot_be_a_base() {
        url.set_path("/");
    }

    // Step 6: resolve "." and ".." segments (RFC 3986, section 5.2.4).
    let path = url.path().to_owned();
    let resolved = remove_dot_segments(&path);
    if resolved != path {
        url.set_path(&resolved);
    }

    // Steps 7 and 8: drop tracking parameters, then sort what remains by
    // name and then value. Duplicates are kept.
    if url.query().is_some() {
        let mut kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(name, _)| !is_tracking_param(name))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept.is_empty() {
            url.set_query(None);
        } else {
            kept.sort();
            url.query_pairs_mut()
                .clear()
                .extend_pairs(kept.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        }
    }

    // Step 9: a trailing slash stays as given.
    Ok(url)
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// `utm_*`, `fbclid`, `gclid`, `mc_cid`, `mc_eid`. The name is decoded
/// already, and the match ignores ASCII case.
fn is_tracking_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("utm_") || matches!(lower.as_str(), "fbclid" | "gclid" | "mc_cid" | "mc_eid")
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

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn idempotent_on_100_random_urls(
            s in r"(http|https|HTTP)://[a-zA-Z0-9-]{1,12}(\.[a-z]{2,6}){0,2}(:[0-9]{1,5})?(/[a-zA-Z0-9._~%-]{0,6}){0,4}(\?[a-zA-Z_]{1,8}=[a-z0-9%+]{0,4}(&[a-zA-Z_]{1,8}=[a-z0-9]{0,4}){0,3})?(#[a-z0-9]{0,4})?"
        ) {
            // Inputs the parser rejects are not URLs, so there is nothing to check.
            if let Ok(once) = normalize(&s) {
                let twice = normalize(once.as_str()).unwrap();
                prop_assert_eq!(twice, once);
            }
        }
    }
}
