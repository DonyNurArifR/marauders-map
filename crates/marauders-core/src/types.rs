//! Core data model (PLAN 4.2).

use time::OffsetDateTime;
use url::Url;

use crate::error::Error;

/// Parts of a response that classification needs. Built by fetch.rs.
#[derive(Debug, Clone, Copy)]
pub struct ResponseParts<'a> {
    pub url: &'a Url,
    pub status: u16,
    /// Names lowercased.
    pub headers: &'a [(String, String)],
    /// Decoded UTF-8.
    pub body_text: &'a str,
    /// Media type, lowercased, no parameters.
    pub content_type: Option<&'a str>,
}

/// Measured once per body (4.6.1). Passed to classify and plan; never recomputed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signals {
    pub visible_text_len: usize,
    pub script_count: usize,
    pub script_bytes: usize,
    pub has_next_data: bool,
    pub has_nuxt_data: bool,
    pub has_sveltekit_data: bool,
    pub mount_point: bool,
    pub php_markers: bool,
    pub login_markers: bool,
    pub dom_nodes: usize,
}

/// What kind of page a response is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteKind {
    Static,
    ServerRendered,
    EmbeddedJson,
    ClientRendered,
    Php,
    /// 403 without challenge, or 429/503 rate-limit pattern.
    Blocked,
    Challenge,
    Captcha,
    LoginRequired,
    UnsupportedContent,
    Unknown,
}

/// The next step for a response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchPlan {
    UseHttp,
    NeedsBrowser { reason: String },
    Skip { reason: SkipReason },
    StopAndReport { reason: StopReason },
}

/// Why a response is skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    UnsupportedContent { media_type: String },
    EmptyBody,
}

/// Why fetching stopped. A stop is reported, not raised as an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Challenge {
        signal: String,
    },
    Captcha {
        provider: Option<String>,
    },
    LoginWall,
    RateLimited {
        retry_after_secs: Option<u64>,
    },
    Forbidden,
    RobotsDisallowed,
    SsrfBlocked {
        address: String,
    },
    RedirectLimit,
    /// 5xx still present after the retry budget (4.22, rule 4b).
    ServerError {
        status: u16,
    },
}

/// The outcome of fetching one URL.
#[derive(Debug, Clone)]
pub struct FetchResult {
    /// Normalized request URL (4.8.3).
    pub url: Url,
    /// After redirects.
    pub final_url: Url,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// `None` when the plan is `Skip` or `StopAndReport`.
    pub body: Option<String>,
    pub kind: SiteKind,
    pub plan: FetchPlan,
    /// UTC.
    pub fetched_at: OffsetDateTime,
    pub from_cache: bool,
    /// For example "charset fell back to UTF-8 lossy".
    pub warnings: Vec<String>,
}

/// Where extracted data came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractSource {
    EmbeddedJson,
    Selector,
    MainContent,
}

/// How a link was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Anchor,
    Next,
    Prev,
    Frame,
}

/// A link discovered in a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Normalized (4.8.3).
    pub url: Url,
    pub kind: LinkKind,
}

/// Data extracted from one page.
#[derive(Debug, Clone, PartialEq)]
pub struct Extracted {
    pub url: Url,
    pub fields: serde_json::Map<String, serde_json::Value>,
    pub missing_optional: Vec<String>,
    pub source: ExtractSource,
    /// Field names resolved by the 4.14 fallback.
    pub fallback_used: Vec<String>,
}

/// A URL that a crawl failed to process.
#[derive(Debug)]
pub struct CrawlError {
    pub url: Url,
    pub error: Error,
}

/// A named set of fields to extract.
#[derive(Debug, Clone, PartialEq)]
pub struct Schema {
    /// Used to key signatures (4.14).
    pub name: String,
    pub fields: Vec<FieldSpec>,
}

/// One field of a [`Schema`].
#[derive(Debug, Clone, PartialEq)]
pub struct FieldSpec {
    pub name: String,
    /// Exactly one selector kind.
    pub selector: Selector,
    pub kind: FieldType,
    pub required: bool,
    pub default: Option<serde_json::Value>,
    /// Fallback anchor (4.14).
    pub text_anchor: Option<String>,
}

/// How a field is located in a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    Css(String),
    XPath(String),
    /// Subset in 4.12.3.
    JsonPath(String),
}

/// The type a field value is coerced to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldType {
    Str,
    Int,
    Float,
    Bool,
    Url,
    List(Box<FieldType>),
}

/// Cache key: sha256 hex (4.15).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey(pub String);

/// A stored response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub stored_at: OffsetDateTime,
}

/// Failure of a cache or signature store.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CacheError {
    #[error("cache I/O error: {0}")]
    Io(String),
    #[error("corrupt cache entry: {0}")]
    Corrupt(String),
}

/// Storage for fetched responses.
pub trait Cache: Send + Sync {
    /// Returns the entry for `key`, or `None` if there is none.
    ///
    /// # Errors
    /// [`CacheError`] if the store cannot be read or the entry is corrupt.
    fn get(&self, key: &CacheKey) -> Result<Option<CacheEntry>, CacheError>;

    /// Stores `entry` under `key`.
    ///
    /// # Errors
    /// [`CacheError`] if the store cannot be written.
    fn put(&self, key: &CacheKey, entry: CacheEntry) -> Result<(), CacheError>;
}

/// Storage for selector fallback signatures (4.14); separate from [`Cache`].
pub trait SignatureStore: Send + Sync {
    /// Returns the signatures for a schema and host, or `None` if there are none.
    ///
    /// # Errors
    /// [`CacheError`] if the store cannot be read or is corrupt.
    fn load(&self, schema: &str, host: &str) -> Result<Option<Signatures>, CacheError>;

    /// Stores the signatures for a schema and host.
    ///
    /// # Errors
    /// [`CacheError`] if the store cannot be written.
    fn save(&self, schema: &str, host: &str, sigs: &Signatures) -> Result<(), CacheError>;
}

/// Signatures keyed by field name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signatures(pub std::collections::BTreeMap<String, Signature>);

/// What the fallback remembers about one matched element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    pub text_anchor: Option<String>,
    pub attr_name: Option<String>,
    pub attr_value: Option<String>,
}
