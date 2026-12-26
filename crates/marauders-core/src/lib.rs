//! Core of marauders-map: data model and errors.

#![forbid(unsafe_code)]

pub mod config;
pub mod error;
pub mod normalize;
pub mod types;

pub use config::{Config, ConfigBuilder, RobotsMode, Scope, SsrfMode};
pub use error::Error;
pub use types::{
    Cache, CacheEntry, CacheError, CacheKey, CrawlError, ExtractSource, Extracted, FetchPlan,
    FetchResult, FieldSpec, FieldType, Link, LinkKind, ResponseParts, Schema, Selector, Signals,
    Signature, SignatureStore, Signatures, SiteKind, SkipReason, StopReason,
};
