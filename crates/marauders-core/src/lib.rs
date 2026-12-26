//! Core of marauders-map: data model and errors.

#![forbid(unsafe_code)]

#[cfg_attr(not(test), allow(dead_code))] // used by classify (T2.5)
mod challenge;
pub mod config;
pub mod error;
pub mod guard;
pub mod normalize;
pub mod resolver;
pub mod runtime;
pub mod types;

#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod test_support;

pub use config::{Config, ConfigBuilder, RobotsMode, Scope, SsrfMode};
pub use error::Error;
pub use types::{
    Cache, CacheEntry, CacheError, CacheKey, CrawlError, ExtractSource, Extracted, FetchPlan,
    FetchResult, FieldSpec, FieldType, Link, LinkKind, ResponseParts, Schema, Selector, Signals,
    Signature, SignatureStore, Signatures, SiteKind, SkipReason, StopReason,
};
