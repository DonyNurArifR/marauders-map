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
    LIST.get_or_init(load).as_ref()
}

/// A fresh parse of the vendored list, for a store that owns its copy.
pub(crate) fn load() -> Option<List> {
    List::from_bytes(LIST_DATA).ok()
}

/// Lowercase, without a trailing dot, for lookups.
fn lookup_name(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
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
