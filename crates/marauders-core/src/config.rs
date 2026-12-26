//! Configuration (PLAN 4.4).

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use url::Url;

use crate::error::Error;
use crate::types::{Cache, SignatureStore};

/// Default `Accept` header (4.4.1).
pub const DEFAULT_ACCEPT: &str =
    "text/html,application/xhtml+xml;q=0.9,application/json;q=0.8,*/*;q=0.1";

/// Whether `robots.txt` is consulted (4.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RobotsMode {
    #[default]
    /// Consult `robots.txt` and refuse URLs it disallows.
    Respect,
    /// Do not consult `robots.txt`. Results then carry a policy warning.
    Ignore,
}

/// Whether the SSRF guard blocks private and internal addresses (4.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SsrfMode {
    #[default]
    /// Refuse private, loopback, link-local and metadata addresses.
    Block,
    /// Allow those addresses. Results then carry a policy warning.
    Allow,
}

/// Which links a crawl may follow (4.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
    #[default]
    /// Follow links only within the host of the start URL.
    SameHost,
    /// Follow links within the domain of the start URL.
    SameDomain,
    /// Follow links to any host.
    Any,
}

/// Runtime settings for fetch and crawl. Build with [`Config::builder`].
///
/// Fields are public for reading. Code that changes a field after
/// [`ConfigBuilder::build`] must call [`Config::validate`] again.
#[non_exhaustive]
#[derive(Clone)]
pub struct Config {
    /// Time allowed to establish a connection. Default 10 s; 1 to 60 s.
    pub connect_timeout: Duration,
    /// Longest wait between reads of a response. Default 15 s; 1 to 120 s.
    pub read_idle_timeout: Duration,
    /// Limit on the whole request, from connect to last body byte. Default 30 s;
    /// at least `connect_timeout` and at most 300 s.
    pub total_timeout: Duration,
    /// Largest response body accepted, in bytes. A longer body fails with
    /// `Error::BodyTooLarge`. Default 10 MiB; 64 KiB to 100 MiB.
    pub max_body_bytes: u64,
    /// Redirects followed before stopping with a redirect-limit result. Default 5; 0 to 20.
    pub max_redirects: u8,
    /// `User-Agent` header value. Printable ASCII. Default names this crate and its version.
    pub user_agent: String,
    /// `Accept` header value. Printable ASCII. Default is [`DEFAULT_ACCEPT`].
    pub accept: String,
    /// Only `http`, `https` or `socks5` schemes (4.4.4).
    pub proxy: Option<Url>,
    /// Whether `robots.txt` is consulted. Default [`RobotsMode::Respect`].
    pub robots: RobotsMode,
    /// Whether private and internal addresses are blocked. Default [`SsrfMode::Block`].
    pub ssrf: SsrfMode,
    /// Whether the HTTP client keeps cookies and sends them back. Default `true`.
    pub cookies: bool,
    /// Requests in flight at once to one host. Default 2; 1 to 32.
    pub per_host_concurrency: u16,
    /// Minimum pause between requests to one host. A longer `Crawl-delay` from
    /// `robots.txt` takes its place. Default 1 s; 0 to 60 s.
    pub per_host_delay: Duration,
    /// Deepest link level a crawl follows from its start URL. Default 3; 0 to 50.
    /// Crawling is not implemented yet, so the fetch path does not read this.
    pub max_depth: u16,
    /// Most pages a crawl visits. Default 100; 1 to 1,000,000. Not read by the
    /// fetch path yet.
    pub max_pages: u32,
    /// Which links a crawl may follow. Default [`Scope::SameHost`]. Not read by the
    /// fetch path yet.
    pub follow_scope: Scope,
    /// Whether a crawl follows links marked `rel="nofollow"`. Default `false`.
    /// Not read by the fetch path yet.
    pub follow_nofollow: bool,
    /// Whether a crawl reads sitemaps. Default `false`. Not read by the fetch path yet.
    pub sitemaps: bool,
    /// Response cache. `None` means no cache. Default `None`. Read by the fetch
    /// path (PLAN 4.15). The Python `cache=True` option sets it to the shared
    /// in-memory store.
    pub cache: Option<Arc<dyn Cache>>,
    /// How long a cached response stays fresh. Default 1 h. `0` disables reads.
    pub cache_ttl: Duration,
    /// Size limit for the response cache, in bytes. Default 256 MiB.
    pub cache_max_bytes: u64,
    /// Store for selector fallback signatures (4.14). `None` means no store.
    /// Default `None`. The fetch path does not read it.
    pub signatures: Option<Arc<dyn SignatureStore>>,
    /// Extra attempts after a transient failure (a network error or a retryable
    /// status). Default 2; 0 to 5.
    pub retries: u8,
    /// Base wait before a retry. Each retry doubles it, with jitter. Default 500 ms;
    /// 0 to 60 s.
    pub retry_backoff: Duration,
    /// Largest DOM node count a page may have. A page over the limit is refused
    /// with `Error::Extraction`. Default 500,000.
    pub max_dom_nodes: u32,
    /// Time limit for a whole crawl. Default 3600 s. Not read by the fetch path yet.
    pub max_crawl_duration: Duration,
    /// Browser pages open at once. Default 2; 1 to 8. Browser rendering is not
    /// implemented yet.
    pub browser_pages: u16,
    /// Time limit for one browser page load. Default 30 s. Not used yet.
    pub browser_timeout: Duration,
    /// CSS selector a browser waits for after load. `None` waits for nothing extra.
    /// Default `None`. Must not be empty. Not used yet.
    pub browser_wait_selector: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_idle_timeout: Duration::from_secs(15),
            total_timeout: Duration::from_secs(30),
            max_body_bytes: 10 * 1024 * 1024,
            max_redirects: 5,
            user_agent: format!(
                "marauders-map/{} (+https://pypi.org/project/marauders-map/)",
                env!("CARGO_PKG_VERSION")
            ),
            accept: DEFAULT_ACCEPT.to_owned(),
            proxy: None,
            robots: RobotsMode::Respect,
            ssrf: SsrfMode::Block,
            cookies: true,
            per_host_concurrency: 2,
            per_host_delay: Duration::from_secs(1),
            max_depth: 3,
            max_pages: 100,
            follow_scope: Scope::SameHost,
            follow_nofollow: false,
            sitemaps: false,
            cache: None,
            cache_ttl: Duration::from_secs(3600),
            cache_max_bytes: 256 * 1024 * 1024,
            signatures: None,
            retries: 2,
            retry_backoff: Duration::from_millis(500),
            max_dom_nodes: 500_000,
            max_crawl_duration: Duration::from_secs(3600),
            browser_pages: 2,
            browser_timeout: Duration::from_secs(30),
            browser_wait_selector: None,
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Proxy URLs may carry credentials; only scheme, host and port are shown.
        let proxy = self.proxy.as_ref().map(|p| {
            let host = p.host_str().unwrap_or("");
            match p.port() {
                Some(port) => format!("{}://{host}:{port}", p.scheme()),
                None => format!("{}://{host}", p.scheme()),
            }
        });
        f.debug_struct("Config")
            .field("connect_timeout", &self.connect_timeout)
            .field("read_idle_timeout", &self.read_idle_timeout)
            .field("total_timeout", &self.total_timeout)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("max_redirects", &self.max_redirects)
            .field("user_agent", &self.user_agent)
            .field("accept", &self.accept)
            .field("proxy", &proxy)
            .field("robots", &self.robots)
            .field("ssrf", &self.ssrf)
            .field("cookies", &self.cookies)
            .field("per_host_concurrency", &self.per_host_concurrency)
            .field("per_host_delay", &self.per_host_delay)
            .field("max_depth", &self.max_depth)
            .field("max_pages", &self.max_pages)
            .field("follow_scope", &self.follow_scope)
            .field("follow_nofollow", &self.follow_nofollow)
            .field("sitemaps", &self.sitemaps)
            .field("cache", &self.cache.as_ref().map(|_| "<dyn Cache>"))
            .field("cache_ttl", &self.cache_ttl)
            .field("cache_max_bytes", &self.cache_max_bytes)
            .field(
                "signatures",
                &self.signatures.as_ref().map(|_| "<dyn SignatureStore>"),
            )
            .field("retries", &self.retries)
            .field("retry_backoff", &self.retry_backoff)
            .field("max_dom_nodes", &self.max_dom_nodes)
            .field("max_crawl_duration", &self.max_crawl_duration)
            .field("browser_pages", &self.browser_pages)
            .field("browser_timeout", &self.browser_timeout)
            .field("browser_wait_selector", &self.browser_wait_selector)
            .finish()
    }
}

