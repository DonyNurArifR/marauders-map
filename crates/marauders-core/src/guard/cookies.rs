//! Cookie policy for the shared client (carried fix, T4.5).
//!
//! reqwest's built-in jar has no public suffix list. A host under `evil.com`
//! could set `Domain=com`, and the jar would then send that cookie to every
//! `.com` host. [`PslCookieStore`] drops any `Set-Cookie` whose `Domain` is a
//! public suffix before the jar sees it, and otherwise behaves as the jar does.

use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::HeaderValue;
use url::Url;

use crate::psl;

/// Jar that refuses `Domain` attributes naming a public suffix.
#[derive(Default)]
pub(crate) struct PslCookieStore {
    jar: Jar,
}

impl CookieStore for PslCookieStore {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let mut kept = cookie_headers.filter(|value| !domain_is_public_suffix(value));
        self.jar.set_cookies(&mut kept, url);
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        self.jar.cookies(url)
    }
}

/// `true` when the `Domain` attribute of a `Set-Cookie` value names a public
/// suffix, including an empty `Domain`. A value that is not UTF-8 is left to
/// the jar, which rejects it.
fn domain_is_public_suffix(value: &HeaderValue) -> bool {
    let Ok(text) = value.to_str() else {
        return false;
    };
    text.split(';').skip(1).any(|attribute| {
        attribute.split_once('=').is_some_and(|(name, domain)| {
            name.trim().eq_ignore_ascii_case("domain")
                && psl::is_public_suffix(domain.trim().trim_start_matches('.'))
        })
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use reqwest::cookie::CookieStore;
    use reqwest::header::HeaderValue;
    use url::Url;

    use super::PslCookieStore;

    fn set(store: &Arc<PslCookieStore>, from: &str, cookie: &str) {
        let value = HeaderValue::from_str(cookie).unwrap();
        let url = Url::parse(from).unwrap();
        store.set_cookies(&mut std::iter::once(&value), &url);
    }

    fn sent_to(store: &Arc<PslCookieStore>, url: &str) -> Option<String> {
        store
            .cookies(&Url::parse(url).unwrap())
            .map(|v| v.to_str().unwrap().to_owned())
    }

    #[test]
    fn public_suffix_cookie_domain_refused() {
        let store = Arc::new(PslCookieStore::default());
        // A host under evil.com sets Domain=com, then Domain=co.uk.
        set(&store, "https://evil.com/", "sid=1; Domain=com; Path=/");
        set(&store, "https://evil.co.uk/", "sid=2; Domain=co.uk; Path=/");
        assert_eq!(sent_to(&store, "https://victim.com/"), None);
        assert_eq!(sent_to(&store, "https://victim.co.uk/"), None);
        // A registrable domain and a host-only cookie still work.
        set(
            &store,
            "https://www.example.test/",
            "ok=1; Domain=example.test; Path=/",
        );
        set(&store, "https://www.example.test/", "host=1; Path=/");
        assert_eq!(
            sent_to(&store, "https://example.test/").as_deref(),
            Some("ok=1")
        );
    }
}
