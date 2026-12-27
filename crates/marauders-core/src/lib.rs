//! Core of marauders-scrape: data model and errors.
//!
//! Result types and enums are `#[non_exhaustive]`: new fields and variants are
//! not breaking changes, so a match needs a wildcard arm.
//!
//! ```compile_fail
//! use marauders_core::SiteKind;
//! fn every(kind: SiteKind) {
//!     match kind {
//!         SiteKind::Static | SiteKind::ServerRendered | SiteKind::EmbeddedJson => {}
//!         SiteKind::ClientRendered | SiteKind::Php | SiteKind::Blocked => {}
//!         SiteKind::Challenge | SiteKind::Captcha | SiteKind::LoginRequired => {}
//!         SiteKind::UnsupportedContent | SiteKind::Unknown => {}
//!     }
//! }
//! ```
//!
//! The runtime and the transport are not part of the API:
//!
//! ```compile_fail
//! use marauders_core::guard::pinning::Transport;
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod cache;
mod challenge;
mod classify;
pub mod config;
pub mod crawl;
mod dom;
pub mod error;
mod extract;
pub mod fetch;
// Public only for the bindings in this workspace; not part of the API.
#[doc(hidden)]
pub mod guard;
mod limits;
mod measure;
pub mod normalize;
mod plan;
mod psl;
mod resolver;
// Public only for the bindings in this workspace; not part of the API.
#[doc(hidden)]
pub mod runtime;
mod signatures;
pub mod types;

#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod test_support;

pub use cache::{DiskCache, MemoryCache};
pub use classify::classify;
pub use config::{Config, ConfigBuilder, RobotsMode, Scope, SsrfMode};
pub use error::Error;
pub use extract::schema::{from_json_str as schema_from_json, load_file as schema_load_file};
pub use extract::{extract, main_content};
pub use fetch::fetch;
pub use guard::check_request;
// The browser adapter's share of the per-host rules; not part of the API.
#[doc(hidden)]
pub use fetch::check_dom_nodes;
#[doc(hidden)]
pub use limits::{
    HostHold, HostTurn, deferred_for, held as host_held, host_name, try_hold_host, wait_for_turn,
};
pub use measure::measure;
pub use plan::plan;
pub use signatures::FileSignatureStore;
pub use types::{
    Cache, CacheEntry, CacheError, CacheKey, CrawlError, ExtractSource, Extracted, FetchPlan,
    FetchResult, FieldSpec, FieldType, Link, LinkKind, ResponseParts, Schema, Selector, Signals,
    Signature, SignatureStore, Signatures, SiteKind, SkipReason, StopReason,
};
