//! Crawl scope (PLAN 4.10.3). Decides whether a candidate URL may be followed
//! from a crawl that started at an origin.

use url::Url;

use crate::config::Scope;

/// `true` when `candidate` may be followed from a crawl that started at
/// `origin` under `scope`. Scope is one of the checks; SSRF and robots still
/// apply at fetch time.
#[must_use]
pub fn in_scope(origin: &Url, candidate: &Url, scope: Scope) -> bool {
    match scope {
        Scope::Any => true,
        Scope::SameHost => same_host(origin, candidate),
        Scope::SameDomain => same_domain(origin, candidate),
    }
}

/// Same scheme, host and port.
fn same_host(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Same host, or the same registrable domain by the public suffix list.
fn same_domain(a: &Url, b: &Url) -> bool {
    if a.host_str() == b.host_str() {
        return true;
    }
    match (a.host_str(), b.host_str()) {
        (Some(x), Some(y)) => crate::psl::registrable_domain(x)
            .is_some_and(|dx| crate::psl::registrable_domain(y) == Some(dx)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::in_scope;
    use crate::config::Scope;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn same_host_scope() {
        let origin = u("https://www.example.test/");
        assert!(in_scope(
            &origin,
            &u("https://www.example.test/a"),
            Scope::SameHost
        ));
        assert!(!in_scope(
            &origin,
            &u("https://example.test/a"),
            Scope::SameHost
        ));
        assert!(!in_scope(
            &origin,
            &u("http://www.example.test/a"),
            Scope::SameHost
        ));
        assert!(!in_scope(
            &origin,
            &u("https://www.example.test:8443/a"),
            Scope::SameHost
        ));
        assert!(!in_scope(
            &origin,
            &u("https://other.test/"),
            Scope::SameHost
        ));
        assert!(in_scope(&origin, &u("https://other.test/"), Scope::Any));
    }

    #[test]
    fn same_domain_scope_uses_psl() {
        let origin = u("https://shop.example.co.uk/");
        assert!(in_scope(
            &origin,
            &u("https://blog.example.co.uk/"),
            Scope::SameDomain
        ));
        assert!(in_scope(
            &origin,
            &u("https://example.co.uk/"),
            Scope::SameDomain
        ));
        // co.uk is a public suffix: different registrable domains.
        assert!(!in_scope(
            &origin,
            &u("https://other.co.uk/"),
            Scope::SameDomain
        ));
        // github.io is in the private section of the list.
        let pages = u("https://alice.github.io/");
        assert!(!in_scope(
            &pages,
            &u("https://bob.github.io/"),
            Scope::SameDomain
        ));
        assert!(in_scope(
            &pages,
            &u("https://alice.github.io/x"),
            Scope::SameDomain
        ));
        // IP literals compare by host only.
        assert!(!in_scope(
            &u("https://93.184.216.34/"),
            &u("https://93.184.216.35/"),
            Scope::SameDomain
        ));
    }
}
