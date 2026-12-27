//! Core data model.

use time::OffsetDateTime;
use url::Url;

use crate::error::Error;

/// Parts of a response that classification needs. Built by fetch.rs.
#[derive(Debug, Clone, Copy)]
pub struct ResponseParts<'a> {
    /// Final URL of the response, after redirects.
    pub url: &'a Url,
    /// HTTP status code.
    pub status: u16,
    /// Names lowercased.
    pub headers: &'a [(String, String)],
    /// Decoded UTF-8.
    pub body_text: &'a str,
    /// Media type, lowercased, no parameters.
    pub content_type: Option<&'a str>,
}

/// Measured once per body. Passed to classify and plan; never recomputed.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signals {
    /// Visible text length in characters, with whitespace runs collapsed.
    pub visible_text_len: usize,
    /// Number of `<script>` elements.
    pub script_count: usize,
    /// Total length of the text inside `<script>` elements, in bytes.
    pub script_bytes: usize,
    /// A `__NEXT_DATA__` script with a `props` object is present.
    pub has_next_data: bool,
    /// The body contains a `window.__NUXT__` assignment.
    pub has_nuxt_data: bool,
    /// A `data-sveltekit-fetched` script is present.
    pub has_sveltekit_data: bool,
    /// An empty client-side mount element is present (`root`, `app`, `__next`,
    /// `__nuxt`, `svelte` ids, or an `<app-root>` element).
    pub mount_point: bool,
    /// A PHP signal: a `PHPSESSID` cookie, a `.php` URL, or a form with a hidden
    /// `_token` or `csrf_token` input.
    pub php_markers: bool,
    /// A password input, or a login-like path (`login` or `signin`), on a 200 response.
    pub login_markers: bool,
    /// Number of DOM elements. `usize::MAX` marks a body that breached a parse limit.
    pub dom_nodes: usize,
}

/// What kind of page a response is.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteKind {
    /// Enough visible text and no script elements.
    Static,
    /// Enough visible text, with scripts but no client-rendering signal.
    ServerRendered,
    /// Data embedded in the page as JSON (Next.js, Nuxt or `SvelteKit`).
    EmbeddedJson,
    /// Little visible text, an empty mount point and three or more scripts:
    /// the content is rendered by JavaScript.
    ClientRendered,
    /// PHP markers and enough visible text.
    Php,
    /// 403 without challenge, or 429/503 rate-limit pattern.
    Blocked,
    /// A bot-challenge page.
    Challenge,
    /// A CAPTCHA page or widget.
    Captcha,
    /// A login wall.
    LoginRequired,
    /// A media type that is not a readable page.
    UnsupportedContent,
    /// Little visible text with no other signal, or no rule matched.
    Unknown,
}

/// The next step for a response.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchPlan {
    /// The body is complete; extract from it.
    UseHttp,
    /// The HTTP body is partial; a browser is needed to see the page.
    NeedsBrowser {
        /// Why a browser is needed.
        reason: String,
    },
    /// The response has no usable body and is skipped.
    Skip {
        /// Why the response is skipped.
        reason: SkipReason,
    },
    /// Fetching stopped for the reason given.
    StopAndReport {
        /// Why fetching stopped.
        reason: StopReason,
    },
}

/// Why a response is skipped.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// The media type cannot be read as a page.
    UnsupportedContent {
        /// The media type of the response.
        media_type: String,
    },
    /// The body is empty.
    EmptyBody,
}

/// Why fetching stopped. A stop is reported, not raised as an error.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// A bot challenge. `signal` names what was seen.
    Challenge {
        /// The signal that identified the challenge.
        signal: String,
    },
    /// A CAPTCHA. `provider` names it when known.
    Captcha {
        /// The CAPTCHA provider, when known.
        provider: Option<String>,
    },
    /// The page requires a login.
    LoginWall,
    /// The site rate-limited the request (for example 429).
    RateLimited {
        /// The `Retry-After` value in seconds, when the site sent one.
        retry_after_secs: Option<u64>,
    },
    /// Access was refused (403) without a challenge.
    Forbidden,
    /// `robots.txt` disallows the URL.
    RobotsDisallowed,
    /// The address is private or internal and SSRF blocking is on.
    SsrfBlocked {
        /// The blocked address.
        address: String,
    },
    /// More redirects than `max_redirects` allows.
    RedirectLimit,
    /// 5xx still present after the retry budget (rule 4b).
    ServerError {
        /// HTTP status of the last response.
        status: u16,
    },
}

