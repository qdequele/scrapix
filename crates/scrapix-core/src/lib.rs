//! # Scrapix Core
//!
//! Core types, traits, and utilities for the Scrapix web crawler.
//!
//! This crate provides the foundational components used across all Scrapix services:
//! - Configuration schemas
//! - Document types
//! - Error types
//! - Core traits

pub mod ack;
pub mod ai_usage;
pub mod browser;
pub mod config;
pub mod content_types;
pub mod crawl_scope;
pub mod document;
pub mod error;
pub mod job_spec;
pub mod metrics;
pub mod redact;
pub mod telemetry;
pub mod traits;
pub mod url_glob;
pub mod url_normalize;

pub use ack::Ack;
pub use ai_usage::AiUsage;
pub use config::*;
pub use crawl_scope::{CrawlScope, StalePages};
pub use document::*;
pub use error::*;
pub use job_spec::JobSpec;
