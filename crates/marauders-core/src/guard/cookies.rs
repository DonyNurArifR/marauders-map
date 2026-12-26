//! Cookie policy for the shared client (carried fix, T4.5).
//!
//! reqwest's built-in jar has no public suffix list. A host under `evil.com`
//! could set `Domain=com`, and the jar would then send that cookie to every
//! `.com` host. [`PslCookieStore`] drops any `Set-Cookie` whose `Domain` is a
//! public suffix before the jar sees it, and otherwise behaves as the jar does.

use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use reqwest::cookie::CookieStore;
use reqwest::header::HeaderValue;
use url::Url;

use crate::error::Error;
use crate::psl;

/// Cookie store for the shared client. Wraps `cookie_store`, the store reqwest
/// uses, constructed with the public suffix list, so the public suffix check
/// runs on the domain that is stored (RFC 6265 section 5.3). Set-Cookie values
/// are parsed by that store only; a value that is not UTF-8 is dropped.
pub(crate) struct PslCookieStore {
    store: RwLock<cookie_store::CookieStore>,
}

impl PslCookieStore {
    /// A store with the vendored public suffix list.
    ///
    /// # Errors
    /// [`Error::Internal`] when the vendored list cannot be parsed. The
    /// client is then not built: without the list, a `Domain` naming a public
    /// suffix could not be refused.
    pub(crate) fn new() -> Result<Self, Error> {
        let list = psl::load()
            .ok_or_else(|| Error::Internal("public suffix list cannot be read".to_owned()))?;
        Ok(Self {
            store: RwLock::new(cookie_store::CookieStore::new_with_public_suffix(Some(
                list,
            ))),
        })
    }
}

fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

impl CookieStore for PslCookieStore {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let mut store = write(&self.store);
        for value in cookie_headers {
            // Not UTF-8: no parse, nothing stored.
            if let Ok(text) = value.to_str() {
                // Parsed and checked by the store itself: one parser, one domain.
                let _ = store.parse(text, url);
            }
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let joined = read(&self.store)
            .get_request_values(url)
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        if joined.is_empty() {
            return None;
        }
        HeaderValue::from_str(&joined).ok()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use reqwest::cookie::CookieStore;
    use reqwest::header::HeaderValue;
    use url::Url;

    use super::PslCookieStore;

    fn store() -> Arc<PslCookieStore> {
        Arc::new(PslCookieStore::new().unwrap())
    }

    /// Sends one Set-Cookie value, given as raw bytes, from `from`.
    fn set_bytes(store: &Arc<PslCookieStore>, from: &str, cookie: &[u8]) {
        let value = HeaderValue::from_bytes(cookie).unwrap();
        let url = Url::parse(from).unwrap();
        store.set_cookies(&mut std::iter::once(&value), &url);
    }

    fn set(store: &Arc<PslCookieStore>, from: &str, cookie: &str) {
        set_bytes(store, from, cookie.as_bytes());
    }

    fn sent_to(store: &Arc<PslCookieStore>, url: &str) -> Option<String> {
        store
            .cookies(&Url::parse(url).unwrap())
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
    }

    #[test]
    fn public_suffix_cookie_domain_refused() {
        let store = store();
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
        let mut names: Vec<String> = sent_to(&store, "https://www.example.test/")
            .unwrap_or_default()
            .split("; ")
            .map(str::to_owned)
            .collect();
        names.sort();
        assert_eq!(names, vec!["host=1", "ok=1"]);
    }

    #[test]
    fn non_ascii_and_idna_domain_forms_refused() {
        // Each input: a Set-Cookie from an attacker host whose Domain names a
        // public suffix, in a form the jar might not parse as plain ASCII.
        let cases: [(&str, &[u8], &str); 6] = [
            (
                "https://evil.com/",
                "a=\u{e9}; Domain=com".as_bytes(),
                "https://victim.com/",
            ),
            (
                "https://evil.com/",
                b"a=1; Domain=com; X=\xc3\xa9",
                "https://victim.com/",
            ),
            (
                "https://evil.com/",
                "a=1; Domain=\u{ff23}\u{ff2f}\u{ff2d}".as_bytes(),
                "https://victim.com/",
            ),
            (
                "https://evil.xn--55qx5d.cn/",
                "a=1; Domain=\u{516c}\u{53f8}.cn".as_bytes(),
                "https://victim.xn--55qx5d.cn/",
            ),
            (
                "https://evil.co.uk/",
                "a=1; Domain=\u{ff43}\u{ff4f}.uk".as_bytes(),
                "https://victim.co.uk/",
            ),
            (
                "https://evil.co.uk/",
                "a=1; Domain=co\u{3002}uk".as_bytes(),
                "https://victim.co.uk/",
            ),
        ];
        for (index, (from, cookie, victim)) in cases.iter().enumerate() {
            let store = store();
            set_bytes(&store, from, cookie);
            assert_eq!(
                sent_to(&store, victim),
                None,
                "case {index} reached {victim}"
            );
        }
    }
}