impl StopReason {
    /// Stable name of the reason, used as the key in
    /// [`CrawlSummary::pages_stopped`](crate::crawl::CrawlSummary::pages_stopped).
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Challenge { .. } => "Challenge",
            Self::Captcha { .. } => "Captcha",
            Self::LoginWall => "LoginWall",
            Self::RateLimited { .. } => "RateLimited",
            Self::Forbidden => "Forbidden",
            Self::RobotsDisallowed => "RobotsDisallowed",
            Self::SsrfBlocked { .. } => "SsrfBlocked",
            Self::RedirectLimit => "RedirectLimit",
            Self::ServerError { .. } => "ServerError",
        }
    }
}

/// The outcome of fetching one URL.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct FetchResult {
    /// Normalized request URL.
    pub url: Url,
    /// After redirects.
    pub final_url: Url,
    /// HTTP status of the final response.
    pub status: u16,
    /// Response headers of the final response.
    pub headers: Vec<(String, String)>,
    /// `None` when the plan is `Skip` or `StopAndReport`.
    pub body: Option<String>,
    /// Classification of the page.
    pub kind: SiteKind,
    /// The next step for this result.
    pub plan: FetchPlan,
    /// UTC.
    pub fetched_at: OffsetDateTime,
    /// `true` when the result was served from the cache.
    pub from_cache: bool,
    /// For example "charset fell back to UTF-8 lossy".
    pub warnings: Vec<String>,
}

/// Where extracted data came from.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractSource {
    /// Values read from embedded JSON.
    EmbeddedJson,
    /// Values read with selectors.
    Selector,
    /// Main text of the page, from `main_content`.
    MainContent,
}

/// How a link was found.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// A plain link (`<a href>`).
    Anchor,
    /// A `rel="next"` link.
    Next,
    /// A `rel="prev"` link.
    Prev,
    /// A link from a frame.
    Frame,
}

/// A link discovered in a page.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Normalized.
    pub url: Url,
    /// How the link was found.
    pub kind: LinkKind,
}

/// Data extracted from one page.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct Extracted {
    /// The page URL the fields came from.
    pub url: Url,
    /// Extracted values, keyed by field name.
    pub fields: serde_json::Map<String, serde_json::Value>,
    /// Optional fields that were not found.
    pub missing_optional: Vec<String>,
    /// Where the values came from.
    pub source: ExtractSource,
    /// Field names resolved by the 4.14 fallback.
    pub fallback_used: Vec<String>,
}

/// A URL that a crawl failed to process.
#[non_exhaustive]
#[derive(Debug)]
pub struct CrawlError {
    /// The URL that failed.
    pub url: Url,
    /// Why it failed.
    pub error: Error,
}

/// A named set of fields to extract.
#[derive(Debug, Clone, PartialEq)]
pub struct Schema {
    /// Used to key signatures.
    pub name: String,
    /// Fields to extract, in schema order.
    pub fields: Vec<FieldSpec>,
}

/// One field of a [`Schema`].
#[derive(Debug, Clone, PartialEq)]
pub struct FieldSpec {
    /// Field name in the output.
    pub name: String,
    /// Exactly one selector kind.
    pub selector: Selector,
    /// Type the value is coerced to.
    pub kind: FieldType,
    /// When `true`, a missing field fails with `Error::RequiredMissing`.
    pub required: bool,
    /// Value used when the field is absent and not required.
    pub default: Option<serde_json::Value>,
    /// Fallback anchor.
    pub text_anchor: Option<String>,
}

/// How a field is located in a page.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    /// A CSS selector (a restricted subset).
    Css(String),
    /// An `XPath` expression. Not supported in v1: extraction rejects it with `Error::Config`.
    XPath(String),
    /// Subset 4.12.3.
    JsonPath(String),
}

/// The type a field value is coerced to.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldType {
    /// Text.
    Str,
    /// Whole number.
    Int,
    /// Floating-point number.
    Float,
    /// `true` or `false`.
    Bool,
    /// URL, resolved against the page URL.
    Url,
    /// A list of the inner type.
    List(Box<FieldType>),
}

/// Cache key: sha256 hex.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey(pub String);

/// A stored response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    /// HTTP status code.
    pub status: u16,
    /// Response headers.
    pub headers: Vec<(String, String)>,
    /// Response body text.
    pub body: String,
    /// When the entry was stored, in UTC.
    pub stored_at: OffsetDateTime,
}

/// Failure of a cache or signature store.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CacheError {
    #[error("cache I/O error: {0}")]
    /// The store could not be read or written.
    Io(String),
    #[error("corrupt cache entry: {0}")]
    /// The stored entry could not be decoded.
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

/// Storage for selector fallback signatures; separate from [`Cache`].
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
    /// Text near the matched element, used to relocate it.
    pub text_anchor: Option<String>,
    /// Attribute that identified the matched element, if any.
    pub attr_name: Option<String>,
    /// Value of that attribute.
    pub attr_value: Option<String>,
}
