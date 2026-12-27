//! Core of marauders-map: data model and errors.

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
pub mod guard;
mod limits;
mod measure;
pub mod normalize;
mod plan;
mod psl;
pub mod resolver;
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
pub use fetch::{check_dom_nodes, fetch};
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
