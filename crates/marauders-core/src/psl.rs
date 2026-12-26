//! Public suffix list (PLAN 4.10.3, cookie guard). The Mozilla list is
//! vendored at `data/public_suffix_list.dat` and parsed once with the
//! `publicsuffix` crate. The full list is used, private section included, so
//! names such as `github.io` count as public suffixes.

use std::net::IpAddr;
use std::sync::OnceLock;

use publicsuffix::{List, Psl};

/// The vendored list (MPL-2.0 data; see `data/NOTICE.txt`).
const LIST_DATA: &[u8] = include_bytes!("../data/public_suffix_list.dat");

static LIST: OnceLock<Option<List>> = OnceLock::new();

fn list() -> Option<&'static List> {
    LIST.get_or_init(|| List::from_bytes(LIST_DATA).ok())
        .as_ref()
}

/// Lowercase, without a trailing dot, for lookups.
fn lookup_name(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// `true` when `domain` is a public suffix: a name no cookie may be scoped to.
/// The implicit `*` rule applies, so an unlisted last label counts too. Fails
/// closed (returns `true`) for an empty name or when the list cannot be read.
pub(crate) fn is_public_suffix(domain: &str) -> bool {
    let name = lookup_name(domain);
    if name.is_empty() {
        return true;
    }
    let Some(list) = list() else {
        return true;
    };
    list.suffix(name.as_bytes())
        .is_none_or(|suffix| suffix.as_bytes() == name.as_bytes())
}

/// The registrable domain (eTLD+1) of `host`. `None` for an IP literal, a
/// public suffix, a single label, or when the list cannot be read.
pub(crate) fn registrable_domain(host: &str) -> Option<String> {
    let name = lookup_name(host);
    if name.parse::<IpAddr>().is_ok() {
        return None;
    }
    let domain = list()?.domain(name.as_bytes())?;
    std::str::from_utf8(domain.as_bytes())
        .ok()
        .map(str::to_owned)
}
