//! # Scrapix Frontier
//!
//! The state of the URL frontier, and what decides when a URL is crawled.
//!
//! - [`store`]: per-job queue, exact URL deduplication, `max_depth` and
//!   `max_pages`, behind [`FrontierStore`] (in memory, or in Redis with the
//!   `redis-store` feature)
//! - [`politeness`]: per-domain rate limiting, with adaptive backoff
//! - [`linkgraph`], [`recrawl`], [`history`]: optional priority boosts and
//!   recrawl decisions
//! - [`simhash`]: near-duplicate content detection, used by the content
//!   worker once a page is fetched (the frontier only compares URLs)
//!
//! ## Example
//!
//! ```rust,no_run
//! use scrapix_core::{CrawlUrl, Result};
//! use scrapix_frontier::{
//!     extract_domain, Admission, FrontierStore, JobRunState, MemoryFrontierStore,
//!     PolitenessScheduler,
//! };
//!
//! # async fn example() -> Result<()> {
//! let store = MemoryFrontierStore::default();
//! let politeness = PolitenessScheduler::with_defaults();
//! store
//!     .ensure_job("job", "{}", Some(100), None, JobRunState::Running)
//!     .await?;
//!
//! // A URL is admitted once per job
//! let url = CrawlUrl::seed("https://example.com/page");
//! assert_eq!(store.admit("job", &url, 1000).await?, Admission::Admitted);
//! assert_eq!(store.admit("job", &url, 1000).await?, Admission::Duplicate);
//!
//! // Get the next URLs to crawl
//! let now_ms = 0;
//! for url in store.pop_ready("job", 10, now_ms).await? {
//!     let domain = extract_domain(&url.url);
//!     if politeness.can_fetch(&domain) {
//!         politeness.start_request(&domain);
//!         // ... fetch URL ...
//!         politeness.complete_request(&domain);
//!     } else {
//!         store.requeue("job", vec![url]).await?;
//!     }
//! }
//! # Ok(())
//! # }
//! ```

pub mod history;
pub mod linkgraph;
pub mod partition;
pub mod politeness;
#[cfg(feature = "redis-store")]
pub mod politeness_redis;
pub mod recrawl;
pub mod simhash;
pub mod store;

// Re-exports
pub use history::{
    check_content_change, fingerprint_bytes, fingerprint_content, ConditionalHeaders,
    ContentChangeResult, CrawlRecord, UrlHistory, UrlHistoryConfig, UrlHistoryStats,
};
pub use linkgraph::{LinkGraph, LinkGraphBuilder, LinkGraphConfig, LinkGraphStats};
pub use partition::extract_domain;
pub use politeness::{
    adapt_on_success, spacing, Acquire, DomainStats, FetchReport, FetchSignal, Grants, JobLimits,
    PolitenessConfig, PolitenessScheduler, PolitenessStore, RobotsInfo, SlotRequest, SlotsRequest,
    Spacing,
};
#[cfg(feature = "redis-store")]
pub use politeness_redis::RedisPoliteness;
pub use recrawl::{
    RecrawlConfig, RecrawlDecision, RecrawlReason, RecrawlScheduler, RecrawlSchedulerBuilder,
    RecrawlStats, SkipReason,
};
pub use simhash::{
    MinHash, NearDuplicateConfig, NearDuplicateDetector, NearDuplicateStats, SimHash,
};
pub use store::{Admission, FrontierStore, JobCounters, JobRunState, MemoryFrontierStore};