impl Config {
    /// Starts a builder with the defaults of 4.4.1.
    #[must_use]
    pub fn builder() -> ConfigBuilder {
        ConfigBuilder::default()
    }

    /// Warnings that apply to every result of a run (4.4.1). Empty for the
    /// default policy.
    #[must_use]
    pub fn policy_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.robots == RobotsMode::Ignore {
            warnings.push("robots.txt is ignored (robots = ignore)".to_owned());
        }
        if self.ssrf == SsrfMode::Allow {
            warnings.push("SSRF guard is disabled (ssrf = allow)".to_owned());
        }
        warnings
    }

    /// Checks every field against the ranges of 4.4.1.
    ///
    /// # Errors
    /// [`Error::Config`] naming the first field out of range.
    pub fn validate(&self) -> Result<(), Error> {
        self.validate_timeouts()?;
        self.validate_limits()?;
        self.validate_text_and_proxy()
    }

    fn validate_timeouts(&self) -> Result<(), Error> {
        in_range("connect_timeout", self.connect_timeout, secs(1), secs(60))?;
        in_range(
            "read_idle_timeout",
            self.read_idle_timeout,
            secs(1),
            secs(120),
        )?;
        in_range(
            "total_timeout",
            self.total_timeout,
            self.connect_timeout,
            secs(300),
        )?;
        in_range("per_host_delay", self.per_host_delay, secs(0), secs(60))?;
        in_range("retry_backoff", self.retry_backoff, secs(0), secs(60))
    }

    fn validate_limits(&self) -> Result<(), Error> {
        in_range(
            "max_body_bytes",
            self.max_body_bytes,
            64 * 1024,
            100 * 1024 * 1024,
        )?;
        in_range("max_redirects", self.max_redirects, 0, 20)?;
        in_range("per_host_concurrency", self.per_host_concurrency, 1, 32)?;
        in_range("max_depth", self.max_depth, 0, 50)?;
        in_range("max_pages", self.max_pages, 1, 1_000_000)?;
        in_range("retries", self.retries, 0, 5)?;
        in_range("browser_pages", self.browser_pages, 1, 8)
    }

    fn validate_text_and_proxy(&self) -> Result<(), Error> {
        if !is_printable_ascii(&self.user_agent) {
            return Err(Error::Config(
                "user_agent must be non-empty printable ASCII".to_owned(),
            ));
        }
        if !is_printable_ascii(&self.accept) {
            return Err(Error::Config(
                "accept must be non-empty printable ASCII".to_owned(),
            ));
        }
        if let Some(proxy) = &self.proxy {
            if !matches!(proxy.scheme(), "http" | "https" | "socks5") {
                return Err(Error::Config(format!(
                    "proxy scheme {} is not supported; use http, https or socks5",
                    proxy.scheme()
                )));
            }
            if proxy.host_str().is_none_or(str::is_empty) {
                return Err(Error::Config("proxy URL must have a host".to_owned()));
            }
        }
        if self.browser_wait_selector.as_deref() == Some("") {
            return Err(Error::Config(
                "browser_wait_selector must not be empty".to_owned(),
            ));
        }
        Ok(())
    }
}

const fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

fn in_range<T: PartialOrd + fmt::Debug + Copy>(
    name: &str,
    value: T,
    min: T,
    max: T,
) -> Result<(), Error> {
    if value < min || value > max {
        return Err(Error::Config(format!(
            "{name} must be between {min:?} and {max:?}, got {value:?}"
        )));
    }
    Ok(())
}

/// Non-empty, and every byte is printable ASCII (0x20 to 0x7e). Rules out
/// control characters, so a value cannot inject a header line.
fn is_printable_ascii(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// Builder for [`Config`]. Each setter replaces one field; [`build`](Self::build)
/// validates the whole set.
#[derive(Clone, Default)]
pub struct ConfigBuilder {
    inner: Config,
}

macro_rules! setters {
    ($($name:ident: $ty:ty),* $(,)?) => {
        $(
            #[must_use]
            #[doc = concat!("Sets the `", stringify!($name), "` option. See [`Config`] for its meaning.")]
            pub fn $name(mut self, value: $ty) -> Self {
                self.inner.$name = value;
                self
            }
        )*
    };
}

impl ConfigBuilder {
    setters! {
        connect_timeout: Duration,
        read_idle_timeout: Duration,
        total_timeout: Duration,
        max_body_bytes: u64,
        max_redirects: u8,
        user_agent: String,
        accept: String,
        proxy: Option<Url>,
        robots: RobotsMode,
        ssrf: SsrfMode,
        cookies: bool,
        per_host_concurrency: u16,
        per_host_delay: Duration,
        max_depth: u16,
        max_pages: u32,
        follow_scope: Scope,
        follow_nofollow: bool,
        sitemaps: bool,
        cache: Option<Arc<dyn Cache>>,
        cache_ttl: Duration,
        cache_max_bytes: u64,
        signatures: Option<Arc<dyn SignatureStore>>,
        retries: u8,
        retry_backoff: Duration,
        max_dom_nodes: u32,
        max_crawl_duration: Duration,
        browser_pages: u16,
        browser_timeout: Duration,
        browser_wait_selector: Option<String>,
    }

    /// Validates and returns the configuration.
    ///
    /// # Errors
    /// [`Error::Config`] if any field is out of range (see [`Config::validate`]).
    pub fn build(self) -> Result<Config, Error> {
        self.inner.validate()?;
        Ok(self.inner)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use url::Url;

    use super::*;

    #[test]
    fn default_config_is_valid() {
        assert!(Config::builder().build().is_ok());
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn rejects_total_timeout_below_connect() {
        let err = Config::builder()
            .connect_timeout(Duration::from_secs(10))
            .total_timeout(Duration::from_secs(5))
            .build()
            .unwrap_err();
        assert!(matches!(err, Error::Config(_)));
    }

    #[test]
    fn rejects_zero_max_pages() {
        let err = Config::builder().max_pages(0).build().unwrap_err();
        assert!(matches!(err, Error::Config(_)));
    }

    #[test]
    fn rejects_socks_without_feature() {
        let proxy = |s: &str| Some(Url::parse(s).unwrap());
        assert!(
            Config::builder()
                .proxy(proxy("socks5://127.0.0.1:1080"))
                .build()
                .is_ok()
        );
        assert!(
            Config::builder()
                .proxy(proxy("socks4://127.0.0.1:1080"))
                .build()
                .is_err()
        );
        assert!(
            Config::builder()
                .proxy(proxy("ftp://127.0.0.1:21"))
                .build()
                .is_err()
        );
    }

    #[test]
    fn robots_ignore_sets_warning_flag() {
        let cfg = Config::builder()
            .robots(RobotsMode::Ignore)
            .build()
            .unwrap();
        assert!(!cfg.policy_warnings().is_empty());
        assert!(Config::default().policy_warnings().is_empty());
    }

    #[test]
    fn rejects_out_of_range_values() {
        assert!(Config::builder().max_body_bytes(1024).build().is_err());
        assert!(Config::builder().max_redirects(21).build().is_err());
        assert!(Config::builder().per_host_concurrency(0).build().is_err());
        assert!(Config::builder().retries(6).build().is_err());
        assert!(
            Config::builder()
                .user_agent("bad\r\nagent".into())
                .build()
                .is_err()
        );
        assert!(Config::builder().accept(String::new()).build().is_err());
    }

    #[test]
    fn rejects_proxy_without_host() {
        let proxy = |s: &str| Some(Url::parse(s).unwrap());
        assert!(
            Config::builder()
                .proxy(proxy("socks5:foo"))
                .build()
                .is_err()
        );
        assert!(Config::builder().proxy(proxy("socks5://")).build().is_err());
    }

    #[test]
    fn debug_redacts_proxy_credentials() {
        let proxy = Url::parse("http://user:secret@proxy.example:8080").unwrap();
        let cfg = Config::builder().proxy(Some(proxy)).build().unwrap();
        let shown = format!("{cfg:?}");
        assert!(!shown.contains("secret"));
    }
}
