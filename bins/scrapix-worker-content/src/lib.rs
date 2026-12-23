//! Scrapix Content Worker
//!
//! Processes raw HTML pages into structured documents for indexing.
//!
//! ## Responsibilities
//!
//! 1. Consume raw pages from the `scrapix.pages.raw` topic
//! 2. Parse HTML to extract content, title, metadata
//! 3. Convert content to Markdown
//! 4. Detect language
//! 5. Optionally split into blocks by headings
//! 6. Publish processed documents to `scrapix.documents` topic
//! 7. Index documents directly to Meilisearch
//!
//! ## Delivery (R2)
//!
//! Every `RawPageMessage` ends in exactly one outcome event carrying its
//! `url_message_id`: `DocumentIndexed`, `DocumentSkipped` or
//! `DocumentFailed`. Skipped/failed pages are acked right after their event
//! is published. Indexed pages hand their `Ack` to the Meilisearch buffer;
//! once Meilisearch accepted the batch containing all of the page's
//! documents, `DocumentIndexed` is published and only then is the message
//! acked. A failed publish or a rejected Meilisearch write leaves the
//! message un-acked (redelivered). A page whose processing panics is
//! reported `DocumentFailed` and acked: redelivered, it would panic again.
//!
//! ## One tenant's Meilisearch
//!
//! A page waits for its own Meilisearch (index configuration, buffer space)
//! in a task of its own, so a slow or hanging one does not hold the
//! `CONCURRENCY` permits every tenant shares. What waits in memory is bounded
//! for the whole worker ([`MAX_WAITING_BYTES`], shared by the destinations);
//! the pages past it wait on disk (`spool`), un-acked, and are indexed when
//! Meilisearch is back. Without disk space left they wait on a topic of their
//! own ([`PAGES_WAITING`]), which this worker reads too, slowly. A page is
//! processed once: its room is reserved before (`room`), and `in_hand` keeps
//! its copies from being processed too. Pages fail only when Meilisearch has
//! not taken a document for [`outage_timeout`].

mod features;
mod in_hand;
mod room;
mod spool;

pub use features::feature_applies;

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use scrapix_lifecycle::{
    consumer_drain_timeout, idle_minutes_from_env, install_signal_handlers,
    shutdown_timeout_from_env, spawn_idle_watchdog, spawn_shutdown_deadline, spawn_wake_listener,
    wake_port_from_env,
};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use scrapix_ai::{
    gateway_codes, AiClient, AiService, AiUsageContext, AiUsageEvent, AiUsageTally,
    AI_BUDGET_EXCEEDED_MESSAGE, AI_USAGE_CONTEXT, AI_USAGE_TALLY,
};
use scrapix_core::content_types;
use scrapix_core::{Ack, Document, FeaturesConfig, RawPage, ScrapixError};
use scrapix_extractor::{
    BlockConfig, BlockSplitter, ContentBlock, ExtractedBlocks, SchemaExtractor,
};
use scrapix_frontier::{NearDuplicateConfig, NearDuplicateDetector};
use scrapix_lab::{log_lab_error, HostedAiClients, LabClient};
use scrapix_ocr::{OcrEngine, OcrReport, OcrRequest};
use scrapix_parser::ParseOptions;
use scrapix_parser::{HtmlParseOptions, HtmlParser, HtmlParserConfig};
use scrapix_queue::{
    control_group_id, topic_names, AnyConsumer, AnyProducer, CancelledJobs, ConsumerBuilder,
    CrawlEvent, CrawlHistoryMessage, DocumentMessage, ProducerBuilder, RawPageMessage,
};
use scrapix_storage::accepted_pages::{page_key, MAX_ACCEPTED_DOCUMENTS};
use scrapix_storage::meilisearch::{json_len, IndexConfigurations};
use scrapix_storage::{
    AcceptedPage, AcceptedPages, DocAck, FollowUp, FollowedUp, IndexedPageDocuments, JobProblem,
    JsonDocument, MeilisearchStorage, MeilisearchStorageBuilder, RedisStorage,
};

use in_hand::PagesInHand;
use room::{Reserved, Share, Space};
use spool::{Spool, SpoolSpace};

/// `JobWarning` when a job asks for AI enrichment on a worker without an
/// AI provider.
pub const WARN_AI_NO_PROVIDER: &str =
    "AI enrichment requested but no AI provider configured on content workers";
/// `JobWarning` (hosted) when a job asks for AI enrichment and its account's
/// team has no AI gateway (the Lab serves no key for it).
pub const WARN_AI_NO_TEAM_AI: &str =
    "AI enrichment requested but AI is not available for this project";
/// `JobWarning` (hosted) when the Lab could not say which AI gateway to use
/// for a page (it was indexed without AI enrichment).
pub const WARN_AI_UNAVAILABLE: &str =
    "AI enrichment skipped for some pages: the AI configuration was unavailable";
/// Metadata keys describing a parsed document, kept on indexed documents
/// even when `features.metadata` is off.
const DOCUMENT_DESCRIPTOR_KEYS: &[&str] = &[
    "content_type",
    "document_format",
    "document_bytes",
    "pdf_bytes",
    "page_count",
    "pdf_type",
    "needs_ocr",
    "pages_needing_ocr",
    "ocr_pages",
    "ocr_backend",
];

/// `JobWarning` when a job asks for OCR (`features.ocr.mode` ≠ `off`) but
/// this worker has no OCR backend (`OCR_BACKEND=off`).
pub const WARN_OCR_UNAVAILABLE: &str =
    "features.ocr is set but OCR is disabled on this worker (OCR_BACKEND=off); scanned pages are flagged (metadata.needs_ocr) but not recognized";
/// `JobWarning` when a job asks for AI enrichment together with block
/// splitting (AI only runs on whole pages).
pub const WARN_AI_BLOCK_SPLIT: &str =
    "AI enrichment is skipped for block-split pages (features.block_split is enabled)";

/// Outcome events (`DocumentIndexed` / `DocumentSkipped` / `DocumentFailed`)
/// published at once. Each publish awaits its delivery report (the producer
/// linger plus the broker ack), so a serial publisher caps a worker's rate.
const MAX_IN_FLIGHT_PUBLISHES: usize = 256;

/// Skipped/failed pages whose event is queued or being published. Past it,
/// page handlers wait, so a slow events topic applies backpressure to the
/// consumer instead of growing the queue.
const MAX_QUEUED_OUTCOMES: usize = 1024;

/// Default interval between periodic Meilisearch flushes (`FLUSH_INTERVAL_MS`).
const DEFAULT_FLUSH_INTERVAL_MS: u64 = 1000;

/// How long the periodic flush leaves a storage alone after a failed flush
/// (the flush interval before it became configurable).
const FLUSH_RETRY_DELAY: Duration = Duration::from_secs(5);

/// How long a page's handler waits for its documents to be buffered before
/// it frees its `CONCURRENCY` permit and leaves them to their own task.
const HANDOFF_AFTER: Duration = Duration::from_secs(1);

/// Processed pages held in memory until their Meilisearch accepted them, all
/// destinations together (see [`Share::reserve`] for what one may take). They
/// are held as JSON text, so this is the memory they really take.
const MAX_WAITING_BYTES: u64 = 128 * 1024 * 1024;

/// Memory a destination may always use, however many others are stuck.
const MIN_WAITING_BYTES: u64 = 256 * 1024;

/// Counted for a page in memory, and for each of its documents, besides their
/// JSON.
const PAGE_OVERHEAD_BYTES: u64 = 4 * 1024;
const DOCUMENT_OVERHEAD_BYTES: u64 = 256;

/// Least disk space counted for a page, which bounds what stays in memory
/// for the pages on disk.
const MIN_SPOOLED_BYTES: u64 = 64 * 1024;

/// How long the disk is left alone after a failed write.
const DISK_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Default of [`outage_timeout`], under the API's `JOB_STALL_TIMEOUT_SECS`
/// (30 min): the job of a Meilisearch that is gone still ends.
const DEFAULT_OUTAGE_TIMEOUT_SECS: u64 = 900;

/// Default disk space for the pages waiting for a Meilisearch
/// (`SPOOL_MAX_MB`), all destinations together.
const DEFAULT_SPOOL_MAX_MB: u64 = 2048;

/// The pages whose Meilisearch has no room for them, neither in memory nor on
/// disk. A topic of their own, so that the other pages of the raw topic never
/// wait behind them.
const PAGES_WAITING: &str = "scrapix.pages.waiting";

/// Pages of [`PAGES_WAITING`] handled at once, besides `CONCURRENCY`.
const WAITING_HANDLERS: usize = 4;

/// How long a page stays on [`PAGES_WAITING`] before it may be sent to its
/// end again, to let the next ones through.
const WAITING_ROUND: Duration = Duration::from_secs(30);

/// Handlers of [`PAGES_WAITING`] that may keep a page for the whole of
/// [`WAITING_ROUND`]. The others send theirs around after a tenth of it, so
/// that stuck destinations never hold every handler.
const WAITING_SEATS: usize = WAITING_HANDLERS / 2;

/// Bytes a worker sends to the end of [`PAGES_WAITING`] again per second:
/// what an outage adds to the topic does not depend on its backlog.
const WAITING_BYTES_PER_SEC: f64 = 2.0 * 1024.0 * 1024.0;

/// How often a handler looks again for room, or tries to send its page again.
const RETRY_EVERY: Duration = Duration::from_millis(250);

/// Longest a page takes to be put back. Past the producer's own timeouts, so
/// that only a full in-process queue reaches it; well under the Kafka poll
/// interval (5 min).
const PUT_BACK_TIMEOUT: Duration = Duration::from_secs(70);

/// Longest the flush of a shutdown takes, within the shutdown deadline.
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(30);

/// `DocumentFailed` error of a page whose Meilisearch is gone.
const NOT_RESPONDING: &str = "Meilisearch is not responding";

/// Longest a page's acknowledgement waits for its `AcceptedPage` record.
const RECORD_ACCEPTED_TIMEOUT: Duration = Duration::from_secs(1);

/// Most memory (as JSON) for the copies a page's blocks hold of what was
/// extracted from the whole page: its schema, custom values and metadata.
const MAX_BLOCK_COPIES_BYTES: usize = 32 * 1024 * 1024;

/// `DocumentFailed` error of a page whose processing panicked.
const PAGE_PANICKED: &str = "internal error while processing the page";

/// A per-job storage unused for this long, with nothing buffered or in
/// flight, is dropped from the cache.
const STORAGE_IDLE_EVICT_AFTER: Duration = Duration::from_secs(600);

/// Interval between periodic Meilisearch flushes: `FLUSH_INTERVAL_MS`
/// (milliseconds, default 1000, at least 50). Read from the environment
/// rather than declared on [`Args`], which `scrapix all` builds field by
/// field.
fn flush_interval_from_env() -> Duration {
    flush_interval(std::env::var("FLUSH_INTERVAL_MS").ok().as_deref())
}

/// The flush interval for a `FLUSH_INTERVAL_MS` value (`None` = unset).
fn flush_interval(raw: Option<&str>) -> Duration {
    let ms = match raw.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => raw.parse::<u64>().unwrap_or_else(|_| {
            warn!(value = %raw, "Invalid FLUSH_INTERVAL_MS; using {DEFAULT_FLUSH_INTERVAL_MS} ms");
            DEFAULT_FLUSH_INTERVAL_MS
        }),
        None => DEFAULT_FLUSH_INTERVAL_MS,
    };
    Duration::from_millis(ms.max(50))
}

/// How long a Meilisearch may not answer before the pages waiting for it
/// fail: `MEILISEARCH_OUTAGE_TIMEOUT_SECS` (default 900).
fn outage_timeout(raw: Option<&str>) -> Duration {
    let secs = raw
        .and_then(|s| s.trim().parse().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(DEFAULT_OUTAGE_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// Where pages wait on disk: `SPOOL_DIR` (default the system's temporary
/// directory), at most `SPOOL_MAX_MB` (default 2048, 0 = never on disk).
fn spool_space_from_env() -> SpoolSpace {
    let dir = std::env::var_os("SPOOL_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(std::env::temp_dir, Into::into);
    let max_mb = std::env::var("SPOOL_MAX_MB")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(DEFAULT_SPOOL_MAX_MB);
    SpoolSpace::new(dir, max_mb.saturating_mul(1024 * 1024))
}

/// Content processing worker for parsing HTML and creating documents
#[derive(Parser, Debug)]
#[command(name = "scrapix-worker-content")]
#[command(version, about = "Content processing worker")]
pub struct Args {
    /// Kafka/Redpanda broker addresses
    #[arg(short, long, env = "KAFKA_BROKERS", default_value = "localhost:9092")]
    pub brokers: String,

    /// Consumer group ID
    #[arg(short, long, env = "KAFKA_GROUP_ID", default_value = "scrapix-content")]
    pub group_id: String,

    /// Number of raw pages processed at once (parse, enrich, buffer).
    /// A page's handler returns once its documents are buffered, or after a
    /// second when its Meilisearch is slow (they then wait apart, in memory
    /// then on disk). Without room for it there, a page waits on the
    /// scrapix.pages.waiting topic before it is processed (up to 4 more pages
    /// are read from it); the page stays un-acked (offset
    /// uncommitted) until Meilisearch accepts their batch. Un-acked work is
    /// therefore bounded by the Meilisearch buffers (at most 4 x batch size
    /// per index) and the documents waiting for them, not by this value.
    #[arg(short, long, env = "CONCURRENCY", default_value = "8")]
    pub concurrency: usize,

    /// Meilisearch URL
    #[arg(long, env = "MEILISEARCH_URL", default_value = "http://localhost:7700")]
    pub meilisearch_url: String,

    /// Meilisearch API key
    #[arg(long, env = "MEILISEARCH_API_KEY")]
    pub meilisearch_key: Option<String>,

    /// Default index UID (can be overridden by message)
    #[arg(long, env = "MEILISEARCH_INDEX", default_value = "documents")]
    pub default_index: String,

    /// Enable content extraction (readability algorithm)
    #[arg(long, env = "EXTRACT_CONTENT", default_value = "true")]
    pub extract_content: bool,

    /// Enable Markdown conversion
    #[arg(long, env = "CONVERT_MARKDOWN", default_value = "true")]
    pub convert_markdown: bool,

    /// Enable language detection
    #[arg(long, env = "DETECT_LANGUAGE", default_value = "true")]
    pub detect_language: bool,

    /// Enable schema.org extraction
    #[arg(long, env = "EXTRACT_SCHEMA", default_value = "true")]
    pub extract_schema: bool,

    /// Minimum content length to consider valid (characters)
    #[arg(long, env = "MIN_CONTENT_LENGTH", default_value = "100")]
    pub min_content_length: usize,

    /// Publish documents to Kafka topic (in addition to Meilisearch)
    #[arg(long, env = "PUBLISH_TO_KAFKA")]
    pub publish_to_kafka: bool,

    /// Publish crawl history to frontier service for recrawl scheduling
    #[arg(long, env = "PUBLISH_HISTORY", default_value = "false")]
    pub publish_history: bool,

    /// Skip Meilisearch indexing (only publish to Kafka)
    #[arg(long, env = "SKIP_MEILISEARCH")]
    pub skip_meilisearch: bool,

    /// Batch size for Meilisearch indexing
    /// Larger batches reduce Meilisearch API call overhead
    #[arg(long, env = "BATCH_SIZE", default_value = "2000")]
    pub batch_size: usize,

    /// Worker ID (for logging/metrics)
    #[arg(long, env = "WORKER_ID")]
    pub worker_id: Option<String>,

    /// Enable verbose logging
    #[arg(short, long)]
    pub verbose: bool,

    // === DEPLOYMENT MODE ===
    /// `standalone` (default: AI through the env provider) or `hosted`
    /// (AI through each team's Lumen gateway, with the key the Lab serves).
    #[arg(long, env = "SCRAPIX_MODE", default_value = "standalone")]
    pub mode: String,

    /// Hosted only: the Lab base URL (lookups go to {LAB_URL}/internal/*).
    #[arg(long, env = "LAB_URL")]
    pub lab_url: Option<String>,

    /// Deprecated fallback for LAB_URL (the old `…/internal/events` URL),
    /// accepted as the API accepts it: the Lab base is derived from it.
    #[arg(long, env = "LAB_EVENTS_URL")]
    pub lab_events_url: Option<String>,

    /// Hosted only: the instance id the Lab minted for this engine (uuid).
    #[arg(long, env = "LAB_INSTANCE_ID")]
    pub lab_instance_id: Option<String>,

    /// Hosted only: the secret the Lab minted with LAB_INSTANCE_ID.
    #[arg(long, env = "LAB_INSTANCE_SECRET", hide_env_values = true)]
    pub lab_instance_secret: Option<String>,

    // === AI ENRICHMENT OPTIONS ===
    /// Enable AI summarization (generates ai_summary field)
    #[arg(long, env = "ENABLE_SUMMARY")]
    pub enable_summary: bool,

    /// Enable AI extraction with custom prompt (generates ai_extraction field)
    #[arg(long, env = "ENABLE_EXTRACTION")]
    pub enable_extraction: bool,

    /// Custom extraction prompt (required if enable_extraction is true)
    /// Use {content} as placeholder for the page content
    #[arg(long, env = "EXTRACTION_PROMPT")]
    pub extraction_prompt: Option<String>,

    /// Maximum tokens for AI responses
    #[arg(long, env = "AI_MAX_TOKENS", default_value = "1000")]
    pub ai_max_tokens: u32,

    /// Maximum concurrent AI requests
    #[arg(long, env = "AI_CONCURRENCY", default_value = "5")]
    pub ai_concurrency: usize,

    // === BLOCK SPLITTING OPTIONS ===
    /// Enable block splitting (creates multiple documents per page, split by headings)
    #[arg(long, env = "ENABLE_BLOCK_SPLIT", default_value = "false")]
    pub enable_block_split: bool,

    /// Minimum heading level to split on (1-6, default: 2 = H2)
    #[arg(long, env = "BLOCK_SPLIT_MIN_LEVEL", default_value = "2")]
    pub block_split_min_level: u8,

    /// Maximum heading level to split on (1-6, default: 4 = H4)
    #[arg(long, env = "BLOCK_SPLIT_MAX_LEVEL", default_value = "4")]
    pub block_split_max_level: u8,

    /// Minimum content length for a block (characters)
    #[arg(long, env = "BLOCK_SPLIT_MIN_LENGTH", default_value = "50")]
    pub block_split_min_length: usize,

    // === NEAR-DUPLICATE DETECTION OPTIONS ===
    /// Enable near-duplicate detection to skip similar content
    #[arg(long, env = "ENABLE_DEDUP", default_value = "false")]
    pub enable_dedup: bool,

    /// Use SimHash (faster) or MinHash (more accurate) for deduplication
    #[arg(long, env = "DEDUP_USE_SIMHASH", default_value = "true")]
    pub dedup_use_simhash: bool,

    /// SimHash Hamming distance threshold (0-64, lower = stricter, default 3)
    #[arg(long, env = "DEDUP_SIMHASH_THRESHOLD", default_value = "3")]
    pub dedup_simhash_threshold: u32,

    /// MinHash Jaccard similarity threshold (0.0-1.0, higher = stricter, default 0.85)
    #[arg(long, env = "DEDUP_MINHASH_THRESHOLD", default_value = "0.85")]
    pub dedup_minhash_threshold: f64,

    /// Maximum fingerprints to store (memory limit)
    #[arg(long, env = "DEDUP_MAX_FINGERPRINTS", default_value = "10000000")]
    pub dedup_max_fingerprints: usize,
}

/// Worker metrics for monitoring
#[derive(Debug, Default)]
struct WorkerMetrics {
    pages_processed: AtomicU64,
    pages_succeeded: AtomicU64,
    pages_failed: AtomicU64,
    pages_skipped: AtomicU64,
    pages_duplicate: AtomicU64,
    documents_created: AtomicU64,
    documents_indexed: AtomicU64,
    bytes_processed: AtomicU64,
    active_processors: AtomicU64,
}

impl WorkerMetrics {
    fn record_success(&self, bytes: u64, doc_count: u64) {
        self.pages_processed.fetch_add(1, Ordering::Relaxed);
        self.pages_succeeded.fetch_add(1, Ordering::Relaxed);
        self.bytes_processed.fetch_add(bytes, Ordering::Relaxed);
        self.documents_created
            .fetch_add(doc_count, Ordering::Relaxed);
        scrapix_core::metrics::content_documents_total()
            .with_label_values(&["success"])
            .inc();
    }

    fn record_failure(&self) {
        self.pages_processed.fetch_add(1, Ordering::Relaxed);
        self.pages_failed.fetch_add(1, Ordering::Relaxed);
        scrapix_core::metrics::content_documents_total()
            .with_label_values(&["failure"])
            .inc();
    }

    fn record_skipped(&self) {
        self.pages_processed.fetch_add(1, Ordering::Relaxed);
        self.pages_skipped.fetch_add(1, Ordering::Relaxed);
        scrapix_core::metrics::content_documents_total()
            .with_label_values(&["skipped"])
            .inc();
    }

    fn record_duplicate(&self) {
        self.pages_processed.fetch_add(1, Ordering::Relaxed);
        self.pages_duplicate.fetch_add(1, Ordering::Relaxed);
        scrapix_core::metrics::content_documents_total()
            .with_label_values(&["duplicate"])
            .inc();
    }

    fn record_indexed(&self, count: u64) {
        self.documents_indexed.fetch_add(count, Ordering::Relaxed);
    }

    fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            pages_processed: self.pages_processed.load(Ordering::Relaxed),
            pages_succeeded: self.pages_succeeded.load(Ordering::Relaxed),
            pages_failed: self.pages_failed.load(Ordering::Relaxed),
            pages_skipped: self.pages_skipped.load(Ordering::Relaxed),
            pages_duplicate: self.pages_duplicate.load(Ordering::Relaxed),
            documents_created: self.documents_created.load(Ordering::Relaxed),
            documents_indexed: self.documents_indexed.load(Ordering::Relaxed),
            bytes_processed: self.bytes_processed.load(Ordering::Relaxed),
            active_processors: self.active_processors.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone)]
struct MetricsSnapshot {
    pages_processed: u64,
    pages_succeeded: u64,
    pages_failed: u64,
    pages_skipped: u64,
    pages_duplicate: u64,
    documents_created: u64,
    documents_indexed: u64,
    bytes_processed: u64,
    active_processors: u64,
}

/// AI configuration for the worker
#[derive(Clone)]
#[allow(dead_code)]
struct AiConfig {
    enable_summary: bool,
    enable_extraction: bool,
    extraction_prompt: Option<String>,
    max_tokens: u32,
}

/// Hosted mode: a page's AI goes through its account's team gateway, with
/// the key the Lab serves (`GET /internal/accounts/{id}/ai`).
struct HostedAi {
    lab: Arc<LabClient>,
    /// One AI service per Lab-minted key.
    clients: HostedAiClients,
}

/// The AI service for one page, and what calling it needs.
#[derive(Clone)]
struct PageAi {
    service: Arc<AiService>,
    /// Hosted: the Lab's vision model (OCR). `None` in standalone, where the
    /// OCR engine picks its own.
    vision_model: Option<String>,
    /// Hosted: the key's Lab id, sent back as `rejected_key_id` when Lumen
    /// refuses it. `None` in standalone.
    key_id: Option<String>,
}

/// Why a page gets no AI.
enum NoAi {
    /// Standalone: no AI provider configured.
    NoProvider,
    /// Standalone, yet the page carries an account: it comes from a hosted
    /// engine, so this worker is misconfigured (SCRAPIX_MODE). Never the
    /// env provider for a tenant.
    HostedPage,
    /// Hosted: the page has no project, so no tenant (never another
    /// project's key, never the env provider).
    NoAccount,
    /// Hosted: the page's project has no AI gateway.
    NoTeamAi,
    /// Hosted: the Lab could not answer (and nothing is cached), or its
    /// answer is unusable.
    Unavailable,
}

impl NoAi {
    fn reason(&self) -> &'static str {
        match self {
            NoAi::NoProvider => "no AI provider configured",
            NoAi::HostedPage => {
                "the page belongs to a hosted account but this worker runs standalone"
            }
            NoAi::NoAccount => "the page has no project",
            NoAi::NoTeamAi => "AI is not available for this project",
            NoAi::Unavailable => "AI configuration unavailable",
        }
    }
}

/// What `DocumentIndexed` reports about a page, besides its documents.
struct IndexedPage {
    document_id: String,
    ai_enriched: bool,
    /// Freshly OCR'd pages (billed).
    ocr_pages: u32,
    /// The page's LLM calls and their gateway cost.
    ai_usage: scrapix_core::AiUsage,
}

/// What processing a page produced.
enum PageOutcome {
    /// Index these documents (one per page, or one per block).
    Index {
        docs: Vec<Document>,
        /// `document_id` reported in `DocumentIndexed`
        document_id: String,
        ai_enriched: bool,
        /// Freshly OCR'd pages (billed), reported in `DocumentIndexed`.
        ocr_pages: u32,
    },
    /// Nothing to index (reason goes into `DocumentSkipped`).
    Skipped(String),
    /// The page could not be turned into a document.
    Failed(String),
}

/// A page that reached its final outcome: publish its event, then ack its
/// message. Either all of its documents reached a final Meilisearch outcome
/// (`DocumentIndexed`, or `DocumentFailed` if any document was refused), or
/// it was skipped / failed before indexing.
struct IndexedNotice {
    job_id: String,
    event: CrawlEvent,
    /// What to count once the event is published.
    metric: NoticeMetric,
    ack: Ack,
    /// Held by skipped/failed pages until published (see
    /// [`MAX_QUEUED_OUTCOMES`]).
    slot: Option<OwnedSemaphorePermit>,
    /// Recorded once the page's `DocumentIndexed` is published. The record of
    /// a page whose old sections may have to go waits for that instead, see
    /// [`ContentWorker::replacing`].
    accepted: Option<AcceptedRecord>,
}

/// What an incremental crawl needs to know a page is indexed.
struct AcceptedRecord {
    pages: Arc<AcceptedPages>,
    key: String,
    page: AcceptedPage,
}

impl AcceptedRecord {
    /// Best effort: without the record the page is fetched in full by the
    /// next crawl. Returns whether it is recorded.
    async fn save(self) -> bool {
        match tokio::time::timeout(
            RECORD_ACCEPTED_TIMEOUT,
            self.pages.save(&self.key, &self.page),
        )
        .await
        {
            Ok(Ok(())) => return true,
            Ok(Err(e)) => debug!(error = %e, "Failed to record an accepted page"),
            Err(_) => debug!("Timed out recording an accepted page"),
        }
        false
    }
}

/// What the publisher counts once a notice's event is published.
enum NoticeMetric {
    /// Meilisearch accepted the page's documents.
    Indexed(u64),
    /// Meilisearch refused a document of the page.
    IndexFailed,
    /// Already counted by the page handler (skipped / failed pages).
    Counted,
}

/// Tracks one page's buffered documents until each is accepted or refused.
struct PageTracker {
    remaining: std::sync::atomic::AtomicUsize,
    error: parking_lot::Mutex<Option<String>>,
    notice: parking_lot::Mutex<Option<IndexedNotice>>,
    tx: mpsc::UnboundedSender<IndexedNotice>,
    pending: Arc<AtomicU64>,
    job_id: Arc<str>,
    /// Told once every document of a split page is accepted.
    replaces: parking_lot::Mutex<Option<(Arc<FollowUp>, IndexedPageDocuments)>>,
}

impl PageTracker {
    /// One document finished (`Some(reason)` = refused). The last one sends
    /// the page's notice.
    fn done(&self, error: Option<String>) {
        if let Some(e) = error {
            self.error.lock().get_or_insert(e);
        }
        if self.remaining.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        let error = self.error.lock().take();
        self.settle(error);
    }

    /// Fail the page now, unless its notice was already sent.
    fn fail(&self, error: &str) {
        self.settle(Some(error.to_string()));
    }

    /// Send the page's notice: indexed, or failed with `error`.
    fn settle(&self, error: Option<String>) {
        let Some(mut notice) = self.notice.lock().take() else {
            return;
        };
        let replaces = self.replaces.lock().take();
        if let (None, Some((follow_up, page))) = (&error, replaces) {
            follow_up.page_accepted(page);
        }
        if let Some(error) = error {
            notice.accepted = None;
            if let CrawlEvent::DocumentIndexed {
                job_id,
                url,
                url_message_id,
                ..
            } = &notice.event
            {
                notice.event = CrawlEvent::DocumentFailed {
                    job_id: job_id.clone(),
                    url: url.clone(),
                    url_message_id: url_message_id.clone(),
                    error,
                    timestamp: now_ms(),
                };
            }
            notice.metric = NoticeMetric::IndexFailed;
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        if self.tx.send(notice).is_err() {
            self.pending.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Take the page's ack back, to finish it with another event.
    fn take_ack(&self) -> Option<Ack> {
        self.notice.lock().take().map(|notice| notice.ack)
    }
}

/// Counts a page as being processed until dropped (also on panic).
struct ActivePage(Arc<WorkerMetrics>);

impl ActivePage {
    fn new(metrics: &Arc<WorkerMetrics>) -> Self {
        metrics.active_processors.fetch_add(1, Ordering::AcqRel);
        Self(metrics.clone())
    }
}

impl Drop for ActivePage {
    fn drop(&mut self) {
        self.0.active_processors.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Run `work`; `Err` when it panics (the panic hook logged it).
async fn catch_panic<T>(work: impl Future<Output = T>) -> Result<T, ()> {
    let mut work = std::pin::pin!(work);
    std::future::poll_fn(move |cx| {
        let polled =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.as_mut().poll(cx)));
        match polled {
            Ok(poll) => poll.map(Ok),
            Err(_) => std::task::Poll::Ready(Err(())),
        }
    })
    .await
}

/// Memory the documents of one page take, all their fields included.
fn waiting_bytes(docs: &[JsonDocument]) -> u64 {
    docs.iter().fold(PAGE_OVERHEAD_BYTES, |bytes, doc| {
        bytes + doc.json().len() as u64 + DOCUMENT_OVERHEAD_BYTES
    })
}

/// The pages of one storage waiting for its Meilisearch.
struct WaitingPages {
    /// Of [`MAX_WAITING_BYTES`].
    memory: Arc<Share>,
    /// The last page took longer than [`HANDOFF_AFTER`] to buffer: handlers
    /// do not wait for the next ones.
    slow: AtomicBool,
    /// The pages that found no memory left, on disk.
    spool: Spool<SpooledPage>,
}

impl WaitingPages {
    fn new(memory: Arc<Space>, disk: Arc<SpoolSpace>) -> Self {
        Self {
            memory: Share::new(memory),
            slow: AtomicBool::new(false),
            spool: Spool::new(disk),
        }
    }

    fn is_slow(&self) -> bool {
        self.slow.load(Ordering::Relaxed)
    }
}

/// Where a page about to be processed will wait for its Meilisearch.
enum Room {
    Memory(Reserved),
    Disk(Reserved),
    /// Indexing is disabled: it will not wait.
    Unneeded,
    /// Nowhere, and its Meilisearch is gone: the page fails.
    Gone,
}

/// The storage a page goes to, and the pages already waiting for it.
type Target = (Arc<MeilisearchStorage>, Arc<WaitingPages>);

/// Whether `storage`'s Meilisearch has not taken a document for so long that
/// its pages fail.
fn is_gone(storage: &MeilisearchStorage, outage_timeout: Duration) -> bool {
    storage
        .failing_for()
        .is_some_and(|failing| failing >= outage_timeout)
}

/// What stays in memory of a page whose documents are on disk.
struct SpooledPage {
    tracker: Arc<PageTracker>,
    job_id: String,
    /// What it takes in memory, see [`waiting_bytes`].
    bytes: u64,
}

/// Where the documents of a page go, and what stops them from waiting.
#[derive(Clone)]
struct Destination {
    index_uid: String,
    storage: Arc<MeilisearchStorage>,
    waiting: Arc<WaitingPages>,
    metrics: Arc<WorkerMetrics>,
    cancelled: Arc<CancelledJobs>,
    shutdown: Arc<AtomicBool>,
    outage_timeout: Duration,
}

impl Destination {
    fn is_gone(&self) -> bool {
        is_gone(&self.storage, self.outage_timeout)
    }

    /// Returns once the worker stops while Meilisearch does not answer:
    /// nothing is worth waiting for then, un-acked pages are redelivered.
    async fn stopped_while_stalled(&self) {
        while !(self.shutdown.load(Ordering::Relaxed) && self.storage.is_stalled()) {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Hand a page's documents to the storage, however long it takes. Their
    /// memory is given back once Meilisearch accepted or refused them all.
    async fn buffer(&self, docs: Vec<JsonDocument>, tracker: Arc<PageTracker>, memory: Reserved) {
        let started = Instant::now();
        let memory = Arc::new(memory);
        let acks = docs
            .into_iter()
            .map(|doc| {
                let (on_accept, on_reject) = (tracker.clone(), tracker.clone());
                let memory = memory.clone();
                let ack = DocAck::new(Ack::from_fn(move || {
                    drop(memory);
                    on_accept.done(None);
                }))
                .on_reject(move |reason| on_reject.done(Some(reason)))
                .for_job(tracker.job_id.clone());
                (doc, ack)
            })
            .collect::<Vec<_>>();
        drop(memory);
        let buffering = catch_panic(async {
            #[cfg(test)]
            tests::panic_if_asked(acks[0].0.json(), "panic-indexing");
            // Once per job; concurrent pages of the same job wait here so
            // settings go out before their documents.
            self.storage.apply_configuration(&self.index_uid).await;
            self.storage.add_page_to_index(acks, &self.index_uid).await;
        });
        let buffered = tokio::select! {
            buffered = buffering => buffered,
            () = self.stopped_while_stalled() => return,
        };
        self.waiting
            .slow
            .store(started.elapsed() >= HANDOFF_AFTER, Ordering::Relaxed);
        if buffered.is_err() {
            tracker.fail(PAGE_PANICKED);
        }
    }

    /// Put a page's documents on disk until there is memory for them, and
    /// start indexing them back if nobody does.
    async fn spool(
        &self,
        docs: &[JsonDocument],
        page: SpooledPage,
        room: Reserved,
    ) -> Result<(), String> {
        let bytes = serde_json::to_vec(docs).map_err(|e| e.to_string())?;
        let waiting = self.waiting.clone();
        let drain = tokio::task::spawn_blocking(move || waiting.spool.push(&bytes, page, room))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        if drain {
            warn!(index = %self.index_uid, "Meilisearch does not keep up: pages wait on disk");
            let destination = self.clone();
            tokio::spawn(async move { destination.drain_spool().await });
        }
        Ok(())
    }

    /// Index the pages on disk as room frees up. When Meilisearch is gone
    /// they all fail; when the worker stops they are left un-acked.
    async fn drain_spool(self) {
        loop {
            let Some(bytes) = self.waiting.spool.peek(|page| page.bytes) else {
                if self.waiting.spool.finish() {
                    return;
                }
                continue;
            };
            let memory = loop {
                if self.shutdown.load(Ordering::Relaxed) {
                    drop(self.waiting.spool.take_all());
                    return;
                }
                if self.is_gone() {
                    let pages = self.waiting.spool.take_all();
                    error!(index = %self.index_uid, pages = pages.len(), "Meilisearch has not answered for too long: the pages waiting on disk fail");
                    for page in pages {
                        page.tracker.fail(NOT_RESPONDING);
                    }
                    return;
                }
                if let Some(memory) = self.waiting.memory.reserve(bytes) {
                    break memory;
                }
                tokio::time::sleep(RETRY_EVERY).await;
            };
            let waiting = self.waiting.clone();
            let popped = tokio::task::spawn_blocking(move || waiting.spool.pop()).await;
            let Ok(Some((bytes, page))) = popped else {
                continue;
            };
            if self.cancelled.contains(&page.job_id) {
                if let Some(ack) = page.tracker.take_ack() {
                    ack.ack();
                }
                continue;
            }
            let docs = bytes
                .map_err(|e| e.to_string())
                .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()));
            let docs: Vec<JsonDocument> = match docs {
                Ok(docs) => docs,
                Err(e) => {
                    error!(index = %self.index_uid, error = %e, "Cannot read back a page from disk");
                    page.tracker.fail("internal error while the page waited");
                    continue;
                }
            };
            let destination = self.clone();
            let active = ActivePage::new(&self.metrics);
            tokio::spawn(async move {
                let _active = active;
                destination.buffer(docs, page.tracker, memory).await;
            });
        }
    }
}

/// Per-job Meilisearch target: `(url, api key, index uid, primary key,
/// batch size)`. One buffered storage per key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StorageKey {
    url: String,
    api_key: String,
    index_uid: String,
    primary_key: String,
    batch_size: usize,
}

/// A per-job buffered storage and what the periodic flush tracks about it.
struct CachedStorage {
    storage: Arc<MeilisearchStorage>,
    waiting: Arc<WaitingPages>,
    /// Last time a page asked for this storage.
    last_used: Instant,
    /// A periodic flush of this storage is running (the next tick skips it,
    /// so a slow Meilisearch only delays its own tenant).
    flushing: Arc<AtomicBool>,
    /// Same for what follows the accepted documents.
    following: Arc<AtomicBool>,
}

/// Clears a flag when dropped (also on panic or cancellation).
struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The CPU-bound stage of an HTML page: the parsed document with the job's
/// schema / custom selectors applied, and its blocks when the page is split.
struct ParsedHtml {
    document: Document,
    /// `Some` when block splitting applies to the page and it has content.
    blocks: Option<Result<ExtractedBlocks, String>>,
}

/// Parse an HTML page and run every DOM-based extraction on one parsed DOM.
///
/// Markdown is only converted when the page's features keep it: not when
/// `features.markdown` is off, and for a block-split page only when no block
/// comes out (the page is then indexed whole).
fn parse_html_page(
    parser: &HtmlParser,
    raw_page: &RawPage,
    features: &FeaturesConfig,
    schema_extractor: Option<&SchemaExtractor>,
    splitter: Option<&BlockSplitter>,
) -> Result<ParsedHtml, ScrapixError> {
    let options = HtmlParseOptions {
        convert_to_markdown: features.markdown_enabled() && splitter.is_none(),
        // A job's schema extractor replaces the parser's schema output.
        extract_schema: features.schema_enabled() && schema_extractor.is_none(),
    };
    let (mut document, (schema, microdata, custom, blocks)) =
        parser.parse_with_dom(raw_page, &options, |dom, document| {
            let schema = schema_extractor
                .filter(|_| features.schema_enabled())
                .map(|extractor| features::schema_from_dom(extractor, dom));
            // The parser only reads JSON-LD: the Microdata items are added
            // to its output below.
            let microdata = if options.extract_schema {
                features::microdata_from_dom(dom)
            } else {
                Vec::new()
            };
            let custom = if features.custom_selectors_enabled() {
                ContentWorker::custom_selectors_from_dom(dom, features)
            } else {
                None
            };
            // A page without content is skipped: no need to split it.
            let has_content = document.content.as_ref().is_some_and(|c| !c.is_empty());
            let blocks = splitter
                .filter(|_| has_content)
                .map(|s| s.split_from_dom(dom).map_err(|e| e.to_string()));
            (schema, microdata, custom, blocks)
        })?;
    ContentWorker::filter_document(&mut document, features);
    if let Some(schema) = schema {
        document.schema = schema;
    } else if !microdata.is_empty() {
        document.schema = scrapix_extractor::merge_microdata(document.schema.take(), microdata);
    }
    document.custom = custom;
    // A block-split page with no block is indexed whole, with its markdown.
    let has_blocks = matches!(&blocks, Some(Ok(extracted)) if extracted.count > 0);
    if splitter.is_some()
        && !has_blocks
        && features.markdown_enabled()
        && document.content.is_some()
    {
        document.markdown = Some(scrapix_parser::html_to_markdown_for_page(
            &raw_page.html,
            &raw_page.final_url,
            true,
        ));
    }
    Ok(ParsedHtml { document, blocks })
}

/// Run CPU-bound `work` on a blocking thread, at most `slots` at once. A
/// panic (or a runtime shutting down) is reported as an error.
async fn run_cpu_bound<T: Send + 'static>(
    slots: &Semaphore,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let _slot = slots.acquire().await.map_err(|e| e.to_string())?;
    let span = tracing::Span::current();
    tokio::task::spawn_blocking(move || {
        let _entered = span.enter();
        work()
    })
    .await
    .map_err(|e| e.to_string())
}

/// Jobs whose near-duplicate fingerprints a worker keeps at once; past
/// it, the least recently started job's are dropped.
const MAX_DEDUP_JOBS: usize = 64;

/// Near-duplicate detectors, one per job, so fingerprints never outlive
/// the crawl that recorded them. A finished or cancelled job's detector is
/// dropped the next time a job starts on this worker.
struct JobDedup {
    config: NearDuplicateConfig,
    jobs: parking_lot::Mutex<JobDetectors>,
}

/// `(job_id -> detector, job ids oldest first)`
type JobDetectors = (
    HashMap<String, Arc<NearDuplicateDetector>>,
    VecDeque<String>,
);

impl JobDedup {
    fn new(config: NearDuplicateConfig) -> Self {
        Self {
            config,
            jobs: parking_lot::Mutex::new((HashMap::new(), VecDeque::new())),
        }
    }

    fn for_job(&self, job_id: &str, finished: &CancelledJobs) -> Arc<NearDuplicateDetector> {
        let mut guard = self.jobs.lock();
        let (detectors, order) = &mut *guard;
        if let Some(detector) = detectors.get(job_id) {
            return detector.clone();
        }
        order.retain(|id| {
            let keep = !finished.contains(id);
            if !keep {
                detectors.remove(id);
            }
            keep
        });
        while order.len() >= MAX_DEDUP_JOBS {
            if let Some(oldest) = order.pop_front() {
                detectors.remove(&oldest);
            }
        }
        let detector = Arc::new(NearDuplicateDetector::new(self.config.clone()));
        detectors.insert(job_id.to_string(), detector.clone());
        order.push_back(job_id.to_string());
        detector
    }

    #[cfg(test)]
    fn jobs(&self) -> usize {
        self.jobs.lock().0.len()
    }
}

/// Schema extractor cache key: `(sorted only_types, convert_dates)`.
type SchemaKey = (Vec<String>, bool);

/// Bound on remembered `(job_id, message)` warnings before the set resets.
const MAX_REMEMBERED_WARNINGS: usize = 10_000;

/// The main content worker
struct ContentWorker {
    consumer: Arc<AnyConsumer>,
    producer: Arc<AnyProducer>,
    parser: Arc<HtmlParser>,
    /// Bounds the CPU-bound parse stage (run on blocking threads) to the
    /// number of cores; `CONCURRENCY` stays the bound on pages in flight.
    parse_slots: Arc<Semaphore>,
    /// `false` only with `SKIP_MEILISEARCH`. A Meilisearch that is
    /// unreachable at startup does not disable indexing: per-job storages
    /// connect lazily and retry, and nothing is acked until accepted.
    indexing_enabled: bool,
    /// Default Meilisearch URL (from env/args)
    default_meilisearch_url: String,
    /// Default Meilisearch API key (from env/args)
    default_meilisearch_key: String,
    /// Per-job buffered storages. A storage's index is configured (created,
    /// settings applied unless `keep_settings`) when it is first created.
    storage_cache: tokio::sync::Mutex<HashMap<StorageKey, CachedStorage>>,
    /// Records the pages Meilisearch accepted, for the crawlers' incremental
    /// crawls (`REDIS_URL`); `None` without Redis.
    accepted_pages: Option<Arc<AcceptedPages>>,
    /// Interval between periodic flushes (`FLUSH_INTERVAL_MS`).
    flush_interval: Duration,
    /// What each index should be configured with, for all the storages.
    configurations: Arc<IndexConfigurations>,
    /// See [`outage_timeout`].
    outage_timeout: Duration,
    /// Memory for the pages waiting for a Meilisearch.
    waiting_space: Arc<Space>,
    /// Disk space for them.
    spool_space: Arc<SpoolSpace>,
    /// Reads [`PAGES_WAITING`]. `None` = pages without room go back to the
    /// end of the raw topic (`scrapix all`, whose queue is in memory).
    waiting_consumer: Option<Arc<AnyConsumer>>,
    /// [`PAGES_WAITING`] could not be written: reported once.
    waiting_refused: AtomicBool,
    /// See [`WAITING_ROUND`].
    waiting_round: Duration,
    /// See [`WAITING_SEATS`].
    waiting_seats: Semaphore,
    /// Held by the page about to go around, see [`WAITING_BYTES_PER_SEC`].
    waiting_turn: tokio::sync::Mutex<()>,
    /// Standalone: the env AI provider (`None` without one, and always in
    /// hosted mode).
    ai_service: Option<Arc<AiService>>,
    /// Hosted: AI through each page's team gateway (`None` in standalone).
    hosted_ai: Option<HostedAi>,
    /// OCR for scanned PDF pages (opt-in per job via `features.ocr`);
    /// `None` with `OCR_BACKEND=off`.
    ocr: Option<Arc<OcrEngine>>,
    ai_config: AiConfig,
    ai_usage_rx: parking_lot::Mutex<Option<scrapix_ai::AiUsageReceiver>>,
    /// Near-duplicate detection (`ENABLE_DEDUP`), one detector per job.
    dedup_detector: Option<JobDedup>,
    block_splitter: Option<Arc<BlockSplitter>>,
    /// Splitter for jobs enabling `block_split` on a worker without
    /// `ENABLE_BLOCK_SPLIT`, built on first use.
    default_block_splitter: std::sync::OnceLock<Arc<BlockSplitter>>,
    /// Schema extractors for jobs with `schema.only_types` / `convert_dates`,
    /// keyed by those options.
    schema_extractors: parking_lot::Mutex<HashMap<SchemaKey, Arc<SchemaExtractor>>>,
    /// `(job_id, message)` pairs already reported as `JobWarning`.
    warned: parking_lot::Mutex<HashSet<(String, String)>>,
    indexed_tx: mpsc::UnboundedSender<IndexedNotice>,
    indexed_rx: parking_lot::Mutex<Option<mpsc::UnboundedReceiver<IndexedNotice>>>,
    /// Notices sent but not yet published/acked.
    pending_notices: Arc<AtomicU64>,
    /// See [`MAX_QUEUED_OUTCOMES`].
    outcome_slots: Arc<Semaphore>,
    metrics: Arc<WorkerMetrics>,
    /// Pages neither acked nor given up yet, wherever they wait.
    in_hand: Arc<PagesInHand>,
    /// See [`Self::activity`].
    held_samples: AtomicU64,
    shutdown: Arc<AtomicBool>,
    worker_id: String,
    concurrency: usize,
    publish_to_kafka: bool,
    publish_history: bool,
    /// Default batch size for per-job storages without `meilisearch.batch_size`
    default_batch_size: usize,
    /// Default feature config built from CLI args, used when message has no features
    default_features: FeaturesConfig,
    /// Jobs cancelled or finished (from `JOB_STATUS`): their pages are
    /// acked without indexing (spec R5).
    cancelled: Arc<CancelledJobs>,
    /// `JOB_STATUS` consumer feeding `cancelled` (per-worker group).
    control_consumer: Option<Arc<AnyConsumer>>,
}

impl ContentWorker {
    /// Create a new content worker (Kafka bus)
    async fn new(args: &Args) -> anyhow::Result<Self> {
        let worker_id = worker_id(args);
        info!(worker_id = %worker_id, "Initializing content worker");
        if args.worker_id.is_none() {
            warn!(
                worker_id = %worker_id,
                "WORKER_ID is not set: using a random id, so the job-control consumer group \
                 changes on every restart (controls published while down are missed and old \
                 groups leak). Set a stable WORKER_ID per worker instance."
            );
        }

        let kafka_consumer = ConsumerBuilder::new(&args.brokers, &args.group_id)
            .client_id(format!("scrapix-content-{}", worker_id))
            .auto_offset_reset("earliest")
            .drain_timeout(consumer_drain_timeout(shutdown_timeout_from_env()))
            .build()?;
        kafka_consumer.subscribe(&[topic_names::PAGES_RAW])?;
        info!(
            topic = topic_names::PAGES_RAW,
            "Subscribed to raw pages topic"
        );

        let kafka_producer = ProducerBuilder::new(&args.brokers)
            .client_id(format!("scrapix-content-{}-producer", worker_id))
            .compression("lz4")
            .build()?;

        // Job control: a per-worker group, so every worker sees every
        // cancel; `latest` so a new group does not replay the history.
        let control_group = control_group_id(&args.group_id, &worker_id);
        let control = ConsumerBuilder::new(&args.brokers, &control_group)
            .client_id(format!("scrapix-content-{}-control", worker_id))
            .auto_offset_reset("latest")
            .build()?;
        control.subscribe(&[topic_names::JOB_STATUS])?;
        info!(topic = topic_names::JOB_STATUS, group = %control_group, "Subscribed to job control topic");

        let waiting = ConsumerBuilder::new(&args.brokers, format!("{}-waiting", args.group_id))
            .client_id(format!("scrapix-content-{}-waiting", worker_id))
            .auto_offset_reset("earliest")
            .drain_timeout(consumer_drain_timeout(shutdown_timeout_from_env()))
            .build()?;
        waiting.subscribe(&[PAGES_WAITING])?;

        startup_check(args).await;
        let mut worker = Self::build(
            args,
            worker_id,
            Arc::new(kafka_consumer.into()),
            Arc::new(kafka_producer.into()),
            !args.skip_meilisearch,
        )?;
        worker.control_consumer = Some(Arc::new(control.into()));
        worker.waiting_consumer = Some(Arc::new(waiting.into()));
        worker.init_ocr().await;
        worker.init_accepted_pages().await;
        Ok(worker)
    }

    /// Create a content worker with pre-built message bus objects.
    ///
    /// Used by `scrapix all` to inject in-process channel producer/consumer instead of Kafka.
    /// The caller is responsible for subscribing the consumer to the appropriate topic before
    /// calling this function (and `control`, when given, to `JOB_STATUS`).
    async fn with_bus(
        args: &Args,
        consumer: Arc<AnyConsumer>,
        producer: Arc<AnyProducer>,
        control: Option<Arc<AnyConsumer>>,
    ) -> anyhow::Result<Self> {
        let worker_id = worker_id(args);
        info!(worker_id = %worker_id, "Initializing content worker (pre-built bus)");
        startup_check(args).await;
        let mut worker = Self::build(args, worker_id, consumer, producer, !args.skip_meilisearch)?;
        worker.control_consumer = control;
        worker.init_ocr().await;
        worker.init_accepted_pages().await;
        Ok(worker)
    }

    /// Build the OCR engine (`OCR_BACKEND`, see `scrapix_ocr::OcrEngine`).
    /// The vision backend reuses the AI client, so its calls are tracked as
    /// `AiUsage` events with feature `ocr`. Hosted: no env client, so the
    /// engine's own backend is local and vision OCR runs with each page's
    /// team client (see [`Self::ocr_ai`]).
    async fn init_ocr(&mut self) {
        let client = self.ai_service.as_ref().map(|s| s.client().clone());
        self.ocr = OcrEngine::from_env(client).await.map(Arc::new);
    }

    /// Connect to the crawlers' Redis (`REDIS_URL`, read from the
    /// environment like `FLUSH_INTERVAL_MS`).
    async fn init_accepted_pages(&mut self) {
        let Some(url) = std::env::var("REDIS_URL")
            .ok()
            .filter(|u| !u.trim().is_empty())
        else {
            info!("REDIS_URL is not set: incremental crawls fetch every page in full");
            return;
        };
        match RedisStorage::with_url(url.trim()).await {
            Ok(redis) => {
                self.accepted_pages = Some(Arc::new(AcceptedPages::redis(Arc::new(redis))));
            }
            Err(e) => {
                warn!(error = %e, "Failed to connect to Redis: incremental crawls fetch every page in full");
            }
        }
    }

    /// Shared construction once the bus exists. Fails on an invalid mode or
    /// Lab configuration (see [`hosted_lab`]).
    fn build(
        args: &Args,
        worker_id: String,
        consumer: Arc<AnyConsumer>,
        producer: Arc<AnyProducer>,
        indexing_enabled: bool,
    ) -> anyhow::Result<Self> {
        let lab = hosted_lab(args)?;
        // The parser can extract everything; each page's features decide
        // what is computed (see `parse_html_page`).
        let parser = HtmlParser::new(HtmlParserConfig {
            extract_content: true,
            convert_to_markdown: true,
            detect_language: true,
            extract_schema: true,
            extract_og_tags: true,
            min_content_length: args.min_content_length,
        });

        let default_features = FeaturesConfig::from_cli_args(
            args.extract_content,
            args.convert_markdown,
            args.extract_schema,
            args.enable_block_split,
            args.enable_summary,
            args.enable_extraction,
            args.extraction_prompt.clone(),
        );

        let ai_config = AiConfig {
            enable_summary: args.enable_summary,
            enable_extraction: args.enable_extraction,
            extraction_prompt: args.extraction_prompt.clone(),
            max_tokens: args.ai_max_tokens,
        };

        // Every AI client (env or hosted) reports its calls on one channel,
        // forwarded as `AiUsage` events.
        let (usage_tx, usage_rx) = mpsc::unbounded_channel();
        // Standalone: the AI service is built whenever an AI provider is
        // configured (AI_PROVIDER + its API key), so per-job `ai_summary` /
        // `ai_extraction` work without worker-level ENABLE_* flags (those
        // only set the default features for messages without features).
        // Hosted: never the env provider; each page's team gateway instead.
        let ai_service = if lab.is_some() {
            info!("Hosted mode: AI enrichment and vision OCR go through each account's team AI gateway");
            None
        } else {
            match AiClient::from_env() {
                Ok(client) => {
                    let service =
                        AiService::minimal(Arc::new(client.with_usage_sender(usage_tx.clone())))
                            .with_summarization()
                            .with_extraction();
                    info!("AI provider configured; AI enrichment available to jobs");
                    Some(Arc::new(service))
                }
                Err(e) => {
                    if args.enable_summary || args.enable_extraction {
                        warn!(error = %e, "Failed to create AI client, AI features disabled");
                    } else {
                        info!(reason = %e, "No AI provider configured; AI enrichment unavailable");
                    }
                    None
                }
            }
        };
        let hosted_ai = lab.map(|lab| HostedAi {
            lab,
            clients: HostedAiClients::new(Some(usage_tx.clone())),
        });
        let ai_usage_rx = (ai_service.is_some() || hosted_ai.is_some()).then_some(usage_rx);

        let dedup_detector = if args.enable_dedup {
            let config = NearDuplicateConfig {
                use_simhash: args.dedup_use_simhash,
                simhash_threshold: args.dedup_simhash_threshold,
                minhash_threshold: args.dedup_minhash_threshold,
                max_fingerprints: args.dedup_max_fingerprints,
                ..Default::default()
            };
            info!(
                use_simhash = args.dedup_use_simhash,
                simhash_threshold = args.dedup_simhash_threshold,
                minhash_threshold = args.dedup_minhash_threshold,
                max_fingerprints = args.dedup_max_fingerprints,
                "Near-duplicate detection enabled (scoped per job and index)"
            );
            Some(JobDedup::new(config))
        } else {
            None
        };

        let block_splitter = if args.enable_block_split {
            info!(
                min_level = args.block_split_min_level,
                max_level = args.block_split_max_level,
                min_content_length = args.block_split_min_length,
                "Block splitting enabled - will create multiple documents per page"
            );
            Some(Arc::new(BlockSplitter::new(BlockConfig {
                min_level: args.block_split_min_level,
                max_level: args.block_split_max_level,
                min_content_length: args.block_split_min_length,
                include_hierarchy: true,
                extract_anchors: true,
                ..Default::default()
            })))
        } else {
            None
        };

        let (indexed_tx, indexed_rx) = mpsc::unbounded_channel();
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());

        Ok(Self {
            consumer,
            producer,
            parser: Arc::new(parser),
            parse_slots: Arc::new(Semaphore::new(cores)),
            indexing_enabled,
            default_meilisearch_url: args.meilisearch_url.clone(),
            default_meilisearch_key: args.meilisearch_key.clone().unwrap_or_default(),
            storage_cache: tokio::sync::Mutex::new(HashMap::new()),
            accepted_pages: None,
            flush_interval: flush_interval_from_env(),
            configurations: Arc::default(),
            outage_timeout: outage_timeout(
                std::env::var("MEILISEARCH_OUTAGE_TIMEOUT_SECS")
                    .ok()
                    .as_deref(),
            ),
            waiting_space: Space::new(MAX_WAITING_BYTES, MIN_WAITING_BYTES),
            spool_space: Arc::new(if indexing_enabled {
                spool_space_from_env().checked()
            } else {
                spool_space_from_env()
            }),
            waiting_consumer: None,
            waiting_refused: AtomicBool::new(false),
            waiting_round: WAITING_ROUND,
            waiting_seats: Semaphore::new(WAITING_SEATS),
            waiting_turn: tokio::sync::Mutex::new(()),
            ai_service,
            hosted_ai,
            ocr: None,
            ai_config,
            ai_usage_rx: parking_lot::Mutex::new(ai_usage_rx),
            dedup_detector,
            block_splitter,
            default_block_splitter: std::sync::OnceLock::new(),
            schema_extractors: parking_lot::Mutex::new(HashMap::new()),
            warned: parking_lot::Mutex::new(HashSet::new()),
            indexed_tx,
            indexed_rx: parking_lot::Mutex::new(Some(indexed_rx)),
            pending_notices: Arc::new(AtomicU64::new(0)),
            outcome_slots: Arc::new(Semaphore::new(MAX_QUEUED_OUTCOMES)),
            metrics: Arc::new(WorkerMetrics::default()),
            in_hand: Arc::default(),
            held_samples: AtomicU64::new(0),
            shutdown: Arc::new(AtomicBool::new(false)),
            worker_id,
            concurrency: args.concurrency.max(1),
            publish_to_kafka: args.publish_to_kafka,
            publish_history: args.publish_history,
            default_batch_size: args.batch_size.max(1),
            default_features,
            cancelled: Arc::new(CancelledJobs::default()),
            control_consumer: None,
        })
    }

    /// The Meilisearch target for a message: `(url, key)` from the message
    /// (falling back to the worker defaults), the message's index, and the
    /// job's `primary_key` / `batch_size`.
    fn storage_key(&self, msg: &RawPageMessage) -> StorageKey {
        let msg_url = msg.meilisearch_url.as_deref().unwrap_or("");
        let (url, api_key) = if msg_url.is_empty() {
            (
                self.default_meilisearch_url.clone(),
                self.default_meilisearch_key.clone(),
            )
        } else {
            (
                msg_url.to_string(),
                msg.meilisearch_api_key.clone().unwrap_or_default(),
            )
        };
        let job = msg.job.as_ref();
        StorageKey {
            url,
            api_key,
            index_uid: msg.index_uid.clone(),
            primary_key: job
                .and_then(|j| j.primary_key.clone())
                .filter(|pk| !pk.is_empty())
                .unwrap_or_else(|| "uid".to_string()),
            batch_size: job
                .and_then(|j| j.batch_size)
                .map(|b| b as usize)
                .filter(|b| *b > 0)
                .unwrap_or(self.default_batch_size),
        }
    }

    /// Get (or create) the buffered storage for a message, without calling
    /// Meilisearch.
    ///
    /// `Ok(None)` = indexing disabled on this worker. `Err` = the job's
    /// Meilisearch target is unusable (never falls back to another
    /// Meilisearch, which could leak a tenant's documents).
    async fn storage_for(&self, msg: &RawPageMessage) -> Result<Option<Target>, String> {
        if !self.indexing_enabled {
            return Ok(None);
        }
        let key = self.storage_key(msg);
        // The map lock covers only the lookup and the (network-free)
        // client construction, never Meilisearch I/O.
        let mut cache = self.storage_cache.lock().await;
        let handle = match cache.get_mut(&key) {
            Some(cached) => {
                cached.last_used = Instant::now();
                (cached.storage.clone(), cached.waiting.clone())
            }
            None => {
                let mut builder = MeilisearchStorageBuilder::new(&key.url, &key.index_uid)
                    .primary_key(&key.primary_key)
                    .batch_size(key.batch_size)
                    .configurations(self.configurations.clone())
                    // A page waits for as long as an outage may last.
                    .backpressure_timeout(self.outage_timeout);
                if !key.api_key.is_empty() {
                    builder = builder.api_key(&key.api_key);
                }
                let storage = Arc::new(
                    builder
                        .connect()
                        .map_err(|e| format!("Invalid Meilisearch target: {e}"))?,
                );
                info!(
                    url = %key.url,
                    index = %key.index_uid,
                    primary_key = %key.primary_key,
                    batch_size = key.batch_size,
                    "Created per-job Meilisearch storage"
                );
                let waiting = Arc::new(WaitingPages::new(
                    self.waiting_space.clone(),
                    self.spool_space.clone(),
                ));
                cache.insert(
                    key.clone(),
                    CachedStorage {
                        storage: storage.clone(),
                        waiting: waiting.clone(),
                        last_used: Instant::now(),
                        flushing: Arc::new(AtomicBool::new(false)),
                        following: Arc::new(AtomicBool::new(false)),
                    },
                );
                (storage, waiting)
            }
        };
        Ok(Some(handle))
    }

    /// Flush all buffered storages, concurrently, and wait for them (acks
    /// follow Meilisearch acceptance). One slow or unreachable Meilisearch
    /// does not delay the others.
    async fn flush_all_storages(&self) {
        let storages: Vec<(String, Arc<MeilisearchStorage>)> = self
            .storage_cache
            .lock()
            .await
            .iter()
            .map(|(k, cached)| (k.index_uid.clone(), cached.storage.clone()))
            .collect();
        let mut flushes = JoinSet::new();
        for (index_uid, storage) in storages {
            flushes.spawn(async move { flush_storage(&index_uid, &storage).await });
        }
        while let Some(joined) = flushes.join_next().await {
            if let Err(e) = joined {
                error!(error = %e, "Meilisearch flush task failed");
            }
        }
    }

    /// One periodic flush tick: start a flush of every storage with
    /// buffered documents, unless its previous flush is still running, and
    /// drop the storages idle for `idle_after`. Also starts what is due for
    /// the documents already accepted. Does not wait for any of it, so the
    /// tick cadence holds whatever a Meilisearch does.
    async fn flush_tick(&self, idle_after: Duration) {
        let mut cache = self.storage_cache.lock().await;
        let now = Instant::now();
        // Storages are handed out under this lock, so a storage only the
        // cache references has no page buffering into it and no flush in
        // flight: with an empty buffer it holds nothing.
        cache.retain(|key, cached| {
            let idle = Arc::strong_count(&cached.storage) == 1
                && cached.storage.is_idle()
                && now.duration_since(cached.last_used) >= idle_after;
            if idle {
                info!(url = %key.url, index = %key.index_uid, "Dropped idle Meilisearch storage");
            }
            !idle
        });
        for (key, cached) in cache.iter() {
            if cached.storage.follow_up_due() && !cached.following.swap(true, Ordering::AcqRel) {
                let running = ClearOnDrop(cached.following.clone());
                let (index_uid, storage) = (key.index_uid.clone(), cached.storage.clone());
                let producer = self.producer.clone();
                let accepted_pages = self.accepted_pages.clone();
                tokio::spawn(async move {
                    let _running = running;
                    let FollowedUp { problems, clean } = storage.follow_up(&index_uid).await;
                    if let Some(pages) = accepted_pages {
                        for (key, page) in clean {
                            let pages = pages.clone();
                            // Redis is down: no use trying the others.
                            if !(AcceptedRecord { pages, key, page }).save().await {
                                break;
                            }
                        }
                    }
                    for JobProblem { job_id, message } in problems {
                        warn!(job_id = %job_id, warning = %message, "Job warning");
                        let event = CrawlEvent::JobWarning {
                            job_id: job_id.clone(),
                            message,
                            timestamp: now_ms(),
                        };
                        publish_with_retry(&producer, &job_id, &event).await;
                    }
                });
            }
            if cached.storage.pending_count() == 0 {
                continue;
            }
            if cached.flushing.swap(true, Ordering::AcqRel) {
                continue;
            }
            let running = ClearOnDrop(cached.flushing.clone());
            let (index_uid, storage) = (key.index_uid.clone(), cached.storage.clone());
            tokio::spawn(async move {
                let _running = running;
                if !flush_storage(&index_uid, &storage).await {
                    // Refused or unreachable: the periodic flush leaves this
                    // storage alone for a while instead of retrying on every
                    // tick (a full batch still flushes on its own).
                    tokio::time::sleep(FLUSH_RETRY_DELAY).await;
                }
            });
        }
    }

    /// Spawn the task that publishes the outcome event of finished pages
    /// (`DocumentIndexed` for accepted pages, `DocumentSkipped` /
    /// `DocumentFailed`) and then acks their messages. Call once.
    fn spawn_indexed_publisher(&self) -> Option<tokio::task::JoinHandle<()>> {
        let rx = self.indexed_rx.lock().take()?;
        let producer = self.producer.clone();
        Some(tokio::spawn(run_notice_publisher(
            rx,
            self.metrics.clone(),
            self.pending_notices.clone(),
            MAX_IN_FLIGHT_PUBLISHES,
            move |job_id: String, event: CrawlEvent| {
                let producer = producer.clone();
                async move { publish_with_retry(&producer, &job_id, &event).await }
            },
        )))
    }

    /// Spawn the task forwarding AI usage events as `AiUsage` crawl events
    /// (reaching ClickHouse through the events topic, R9). Call once.
    fn spawn_ai_usage_forwarder(&self) -> Option<tokio::task::JoinHandle<()>> {
        let mut rx = self.ai_usage_rx.lock().take()?;
        let producer = self.producer.clone();
        Some(tokio::spawn(async move {
            while let Some(usage) = rx.recv().await {
                let Some(event) = ai_usage_event(usage) else {
                    continue;
                };
                let job_id = match &event {
                    CrawlEvent::AiUsage { job_id, .. } => job_id.clone(),
                    _ => String::new(),
                };
                if !publish_with_retry(&producer, &job_id, &event).await {
                    error!(job_id = %job_id, "Dropped AiUsage event after retries (billing data)");
                }
            }
        }))
    }

    /// Wait (bounded) until `cond` holds.
    async fn wait_until(timeout: Duration, cond: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while !cond() {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        true
    }

    /// Flush every storage and wait (bounded) for the resulting
    /// `DocumentIndexed` publishes and acks to go through.
    async fn drain(&self) {
        let _ = Self::wait_until(Duration::from_secs(30), || {
            self.metrics.active_processors.load(Ordering::Acquire) == 0
        })
        .await;
        if tokio::time::timeout(SHUTDOWN_FLUSH_TIMEOUT, self.flush_all_storages())
            .await
            .is_err()
        {
            warn!("Timed out flushing to Meilisearch during drain; what is left is redelivered");
        }
        if !Self::wait_until(Duration::from_secs(10), || {
            self.pending_notices.load(Ordering::Acquire) == 0
        })
        .await
        {
            warn!("Timed out publishing DocumentIndexed events during drain");
        }
    }

    /// Run the content worker
    async fn run(self: &Arc<Self>) -> anyhow::Result<()> {
        info!(worker_id = %self.worker_id, concurrency = self.concurrency, "Starting content worker main loop");

        let metrics = self.metrics.clone();
        let shutdown = self.shutdown.clone();
        let metrics_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            while !shutdown.load(Ordering::Relaxed) {
                interval.tick().await;
                let snapshot = metrics.snapshot();
                info!(
                    processed = snapshot.pages_processed,
                    succeeded = snapshot.pages_succeeded,
                    failed = snapshot.pages_failed,
                    skipped = snapshot.pages_skipped,
                    duplicates = snapshot.pages_duplicate,
                    docs_created = snapshot.documents_created,
                    docs_indexed = snapshot.documents_indexed,
                    bytes_mb = snapshot.bytes_processed / (1024 * 1024),
                    active = snapshot.active_processors,
                    "Worker metrics"
                );
            }
        });

        let publisher_handle = self.spawn_indexed_publisher();
        let ai_usage_handle = self.spawn_ai_usage_forwarder();
        let control_handle = match self.control_consumer {
            Some(ref c) => Some(scrapix_queue::control::spawn_listener(
                c.clone(),
                self.cancelled.clone(),
                self.shutdown.clone(),
            )),
            None => {
                warn!("No job control consumer: cancelled jobs are not skipped");
                None
            }
        };

        // The consumer is stopped only after the final flush, so acks from
        // documents buffered at shutdown still reach its last commit.
        let consumer_stop = Arc::new(AtomicBool::new(false));
        let consumer_done = Arc::new(AtomicBool::new(false));

        // Periodic flush so documents are indexed (and acked) even when a
        // batch never fills up.
        let flush_handle = if self.indexing_enabled {
            let worker = self.clone();
            let done = consumer_stop.clone();
            Some(tokio::spawn(async move {
                let mut interval = tokio::time::interval(worker.flush_interval);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                while !done.load(Ordering::Relaxed) {
                    interval.tick().await;
                    worker.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
                }
            }))
        } else {
            None
        };

        let coordinator = {
            let worker = self.clone();
            let (stop, done) = (consumer_stop.clone(), consumer_done.clone());
            async move {
                while !worker.shutdown.load(Ordering::Relaxed) && !done.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                if !done.load(Ordering::Relaxed) {
                    info!("Shutdown requested: flushing buffered documents before stopping the consumer");
                    worker.drain().await;
                }
                stop.store(true, Ordering::Relaxed);
            }
        };

        let processing = {
            let worker = self.clone();
            let (stop, done) = (consumer_stop.clone(), consumer_done.clone());
            async move {
                let result = worker.clone().process_messages(stop).await;
                done.store(true, Ordering::Relaxed);
                // Ends the wait of the pages of the other topic too.
                worker.shutdown.store(true, Ordering::Relaxed);
                result
            }
        };

        let waiting = {
            let (worker, stop) = (self.clone(), consumer_stop.clone());
            async move {
                if let Err(e) = worker.process_waiting(stop).await {
                    error!(topic = PAGES_WAITING, error = %e, "Cannot read the waiting pages");
                }
            }
        };

        let (result, (), ()) = tokio::join!(processing, coordinator, waiting);

        // Cleanup
        self.shutdown.store(true, Ordering::Relaxed);
        consumer_stop.store(true, Ordering::Relaxed);
        metrics_handle.abort();
        if let Some(handle) = flush_handle {
            // Wait for any in-flight flush to complete instead of aborting
            let _ = handle.await;
        }
        // Final flush (the in-process bus has no commits; with Kafka any
        // ack that lands after the consumer's last commit is redelivered,
        // which is correct for at-least-once).
        self.drain().await;
        if let Some(handle) = publisher_handle {
            handle.abort();
        }
        if let Some(handle) = ai_usage_handle {
            handle.abort();
        }
        if let Some(handle) = control_handle {
            handle.abort();
        }
        self.producer.flush(Duration::from_secs(5));

        result
    }

    /// Process messages from the raw pages queue with `CONCURRENCY`
    /// in-flight pages, each finished by an explicit ack.
    async fn process_messages(self: Arc<Self>, stop: Arc<AtomicBool>) -> anyhow::Result<()> {
        let worker = self.clone();
        self.consumer
            .process_with_ack::<RawPageMessage, _, _>(
                move |msg, metadata, ack| {
                    let worker = worker.clone();
                    async move {
                        debug!(
                            url = %msg.url,
                            job_id = %msg.job_id,
                            partition = metadata.partition,
                            offset = metadata.offset,
                            "Received raw page for processing"
                        );
                        worker.handle_message(msg, ack).await;
                    }
                },
                self.concurrency,
                stop,
            )
            .await?;
        Ok(())
    }

    /// Process the pages of [`PAGES_WAITING`], each once its Meilisearch has
    /// room for it.
    async fn process_waiting(self: Arc<Self>, stop: Arc<AtomicBool>) -> anyhow::Result<()> {
        let Some(consumer) = self.waiting_consumer.clone() else {
            return Ok(());
        };
        consumer
            .process_with_ack::<RawPageMessage, _, _>(
                move |msg, metadata, ack| {
                    let worker = self.clone();
                    let sent_at = metadata.timestamp.unwrap_or_else(now_ms);
                    async move { worker.handle_page(msg, ack, Some(sent_at)).await }
                },
                WAITING_HANDLERS,
                stop,
            )
            .await?;
        Ok(())
    }

    /// Process one raw page and finish it with exactly one outcome event.
    async fn handle_message(&self, msg: RawPageMessage, ack: Ack) {
        self.handle_page(msg, ack, None).await;
    }

    /// [`handle_message`](Self::handle_message), also for a page read from
    /// [`PAGES_WAITING`], sent there at `waiting_since` (epoch millis).
    async fn handle_page(&self, msg: RawPageMessage, ack: Ack, waiting_since: Option<i64>) {
        let active = ActivePage::new(&self.metrics);
        let Some(taken) = self.take_in_hand(&msg, ack, waiting_since).await else {
            return;
        };
        let (ack, target, room) = match taken {
            (ack, Ok((target, room))) => (ack, target, room),
            (ack, Err(error)) => return self.fail_page(&msg, error, ack).await,
        };
        // Every LLM call made for the page (AI enrichment, OCR) is tallied
        // and reported on its `DocumentIndexed`.
        let tally = AiUsageTally::new();
        let outcome = catch_panic(AI_USAGE_TALLY.scope(tally.clone(), self.process_page(&msg)))
            .await
            .unwrap_or_else(|()| PageOutcome::Failed(PAGE_PANICKED.to_string()));
        let ai_usage = tally.totals();
        match outcome {
            PageOutcome::Skipped(reason) => {
                debug!(url = %msg.url, reason = %reason, "Page skipped");
                let event = CrawlEvent::DocumentSkipped {
                    job_id: msg.job_id.clone(),
                    url: msg.url.clone(),
                    url_message_id: msg.url_message_id.clone(),
                    reason,
                    timestamp: now_ms(),
                };
                self.finish(&msg, event, ack).await;
            }
            PageOutcome::Failed(error) => self.fail_page(&msg, error, ack).await,
            PageOutcome::Index {
                docs,
                document_id,
                ai_enriched,
                ocr_pages,
            } => {
                let page = IndexedPage {
                    document_id,
                    ai_enriched,
                    ocr_pages,
                    ai_usage,
                };
                let tracker = self.page_tracker(&msg, &docs, page, ack, target.as_ref());
                if catch_panic(self.index_page(&msg, docs, &tracker, active, target, room))
                    .await
                    .is_err()
                {
                    tracker.fail(PAGE_PANICKED);
                }
            }
        }
    }

    /// Report a page as failed, then ack it.
    async fn fail_page(&self, msg: &RawPageMessage, error: String, ack: Ack) {
        warn!(url = %msg.url, job_id = %msg.job_id, error = %error, "Failed to process page");
        self.metrics.record_failure();
        let event = CrawlEvent::DocumentFailed {
            job_id: msg.job_id.clone(),
            url: msg.url.clone(),
            url_message_id: msg.url_message_id.clone(),
            error,
            timestamp: now_ms(),
        };
        self.finish(msg, event, ack).await;
    }

    /// What the idle watchdog looks at: changes as pages are processed, and
    /// between any two calls while the worker holds pages, so that waiting
    /// for a Meilisearch is not being idle.
    fn activity(&self) -> u64 {
        if !self.in_hand.is_empty() || self.metrics.active_processors.load(Ordering::Relaxed) > 0 {
            self.held_samples.fetch_add(1, Ordering::Relaxed);
        }
        self.metrics
            .pages_processed
            .load(Ordering::Relaxed)
            .wrapping_add(self.held_samples.load(Ordering::Relaxed))
    }

    /// Take a page to process it: its ack, where it goes and its room there,
    /// or why it fails without being processed. While its destination has no
    /// room left, or another copy of the page is in hand, it waits on
    /// [`PAGES_WAITING`] instead, before anything is spent on it: a page of
    /// the raw topic goes there at once, a page already there is kept until
    /// there is room or its turn to go around comes. `None` = nothing is left
    /// to do for this message, or the worker stops (it is then left un-acked).
    async fn take_in_hand(
        &self,
        msg: &RawPageMessage,
        mut ack: Ack,
        waiting_since: Option<i64>,
    ) -> Option<(Ack, Result<(Option<Target>, Room), String>)> {
        let mut target = None;
        let started = Instant::now();
        let mut turn = std::pin::pin!(self.turn_to_go_around(msg, waiting_since));
        let mut may_go = false;
        loop {
            if self.shutdown.load(Ordering::Relaxed) {
                return None;
            }
            if self.cancelled.contains(&msg.job_id) {
                // R5: a cancelled/finished job is not indexed. (Documents
                // already buffered for it still flush with their batch.)
                debug!(url = %msg.url, job_id = %msg.job_id, "Skipping page of a cancelled job");
                ack.ack();
                return None;
            }
            if self.in_hand.is_finished(&msg.message_id) {
                ack.ack();
                return None;
            }
            if target.is_none() {
                target = match self.storage_for(msg).await {
                    Ok(found) => Some(found),
                    Err(error) => return Some((ack, Err(error))),
                };
            }
            if !self.in_hand.is_held(&msg.message_id) {
                let destination = target.as_ref().and_then(Option::as_ref);
                // A page of the raw topic gives memory a moment to free up.
                let patient = waiting_since.is_none() && started.elapsed() < HANDOFF_AFTER;
                match self.reserve_room(msg, destination, patient) {
                    Some(room) => {
                        ack = match self.in_hand.take(&msg.message_id, ack) {
                            Ok(ack) if matches!(room, Room::Gone) => {
                                return Some((ack, Err(NOT_RESPONDING.to_string())))
                            }
                            Ok(ack) => return Some((ack, Ok((target.flatten(), room)))),
                            Err(ack) => ack,
                        };
                    }
                    None if patient && destination.is_some_and(|(_, w)| !w.is_slow()) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    None => {}
                }
            }
            if may_go {
                if self.put_back(msg).await {
                    ack.ack();
                    return None;
                }
                tokio::time::sleep(RETRY_EVERY).await;
                continue;
            }
            tokio::select! {
                biased;
                () = &mut turn => may_go = true,
                () = tokio::time::sleep(RETRY_EVERY) => {}
            }
        }
    }

    /// Reserve room for a page before it is processed, about the size of what
    /// was downloaded: in memory, or on disk once its destination does not
    /// keep up. A `patient` page would rather wait for memory. `None` = there
    /// is none for now.
    fn reserve_room(
        &self,
        msg: &RawPageMessage,
        target: Option<&Target>,
        patient: bool,
    ) -> Option<Room> {
        let Some((storage, waiting)) = target else {
            return Some(Room::Unneeded);
        };
        let bytes = PAGE_OVERHEAD_BYTES + msg.html.len() as u64;
        // The pages on disk go first.
        let idle = waiting.spool.is_idle();
        if idle {
            if let Some(memory) = waiting.memory.reserve(bytes) {
                return Some(Room::Memory(memory));
            }
        }
        if is_gone(storage, self.outage_timeout) {
            return Some(Room::Gone);
        }
        if patient && idle && !waiting.is_slow() {
            return None;
        }
        waiting.slow.store(true, Ordering::Relaxed);
        let disk = waiting.spool.reserve(bytes.max(MIN_SPOOLED_BYTES))?;
        Some(Room::Disk(disk))
    }

    /// Returns once a page may be sent to the end of [`PAGES_WAITING`]: at
    /// once from the raw topic, slowly when it is already there.
    async fn turn_to_go_around(&self, msg: &RawPageMessage, waiting_since: Option<i64>) {
        let Some(since) = waiting_since else {
            return;
        };
        let waited = u64::try_from(now_ms().saturating_sub(since)).unwrap_or(0);
        let left = |round: Duration| round.saturating_sub(Duration::from_millis(waited));
        if !left(self.waiting_round).is_zero() {
            let seat = self.waiting_seats.try_acquire().ok();
            let round = if seat.is_some() {
                self.waiting_round
            } else {
                self.waiting_round / 10
            };
            tokio::time::sleep(left(round)).await;
        }
        let _turn = self.waiting_turn.lock().await;
        let secs = json_len(msg) as f64 / WAITING_BYTES_PER_SEC;
        tokio::time::sleep(Duration::from_secs_f64(secs)).await;
    }

    /// Send a page to the end of [`PAGES_WAITING`]. Without it, the page goes
    /// around on the raw topic. Returns whether it is on a topic: its first
    /// copy can then be acked.
    async fn put_back(&self, msg: &RawPageMessage) -> bool {
        if self.waiting_consumer.is_some() {
            match self.send_page(PAGES_WAITING, msg).await {
                Ok(()) => return true,
                Err(e) if !self.waiting_refused.swap(true, Ordering::Relaxed) => {
                    warn!(topic = PAGES_WAITING, error = %e, "Cannot write to the topic of the waiting pages (does it exist?): they go around on the raw pages topic");
                }
                Err(_) => {}
            }
        }
        tokio::time::sleep(RETRY_EVERY).await;
        match self.send_page(topic_names::PAGES_RAW, msg).await {
            Ok(()) => true,
            Err(e) => {
                warn!(url = %msg.url, error = %e, "Failed to put a page back on its topic");
                false
            }
        }
    }

    async fn send_page(&self, topic: &str, msg: &RawPageMessage) -> Result<(), String> {
        let send = self.producer.send(topic, Some(&msg.job_id), msg);
        match tokio::time::timeout(PUT_BACK_TIMEOUT, send).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("timed out".to_string()),
        }
    }

    /// The tracker of a page about to be indexed: it holds the page's ack
    /// and `DocumentIndexed` until its documents are settled.
    fn page_tracker(
        &self,
        msg: &RawPageMessage,
        docs: &[Document],
        page: IndexedPage,
        ack: Ack,
        target: Option<&Target>,
    ) -> Arc<PageTracker> {
        let IndexedPage {
            document_id,
            ai_enriched,
            ocr_pages,
            ai_usage,
        } = page;
        let mut accepted = self.accepted_record(msg, docs);
        let replaces = target.and_then(|(storage, _)| {
            let page_id = docs.first()?.parent_document_id.as_deref()?;
            storage.followed().page_started(page_id, &msg.job_id);
            let mut page = self.replacing(msg, docs)?;
            page.records
                .extend(accepted.take().map(|record| (record.key, record.page)));
            Some((storage.followed().clone(), page))
        });
        Arc::new(PageTracker {
            remaining: std::sync::atomic::AtomicUsize::new(docs.len()),
            error: parking_lot::Mutex::new(None),
            notice: parking_lot::Mutex::new(Some(IndexedNotice {
                job_id: msg.job_id.clone(),
                event: CrawlEvent::DocumentIndexed {
                    job_id: msg.job_id.clone(),
                    account_id: msg.account_id.clone(),
                    url: msg.url.clone(),
                    document_id,
                    timestamp: now_ms(),
                    url_message_id: msg.url_message_id.clone(),
                    ai_enriched,
                    ocr_pages,
                    ai_usage,
                    documents: docs.len() as u64,
                },
                metric: NoticeMetric::Indexed(docs.len() as u64),
                ack,
                slot: None,
                accepted,
            })),
            tx: self.indexed_tx.clone(),
            pending: self.pending_notices.clone(),
            job_id: msg.job_id.as_str().into(),
            replaces: parking_lot::Mutex::new(replaces),
        })
    }

    /// What tells the sections of earlier crawls that a page no longer has.
    /// Only for a page that was split: one indexed whole does not say that
    /// its sections are gone (its splitting may have failed).
    fn replacing(&self, msg: &RawPageMessage, docs: &[Document]) -> Option<IndexedPageDocuments> {
        if self.storage_key(msg).primary_key != "uid" || docs.len() > MAX_ACCEPTED_DOCUMENTS {
            return None;
        }
        let first = docs.first()?;
        Some(IndexedPageDocuments {
            page_id: first.parent_document_id.clone()?,
            document_ids: docs.iter().map(|doc| doc.uid.clone()).collect(),
            job_id: msg.job_id.clone(),
            crawl_scope: first._crawl_scope.clone()?,
            fetched_at: first.crawled_at,
            records: Vec::new(),
        })
    }

    /// What to record about a page once it is accepted: nothing without
    /// Redis, or for a page a crawler could not ask for conditionally.
    fn accepted_record(&self, msg: &RawPageMessage, docs: &[Document]) -> Option<AcceptedRecord> {
        let pages = self.accepted_pages.clone()?;
        if (msg.etag.is_none() && msg.last_modified.is_none())
            || docs.len() > MAX_ACCEPTED_DOCUMENTS
        {
            return None;
        }
        let primary_key = self.storage_key(msg).primary_key;
        let document_ids = docs
            .iter()
            .map(|doc| document_id(doc, &primary_key))
            .collect::<Option<Vec<_>>>()?;
        Some(AcceptedRecord {
            pages,
            key: page_key(
                msg.account_id.as_deref(),
                msg.meilisearch_url.as_deref(),
                &msg.index_uid,
                &msg.url,
            ),
            page: AcceptedPage {
                page_message_id: msg.message_id.clone(),
                document_ids,
            },
        })
    }

    /// Hand a terminal event to the publisher, which publishes it and then
    /// acks (a failed publish leaves the message un-acked for redelivery).
    /// The page handler does not wait for the delivery, only for a free
    /// slot when [`MAX_QUEUED_OUTCOMES`] events are already waiting.
    async fn finish(&self, msg: &RawPageMessage, event: CrawlEvent, ack: Ack) {
        let slot = self.outcome_slots.clone().acquire_owned().await.ok();
        self.pending_notices.fetch_add(1, Ordering::AcqRel);
        let notice = IndexedNotice {
            job_id: msg.job_id.clone(),
            event,
            metric: NoticeMetric::Counted,
            ack,
            slot,
            accepted: None,
        };
        if self.indexed_tx.send(notice).is_err() {
            self.pending_notices.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Hand a page's documents to Meilisearch; `DocumentIndexed` + ack
    /// happen once Meilisearch accepted all of them (`DocumentFailed` + ack
    /// if any was refused permanently or timed out on backpressure).
    async fn index_page(
        &self,
        msg: &RawPageMessage,
        docs: Vec<Document>,
        tracker: &Arc<PageTracker>,
        active: ActivePage,
        target: Option<Target>,
        room: Room,
    ) {
        // Publish documents to Kafka if enabled (a failure leaves the page
        // un-acked; redelivery re-publishes).
        if self.publish_to_kafka {
            // One awaited delivery per document: send them together.
            let mut sends = JoinSet::new();
            for doc in &docs {
                let doc_msg = DocumentMessage::new(doc.clone(), &msg.job_id, &msg.index_uid);
                let (producer, job_id) = (self.producer.clone(), msg.job_id.clone());
                sends.spawn(async move {
                    producer
                        .send(topic_names::DOCUMENTS, Some(&job_id), &doc_msg)
                        .await
                        .map_err(|e| e.to_string())
                });
            }
            let mut failure = None;
            while let Some(sent) = sends.join_next().await {
                match sent {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => failure = Some(e),
                    Err(e) => failure = Some(e.to_string()),
                }
            }
            if let Some(e) = failure {
                warn!(url = %msg.url, error = %e, "Failed to publish document to Kafka");
                return;
            }
        }

        self.publish_history(msg).await;

        let Some((storage, waiting)) = target else {
            // Indexing explicitly disabled (SKIP_MEILISEARCH): nothing was
            // indexed, so the page is reported as skipped.
            let skipped = CrawlEvent::DocumentSkipped {
                job_id: msg.job_id.clone(),
                url: msg.url.clone(),
                url_message_id: msg.url_message_id.clone(),
                reason: "indexing disabled".to_string(),
                timestamp: now_ms(),
            };
            if let Some(ack) = tracker.take_ack() {
                self.finish(msg, skipped, ack).await;
            }
            return;
        };

        // Before any wait: the order in which jobs ask for their settings is
        // the order of their pages here.
        storage.request_configuration(
            &msg.index_uid,
            &msg.job_id,
            &self.resolve_features(msg),
            msg.job.as_ref(),
        );
        let destination = Destination {
            index_uid: msg.index_uid.clone(),
            storage,
            waiting,
            metrics: self.metrics.clone(),
            cancelled: self.cancelled.clone(),
            shutdown: self.shutdown.clone(),
            outage_timeout: self.outage_timeout,
        };
        // As JSON from here on: the parsed page may take many times its size.
        let json = docs.iter().map(JsonDocument::new).collect();
        drop(docs);
        let docs: Vec<JsonDocument> = match json {
            Ok(docs) => docs,
            Err(e) => return tracker.fail(&e.to_string()),
        };
        let bytes = waiting_bytes(&docs);
        let waiting = destination.waiting.clone();
        let memory = match room {
            Room::Memory(mut memory) => {
                memory.resize(bytes);
                memory
            }
            Room::Disk(mut disk) => {
                disk.resize(bytes.max(MIN_SPOOLED_BYTES));
                let page = SpooledPage {
                    tracker: tracker.clone(),
                    job_id: msg.job_id.clone(),
                    bytes,
                };
                match destination.spool(&docs, page, disk).await {
                    Ok(()) => return,
                    Err(e) => {
                        warn!(error = %e, "Cannot write a waiting page to SPOOL_DIR: it stays in memory");
                        waiting.spool.close_for(DISK_RETRY_DELAY);
                        waiting.memory.count(bytes)
                    }
                }
            }
            Room::Unneeded | Room::Gone => waiting.memory.count(bytes),
        };
        let handed_off = waiting.is_slow();
        let tracker = tracker.clone();
        let task = tokio::spawn(async move {
            let _active = active;
            destination.buffer(docs, tracker, memory).await;
        });
        if !handed_off {
            // Dropping the handle on timeout leaves the task running.
            if tokio::time::timeout(HANDOFF_AFTER, task).await.is_err() {
                waiting.slow.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Publish crawl history for recrawl scheduling if enabled
    async fn publish_history(&self, msg: &RawPageMessage) {
        if !self.publish_history {
            return;
        }
        use sha2::{Digest, Sha256};

        let content_hash = {
            let mut hasher = Sha256::new();
            hasher.update(msg.html.as_bytes());
            hex::encode(hasher.finalize())
        };

        let mut history_msg = CrawlHistoryMessage::new(&msg.url, msg.status, &msg.job_id)
            .with_content_hash(&content_hash)
            .with_content_length(downloaded_bytes(msg))
            .with_content_changed(true); // Assume changed since we processed it
        if let Some(ref etag) = msg.etag {
            history_msg = history_msg.with_etag(etag);
        }
        if let Some(ref last_modified) = msg.last_modified {
            history_msg = history_msg.with_last_modified(last_modified);
        }

        if let Err(e) = self
            .producer
            .send(topic_names::CRAWL_HISTORY, Some(&msg.job_id), &history_msg)
            .await
        {
            debug!(error = %e, "Failed to publish crawl history");
        }
    }

    /// Publish `JobWarning{message}` at most once per job per worker.
    async fn warn_job_once(&self, job_id: &str, message: &str) {
        let key = (job_id.to_string(), message.to_string());
        {
            let mut warned = self.warned.lock();
            if warned.len() >= MAX_REMEMBERED_WARNINGS {
                warned.clear();
            }
            if !warned.insert(key.clone()) {
                return;
            }
        }
        warn!(job_id = %job_id, warning = %message, "Job warning");
        let event = CrawlEvent::JobWarning {
            job_id: job_id.to_string(),
            message: message.to_string(),
            timestamp: now_ms(),
        };
        if let Err(e) = self
            .producer
            .send(topic_names::EVENTS, Some(job_id), &event)
            .await
        {
            // Best effort; forget it so a later page retries the warning.
            debug!(error = %e, "Failed to publish JobWarning");
            self.warned.lock().remove(&key);
        }
    }

    /// Process a single raw page into an outcome.
    async fn process_page(&self, msg: &RawPageMessage) -> PageOutcome {
        #[cfg(test)]
        tests::panic_if_asked(&msg.url, "panic-processing");
        // Defense in depth (R1): current crawlers only forward 2xx pages.
        if !(200..300).contains(&msg.status) {
            self.metrics.record_skipped();
            return PageOutcome::Skipped("non-2xx status".to_string());
        }

        let index_only = msg
            .job
            .as_ref()
            .map(|j| j.index_only.as_slice())
            .unwrap_or_default();
        if !features::index_only_allows(index_only, indexed_url(msg)) {
            self.metrics.record_skipped();
            return PageOutcome::Skipped("index_only".to_string());
        }

        // Route by content type: binary documents (PDF, office formats,
        // generic downloads — base64 bodies) and markdown each get their own
        // path, other non-HTML is skipped.
        if let Some(ref content_type) = msg.content_type {
            if content_types::is_binary_document(content_type) {
                return self.process_document_page(msg, content_type).await;
            }
            if content_type.contains("text/markdown") {
                return self.process_markdown_page(msg).await;
            }
            if !content_type.contains("text/html") && !content_type.contains("application/xhtml") {
                self.metrics.record_skipped();
                return PageOutcome::Skipped(format!("unsupported content type {content_type}"));
            }
        }

        let start = Instant::now();
        let page_size = downloaded_bytes(msg);

        let raw_page = RawPage {
            url: msg.url.clone(),
            final_url: msg.final_url.clone(),
            status: msg.status,
            headers: HashMap::new(),
            html: msg.html.clone(),
            content_type: msg.content_type.clone(),
            js_rendered: msg.js_rendered,
            fetched_at: chrono::DateTime::from_timestamp_millis(msg.fetched_at)
                .unwrap_or_else(chrono::Utc::now),
            fetch_duration_ms: msg.fetch_duration_ms,
        };

        // Parsing (DOM, readability, markdown, language, schema, selectors,
        // blocks) is CPU-bound: it runs on a blocking thread, on one DOM.
        let features = features::page_features(&self.resolve_features(msg), indexed_url(msg));
        let schema_extractor = if features.schema_enabled() {
            self.schema_extractor_for(&features)
        } else {
            None
        };
        let splitter = features
            .block_split_enabled()
            .then(|| self.block_splitter());
        let parsed = {
            let parser = self.parser.clone();
            let features = features.clone();
            run_cpu_bound(&self.parse_slots, move || {
                parse_html_page(
                    &parser,
                    &raw_page,
                    &features,
                    schema_extractor.as_deref(),
                    splitter.as_deref(),
                )
            })
            .await
        };
        let ParsedHtml {
            mut document,
            blocks,
        } = match parsed {
            Ok(Ok(parsed)) => parsed,
            Ok(Err(e)) => return PageOutcome::Failed(format!("Parse error: {}", e)),
            Err(e) => return PageOutcome::Failed(format!("Parse task failed: {}", e)),
        };
        self.stamp(&mut document, msg);

        let content_len = document.content.as_ref().map(|c| c.len()).unwrap_or(0);
        if content_len == 0 {
            self.metrics.record_skipped();
            return PageOutcome::Skipped("no content".to_string());
        }

        if let Some(reason) = self.near_duplicate(&document, msg) {
            return PageOutcome::Skipped(reason);
        }

        info!(
            url = %msg.url,
            title = ?document.title,
            content_len = content_len,
            language = ?document.language,
            duration_ms = start.elapsed().as_millis(),
            "Page parsed successfully"
        );

        if features.block_split_enabled() {
            if ai_requested(&features) {
                self.warn_job_once(&msg.job_id, WARN_AI_BLOCK_SPLIT).await;
            }
            match blocks {
                Some(Ok(extracted)) if extracted.count > 0 => {
                    info!(url = %msg.url, block_count = extracted.count, "Split page into content blocks");
                    self.metrics
                        .record_success(page_size, extracted.count as u64);
                    let page_uid = document.uid.clone();
                    let docs = Self::block_documents(document, &extracted.blocks);
                    let document_id = format!("{page_uid}-blocks");
                    return PageOutcome::Index {
                        docs,
                        document_id,
                        ai_enriched: false,
                        ocr_pages: 0,
                    };
                }
                Some(Ok(_)) | None => {
                    debug!(url = %msg.url, "No blocks extracted, indexing full document");
                }
                Some(Err(e)) => {
                    warn!(url = %msg.url, error = %e, "Block splitting failed, indexing full document");
                }
            }
            self.metrics.record_success(page_size, 1);
            return single(document, false);
        }

        let (document, ai_enriched) = self.enrich_with_ai(document, &features, msg).await;
        self.metrics.record_success(page_size, 1);
        single(document, ai_enriched)
    }

    /// Process a page that was returned as server-provided markdown (e.g. Cloudflare "Markdown for Agents")
    async fn process_markdown_page(&self, msg: &RawPageMessage) -> PageOutcome {
        let page_size = downloaded_bytes(msg);
        let parsed = {
            let (url, markdown) = (msg.final_url.clone(), msg.html.clone());
            run_cpu_bound(&self.parse_slots, move || {
                scrapix_parser::parse_markdown_page(&url, &markdown)
            })
            .await
        };
        let mut document = match parsed {
            Ok(Ok(doc)) => doc,
            Ok(Err(e)) => return PageOutcome::Failed(format!("Markdown parse error: {}", e)),
            Err(e) => return PageOutcome::Failed(format!("Parse task failed: {}", e)),
        };

        let content_len = document.content.as_ref().map(|c| c.len()).unwrap_or(0);
        if content_len == 0 {
            self.metrics.record_skipped();
            return PageOutcome::Skipped("no content".to_string());
        }
        if let Some(reason) = self.near_duplicate(&document, msg) {
            return PageOutcome::Skipped(reason);
        }

        let features = features::page_features(&self.resolve_features(msg), indexed_url(msg));
        self.stamp(&mut document, msg);
        Self::filter_document(&mut document, &features);

        info!(
            url = %msg.url,
            title = ?document.title,
            content_len = content_len,
            "Markdown page parsed successfully (server-provided)"
        );

        // No block splitting for server-provided markdown
        let (document, ai_enriched) = self.enrich_with_ai(document, &features, msg).await;
        self.metrics.record_success(page_size, 1);
        single(document, ai_enriched)
    }

    /// Process a binary document: PDF (pdf-inspector) or an office/other
    /// format (anydoc), with opt-in OCR of scanned PDF pages.
    ///
    /// The upstream fetcher base64-encodes document bytes into `msg.html`
    /// so they survive the JSON Kafka payload. The format is decided from
    /// the `Content-Type` header, then the bytes (never the URL extension),
    /// and must be enabled by the job (`features.pdf` / `features.documents`).
    /// A scanned document that is not OCR'd is still indexed, flagged with
    /// `metadata.needs_ocr`, so operators see it instead of a silent blank.
    async fn process_document_page(&self, msg: &RawPageMessage, content_type: &str) -> PageOutcome {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};

        let bytes = match BASE64.decode(msg.html.as_bytes()) {
            Ok(b) => b,
            Err(e) => {
                return PageOutcome::Failed(format!(
                    "Failed to base64-decode document payload: {}",
                    e
                ))
            }
        };
        let bytes_len = bytes.len();

        let job_features = self.resolve_features(msg);
        let Some(kind) = scrapix_parser::detect_kind(Some(content_type), &bytes) else {
            self.metrics.record_skipped();
            return PageOutcome::Skipped(format!("unrecognized document ({content_type})"));
        };
        if !kind.allowed_by(&job_features) {
            self.metrics.record_skipped();
            return PageOutcome::Skipped(format!("{} documents not enabled", kind.as_str()));
        }

        // Parsing is CPU-bound (a large PDF can take a while): keep it off
        // the async runtime.
        let opts = ParseOptions {
            max_pages: job_features.pdf_max_pages(),
        };
        let parse_bytes = bytes.clone();
        let parsed = tokio::task::spawn_blocking(move || {
            scrapix_parser::document::default_dispatch().parse(&parse_bytes, kind, &opts)
        })
        .await;
        let mut parsed = match parsed {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return PageOutcome::Failed(format!("Document parse error: {}", e)),
            Err(e) => return PageOutcome::Failed(format!("Document parse task failed: {}", e)),
        };

        let ocr_mode = job_features.ocr_mode();
        let mut ocr_report = None;
        if !ocr_mode.is_off() {
            match self.ocr.as_ref() {
                Some(engine) => {
                    let max_pages = job_features.ocr_max_pages();
                    let has_pages = !engine.plan(&parsed, ocr_mode, max_pages).is_empty();
                    let report = match self.ocr_ai(msg, engine, has_pages).await {
                        Ok(ai) => {
                            let request = OcrRequest {
                                mode: ocr_mode,
                                max_pages,
                                account_id: msg.account_id.clone(),
                                usage_context: Some(AiUsageContext {
                                    job_id: msg.job_id.clone(),
                                    account_id: msg.account_id.clone(),
                                    feature: "ocr".to_string(),
                                    url: msg.url.clone(),
                                }),
                                client: ai.as_ref().map(|ai| ai.service.client().clone()),
                                model: ai.and_then(|ai| ai.vision_model),
                            };
                            engine.apply(&bytes, &mut parsed, &request).await
                        }
                        Err(warning) => OcrReport::skipped(&parsed, ocr_mode, warning),
                    };
                    if let Some(ref warning) = report.warning {
                        self.warn_job_once(&msg.job_id, warning).await;
                    }
                    ocr_report = Some(report);
                }
                None => self.warn_job_once(&msg.job_id, WARN_OCR_UNAVAILABLE).await,
            }
        }

        let fallback_title = scrapix_parser::pdf::title_from_url(&msg.final_url);
        let mut document = match scrapix_parser::build_document(
            &msg.final_url,
            bytes_len,
            &parsed,
            fallback_title,
        ) {
            Ok(doc) => doc,
            Err(e) => return PageOutcome::Failed(format!("Document build error: {}", e)),
        };
        if let (Some(report), Some(meta)) = (ocr_report.as_ref(), document.metadata.as_mut()) {
            if report.pages_processed > 0 {
                meta.insert("ocr_pages".to_string(), report.pages_processed.to_string());
                if let Some(ref backend) = report.backend {
                    meta.insert("ocr_backend".to_string(), backend.clone());
                }
            }
        }

        let features = features::page_features(&job_features, indexed_url(msg));
        self.stamp(&mut document, msg);
        let descriptor = document.metadata.clone();
        Self::filter_document(&mut document, &features);
        // The document descriptor (format, pages, OCR flags) describes the
        // document itself rather than extracted meta tags: it is kept even
        // without `features.metadata`, so a scanned document is always
        // visibly flagged instead of indexed as a silent blank.
        if document.metadata.is_none() {
            document.metadata = descriptor.map(|mut m| {
                m.retain(|k, _| DOCUMENT_DESCRIPTOR_KEYS.contains(&k.as_str()));
                m
            });
        }

        if let Some(reason) = self.near_duplicate(&document, msg) {
            return PageOutcome::Skipped(reason);
        }

        info!(
            url = %msg.url,
            format = kind.as_str(),
            title = ?document.title,
            bytes = bytes_len,
            pages = ?parsed.page_count,
            needs_ocr = parsed.needs_ocr(),
            ocr_pages = ocr_report.as_ref().map_or(0, |r| r.pages_processed),
            "Document parsed successfully"
        );

        // Documents have no HTML heading tree: no block splitting.
        let (document, ai_enriched) = self.enrich_with_ai(document, &features, msg).await;
        self.metrics.record_success(bytes_len as u64, 1);
        PageOutcome::Index {
            document_id: document.uid.clone(),
            docs: vec![document],
            ai_enriched,
            ocr_pages: ocr_report.map_or(0, |r| r.billable_pages()),
        }
    }

    /// Stamp job id and crawl scope (Replace strategy stale cleanup), the
    /// time of the fetch (pages may be processed in another order) and the
    /// source (multi-tenant indexing; falls back to the domain).
    fn stamp(&self, document: &mut Document, msg: &RawPageMessage) {
        if let Some(fetched_at) = chrono::DateTime::from_timestamp_millis(msg.fetched_at) {
            document.crawled_at = fetched_at;
        }
        document._crawl_job_id = Some(msg.job_id.clone());
        document._crawl_scope = msg.job.as_ref().and_then(|j| j.crawl_scope.clone());
        document.source = Some(
            msg.source
                .clone()
                .unwrap_or_else(|| document.domain.clone()),
        );
    }

    /// Near-duplicate check, scoped to the page's job and Meilisearch
    /// index (R9): a page is never skipped as a copy of a page an earlier
    /// crawl saw (the original may be gone, e.g. moved to the new URL).
    /// Returns the skip reason for a duplicate.
    fn near_duplicate(&self, document: &Document, msg: &RawPageMessage) -> Option<String> {
        let detector = self
            .dedup_detector
            .as_ref()?
            .for_job(&msg.job_id, &self.cancelled);
        let content = document
            .content
            .as_ref()
            .or(document.markdown.as_ref())
            .map(|s| s.as_str())
            .unwrap_or("");
        let key = self.storage_key(msg);
        let namespace = format!("{}|{}", key.url, key.index_uid);
        let duplicate_of = detector.check_and_insert(&namespace, &msg.url, content)?;
        self.metrics.record_duplicate();
        Some(format!("Near-duplicate of {}", duplicate_of))
    }

    /// The block splitter: the worker's (`ENABLE_BLOCK_SPLIT` and its
    /// levels), else the default one for jobs enabling `block_split`.
    fn block_splitter(&self) -> Arc<BlockSplitter> {
        match self.block_splitter.as_ref() {
            Some(splitter) => splitter.clone(),
            None => self
                .default_block_splitter
                .get_or_init(|| {
                    Arc::new(BlockSplitter::new(BlockConfig {
                        include_hierarchy: true,
                        extract_anchors: true,
                        ..Default::default()
                    }))
                })
                .clone(),
        }
    }

    /// The job's schema extractor, when it sets `only_types` / `convert_dates`.
    fn schema_extractor_for(&self, features: &FeaturesConfig) -> Option<Arc<SchemaExtractor>> {
        let key = features::schema_key(features)?;
        let mut cache = self.schema_extractors.lock();
        Some(
            cache
                .entry(key)
                .or_insert_with_key(|k| Arc::new(features::schema_extractor(k)))
                .clone(),
        )
    }

    /// The documents of a page's blocks. Each carries what was extracted
    /// from the whole page, unless the copies would take too much memory:
    /// then the first block alone does.
    fn block_documents(mut page: Document, blocks: &[ContentBlock]) -> Vec<Document> {
        let extracted = json_len(&(&page.schema, &page.custom, &page.metadata));
        let shared = extracted.saturating_mul(blocks.len()) <= MAX_BLOCK_COPIES_BYTES;
        let mut used_ids = HashSet::new();
        let mut docs = Vec::with_capacity(blocks.len());
        for block in blocks {
            docs.push(Self::create_block_document(&page, block, &mut used_ids));
            if !shared {
                (page.schema, page.custom, page.metadata) = (None, None, None);
            }
        }
        docs
    }

    /// Create a document from a content block. `used_ids` holds the id
    /// keys of the page's blocks so far: a block whose heading id repeats
    /// one (duplicate `id` attributes) gets a distinct uid instead of
    /// overwriting the earlier block.
    fn create_block_document(
        parent_doc: &Document,
        block: &ContentBlock,
        used_ids: &mut HashSet<String>,
    ) -> Document {
        // Build URL with anchor if available (an empty `id` is no anchor)
        let anchor = block
            .anchor
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty());
        let block_url = match anchor {
            Some(anchor) => format!("{}#{}", parent_doc.url, anchor),
            None => format!("{}#block-{}", parent_doc.url, block.index),
        };
        // The first block with a given URL keeps the uid it always had.
        let mut id_key = block_url.clone();
        let mut n = block.index;
        while !used_ids.insert(id_key.clone()) {
            id_key = format!("{block_url}~{n}");
            n += 1;
        }

        // Build title from heading hierarchy
        let heading = block.heading.as_deref().filter(|h| !h.is_empty());
        let block_title = if let Some(heading) = heading {
            match &parent_doc.title {
                Some(page_title) => Some(format!("{} - {}", page_title, heading)),
                None => Some(heading.to_string()),
            }
        } else {
            parent_doc.title.clone()
        };

        // Build URL tags from heading hierarchy
        let urls_tags: Vec<String> = [&block.h1, &block.h2, &block.h3, &block.h4]
            .into_iter()
            .flatten()
            .cloned()
            .collect();

        Document {
            uid: Document::uid_from_url(&id_key),
            url: parent_doc.url.clone(),
            block_url: Some(block_url),
            domain: parent_doc.domain.clone(),
            source: parent_doc.source.clone(),
            title: block_title,
            urls_tags: if urls_tags.is_empty() {
                parent_doc.urls_tags.clone()
            } else {
                Some(urls_tags)
            },
            content: Some(block.content.clone()),
            markdown: block.markdown.clone(),
            metadata: parent_doc.metadata.clone(),
            language: parent_doc.language.clone(),
            crawled_at: parent_doc.crawled_at,
            // Block-specific fields
            parent_document_id: Some(parent_doc.uid.clone()),
            page_block: Some(block.index),
            h1: block.h1.clone(),
            h2: block.h2.clone(),
            h3: block.h3.clone(),
            h4: block.h4.clone(),
            h5: block.h5.clone(),
            h6: block.h6.clone(),
            anchor: anchor.map(str::to_string),
            // Page-level extractions apply to every block of the page
            schema: parent_doc.schema.clone(),
            custom: parent_doc.custom.clone(),
            // Not computed for blocks (AI enrichment is skipped)
            ai_summary: None,
            ai_extraction: None,
            _crawl_job_id: parent_doc._crawl_job_id.clone(),
            _crawl_scope: parent_doc._crawl_scope.clone(),
        }
    }

    /// The AI service for a page. Standalone: the env provider. Hosted: the
    /// page account's team gateway, with the key the Lab serves (cached by
    /// the client; served stale while the Lab is down); `rejected_key_id` is
    /// the key Lumen just refused, so the Lab replaces it.
    async fn resolve_ai(
        &self,
        msg: &RawPageMessage,
        rejected_key_id: Option<&str>,
    ) -> Result<PageAi, NoAi> {
        let Some(hosted) = self.hosted_ai.as_ref() else {
            let service = self.ai_service.clone().ok_or(NoAi::NoProvider)?;
            if page_account(msg).is_some() {
                return Err(NoAi::HostedPage);
            }
            return Ok(PageAi {
                service,
                vision_model: None,
                key_id: None,
            });
        };
        let Some(project_id) = page_account(msg) else {
            return Err(NoAi::NoAccount);
        };
        let target = match hosted.lab.ai(project_id, rejected_key_id).await {
            Ok(Some(target)) => target,
            Ok(None) => return Err(NoAi::NoTeamAi),
            Err(e) => {
                log_lab_error(&e, "AI lookup");
                return Err(NoAi::Unavailable);
            }
        };
        let service = hosted.clients.get_or_build(&target).map_err(|e| {
            error!(error = %e, key_id = %target.key_id, "cannot build the Lumen AI client");
            NoAi::Unavailable
        })?;
        Ok(PageAi {
            service,
            vision_model: Some(target.vision_model),
            key_id: Some(target.key_id),
        })
    }

    /// Report why a page is enriched without AI: a `JobWarning` (once per
    /// job) when the job can act on it, a log line otherwise.
    async fn report_no_ai(&self, msg: &RawPageMessage, why: &NoAi) {
        match why {
            NoAi::NoProvider => self.warn_job_once(&msg.job_id, WARN_AI_NO_PROVIDER).await,
            NoAi::HostedPage => {
                error!(
                    job_id = %msg.job_id,
                    url = %msg.url,
                    "AI enrichment skipped: the page belongs to a hosted account but this content \
                     worker runs standalone; set SCRAPIX_MODE=hosted and the API's LAB_* on it"
                );
                self.warn_job_once(&msg.job_id, WARN_AI_UNAVAILABLE).await;
            }
            NoAi::NoAccount => warn!(
                job_id = %msg.job_id,
                url = %msg.url,
                "AI enrichment skipped: the page has no project (hosted AI needs the project's key)"
            ),
            NoAi::NoTeamAi => self.warn_job_once(&msg.job_id, WARN_AI_NO_TEAM_AI).await,
            NoAi::Unavailable => {
                warn!(
                    job_id = %msg.job_id,
                    url = %msg.url,
                    "AI enrichment skipped for this page: AI configuration unavailable"
                );
                self.warn_job_once(&msg.job_id, WARN_AI_UNAVAILABLE).await;
            }
        }
    }

    /// Run an AI call for a page with `ai`. Hosted: a key Lumen refuses
    /// (`LM-4004`) is replaced once through the Lab and the call retried.
    async fn call_ai<T, F, Fut>(
        &self,
        msg: &RawPageMessage,
        ai: PageAi,
        call: F,
    ) -> Result<T, ScrapixError>
    where
        F: Fn(Arc<AiService>) -> Fut,
        Fut: Future<Output = Result<T, ScrapixError>>,
    {
        let key_id = ai.key_id.clone();
        scrapix_lab::retry_on_key_refused(
            ai,
            key_id,
            |ai: PageAi| call(ai.service),
            |rejected| async move {
                match self.resolve_ai(msg, Some(&rejected)).await {
                    Ok(next) => Some(next),
                    Err(why) => {
                        warn!(key_id = %rejected, reason = why.reason(), "no replacement for a refused AI key");
                        None
                    }
                }
            },
        )
        .await
    }

    /// Log a failed AI call (`what`: "generate AI summary", "run AI
    /// extraction"). A refusal by the AI gateway (budget exceeded, unknown
    /// model, ...) also becomes a `JobWarning`: Scrapix's insufficient-credits
    /// message for a used-up budget, the gateway's message otherwise. The
    /// page is indexed without that enrichment, the job goes on.
    async fn report_ai_error(&self, msg: &RawPageMessage, what: &str, err: &ScrapixError) {
        match err {
            ScrapixError::AiGateway { code, message } => {
                warn!(url = %msg.url, code = %code, message = %message, "AI gateway refused to {what}");
                let warning = if code == gateway_codes::BUDGET_EXCEEDED {
                    format!("AI enrichment skipped: {AI_BUDGET_EXCEEDED_MESSAGE}")
                } else {
                    format!("AI enrichment skipped by the AI gateway ({code}): {message}")
                };
                self.warn_job_once(&msg.job_id, &warning).await;
            }
            e => warn!(url = %msg.url, error = %e, "Failed to {what}"),
        }
    }

    /// Hosted: vision OCR runs on the page account's team gateway (its client
    /// and the Lab's vision model), never the worker's env client. Without
    /// team AI (no project, none for the project, Lab unreachable) an engine
    /// whose own backend is an AI provider skips OCR with the returned
    /// warning, and a local engine (Tesseract) runs as configured.
    /// Standalone: a page carrying an account comes from a hosted engine
    /// (misconfigured worker), so an AI backend skips OCR rather than spend
    /// the env key on a tenant.
    /// `Ok(None)`: the engine runs as configured (standalone, a local-only
    /// engine, or no page to recognize).
    async fn ocr_ai(
        &self,
        msg: &RawPageMessage,
        engine: &OcrEngine,
        has_pages: bool,
    ) -> Result<Option<PageAi>, String> {
        if self.hosted_ai.is_none() {
            if has_pages && engine.uses_ai() && page_account(msg).is_some() {
                error!(
                    job_id = %msg.job_id,
                    url = %msg.url,
                    "Vision OCR skipped: {}; set SCRAPIX_MODE=hosted on this worker",
                    NoAi::HostedPage.reason()
                );
                return Err(format!("OCR skipped: {}", NoAi::Unavailable.reason()));
            }
            return Ok(None);
        }
        if !has_pages || !engine.accepts_request_client() {
            return Ok(None);
        }
        let why = match self.resolve_ai(msg, None).await {
            Ok(ai) => return Ok(Some(ai)),
            Err(why) => why,
        };
        warn!(
            job_id = %msg.job_id,
            url = %msg.url,
            reason = why.reason(),
            "Vision OCR skipped: no AI gateway for this page"
        );
        if engine.uses_ai() {
            Err(format!("OCR skipped: {}", why.reason()))
        } else {
            Ok(None)
        }
    }

    /// Enrich document with AI-generated content (summary, extraction).
    /// Returns whether any enrichment was actually produced.
    async fn enrich_with_ai(
        &self,
        mut document: Document,
        features: &FeaturesConfig,
        msg: &RawPageMessage,
    ) -> (Document, bool) {
        if !ai_requested(features) {
            return (document, false);
        }
        let ai = match self.resolve_ai(msg, None).await {
            Ok(ai) => ai,
            Err(why) => {
                self.report_no_ai(msg, &why).await;
                return (document, false);
            }
        };

        // Get content to process - prefer markdown, fallback to content
        let content = document
            .markdown
            .as_ref()
            .or(document.content.as_ref())
            .cloned()
            .unwrap_or_default();
        if content.is_empty() {
            return (document, false);
        }

        // Truncate content if too long (keep first ~6000 tokens worth),
        // on a valid UTF-8 char boundary.
        let content_for_ai = if content.len() > 24000 {
            let mut end = 24000;
            while end > 0 && !content.is_char_boundary(end) {
                end -= 1;
            }
            content[..end].to_string()
        } else {
            content
        };
        let content_for_ai = content_for_ai.as_str();

        let context = |feature: &str| AiUsageContext {
            job_id: msg.job_id.clone(),
            account_id: msg.account_id.clone(),
            feature: feature.to_string(),
            url: msg.url.clone(),
        };

        // Independent calls run concurrently; each carries its own usage
        // attribution (also sent to the AI gateway as metadata). Individual
        // failures are logged.
        let summary_fut = AI_USAGE_CONTEXT.scope(context("ai_summary"), async {
            if !features.ai_summary_enabled() {
                return None;
            }
            let summary = self
                .call_ai(msg, ai.clone(), |service| async move {
                    service.tldr(content_for_ai).await
                })
                .await;
            match summary {
                Ok(summary) => Some(summary),
                Err(e) => {
                    self.report_ai_error(msg, "generate AI summary", &e).await;
                    None
                }
            }
        });

        let extraction_fut = AI_USAGE_CONTEXT.scope(context("ai_extraction"), async {
            if !features.ai_extraction_enabled() {
                return None;
            }
            // Per-job extraction prompt, falling back to the CLI config
            let prompt = features
                .ai_extraction
                .as_ref()
                .map(|c| &c.prompt)
                .filter(|p| !p.is_empty())
                .or(self.ai_config.extraction_prompt.as_ref());
            let Some(prompt) = prompt else {
                warn!(url = %document.url, "AI extraction enabled but no prompt provided");
                return None;
            };
            let prompt = prompt.as_str();
            let extraction = self
                .call_ai(msg, ai.clone(), |service| async move {
                    service.extract(content_for_ai, prompt).await
                })
                .await;
            match extraction {
                Ok(result) => Some(result.data),
                Err(e) => {
                    self.report_ai_error(msg, "run AI extraction", &e).await;
                    None
                }
            }
        });

        let (summary, extraction) = tokio::join!(summary_fut, extraction_fut);
        let enriched = summary.is_some() || extraction.is_some();
        if summary.is_some() {
            document.ai_summary = summary;
        }
        if extraction.is_some() {
            document.ai_extraction = extraction;
        }
        (document, enriched)
    }

    /// Resolve per-job features: use message features if present, otherwise fall back to CLI defaults
    fn resolve_features(&self, msg: &RawPageMessage) -> FeaturesConfig {
        msg.features
            .clone()
            .unwrap_or_else(|| self.default_features.clone())
    }

    /// Null out document fields that the page's features say should be disabled
    fn filter_document(document: &mut Document, features: &FeaturesConfig) {
        if !features.metadata_enabled() {
            document.metadata = None;
        }
        if !features.markdown_enabled() {
            document.markdown = None;
        }
        if !features.schema_enabled() {
            document.schema = None;
        }
    }

    /// Extract custom CSS selectors from the page's DOM if the per-job
    /// config enables them
    fn custom_selectors_from_dom(
        dom: &scrapix_extractor::scraper::Html,
        features: &FeaturesConfig,
    ) -> Option<HashMap<String, serde_json::Value>> {
        let config = features.custom_selectors.as_ref()?;
        if !config.enabled || config.selectors.is_empty() {
            return None;
        }
        let values: HashMap<String, serde_json::Value> = config
            .selectors
            .iter()
            .filter_map(|(field, def)| {
                scrapix_extractor::combined_matches(dom, def.selectors())
                    .map(|value| (field.clone(), value))
            })
            .collect();
        (!values.is_empty()).then_some(values)
    }
}

/// The URL a page is indexed under (its final URL after redirects): what
/// `index_only` and the per-feature page filters match.
fn indexed_url(msg: &RawPageMessage) -> &str {
    if msg.final_url.is_empty() {
        &msg.url
    } else {
        &msg.final_url
    }
}

/// The page's tenant, if it carries one: hosted engines stamp the Lab
/// project id (in the message's `account_id`); a standalone engine never
/// does.
fn page_account(msg: &RawPageMessage) -> Option<&str> {
    msg.account_id.as_deref().filter(|a| !a.is_empty())
}

/// The Lab for `SCRAPIX_MODE=hosted` (`None` in standalone). Hosted refuses
/// to start without LAB_URL, LAB_INSTANCE_ID and LAB_INSTANCE_SECRET (fail
/// closed: never the env AI provider for a tenant). Standalone ignores the
/// Lab settings with a warning: workers often share an env or secret bundle
/// with the API, so refusing them would crash-loop a worker whose mode was
/// not set.
fn hosted_lab(args: &Args) -> anyhow::Result<Option<Arc<LabClient>>> {
    let set = |v: &Option<String>| {
        v.as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    match args.mode.trim() {
        "standalone" => {
            if set(&args.lab_url).is_some()
                || set(&args.lab_events_url).is_some()
                || set(&args.lab_instance_id).is_some()
                || set(&args.lab_instance_secret).is_some()
            {
                warn!(
                    "LAB_URL/LAB_EVENTS_URL/LAB_INSTANCE_ID/LAB_INSTANCE_SECRET are ignored in \
                     standalone mode: AI uses the env provider. Set SCRAPIX_MODE=hosted (as on \
                     the API) for each team's AI gateway"
                );
            }
            Ok(None)
        }
        "hosted" => {
            // LAB_EVENTS_URL: the deprecated spelling the API still accepts.
            let url = match (set(&args.lab_url), set(&args.lab_events_url)) {
                (Some(url), _) => url,
                (None, Some(events_url)) => {
                    warn!("LAB_EVENTS_URL is deprecated: set LAB_URL to the Lab base URL");
                    LabClient::base_from_events_url(&events_url)
                }
                (None, None) => {
                    anyhow::bail!("SCRAPIX_MODE=hosted requires LAB_URL (the Lab base URL)")
                }
            };
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                anyhow::bail!("LAB_URL must start with http:// or https://, got `{url}`");
            }
            let id = set(&args.lab_instance_id).ok_or_else(|| {
                anyhow::anyhow!("SCRAPIX_MODE=hosted requires LAB_INSTANCE_ID (the API's)")
            })?;
            let secret = set(&args.lab_instance_secret).ok_or_else(|| {
                anyhow::anyhow!("SCRAPIX_MODE=hosted requires LAB_INSTANCE_SECRET (the API's)")
            })?;
            info!(url = %url, "Hosted mode: AI targets from the Lab");
            Ok(Some(Arc::new(LabClient::new(&url, &id, &secret))))
        }
        other => anyhow::bail!("SCRAPIX_MODE must be `standalone` or `hosted`, got `{other}`"),
    }
}

fn worker_id(args: &Args) -> String {
    args.worker_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()[..8].to_string())
}

/// Startup connectivity check: initializes the default index. A failure is
/// only logged; indexing stays enabled (per-job storages connect lazily and
/// retry until Meilisearch accepts their documents).
async fn startup_check(args: &Args) {
    if args.skip_meilisearch {
        info!("Meilisearch indexing disabled (SKIP_MEILISEARCH)");
        return;
    }
    let mut builder = MeilisearchStorageBuilder::new(&args.meilisearch_url, &args.default_index)
        .batch_size(args.batch_size);
    if let Some(ref key) = args.meilisearch_key {
        builder = builder.api_key(key);
    }
    // `build()` waits for the index-creation task; bound it so a
    // blackholed Meilisearch cannot hang startup.
    let timeout = scrapix_storage::MeilisearchConfig::default().timeout;
    match tokio::time::timeout(timeout, builder.build()).await {
        Ok(Ok(_)) => info!(
            url = %args.meilisearch_url,
            index = %args.default_index,
            "Connected to Meilisearch"
        ),
        Ok(Err(e)) => warn!(
            error = %e,
            "Meilisearch not reachable at startup; indexing stays enabled and will retry"
        ),
        Err(_) => warn!(
            timeout_secs = timeout.as_secs(),
            "Meilisearch startup check timed out; indexing stays enabled and will retry"
        ),
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `doc`'s value of the index's primary key.
fn document_id(doc: &Document, primary_key: &str) -> Option<String> {
    if primary_key == "uid" {
        return Some(doc.uid.clone());
    }
    match serde_json::to_value(doc).ok()?.get(primary_key)? {
        serde_json::Value::String(id) => Some(id.clone()),
        serde_json::Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

fn single(document: Document, ai_enriched: bool) -> PageOutcome {
    PageOutcome::Index {
        document_id: document.uid.clone(),
        docs: vec![document],
        ai_enriched,
        ocr_pages: 0,
    }
}

fn ai_requested(features: &FeaturesConfig) -> bool {
    features.ai_summary_enabled() || features.ai_extraction_enabled()
}

/// Flush one storage, recording the flush duration. Returns whether
/// Meilisearch accepted everything it was sent.
async fn flush_storage(index_uid: &str, storage: &MeilisearchStorage) -> bool {
    let flush_started = Instant::now();
    let result = storage.flush().await;
    scrapix_core::metrics::content_flush_duration_seconds()
        .observe(flush_started.elapsed().as_secs_f64());
    match result {
        Ok(count) => {
            if count > 0 {
                debug!(count, index = %index_uid, "Flushed Meilisearch storage");
            }
            true
        }
        Err(e) => {
            warn!(
                error = %e,
                index = %index_uid,
                pending = storage.pending_count(),
                "Failed to flush Meilisearch storage; documents kept for retry"
            );
            false
        }
    }
}

/// Publish the event of each notice with `publish` (up to `max_in_flight`
/// at once), then ack its message and count it. A notice whose event was
/// not published is dropped with its ack: the message stays un-acked and is
/// redelivered. Order across pages is not kept (each outcome carries its
/// own `url_message_id`).
async fn run_notice_publisher<F, Fut>(
    mut rx: mpsc::UnboundedReceiver<IndexedNotice>,
    metrics: Arc<WorkerMetrics>,
    pending: Arc<AtomicU64>,
    max_in_flight: usize,
    publish: F,
) where
    F: Fn(String, CrawlEvent) -> Fut,
    Fut: Future<Output = bool> + Send + 'static,
{
    /// One notice is no longer pending, however its task ends.
    struct Settled(Arc<AtomicU64>);
    impl Drop for Settled {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    let mut in_flight = JoinSet::new();
    loop {
        tokio::select! {
            notice = rx.recv(), if in_flight.len() < max_in_flight.max(1) => {
                let Some(notice) = notice else { break };
                let IndexedNotice { job_id, event, metric, ack, slot, accepted } = notice;
                let published = publish(job_id, event);
                let settled = Settled(pending.clone());
                let metrics = metrics.clone();
                in_flight.spawn(async move {
                    let (_settled, _slot) = (settled, slot);
                    if published.await {
                        if let Some(accepted) = accepted {
                            accepted.save().await;
                        }
                        ack.ack();
                        match metric {
                            NoticeMetric::Indexed(docs) => metrics.record_indexed(docs),
                            NoticeMetric::IndexFailed => metrics.record_failure(),
                            NoticeMetric::Counted => {}
                        }
                    }
                    // Not published: the ack is dropped, the message stays
                    // un-acked and is redelivered.
                });
            }
            Some(joined) = in_flight.join_next(), if !in_flight.is_empty() => {
                if let Err(e) = joined {
                    error!(error = %e, "Outcome event publish task failed");
                }
            }
        }
    }
    while in_flight.join_next().await.is_some() {}
}

/// Publish an event to the events topic, retrying transient failures.
/// Returns whether it was published.
async fn publish_with_retry(producer: &AnyProducer, job_id: &str, event: &CrawlEvent) -> bool {
    let mut delay = Duration::from_millis(100);
    for attempt in 1..=3 {
        match producer
            .send(topic_names::EVENTS, Some(job_id), event)
            .await
        {
            Ok(_) => return true,
            Err(e) => {
                warn!(job_id = %job_id, attempt, error = %e, "Failed to publish event");
                if attempt < 3 {
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
            }
        }
    }
    false
}

/// Convert an AI client usage event into an `AiUsage` crawl event. Calls
/// made outside a job context (no attribution) are not reported.
fn ai_usage_event(usage: AiUsageEvent) -> Option<CrawlEvent> {
    let ctx = usage.context?;
    Some(CrawlEvent::AiUsage {
        job_id: ctx.job_id,
        account_id: ctx.account_id,
        provider: usage.provider,
        model: usage.model,
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        duration_ms: usage.duration_ms,
        feature: ctx.feature,
        url: ctx.url,
        timestamp: usage.timestamp.timestamp_millis(),
    })
}

pub async fn run(args: Args) -> anyhow::Result<()> {
    info!(
        concurrency = args.concurrency,
        brokers = %args.brokers,
        group_id = %args.group_id,
        meilisearch = %args.meilisearch_url,
        "Starting Scrapix content worker"
    );

    let worker = Arc::new(ContentWorker::new(&args).await?);

    // Install SIGTERM + Ctrl-C handler.
    let signal_handle = install_signal_handlers(worker.shutdown.clone());
    // Hard stop SHUTDOWN_TIMEOUT_SECS after shutdown starts (before ECS's SIGKILL).
    spawn_shutdown_deadline(worker.shutdown.clone(), shutdown_timeout_from_env());

    // Wake listener on WAKE_PORT: /metrics, /health and the API's wake pings.
    let wake_handle = spawn_wake_listener(wake_port_from_env(), worker.shutdown.clone());

    // Idle watchdog: exit cleanly after IDLE_EXIT_MINUTES without a page
    // processed or waiting.
    let idle_worker = worker.clone();
    let idle_handle = spawn_idle_watchdog(
        move || idle_worker.activity(),
        idle_minutes_from_env(10.0),
        worker.shutdown.clone(),
    );

    let result = worker.run().await;

    signal_handle.abort();
    wake_handle.abort();
    idle_handle.abort();

    let metrics = worker.metrics.snapshot();
    info!(
        processed = metrics.pages_processed,
        succeeded = metrics.pages_succeeded,
        failed = metrics.pages_failed,
        skipped = metrics.pages_skipped,
        duplicates = metrics.pages_duplicate,
        docs_created = metrics.documents_created,
        docs_indexed = metrics.documents_indexed,
        bytes_mb = metrics.bytes_processed / (1024 * 1024),
        "Final worker metrics"
    );

    result
}

/// Run the content worker using pre-built message bus trait objects.
///
/// Used by `scrapix all` to run the content worker in-process alongside other services.
pub async fn run_with_bus(
    args: Args,
    consumer: Arc<AnyConsumer>,
    producer: Arc<AnyProducer>,
    control: Option<Arc<AnyConsumer>>,
) -> anyhow::Result<()> {
    info!(
        concurrency = args.concurrency,
        "Starting Scrapix content worker (in-process bus)"
    );

    let worker = Arc::new(ContentWorker::with_bus(&args, consumer, producer, control).await?);

    let result = worker.run().await;

    let metrics = worker.metrics.snapshot();
    info!(
        processed = metrics.pages_processed,
        succeeded = metrics.pages_succeeded,
        failed = metrics.pages_failed,
        "Final content worker metrics (in-process)"
    );

    result
}

/// The size of the page as it was downloaded: the `html` of a binary document
/// is its base64 text. `0` in a message of an older crawler.
fn downloaded_bytes(msg: &RawPageMessage) -> u64 {
    match msg.content_length {
        0 => msg.html.len() as u64,
        bytes => bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrapix_core::{FeatureToggle, JobSpec};
    use scrapix_queue::{ChannelBus, UrlMessage};
    use serde::de::DeserializeOwned;
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const PAGE: &str = "<html><head><title>Guide</title></head><body><main><h1>Guide</h1>\
        <p>This page explains in detail how the crawler, the frontier and the content worker \
        cooperate to index documents into Meilisearch with at-least-once delivery.</p>\
        <p>Every raw page ends in exactly one outcome event, and offsets commit only after \
        Meilisearch accepted the batch containing the page's documents.</p></main></body></html>";

    /// Panic for a page whose URL names this `stage`.
    pub(super) fn panic_if_asked(url: &str, stage: &str) {
        assert!(!url.contains(stage), "asked by the test page");
    }

    fn task_accepted() -> ResponseTemplate {
        ResponseTemplate::new(202).set_body_json(serde_json::json!({
            "taskUid": 1, "indexUid": "idx", "status": "enqueued",
            "type": "documentAdditionOrUpdate", "enqueuedAt": "2026-01-01T00:00:00Z"}))
    }

    /// Meilisearch mock: index lookups 404 (fresh index), index creation
    /// and settings accepted, document additions answered by `docs`.
    async fn meilisearch(docs: ResponseTemplate) -> MockServer {
        let ms = MockServer::start().await;
        mount_meilisearch(&ms, docs).await;
        ms
    }

    /// Mount the [`meilisearch`] mocks on an existing server (mocks mounted
    /// earlier take precedence).
    async fn mount_meilisearch(ms: &MockServer, docs: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path_regex(r"^/indexes/[^/]+$"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "message": "not found", "code": "index_not_found",
                "type": "invalid_request", "link": "https://docs.meilisearch.com"})))
            .mount(ms)
            .await;
        Mock::given(method("POST"))
            .and(path("/indexes"))
            .respond_with(task_accepted())
            .mount(ms)
            .await;
        Mock::given(method("PATCH"))
            .and(path_regex(r"^/indexes/[^/]+/settings$"))
            .respond_with(task_accepted())
            .mount(ms)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(r"^/indexes/[^/]+/documents$"))
            .respond_with(docs)
            .mount(ms)
            .await;
    }

    /// Worker against `ms` (indexing enabled, no startup check), with
    /// extra CLI flags.
    fn build_worker(bus: &ChannelBus, ms: &MockServer, extra: &[&str]) -> ContentWorker {
        let uri = ms.uri();
        let mut argv = vec!["scrapix-worker-content", "--meilisearch-url", uri.as_str()];
        argv.extend_from_slice(extra);
        ContentWorker::build(
            &Args::parse_from(argv),
            "test".into(),
            Arc::new(AnyConsumer::from(bus.consumer())),
            Arc::new(AnyProducer::from(bus.producer())),
            true,
        )
        .unwrap()
    }

    fn started(w: ContentWorker) -> Arc<ContentWorker> {
        let w = Arc::new(w);
        w.spawn_indexed_publisher();
        w
    }

    fn worker(bus: &ChannelBus, ms: &MockServer) -> Arc<ContentWorker> {
        started(build_worker(bus, ms, &[]))
    }

    fn events_reader(bus: &ChannelBus) -> AnyConsumer {
        let c = AnyConsumer::from(bus.consumer());
        c.subscribe(&[topic_names::EVENTS]).unwrap();
        c
    }

    async fn drain<T: DeserializeOwned + Send>(c: &AnyConsumer) -> Vec<T> {
        let mut out = Vec::new();
        while let Some(m) = c.poll_one::<T>(Duration::from_millis(50)).await.unwrap() {
            out.push(m);
        }
        out
    }

    fn tracked_ack() -> (Ack, Arc<AtomicBool>) {
        let acked = Arc::new(AtomicBool::new(false));
        let flag = acked.clone();
        (
            Ack::from_fn(move || flag.store(true, Ordering::SeqCst)),
            acked,
        )
    }

    fn page(url: &str, status: u16, job: Option<JobSpec>) -> RawPageMessage {
        let parent = UrlMessage::new(scrapix_core::CrawlUrl::seed(url), "job-1", "idx")
            .account("acct")
            .with_job(job);
        let raw = RawPage {
            url: url.to_string(),
            final_url: url.to_string(),
            status,
            headers: HashMap::new(),
            html: PAGE.to_string(),
            content_type: Some("text/html".to_string()),
            js_rendered: false,
            fetched_at: chrono::Utc::now(),
            fetch_duration_ms: 1,
        };
        RawPageMessage::from_url_message(&parent, raw, None, None)
    }

    async fn wait_for(flag: &AtomicBool) -> bool {
        ContentWorker::wait_until(Duration::from_secs(5), || flag.load(Ordering::SeqCst)).await
    }

    #[tokio::test]
    async fn indexed_event_and_ack_follow_meilisearch_acceptance() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        let msg = page("https://a.test/guide", 200, None);
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;

        // Buffered, not yet sent: no ack, no DocumentIndexed.
        assert!(!acked.load(Ordering::SeqCst));
        assert!(drain::<CrawlEvent>(&events).await.is_empty());

        w.flush_all_storages().await;
        assert!(wait_for(&acked).await, "acked after Meilisearch accepted");
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::DocumentIndexed { url_message_id, ai_enriched: false, account_id: Some(_), .. }
                    if *url_message_id == msg.url_message_id
            )),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn rejected_batch_is_not_acked_and_not_reported() {
        let ms = meilisearch(ResponseTemplate::new(500)).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        let (ack, acked) = tracked_ack();

        w.handle_message(page("https://a.test/guide", 200, None), ack)
            .await;
        w.flush_all_storages().await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(!acked.load(Ordering::SeqCst));
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, CrawlEvent::DocumentIndexed { .. })),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn non_2xx_page_is_skipped_and_acked() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        let msg = page("https://a.test/missing", 404, None);
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;

        assert!(wait_for(&acked).await, "acked once its event is published");
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::DocumentSkipped { reason, url_message_id, .. }
                    if reason == "non-2xx status" && *url_message_id == msg.url_message_id
            )),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn index_only_mismatch_is_skipped() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        let job = JobSpec {
            index_only: vec!["https://a.test/docs/*".into()],
            ..Default::default()
        };
        let (ack, acked) = tracked_ack();

        w.handle_message(page("https://a.test/blog/1", 200, Some(job)), ack)
            .await;

        assert!(wait_for(&acked).await, "acked once its event is published");
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert!(
            events.iter().any(
                |e| matches!(e, CrawlEvent::DocumentSkipped { reason, .. } if reason == "index_only")
            ),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn job_primary_key_and_batch_size_are_honored() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let job = JobSpec {
            primary_key: Some("id".into()),
            batch_size: Some(1),
            ..Default::default()
        };
        let (ack, acked) = tracked_ack();

        // batch_size 1: the add itself sends the batch, no flush needed.
        w.handle_message(page("https://a.test/guide", 200, Some(job)), ack)
            .await;
        assert!(wait_for(&acked).await);

        let requests = ms.received_requests().await.unwrap();
        let add = requests
            .iter()
            .find(|r| r.url.path() == "/indexes/idx/documents")
            .expect("documents sent");
        assert!(add.url.query().unwrap_or("").contains("primaryKey=id"));
        let create = requests
            .iter()
            .find(|r| r.method.as_str() == "POST" && r.url.path() == "/indexes")
            .expect("index created");
        let body: serde_json::Value = serde_json::from_slice(&create.body).unwrap();
        assert_eq!(body["primaryKey"], "id");
    }

    #[tokio::test]
    async fn ai_without_provider_indexes_and_warns_once_per_job() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let mut w = build_worker(&bus, &ms, &[]);
        // No AI provider, whatever this environment's AI_* variables say.
        w.ai_service = None;
        let w = started(w);
        let features = FeaturesConfig {
            ai_summary: Some(FeatureToggle {
                enabled: true,
                include_pages: vec![],
                exclude_pages: vec![],
            }),
            ..Default::default()
        };
        let mut acks = Vec::new();
        for p in ["https://a.test/1", "https://a.test/2"] {
            let mut msg = page(p, 200, None);
            msg.features = Some(features.clone());
            let (ack, acked) = tracked_ack();
            w.handle_message(msg, ack).await;
            acks.push(acked);
        }
        w.flush_all_storages().await;
        for acked in &acks {
            assert!(wait_for(acked).await);
        }

        let events: Vec<CrawlEvent> = drain(&events).await;
        let warnings = events
            .iter()
            .filter(|e| matches!(e, CrawlEvent::JobWarning { message, .. } if message == WARN_AI_NO_PROVIDER))
            .count();
        assert_eq!(warnings, 1, "{events:?}");
        let indexed = events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    CrawlEvent::DocumentIndexed {
                        ai_enriched: false,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(indexed, 2, "{events:?}");
    }

    #[tokio::test]
    async fn near_duplicates_are_scoped_per_index_and_ignore_recrawls() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(build_worker(&bus, &ms, &["--enable-dedup"]));

        let a = page("https://a.test/guide", 200, None);
        let recrawl = page("https://a.test/guide", 200, None);
        let mut other_index = page("https://b.test/guide", 200, None);
        other_index.index_uid = "other".into();
        let copy = page("https://a.test/copy", 200, None);

        for m in [&a, &recrawl, &other_index] {
            let (ack, _) = tracked_ack();
            w.handle_message(m.clone(), ack).await;
        }
        let (ack, acked) = tracked_ack();
        w.handle_message(copy.clone(), ack).await;
        assert!(wait_for(&acked).await, "duplicate skip is acked");

        let events: Vec<CrawlEvent> = drain(&events).await;
        let skipped: Vec<&String> = events
            .iter()
            .filter_map(|e| match e {
                CrawlEvent::DocumentSkipped { url_message_id, .. } => Some(url_message_id),
                _ => None,
            })
            .collect();
        assert_eq!(skipped, vec![&copy.url_message_id], "{events:?}");
    }

    #[test]
    fn ai_usage_events_carry_job_attribution() {
        let usage = AiUsageEvent {
            provider: "openai".into(),
            model: "m".into(),
            prompt_tokens: 3,
            completion_tokens: 4,
            total_tokens: 7,
            duration_ms: 5,
            cost_micro_usd: None,
            timestamp: chrono::Utc::now(),
            context: Some(AiUsageContext {
                job_id: "job".into(),
                account_id: Some("acct".into()),
                feature: "ai_summary".into(),
                url: "https://a.test/".into(),
            }),
        };
        match ai_usage_event(usage.clone()) {
            Some(CrawlEvent::AiUsage {
                job_id,
                account_id,
                prompt_tokens: 3,
                completion_tokens: 4,
                feature,
                ..
            }) => {
                assert_eq!(job_id, "job");
                assert_eq!(account_id.as_deref(), Some("acct"));
                assert_eq!(feature, "ai_summary");
            }
            other => panic!("unexpected {other:?}"),
        }
        let unattributed = AiUsageEvent {
            context: None,
            ..usage
        };
        assert!(ai_usage_event(unattributed).is_none());
    }

    fn failed_for<'a>(events: &'a [CrawlEvent], id: &str) -> Option<&'a String> {
        events.iter().find_map(|e| match e {
            CrawlEvent::DocumentFailed {
                url_message_id,
                error,
                ..
            } if url_message_id == id => Some(error),
            _ => None,
        })
    }

    fn indexed_count(events: &[CrawlEvent]) -> usize {
        events
            .iter()
            .filter(|e| matches!(e, CrawlEvent::DocumentIndexed { .. }))
            .count()
    }

    #[tokio::test]
    async fn meilisearch_unreachable_at_startup_keeps_indexing_enabled() {
        let ms = MockServer::start().await;
        // Startup index initialization fails...
        Mock::given(method("POST"))
            .and(path("/indexes"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&ms)
            .await;
        mount_meilisearch(&ms, task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let args = Args::parse_from(["scrapix-worker-content", "--meilisearch-url", &ms.uri()]);
        let w = ContentWorker::with_bus(
            &args,
            Arc::new(AnyConsumer::from(bus.consumer())),
            Arc::new(AnyProducer::from(bus.producer())),
            None,
        )
        .await
        .unwrap();
        assert!(w.indexing_enabled);
        let w = started(w);
        let msg = page("https://a.test/guide", 200, None);
        let (ack, acked) = tracked_ack();

        // ...but pages are still indexed, and acked only once accepted.
        w.handle_message(msg.clone(), ack).await;
        assert!(!acked.load(Ordering::SeqCst));
        w.flush_all_storages().await;
        assert!(wait_for(&acked).await);
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(indexed_count(&events), 1, "{events:?}");
    }

    #[tokio::test]
    async fn skip_meilisearch_reports_indexing_disabled() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let args = Args::parse_from([
            "scrapix-worker-content",
            "--meilisearch-url",
            &ms.uri(),
            "--skip-meilisearch",
        ]);
        let w = ContentWorker::with_bus(
            &args,
            Arc::new(AnyConsumer::from(bus.consumer())),
            Arc::new(AnyProducer::from(bus.producer())),
            None,
        )
        .await
        .unwrap();
        let w = started(w);
        let msg = page("https://a.test/guide", 200, None);
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;

        assert!(wait_for(&acked).await, "acked once its event is published");
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::DocumentSkipped { reason, url_message_id, .. }
                    if reason == "indexing disabled" && *url_message_id == msg.url_message_id
            )),
            "{events:?}"
        );
        assert_eq!(indexed_count(&events), 0);
        assert!(ms.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn jobs_with_different_settings_on_one_index_each_get_them() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let job = |attr: &str| JobSpec {
            index_settings: Some(scrapix_core::MeilisearchSettings {
                searchable_attributes: Some(vec![attr.to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        for (url, spec) in [
            ("https://a.test/1", job("a")),
            ("https://a.test/2", job("a")),
            ("https://a.test/3", job("b")),
        ] {
            let (ack, _) = tracked_ack();
            w.handle_message(page(url, 200, Some(spec)), ack).await;
        }

        let patches: Vec<serde_json::Value> = ms
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PATCH")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(patches.len(), 2, "once per distinct job configuration");
        assert_eq!(patches[0]["searchableAttributes"], serde_json::json!(["a"]));
        assert_eq!(patches[1]["searchableAttributes"], serde_json::json!(["b"]));
    }

    #[tokio::test]
    async fn permanently_refused_batch_fails_the_page_and_acks() {
        let ms = meilisearch(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "message": "The provided API key is invalid.", "code": "invalid_api_key",
            "type": "auth", "link": "https://docs.meilisearch.com/errors#invalid_api_key"})))
        .await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        let msg = page("https://a.test/guide", 200, None);
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;
        w.flush_all_storages().await;

        assert!(wait_for(&acked).await, "refused page is acked, not stalled");
        let events: Vec<CrawlEvent> = drain(&events).await;
        let error = failed_for(&events, &msg.url_message_id).expect("DocumentFailed");
        assert!(error.contains("refused"), "{error}");
        assert_eq!(indexed_count(&events), 0, "{events:?}");
    }

    #[tokio::test]
    async fn block_split_page_acks_once_after_all_blocks_are_accepted() {
        let ms = MockServer::start().await;
        let docs = |status: u16| {
            Mock::given(method("POST"))
                .and(path_regex(r"^/indexes/[^/]+/documents$"))
                .respond_with(if status == 202 {
                    task_accepted()
                } else {
                    ResponseTemplate::new(status)
                })
                .up_to_n_times(1)
        };
        // 1st batch accepted, 2nd rejected (retryable), then accepted.
        docs(202).mount(&ms).await;
        docs(500).mount(&ms).await;
        mount_meilisearch(&ms, task_accepted()).await;

        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        let section = |h: &str| {
            format!(
                "<h2 id=\"{h}\">{h}</h2><p>Section {h} has a long enough paragraph to be kept \
                 as its own block by the splitter, well over fifty characters.</p>"
            )
        };
        let html = format!(
            "<html><head><title>T</title></head><body><main>{}{}{}</main></body></html>",
            section("one"),
            section("two"),
            section("three")
        );
        let mut msg = page(
            "https://a.test/blocks",
            200,
            Some(JobSpec {
                batch_size: Some(2),
                ..Default::default()
            }),
        );
        msg.html = html;
        msg.features = Some(FeaturesConfig {
            block_split: Some(FeatureToggle {
                enabled: true,
                include_pages: vec![],
                exclude_pages: vec![],
            }),
            ..Default::default()
        });
        let (ack, acked) = tracked_ack();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = count.clone();
        let ack = Ack::from_fn(move || {
            c.fetch_add(1, Ordering::SeqCst);
            ack.ack();
        });

        // Blocks 1-2 go out as the first (accepted) batch; block 3 stays
        // buffered: the page is not acked yet.
        w.handle_message(msg.clone(), ack).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!acked.load(Ordering::SeqCst));

        // Block 3's first send is rejected: still not acked.
        w.flush_all_storages().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!acked.load(Ordering::SeqCst));

        // Accepted: acked exactly once, one DocumentIndexed for the page.
        w.flush_all_storages().await;
        assert!(wait_for(&acked).await);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let sent: usize = ms
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().ends_with("/documents"))
            .map(|r| {
                serde_json::from_slice::<Vec<serde_json::Value>>(&r.body)
                    .unwrap()
                    .len()
            })
            .sum();
        assert_eq!(sent, 4, "2 + 1 rejected + 1 accepted");
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(indexed_count(&events), 1, "{events:?}");
        let documents: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                CrawlEvent::DocumentIndexed { documents, .. } => Some(*documents),
                _ => None,
            })
            .collect();
        assert_eq!(documents, vec![3], "the page wrote one document per block");
    }

    /// Block documents keep the page's `custom` and `schema`, have unique
    /// uids even with duplicate or empty heading ids, and clean titles.
    #[tokio::test]
    async fn block_documents_carry_page_fields_and_unique_ids() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let para = "<p>A paragraph long enough to be kept as its own block by the \
                    splitter, well over fifty characters.</p>";
        let html = format!(
            "<html><head><title>Docs</title><script type=\"application/ld+json\">\
             {{\"@type\":\"Article\",\"headline\":\"H\"}}</script></head><body><main>\
             <ul class=\"crumbs\"><li>Home</li><li>Books</li><li>Mystery</li></ul>\
             <h2 id=\"dup\">One</h2>{para}<h2 id=\"dup\">Two</h2>{para}\
             <h2 id=\"\">{zw}How it works</h2>{para}<h2>Four</h2>{para}\
             </main></body></html>",
            zw = '\u{200B}'
        );
        let mut msg = page("https://a.test/docs", 200, None);
        msg.html = html;
        let on = || {
            Some(FeatureToggle {
                enabled: true,
                include_pages: vec![],
                exclude_pages: vec![],
            })
        };
        msg.features = Some(FeaturesConfig {
            block_split: on(),
            schema: Some(scrapix_core::SchemaFeatureConfig {
                enabled: true,
                only_types: vec![],
                convert_dates: false,
                include_pages: vec![],
                exclude_pages: vec![],
            }),
            custom_selectors: Some(scrapix_core::CustomSelectorsConfig {
                enabled: true,
                selectors: HashMap::from([(
                    "crumbs".to_string(),
                    scrapix_core::SelectorDef::Single(".crumbs li".to_string()),
                )]),
                include_pages: vec![],
                exclude_pages: vec![],
            }),
            ..Default::default()
        });
        let PageOutcome::Index { docs, .. } = w.process_page(&msg).await else {
            panic!("page must be indexed");
        };
        assert!(docs.len() >= 4, "{docs:?}");
        let uids: HashSet<&String> = docs.iter().map(|d| &d.uid).collect();
        assert_eq!(uids.len(), docs.len(), "block uids must be unique");
        for doc in &docs {
            assert_eq!(
                doc.custom.as_ref().unwrap()["crumbs"],
                serde_json::json!(["Home", "Books", "Mystery"])
            );
            assert_eq!(doc.schema.as_ref().unwrap()["headline"], "H");
        }
        let how = docs
            .iter()
            .find(|d| d.h2.as_deref() == Some("How it works"))
            .expect("the zero-width heading block");
        assert_eq!(how.title.as_deref(), Some("Docs - How it works"));
        assert!(how.anchor.is_none(), "an empty id is no anchor");
        let dup: Vec<&Document> = docs
            .iter()
            .filter(|d| d.anchor.as_deref() == Some("dup"))
            .collect();
        assert_eq!(dup.len(), 2);
        assert_eq!(
            dup[0].uid,
            Document::uid_from_url("https://a.test/docs#dup"),
            "the first block keeps its stable uid"
        );
    }

    /// `index_only` and per-feature page filters match the URL the page is
    /// indexed under (after redirects), not the requested one.
    #[tokio::test]
    async fn page_filters_match_the_final_url() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let job = JobSpec {
            index_only: vec!["https://a.test/docs/**".into()],
            ..Default::default()
        };
        let mut moved_out = page("https://a.test/docs/old", 200, Some(job.clone()));
        moved_out.final_url = "https://a.test/blog/new".into();
        assert!(matches!(
            w.process_page(&moved_out).await,
            PageOutcome::Skipped(reason) if reason == "index_only"
        ));

        let mut moved_in = page("https://a.test/blog/old", 200, Some(job));
        moved_in.final_url = "https://a.test/docs/new".into();
        moved_in.features = Some(FeaturesConfig {
            markdown: Some(FeatureToggle {
                enabled: true,
                include_pages: vec!["https://a.test/docs/**".into()],
                exclude_pages: vec![],
            }),
            ..Default::default()
        });
        let (doc, _) = indexed_doc(w.process_page(&moved_in).await);
        assert_eq!(doc.url, "https://a.test/docs/new");
        assert!(doc.markdown.is_some(), "markdown's include_pages match");
    }

    /// Near-duplicate memory is per job: a page moved to a new URL is not a
    /// copy of the URL an earlier crawl saw, and a finished job's
    /// fingerprints are dropped.
    #[tokio::test]
    async fn near_duplicates_are_scoped_per_job() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = build_worker(&bus, &ms, &["--enable-dedup"]);
        let in_job = |url: &str, job: &str| {
            let mut m = page(url, 200, None);
            m.job_id = job.into();
            m
        };
        assert!(matches!(
            w.process_page(&in_job("https://a.test/old", "job-a")).await,
            PageOutcome::Index { .. }
        ));
        w.cancelled.insert("job-a");
        assert!(
            matches!(
                w.process_page(&in_job("https://a.test/new", "job-b")).await,
                PageOutcome::Index { .. }
            ),
            "not a copy of the previous crawl's page"
        );
        assert!(
            matches!(
                w.process_page(&in_job("https://a.test/copy", "job-b")).await,
                PageOutcome::Skipped(reason) if reason.starts_with("Near-duplicate of")
            ),
            "copies within one job are still skipped"
        );
        assert_eq!(
            w.dedup_detector.as_ref().unwrap().jobs(),
            1,
            "the finished job's detector is dropped"
        );
    }

    /// R5: a page of a cancelled (or finished) job is acked and never
    /// indexed, with no outcome event.
    #[tokio::test]
    async fn cancelled_job_page_is_acked_and_not_indexed() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        w.cancelled.insert("job-1");
        let (ack, acked) = tracked_ack();

        w.handle_message(page("https://a.test/guide", 200, None), ack)
            .await;
        w.flush_all_storages().await;

        assert!(acked.load(Ordering::SeqCst), "acked without work");
        let requests = ms.received_requests().await.unwrap();
        assert!(
            !requests
                .iter()
                .any(|r| r.url.path().ends_with("/documents")),
            "nothing sent to Meilisearch: {:?}",
            requests
                .iter()
                .map(|r| r.url.path().to_string())
                .collect::<Vec<_>>()
        );
        assert!(drain::<CrawlEvent>(&events).await.is_empty());
    }

    // ---------------------------------------------------------------------
    // Binary documents (SCR-81) and OCR (SCR-86)
    // ---------------------------------------------------------------------

    fn fixture(name: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/scrapix-parser/tests/fixtures")
            .join(name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
    }

    /// A crawled document as the fetcher forwards it: base64 body.
    fn doc_page(
        url: &str,
        content_type: &str,
        bytes: &[u8],
        features: FeaturesConfig,
    ) -> RawPageMessage {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
        let mut msg = page(url, 200, None);
        msg.html = BASE64.encode(bytes);
        msg.content_type = Some(content_type.to_string());
        msg.features = Some(features);
        msg
    }

    /// Markdown on, `features.metadata` off: the document descriptor
    /// metadata must survive regardless.
    fn markdown_on() -> Option<FeatureToggle> {
        Some(FeatureToggle {
            enabled: true,
            include_pages: vec![],
            exclude_pages: vec![],
        })
    }

    fn documents_on() -> FeaturesConfig {
        FeaturesConfig {
            markdown: markdown_on(),
            documents: Some(scrapix_core::DocumentsConfig {
                enabled: true,
                max_size_mb: None,
            }),
            ..Default::default()
        }
    }

    fn pdf_on(ocr: scrapix_core::OcrMode) -> FeaturesConfig {
        FeaturesConfig {
            markdown: markdown_on(),
            pdf: Some(scrapix_core::PdfConfig {
                enabled: true,
                ..Default::default()
            }),
            ocr: Some(scrapix_core::OcrConfig {
                mode: ocr,
                max_pages: None,
            }),
            ..Default::default()
        }
    }

    fn indexed_doc(outcome: PageOutcome) -> (Document, u32) {
        match outcome {
            PageOutcome::Index {
                mut docs,
                ocr_pages,
                ..
            } => (docs.remove(0), ocr_pages),
            PageOutcome::Skipped(r) => panic!("skipped: {r}"),
            PageOutcome::Failed(e) => panic!("failed: {e}"),
        }
    }

    #[tokio::test]
    async fn crawled_office_documents_are_indexed_as_markdown() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        for (file, content_type, format) in [
            (
                "report.docx",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "docx",
            ),
            ("report.xlsx", "application/octet-stream", "xlsx"),
            (
                "report.pptx",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                "pptx",
            ),
            ("report.epub", "application/epub+zip", "epub"),
        ] {
            let msg = doc_page(
                &format!("https://a.test/files/{file}"),
                content_type,
                &fixture(file),
                documents_on(),
            );
            let (doc, ocr_pages) = indexed_doc(w.process_page(&msg).await);
            let md = doc.markdown.as_deref().unwrap_or_default();
            assert!(
                md.contains("North") || md.contains("Revenue grew"),
                "{file}: {md}"
            );
            assert!(
                doc.content.as_deref().is_some_and(|c| !c.is_empty()),
                "{file}"
            );
            let meta = doc.metadata.expect("metadata");
            assert_eq!(meta["document_format"], format, "{file}");
            assert_eq!(meta["needs_ocr"], "false", "{file}");
            assert_eq!(ocr_pages, 0);
        }
    }

    #[tokio::test]
    async fn documents_the_job_did_not_enable_are_skipped() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        // Only PDFs enabled: a DOCX behind a generic download type is skipped.
        let msg = doc_page(
            "https://a.test/download",
            "application/octet-stream",
            &fixture("report.docx"),
            pdf_on(scrapix_core::OcrMode::Off),
        );
        match w.process_page(&msg).await {
            PageOutcome::Skipped(reason) => assert!(reason.contains("docx"), "{reason}"),
            _ => panic!("expected a skip"),
        }
    }

    #[tokio::test]
    async fn text_pdf_keeps_its_table() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let msg = doc_page(
            "https://a.test/report.pdf",
            "application/pdf",
            &fixture("text-table.pdf"),
            pdf_on(scrapix_core::OcrMode::Off),
        );
        let (doc, _) = indexed_doc(w.process_page(&msg).await);
        assert!(doc.markdown.as_deref().unwrap().contains("|North|120|135|"));
        assert_eq!(doc.title.as_deref(), Some("Quarterly Report"));
    }

    #[tokio::test]
    async fn scanned_pdf_without_ocr_is_indexed_flagged() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let msg = doc_page(
            "https://a.test/scan.pdf",
            "application/pdf",
            &fixture("scanned.pdf"),
            pdf_on(scrapix_core::OcrMode::Off),
        );
        let (doc, ocr_pages) = indexed_doc(w.process_page(&msg).await);
        assert!(doc.content.is_none());
        let meta = doc.metadata.unwrap();
        assert_eq!(meta["needs_ocr"], "true");
        assert_eq!(meta["pages_needing_ocr"], "1");
        assert_eq!(ocr_pages, 0);
    }

    struct FakeRaster;
    impl scrapix_ocr::PageRasterizer for FakeRaster {
        fn name(&self) -> &str {
            "fake"
        }
        fn render_png(
            &self,
            _: &[u8],
            pages: &[u32],
            _: f32,
        ) -> Result<Vec<Vec<u8>>, scrapix_ocr::OcrError> {
            Ok(pages
                .iter()
                .map(|p| format!("png-{p}").into_bytes())
                .collect())
        }
    }

    struct FakeOcr;
    #[async_trait::async_trait]
    impl scrapix_ocr::OcrBackend for FakeOcr {
        fn name(&self) -> &str {
            "fake-ocr"
        }
        async fn recognize(&self, _: &[u8], _: &str) -> Result<String, scrapix_ocr::OcrError> {
            Ok("Invoice number 4821".to_string())
        }
    }

    fn fake_ocr_engine() -> Arc<OcrEngine> {
        Arc::new(OcrEngine::new(
            Arc::new(FakeRaster),
            Arc::new(FakeOcr),
            Arc::new(scrapix_ocr::MemoryOcrCache::new(10)),
            Arc::new(scrapix_ocr::MemoryOcrBudget::new(0)),
            scrapix_ocr::OcrSettings::default(),
        ))
    }

    #[tokio::test]
    async fn ocr_auto_recognizes_only_the_scanned_page_of_a_mixed_pdf() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let mut w = build_worker(&bus, &ms, &[]);
        w.ocr = Some(fake_ocr_engine());
        let w = started(w);
        let msg = doc_page(
            "https://a.test/mixed.pdf",
            "application/pdf",
            &fixture("mixed.pdf"),
            pdf_on(scrapix_core::OcrMode::Auto),
        );
        let (doc, ocr_pages) = indexed_doc(w.process_page(&msg).await);
        assert_eq!(ocr_pages, 1, "only page 2 was OCR'd (and billed)");
        let md = doc.markdown.unwrap();
        assert!(md.contains("Quarterly Report"), "native page kept: {md}");
        assert!(
            md.contains("Invoice number 4821"),
            "OCR'd page merged: {md}"
        );
        assert!(
            md.find("Quarterly Report") < md.find("Invoice number"),
            "page order"
        );
        let meta = doc.metadata.unwrap();
        assert_eq!(meta["needs_ocr"], "false");
        assert_eq!(meta["ocr_pages"], "1");
        assert_eq!(meta["ocr_backend"], "fake-ocr");

        // Re-crawling the same document hits the OCR cache: nothing billed.
        let (_, ocr_pages) = indexed_doc(w.process_page(&msg).await);
        assert_eq!(ocr_pages, 0);
    }

    #[tokio::test]
    async fn ocr_requested_on_a_worker_without_ocr_warns_and_flags() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms); // `ocr: None`
        let msg = doc_page(
            "https://a.test/scan.pdf",
            "application/pdf",
            &fixture("scanned.pdf"),
            pdf_on(scrapix_core::OcrMode::Auto),
        );
        let (doc, _) = indexed_doc(w.process_page(&msg).await);
        assert_eq!(doc.metadata.unwrap()["needs_ocr"], "true");
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert!(events.iter().any(|e| matches!(
            e,
            CrawlEvent::JobWarning { message, .. } if message == WARN_OCR_UNAVAILABLE
        )));
    }

    // === Hosted: AI through each team's Lumen gateway ===

    use scrapix_lab::testing::{FakeLab, INSTANCE_ID, SECRET};

    /// A chat completion answering `reply`.
    fn completion(reply: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 1,
            "model": "mock",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": reply},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        }))
    }

    fn gateway_error(status: u16, code: &str, message: &str) -> ResponseTemplate {
        ResponseTemplate::new(status).set_body_json(serde_json::json!({
            "error": {"code": code, "message": message, "type": "lumen_error"}
        }))
    }

    /// Lumen answering every chat call with `reply`.
    async fn lumen_answering(reply: &str) -> MockServer {
        let lumen = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(completion(reply))
            .mount(&lumen)
            .await;
        lumen
    }

    /// The Lab's AI target for `lumen`: key `api_key`, with id `key_id`.
    fn lumen_target(lumen: &MockServer, key_id: &str, api_key: &str) -> scrapix_lab::AiTarget {
        scrapix_lab::AiTarget {
            base_url: format!("{}/v1/", lumen.uri()),
            api_key: api_key.into(),
            key_id: key_id.into(),
            default_model: "lab-default-model".into(),
            vision_model: "lab-vision-model".into(),
        }
    }

    /// A hosted worker against `ms`, resolving AI through `lab`.
    fn hosted_worker(bus: &ChannelBus, ms: &MockServer, lab: &FakeLab) -> ContentWorker {
        build_worker(
            bus,
            ms,
            &[
                "--mode",
                "hosted",
                "--lab-url",
                &lab.url,
                "--lab-instance-id",
                INSTANCE_ID,
                "--lab-instance-secret",
                SECRET,
            ],
        )
    }

    fn summary_features() -> FeaturesConfig {
        FeaturesConfig {
            ai_summary: Some(FeatureToggle {
                enabled: true,
                include_pages: vec![],
                exclude_pages: vec![],
            }),
            ..Default::default()
        }
    }

    /// A page of `account` asking for an AI summary.
    fn ai_page(url: &str, account: Option<&str>) -> RawPageMessage {
        let mut msg = page(url, 200, None);
        msg.account_id = account.map(Into::into);
        msg.features = Some(summary_features());
        msg
    }

    /// Handle `msgs`, flush, and wait until every page is acked.
    async fn index_all(w: &Arc<ContentWorker>, msgs: Vec<RawPageMessage>) {
        let mut acks = Vec::new();
        for msg in msgs {
            let (ack, acked) = tracked_ack();
            w.handle_message(msg, ack).await;
            acks.push(acked);
        }
        w.flush_all_storages().await;
        for acked in &acks {
            assert!(wait_for(acked).await);
        }
    }

    fn ai_enriched(events: &[CrawlEvent]) -> Vec<bool> {
        events
            .iter()
            .filter_map(|e| match e {
                CrawlEvent::DocumentIndexed { ai_enriched, .. } => Some(*ai_enriched),
                _ => None,
            })
            .collect()
    }

    fn bearer(request: &wiremock::Request) -> String {
        request.headers["authorization"]
            .to_str()
            .unwrap()
            .to_string()
    }

    fn lumen_metadata(request: &wiremock::Request) -> serde_json::Value {
        let header = request
            .headers
            .get("x-lumen-metadata")
            .expect("x-lumen-metadata");
        serde_json::from_str(header.to_str().unwrap()).unwrap()
    }

    /// Log lines written while a [`capture_logs`] guard is held.
    #[derive(Clone, Default)]
    struct LogBuf(Arc<parking_lot::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl LogBuf {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock()).into_owned()
        }
    }

    /// Capture this thread's logs (the `#[tokio::test]` runtime runs on it).
    fn capture_logs() -> (LogBuf, tracing::subscriber::DefaultGuard) {
        let logs = LogBuf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    #[tokio::test]
    async fn hosted_worker_enriches_with_the_message_account_key() {
        let ms = meilisearch(task_accepted()).await;
        let lumen = lumen_answering("A short summary.").await;
        let lab = FakeLab::start().await;
        lab.set_ai("acct-a", Some(lumen_target(&lumen, "k-a", "fg-A")));
        lab.set_ai("acct-b", Some(lumen_target(&lumen, "k-b", "fg-B")));
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(hosted_worker(&bus, &ms, &lab));
        let forwarder = w
            .spawn_ai_usage_forwarder()
            .expect("hosted calls are tracked");

        index_all(
            &w,
            vec![
                ai_page("https://a.test/1", Some("acct-a")),
                ai_page("https://a.test/2", Some("acct-b")),
            ],
        )
        .await;

        let requests = lumen.received_requests().await.unwrap();
        let keys: Vec<String> = requests.iter().map(bearer).collect();
        assert_eq!(keys, vec!["Bearer fg-A", "Bearer fg-B"]);
        for request in &requests {
            assert_eq!(request.url.path(), "/v1/chat/completions");
            let meta = lumen_metadata(request);
            assert_eq!(meta["product"], "scrapix");
            assert_eq!(meta["feature"], "ai_summary");
            assert_eq!(meta["job_id"], "job-1");
            let body: serde_json::Value = request.body_json().unwrap();
            assert_eq!(body["model"], "lab-default-model");
        }
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(ai_enriched(&events), vec![true, true], "{events:?}");
        // Hosted calls feed the same `AiUsage` events as the env client.
        let usage: Vec<(Option<String>, String)> = events
            .iter()
            .filter_map(|e| match e {
                CrawlEvent::AiUsage {
                    account_id,
                    feature,
                    ..
                } => Some((account_id.clone(), feature.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            usage,
            vec![
                (Some("acct-a".to_string()), "ai_summary".to_string()),
                (Some("acct-b".to_string()), "ai_summary".to_string()),
            ]
        );
        forwarder.abort();
    }

    /// Each page's LLM calls and their Lumen-reported cost ride on its
    /// `DocumentIndexed`, for the job's `usage.ai`.
    #[tokio::test]
    async fn indexed_pages_report_their_ai_calls_and_cost() {
        let ms = meilisearch(task_accepted()).await;
        let lumen = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(completion("A summary.").insert_header("x-lumen-cost-micro-usd", "250"))
            .mount(&lumen)
            .await;
        let lab = FakeLab::start().await;
        lab.set_ai("acct-a", Some(lumen_target(&lumen, "k-a", "fg-A")));
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(hosted_worker(&bus, &ms, &lab));

        let mut plain = page("https://a.test/plain", 200, None);
        plain.account_id = Some("acct-a".into());
        index_all(&w, vec![ai_page("https://a.test/1", Some("acct-a")), plain]).await;

        let events: Vec<CrawlEvent> = drain(&events).await;
        let mut usage: Vec<(bool, scrapix_core::AiUsage)> = events
            .iter()
            .filter_map(|e| match e {
                CrawlEvent::DocumentIndexed {
                    ai_enriched,
                    ai_usage,
                    ..
                } => Some((*ai_enriched, *ai_usage)),
                _ => None,
            })
            .collect();
        usage.sort_by_key(|(enriched, _)| *enriched);
        assert_eq!(usage.len(), 2, "{events:?}");
        assert!(usage[0].1.is_empty(), "a page without AI reports none");
        assert!(usage[1].0);
        assert_eq!(usage[1].1.calls, 1);
        assert_eq!(usage[1].1.cost_micro_usd, 250);
        assert!(usage[1].1.prompt_tokens > 0);
    }

    #[tokio::test]
    async fn hosted_worker_without_account_skips_ai() {
        let (logs, _guard) = capture_logs();
        let ms = meilisearch(task_accepted()).await;
        let lumen = lumen_answering("A short summary.").await;
        let lab = FakeLab::start().await;
        // A key exists for some account: never used for an unattributed page.
        lab.set_ai("acct", Some(lumen_target(&lumen, "k-1", "fg-1")));
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(hosted_worker(&bus, &ms, &lab));

        index_all(&w, vec![ai_page("https://a.test/1", None)]).await;

        assert!(lumen.received_requests().await.unwrap().is_empty());
        assert!(lab.ai_queries().is_empty());
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(ai_enriched(&events), vec![false], "{events:?}");
        let logs = logs.text();
        assert!(
            logs.contains("WARN") && logs.contains("no project"),
            "{logs}"
        );
    }

    #[tokio::test]
    async fn standalone_worker_uses_env_ai() {
        let ms = meilisearch(task_accepted()).await;
        let env_ai = lumen_answering("A short summary.").await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(standalone_worker_with_env_ai(&bus, &ms, &env_ai));

        index_all(&w, vec![ai_page("https://a.test/1", None)]).await;

        let requests = env_ai.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(bearer(&requests[0]), "Bearer env-key");
        // Not a Lumen target: no metadata header.
        assert!(requests[0].headers.get("x-lumen-metadata").is_none());
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(ai_enriched(&events), vec![true], "{events:?}");
    }

    /// A standalone worker with the env provider (AI_PROVIDER + its key)
    /// pointed at `env_ai`.
    fn standalone_worker_with_env_ai(
        bus: &ChannelBus,
        ms: &MockServer,
        env_ai: &MockServer,
    ) -> ContentWorker {
        let mut w = build_worker(bus, ms, &[]);
        let client = AiClient::new(scrapix_ai::AiClientConfig {
            api_key: "env-key".into(),
            provider: "openai".into(),
            base_url: Some(format!("{}/v1", env_ai.uri())),
            max_retries: 0,
            ..Default::default()
        })
        .unwrap();
        w.ai_service = Some(Arc::new(
            AiService::minimal(Arc::new(client)).with_summarization(),
        ));
        w
    }

    #[tokio::test]
    async fn standalone_worker_never_spends_env_ai_on_a_hosted_page() {
        let (logs, _guard) = capture_logs();
        let ms = meilisearch(task_accepted()).await;
        let env_ai = lumen_answering("A short summary.").await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(standalone_worker_with_env_ai(&bus, &ms, &env_ai));

        // An account on the page: it comes from a hosted engine, and this
        // worker was left on the default standalone mode.
        index_all(&w, vec![ai_page("https://a.test/1", Some("acct"))]).await;

        assert!(env_ai.received_requests().await.unwrap().is_empty());
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(ai_enriched(&events), vec![false], "{events:?}");
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::JobWarning { message, .. } if message == WARN_AI_UNAVAILABLE
            )),
            "{events:?}"
        );
        let logs = logs.text();
        assert!(
            logs.contains("ERROR") && logs.contains("SCRAPIX_MODE=hosted"),
            "{logs}"
        );
    }

    struct FakeVision;
    #[async_trait::async_trait]
    impl scrapix_ocr::OcrBackend for FakeVision {
        fn name(&self) -> &str {
            "fake-vision"
        }
        async fn recognize(&self, _: &[u8], _: &str) -> Result<String, scrapix_ocr::OcrError> {
            Ok("Invoice number 4821".to_string())
        }
        fn uses_ai(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn standalone_worker_skips_ai_ocr_on_a_hosted_page() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let mut w = build_worker(&bus, &ms, &[]);
        w.ocr = Some(Arc::new(OcrEngine::new(
            Arc::new(FakeRaster),
            Arc::new(FakeVision),
            Arc::new(scrapix_ocr::MemoryOcrCache::new(10)),
            Arc::new(scrapix_ocr::MemoryOcrBudget::new(0)),
            scrapix_ocr::OcrSettings::default(),
        )));
        let w = started(w);
        let mut msg = doc_page(
            "https://a.test/mixed.pdf",
            "application/pdf",
            &fixture("mixed.pdf"),
            pdf_on(scrapix_core::OcrMode::Auto),
        );

        // No account (a standalone engine's page): the env-backed engine
        // runs as configured.
        msg.account_id = None;
        let (doc, ocr_pages) = indexed_doc(w.process_page(&msg).await);
        assert_eq!(ocr_pages, 1);
        assert!(doc.markdown.unwrap().contains("Invoice number 4821"));

        // An account: skipped, the scanned page stays flagged.
        msg.account_id = Some("acct".into());
        let (doc, ocr_pages) = indexed_doc(w.process_page(&msg).await);
        assert_eq!(ocr_pages, 0);
        assert!(!doc.markdown.unwrap().contains("Invoice number 4821"));
        assert_eq!(doc.metadata.unwrap()["needs_ocr"], "true");
    }

    #[tokio::test]
    async fn hosted_worker_without_team_ai_skips_ai() {
        let ms = meilisearch(task_accepted()).await;
        let lab = FakeLab::start().await; // no `/ai` target: 404
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(hosted_worker(&bus, &ms, &lab));

        index_all(&w, vec![ai_page("https://a.test/1", Some("acct"))]).await;

        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(ai_enriched(&events), vec![false], "{events:?}");
        assert!(events.iter().any(|e| matches!(
            e,
            CrawlEvent::JobWarning { message, .. } if message == WARN_AI_NO_TEAM_AI
        )));
    }

    #[tokio::test]
    async fn hosted_worker_with_the_lab_down_still_indexes() {
        let ms = meilisearch(task_accepted()).await;
        let lumen = lumen_answering("A short summary.").await;
        let lab = FakeLab::start().await;
        lab.set_ai("acct", Some(lumen_target(&lumen, "k-1", "fg-1")));
        lab.set_down(true);
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(hosted_worker(&bus, &ms, &lab));

        index_all(&w, vec![ai_page("https://a.test/1", Some("acct"))]).await;

        assert!(lumen.received_requests().await.unwrap().is_empty());
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(ai_enriched(&events), vec![false], "{events:?}");
        assert!(events.iter().any(|e| matches!(
            e,
            CrawlEvent::JobWarning { message, .. } if message == WARN_AI_UNAVAILABLE
        )));
    }

    #[tokio::test]
    async fn hosted_worker_replaces_a_refused_key_once() {
        let ms = meilisearch(task_accepted()).await;
        let lumen = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::header("authorization", "Bearer fg-1"))
            .respond_with(gateway_error(401, "LM-4004", "key refused"))
            .mount(&lumen)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::header("authorization", "Bearer fg-2"))
            .respond_with(completion("A short summary."))
            .mount(&lumen)
            .await;
        let lab = FakeLab::start().await;
        lab.set_ai("acct", Some(lumen_target(&lumen, "k-1", "fg-1")));
        lab.rotate_ai("acct", lumen_target(&lumen, "k-2", "fg-2"));
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(hosted_worker(&bus, &ms, &lab));

        index_all(&w, vec![ai_page("https://a.test/1", Some("acct"))]).await;

        assert_eq!(lab.ai_queries(), vec![None, Some("k-1".to_string())]);
        let keys: Vec<String> = lumen
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(bearer)
            .collect();
        assert_eq!(keys, vec!["Bearer fg-1", "Bearer fg-2"]);
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(ai_enriched(&events), vec![true], "{events:?}");
    }

    #[tokio::test]
    async fn hosted_worker_over_budget_indexes_without_ai() {
        let ms = meilisearch(task_accepted()).await;
        let lumen = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(gateway_error(402, "LM-4001", "team budget exceeded"))
            .mount(&lumen)
            .await;
        let lab = FakeLab::start().await;
        lab.set_ai("acct", Some(lumen_target(&lumen, "k-1", "fg-1")));
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(hosted_worker(&bus, &ms, &lab));

        index_all(&w, vec![ai_page("https://a.test/1", Some("acct"))]).await;

        // Not retried, not re-resolved.
        assert_eq!(lumen.received_requests().await.unwrap().len(), 1);
        assert_eq!(lab.ai_queries(), vec![None]);
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(ai_enriched(&events), vec![false], "{events:?}");
        // Scrapix's insufficient-credits wording, not Lumen's raw code.
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::JobWarning { message, .. }
                    if message.contains(scrapix_ai::AI_BUDGET_EXCEEDED_MESSAGE)
                        && !message.contains("LM-4001")
            )),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn hosted_worker_ocr_uses_the_team_key_and_vision_model() {
        let ms = meilisearch(task_accepted()).await;
        let lumen = lumen_answering("Invoice number 4821").await;
        let lab = FakeLab::start().await;
        lab.set_ai("acct", Some(lumen_target(&lumen, "k-1", "fg-1")));
        let bus = ChannelBus::new();
        let mut w = hosted_worker(&bus, &ms, &lab);
        // A local engine (no env AI client) that takes a request's client.
        w.ocr = Some(Arc::new(
            OcrEngine::new(
                Arc::new(FakeRaster),
                Arc::new(FakeOcr),
                Arc::new(scrapix_ocr::MemoryOcrCache::new(10)),
                Arc::new(scrapix_ocr::MemoryOcrBudget::new(0)),
                scrapix_ocr::OcrSettings::default(),
            )
            .with_request_vision(true),
        ));
        let w = started(w);
        let msg = doc_page(
            "https://a.test/scan.pdf",
            "application/pdf",
            &fixture("scanned.pdf"),
            pdf_on(scrapix_core::OcrMode::Auto),
        );

        let (doc, ocr_pages) = indexed_doc(w.process_page(&msg).await);

        assert_eq!(ocr_pages, 1);
        assert!(doc.markdown.unwrap().contains("Invoice number 4821"));
        let requests = lumen.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(bearer(&requests[0]), "Bearer fg-1");
        let body: serde_json::Value = requests[0].body_json().unwrap();
        assert_eq!(body["model"], "lab-vision-model");
        let meta = lumen_metadata(&requests[0]);
        assert_eq!(meta["feature"], "ocr");
        assert_eq!(meta["job_id"], "job-1");
    }

    /// A standalone worker given the API's Lab settings (a shared secret
    /// bundle) starts, warns, and keeps using its env provider: no Lab call.
    #[tokio::test]
    async fn standalone_worker_ignores_lab_settings() {
        let (logs, _guard) = capture_logs();
        let ms = meilisearch(task_accepted()).await;
        let env_ai = lumen_answering("A short summary.").await;
        let lab = FakeLab::start().await;
        lab.set_ai("acct", Some(lumen_target(&env_ai, "k-1", "fg-1")));
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let mut w = build_worker(
            &bus,
            &ms,
            &[
                "--lab-url",
                &lab.url,
                "--lab-instance-id",
                INSTANCE_ID,
                "--lab-instance-secret",
                SECRET,
            ],
        );
        assert!(w.hosted_ai.is_none());
        let client = AiClient::new(scrapix_ai::AiClientConfig {
            api_key: "env-key".into(),
            provider: "openai".into(),
            base_url: Some(format!("{}/v1", env_ai.uri())),
            max_retries: 0,
            ..Default::default()
        })
        .unwrap();
        w.ai_service = Some(Arc::new(
            AiService::minimal(Arc::new(client)).with_summarization(),
        ));
        let w = started(w);

        index_all(&w, vec![ai_page("https://a.test/1", None)]).await;

        assert!(lab.ai_queries().is_empty());
        let requests = env_ai.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(bearer(&requests[0]), "Bearer env-key");
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(ai_enriched(&events), vec![true], "{events:?}");
        let logs = logs.text();
        assert!(
            logs.contains("WARN") && logs.contains("ignored in standalone mode"),
            "{logs}"
        );
    }

    /// A bundle that only sets the deprecated LAB_EVENTS_URL (the API still
    /// accepts it): the worker derives the Lab base from it, as the API does.
    #[tokio::test]
    async fn hosted_worker_falls_back_to_lab_events_url() {
        let (logs, _guard) = capture_logs();
        let ms = meilisearch(task_accepted()).await;
        let lumen = lumen_answering("A short summary.").await;
        let lab = FakeLab::start().await;
        lab.set_ai("acct", Some(lumen_target(&lumen, "k-1", "fg-1")));
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let events_url = format!("{}/internal/events", lab.url);
        let w = started(build_worker(
            &bus,
            &ms,
            &[
                "--mode",
                "hosted",
                "--lab-events-url",
                &events_url,
                "--lab-instance-id",
                INSTANCE_ID,
                "--lab-instance-secret",
                SECRET,
            ],
        ));

        index_all(&w, vec![ai_page("https://a.test/1", Some("acct"))]).await;

        assert_eq!(lab.ai_queries(), vec![None]);
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert_eq!(ai_enriched(&events), vec![true], "{events:?}");
        let logs = logs.text();
        assert!(
            logs.contains("WARN") && logs.contains("LAB_EVENTS_URL is deprecated"),
            "{logs}"
        );
    }

    #[test]
    fn hosted_mode_needs_the_lab_settings() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["scrapix-worker-content"];
            argv.extend_from_slice(extra);
            hosted_lab(&Args::parse_from(argv)).map(|lab| lab.is_some())
        };
        let lab = [
            "--lab-url",
            "http://lab.test",
            "--lab-instance-id",
            INSTANCE_ID,
            "--lab-instance-secret",
            SECRET,
        ];
        assert!(!parse(&[]).unwrap(), "standalone by default");
        let mut hosted = vec!["--mode", "hosted"];
        hosted.extend_from_slice(&lab);
        assert!(parse(&hosted).unwrap());
        // Hosted with any Lab setting missing: refuse to start.
        for missing in ["--lab-url", "--lab-instance-id", "--lab-instance-secret"] {
            let i = hosted.iter().position(|a| *a == missing).unwrap();
            let mut partial = hosted.clone();
            partial.drain(i..i + 2);
            let err = parse(&partial).unwrap_err().to_string();
            assert!(err.contains("SCRAPIX_MODE=hosted requires"), "{err}");
        }
        // Standalone ignores the Lab settings (shared env bundles): it
        // starts, with no Lab.
        assert!(!parse(&lab).unwrap());
        assert!(!parse(&["--lab-url", "http://lab.test"]).unwrap());
        assert!(parse(&["--mode", "cloud"]).is_err());
    }

    // ---- SCR-89: one DOM parse, markdown only when used, CPU off the runtime

    const ARTICLE: &str = r#"<html><head><title>Field guide</title>
        <meta name="description" content="A guide to the crawl pipeline">
        <meta property="og:title" content="Field guide (og)">
        <base href="https://cdn.a.test/docs/">
        <script type="application/ld+json">{"@type":"Article","headline":"Field guide","datePublished":"2024-03-01"}</script>
        <script type="application/ld+json">{"@type":"Product","name":"Crawler"}</script>
        <style>.lead { color: red }</style></head>
        <body><nav><a href="/home">Home</a> <a href="/docs">Docs</a></nav>
        <header><h1>Field guide</h1></header>
        <main><article>
        <p class="lead">The crawler fetches pages, the frontier schedules them and the content
        worker turns every raw page into documents that are indexed into Meilisearch.</p>
        <h2 id="frontier">Frontier</h2>
        <p>The frontier deduplicates URLs, assigns priorities and partitions the queue by
        domain. Read the <a href="intro">introduction</a> or the <a href="/api#jobs">API</a>.</p>
        <h2 id="content">Content worker</h2>
        <p>The content worker parses the HTML once, extracts the main content, converts it to
        Markdown when the job asks for it and detects the language of the page.</p>
        <ul><li>Schema.org data is read from JSON-LD</li><li>Custom selectors pick fields</li></ul>
        <p itemscope itemtype="https://schema.org/Organization">Built by
        <span itemprop="name">Scrapix</span>.</p>
        <p itemscope itemtype="https://schema.org/Product">The <span itemprop="name">crawler
        (microdata)</span> is described twice.</p>
        <h3>Blocks</h3>
        <p>With block splitting, every heading starts a new document that carries the heading
        hierarchy of the page, so a search hit points at the right section.</p>
        <table><tr><th>Stage</th><th>Output</th></tr><tr><td>Parse</td><td>Document</td></tr></table>
        <img src="img/diagram.png" alt="Pipeline diagram">
        </article></main>
        <aside><span class="tag">rust</span> <span class="tag">search</span></aside>
        <footer>Copyright Example</footer>
        <script>var html = "<h2>not content</h2>";</script></body></html>"#;

    const TOO_SHORT: &str =
        "<html><head><title>Short</title></head><body><h2>Tiny</h2><p>Too short.</p></body></html>";

    fn on() -> Option<FeatureToggle> {
        Some(FeatureToggle {
            enabled: true,
            include_pages: vec![],
            exclude_pages: vec![],
        })
    }

    /// Every combination of the features that shape an HTML page's documents.
    fn feature_matrix() -> Vec<FeaturesConfig> {
        let schemas = [
            None,
            Some(scrapix_core::SchemaFeatureConfig {
                enabled: true,
                only_types: vec![],
                convert_dates: false,
                include_pages: vec![],
                exclude_pages: vec![],
            }),
            Some(scrapix_core::SchemaFeatureConfig {
                enabled: true,
                only_types: vec!["Article".into()],
                convert_dates: true,
                include_pages: vec![],
                exclude_pages: vec![],
            }),
        ];
        let selectors = scrapix_core::CustomSelectorsConfig {
            enabled: true,
            selectors: HashMap::from([
                (
                    "tags".to_string(),
                    scrapix_core::SelectorDef::Single(".tag".into()),
                ),
                (
                    "lead".to_string(),
                    scrapix_core::SelectorDef::Multiple(vec!["p.lead".into(), "h1".into()]),
                ),
                (
                    "missing".to_string(),
                    scrapix_core::SelectorDef::Single(".nope".into()),
                ),
            ]),
            include_pages: vec![],
            exclude_pages: vec![],
        };
        let mut matrix = Vec::new();
        for markdown in [None, on()] {
            for block_split in [None, on()] {
                for metadata in [None, on()] {
                    for schema in &schemas {
                        for custom_selectors in [None, Some(selectors.clone())] {
                            matrix.push(FeaturesConfig {
                                markdown: markdown.clone(),
                                block_split: block_split.clone(),
                                metadata: metadata.clone(),
                                schema: schema.clone(),
                                custom_selectors,
                                ..Default::default()
                            });
                        }
                    }
                }
            }
        }
        matrix
    }

    /// What was extracted from the whole page is copied to its blocks within
    /// a limit; past it, only the first block has it.
    #[test]
    fn page_values_are_not_copied_to_blocks_without_a_limit() {
        let html: String = (0..100)
            .map(|i| format!("<h2>Part {i}</h2><p>{}</p>", "Some text. ".repeat(20)))
            .collect();
        let extracted = BlockSplitter::new(BlockConfig::default())
            .split(&format!("<main>{html}</main>"))
            .unwrap();
        assert!(extracted.count >= 100);
        let carrying = |bytes: usize| {
            let mut page = Document::new("https://a.test/a", "a.test");
            page.schema = Some(serde_json::json!({ "v": "x".repeat(bytes) }));
            let docs = ContentWorker::block_documents(page, &extracted.blocks);
            assert_eq!(docs.len(), extracted.count);
            assert!(docs[0].schema.is_some());
            docs.iter().filter(|doc| doc.schema.is_some()).count()
        };
        assert_eq!(carrying(1_000), extracted.count);
        assert_eq!(carrying(MAX_BLOCK_COPIES_BYTES / 50), 1);
    }

    /// Without schema options the parser reads the JSON-LD; the Microdata
    /// items of another type are added to it, and none when schema is off.
    #[test]
    fn default_schema_field_has_the_pages_microdata() {
        let parser = HtmlParser::with_defaults();
        let raw_page = RawPage {
            url: "https://a.test/docs/guide".into(),
            final_url: "https://a.test/docs/guide".into(),
            status: 200,
            headers: HashMap::new(),
            html: ARTICLE.to_string(),
            content_type: Some("text/html".into()),
            js_rendered: false,
            fetched_at: chrono::Utc::now(),
            fetch_duration_ms: 1,
        };
        let on = FeaturesConfig::from_cli_args(true, true, true, false, false, false, None);
        let parsed = parse_html_page(&parser, &raw_page, &on, None, None).unwrap();
        let schema = parsed.document.schema.expect("schema");
        let summary: Vec<_> = schema
            .as_array()
            .expect("several items")
            .iter()
            .map(|item| (item["@type"].as_str().unwrap(), item.get("name").cloned()))
            .collect();
        assert_eq!(
            summary,
            [
                ("Article", None),
                ("Product", Some("Crawler".into())),
                ("Organization", Some("Scrapix".into())),
            ]
        );

        let off = FeaturesConfig::from_cli_args(true, true, false, false, false, false, None);
        let parsed = parse_html_page(&parser, &raw_page, &off, None, None).unwrap();
        assert!(parsed.document.schema.is_none());
    }

    /// The documents the worker indexed for an HTML page before the DOM was
    /// shared: a full parse (markdown always converted, then dropped by
    /// `filter_document`), and one more parse of the HTML for each of the
    /// job's schema options, its custom selectors and the block split.
    /// `None` = the page is skipped (no content).
    fn separate_parses(w: &ContentWorker, msg: &RawPageMessage) -> Option<Vec<Document>> {
        let raw_page = RawPage {
            url: msg.url.clone(),
            final_url: msg.final_url.clone(),
            status: msg.status,
            headers: HashMap::new(),
            html: msg.html.clone(),
            content_type: msg.content_type.clone(),
            js_rendered: msg.js_rendered,
            fetched_at: chrono::Utc::now(),
            fetch_duration_ms: msg.fetch_duration_ms,
        };
        let mut document = w.parser.parse(&raw_page).unwrap();
        let features = features::page_features(&w.resolve_features(msg), indexed_url(msg));
        w.stamp(&mut document, msg);
        ContentWorker::filter_document(&mut document, &features);
        if features.schema_enabled() {
            if let Some(extractor) = w.schema_extractor_for(&features) {
                document.schema = features::extract_schema(&extractor, &msg.html);
            } else {
                let dom = scrapix_extractor::scraper::Html::parse_document(&msg.html);
                document.schema = scrapix_extractor::merge_microdata(
                    document.schema.take(),
                    features::microdata_from_dom(&dom),
                );
            }
        }
        if features.custom_selectors_enabled() {
            let config = features.custom_selectors.as_ref().unwrap();
            let dom = scrapix_extractor::scraper::Html::parse_document(&msg.html);
            let values: HashMap<String, serde_json::Value> = config
                .selectors
                .iter()
                .filter_map(|(field, def)| {
                    scrapix_extractor::combined_matches(&dom, def.selectors())
                        .map(|value| (field.clone(), value))
                })
                .collect();
            document.custom = (!values.is_empty()).then_some(values);
        }
        if document.content.as_ref().map_or(0, |c| c.len()) == 0 {
            return None;
        }
        if features.block_split_enabled() {
            let splitter = BlockSplitter::new(BlockConfig {
                include_hierarchy: true,
                extract_anchors: true,
                ..Default::default()
            });
            if let Ok(extracted) = splitter.split(&msg.html) {
                if extracted.count > 0 {
                    let mut used_ids = HashSet::new();
                    return Some(
                        extracted
                            .blocks
                            .iter()
                            .map(|block| {
                                ContentWorker::create_block_document(
                                    &document,
                                    block,
                                    &mut used_ids,
                                )
                            })
                            .collect(),
                    );
                }
            }
        }
        Some(vec![document])
    }

    /// Documents as JSON, without the parse timestamp.
    fn comparable(docs: Vec<Document>) -> Vec<serde_json::Value> {
        docs.into_iter()
            .map(|doc| {
                let mut value = serde_json::to_value(doc).unwrap();
                value.as_object_mut().unwrap().remove("crawled_at");
                value
            })
            .collect()
    }

    #[tokio::test]
    async fn one_dom_parse_indexes_the_same_documents_as_separate_parses() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = build_worker(&bus, &ms, &[]);
        let mut with_markdown = 0;
        let mut split_pages = 0;
        for (name, html) in [("article", ARTICLE), ("page", PAGE), ("short", TOO_SHORT)] {
            for (i, features) in feature_matrix().into_iter().enumerate() {
                let mut msg = page(&format!("https://a.test/docs/{name}"), 200, None);
                msg.html = html.to_string();
                msg.features = Some(features.clone());

                let expected = separate_parses(&w, &msg).map(comparable);
                let actual = match w.process_page(&msg).await {
                    PageOutcome::Index { docs, .. } => Some(comparable(docs)),
                    PageOutcome::Skipped(reason) => {
                        assert_eq!(reason, "no content");
                        None
                    }
                    PageOutcome::Failed(e) => panic!("{name} #{i}: {e}"),
                };
                assert_eq!(actual, expected, "{name} #{i}: {features:?}");

                if let Some(docs) = &actual {
                    let has_markdown = docs.iter().any(|d| !d["markdown"].is_null());
                    if !features.block_split_enabled() {
                        assert_eq!(has_markdown, features.markdown_enabled(), "{name} #{i}");
                    }
                    with_markdown += usize::from(has_markdown);
                    split_pages += usize::from(docs.len() > 1);
                }
            }
        }
        assert!(with_markdown > 0, "the matrix covers markdown documents");
        assert!(split_pages > 0, "the matrix covers block-split pages");
    }

    /// A block-split page with no block is indexed whole, with the markdown
    /// the parse skipped at first.
    #[tokio::test]
    async fn block_split_page_without_blocks_keeps_its_markdown() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        // Split on h5/h6 only: the article has none below its h3.
        let w = build_worker(
            &bus,
            &ms,
            &[
                "--enable-block-split",
                "--block-split-min-level",
                "5",
                "--block-split-max-level",
                "6",
                "--block-split-min-length",
                "100000",
            ],
        );
        let mut msg = page("https://a.test/docs/article", 200, None);
        msg.html = ARTICLE.to_string();
        msg.features = Some(FeaturesConfig {
            markdown: on(),
            block_split: on(),
            ..Default::default()
        });
        let PageOutcome::Index { docs, .. } = w.process_page(&msg).await else {
            panic!("page not indexed");
        };
        assert_eq!(docs.len(), 1, "indexed whole");
        let markdown = docs[0].markdown.as_deref().expect("markdown kept");
        let expected = w
            .parser
            .parse(&RawPage {
                url: msg.url.clone(),
                final_url: msg.final_url.clone(),
                status: 200,
                headers: HashMap::new(),
                html: msg.html.clone(),
                content_type: msg.content_type.clone(),
                js_rendered: false,
                fetched_at: chrono::Utc::now(),
                fetch_duration_ms: 1,
            })
            .unwrap();
        assert_eq!(Some(markdown), expected.markdown.as_deref());
        assert!(markdown.contains("Frontier\n---"), "{markdown}");
    }

    #[tokio::test]
    async fn a_panicking_parse_is_a_page_failure_not_a_worker_crash() {
        let slots = Semaphore::new(1);
        let failed: Result<(), String> = run_cpu_bound(&slots, || panic!("parser bug")).await;
        let error = failed.expect_err("a panic is reported");
        assert!(error.contains("panic"), "{error}");
        // The slot is free again and the next page parses.
        assert_eq!(run_cpu_bound(&slots, || 7).await, Ok(7));
    }

    #[tokio::test]
    async fn cpu_bound_work_is_bounded_by_its_slots() {
        let slots = Arc::new(Semaphore::new(2));
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut tasks = JoinSet::new();
        for _ in 0..8 {
            let (slots, running, peak) = (slots.clone(), running.clone(), peak.clone());
            tasks.spawn(async move {
                run_cpu_bound(&slots, move || {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    running.fetch_sub(1, Ordering::SeqCst);
                })
                .await
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.unwrap().unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }

    // ---- SCR-89: concurrent outcome publisher

    fn notice(i: usize, published: bool) -> (IndexedNotice, Arc<AtomicBool>) {
        let (ack, acked) = tracked_ack();
        let notice = IndexedNotice {
            job_id: "job-1".into(),
            event: CrawlEvent::DocumentSkipped {
                job_id: "job-1".into(),
                url: format!("https://a.test/{i}"),
                url_message_id: format!("m-{i}"),
                reason: if published { "ok" } else { "unpublished" }.into(),
                timestamp: 0,
            },
            metric: NoticeMetric::Indexed(2),
            ack,
            slot: None,
            accepted: None,
        };
        (notice, acked)
    }

    /// Whether the fake publisher "publishes" this event.
    fn publishable(event: &CrawlEvent) -> bool {
        !matches!(event, CrawlEvent::DocumentSkipped { reason, .. } if reason == "unpublished")
    }

    #[tokio::test]
    async fn publisher_is_concurrent_and_acks_only_published_pages() {
        const N: usize = 16;
        let (tx, rx) = mpsc::unbounded_channel();
        let metrics = Arc::new(WorkerMetrics::default());
        let pending = Arc::new(AtomicU64::new(0));
        // A publish only resolves once all N are in flight together: a
        // publisher that awaits one delivery at a time never gets there.
        let all_in_flight = Arc::new(tokio::sync::Barrier::new(N));
        let publisher = tokio::spawn(run_notice_publisher(
            rx,
            metrics.clone(),
            pending.clone(),
            N,
            move |_job_id: String, event: CrawlEvent| {
                let all_in_flight = all_in_flight.clone();
                async move {
                    all_in_flight.wait().await;
                    publishable(&event)
                }
            },
        ));

        let mut acks = Vec::new();
        for i in 0..N {
            let published = i % 4 != 0;
            let (notice, acked) = notice(i, published);
            pending.fetch_add(1, Ordering::AcqRel);
            tx.send(notice).unwrap();
            acks.push((published, acked));
        }
        assert!(
            ContentWorker::wait_until(Duration::from_secs(5), || {
                pending.load(Ordering::Acquire) == 0
            })
            .await,
            "every notice settles (published concurrently)"
        );
        for (i, (published, acked)) in acks.iter().enumerate() {
            assert_eq!(
                acked.load(Ordering::SeqCst),
                *published,
                "page {i}: acked if and only if its event was published"
            );
        }
        let published = acks.iter().filter(|(p, _)| *p).count() as u64;
        assert_eq!(
            metrics.documents_indexed.load(Ordering::Relaxed),
            2 * published,
            "only published pages are counted"
        );
        drop(tx);
        publisher.await.unwrap();
    }

    #[tokio::test]
    async fn publisher_keeps_at_most_max_in_flight_publishes() {
        const MAX: usize = 4;
        let (tx, rx) = mpsc::unbounded_channel();
        let pending = Arc::new(AtomicU64::new(0));
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut acks = Vec::new();
        for i in 0..32 {
            let (notice, acked) = notice(i, true);
            pending.fetch_add(1, Ordering::AcqRel);
            tx.send(notice).unwrap();
            acks.push(acked);
        }
        drop(tx);
        let (r, p) = (running.clone(), peak.clone());
        run_notice_publisher(
            rx,
            Arc::new(WorkerMetrics::default()),
            pending.clone(),
            MAX,
            move |_job_id: String, _event: CrawlEvent| {
                let (running, peak) = (r.clone(), p.clone());
                async move {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    true
                }
            },
        )
        .await;
        // The publisher returns once the channel is closed and drained.
        assert_eq!(pending.load(Ordering::Acquire), 0);
        assert!(acks.iter().all(|a| a.load(Ordering::SeqCst)));
        assert_eq!(peak.load(Ordering::SeqCst), MAX);
    }

    // ---- SCR-89: Meilisearch flushing

    #[test]
    fn flush_interval_defaults_to_one_second() {
        assert_eq!(flush_interval(None), Duration::from_millis(1000));
        assert_eq!(flush_interval(Some("250")), Duration::from_millis(250));
        assert_eq!(flush_interval(Some(" 5000 ")), Duration::from_millis(5000));
        assert_eq!(flush_interval(Some("0")), Duration::from_millis(50));
        assert_eq!(flush_interval(Some("soon")), Duration::from_millis(1000));
    }

    #[tokio::test]
    async fn a_slow_meilisearch_does_not_delay_the_other_tenants() {
        let fast = meilisearch(task_accepted()).await;
        let slow = meilisearch(task_accepted().set_delay(Duration::from_secs(3))).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &fast);

        let (slow_ack, slow_acked) = tracked_ack();
        let mut slow_page = page("https://slow.test/1", 200, None);
        slow_page.meilisearch_url = Some(slow.uri());
        w.handle_message(slow_page, slow_ack).await;
        let (fast_ack, fast_acked) = tracked_ack();
        w.handle_message(page("https://fast.test/1", 200, None), fast_ack)
            .await;

        // The tick starts both flushes and waits for neither.
        let started = Instant::now();
        w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
        assert!(started.elapsed() < Duration::from_secs(1), "tick blocked");
        // A second tick while the slow flush runs does not start another.
        w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;

        assert!(wait_for(&fast_acked).await, "fast tenant indexed");
        assert!(
            !slow_acked.load(Ordering::SeqCst),
            "the slow tenant is still waiting for its Meilisearch"
        );

        // Waiting for every storage takes the slowest one, once.
        w.flush_all_storages().await;
        assert!(wait_for(&slow_acked).await, "slow tenant indexed");
        let slow_batches = slow
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().ends_with("/documents"))
            .count();
        assert_eq!(slow_batches, 1, "the slow batch was sent once");
    }

    async fn cached_storages(w: &ContentWorker) -> usize {
        w.storage_cache.lock().await.len()
    }

    #[tokio::test]
    async fn idle_storages_are_evicted_only_once_empty() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);

        let (ack, acked) = tracked_ack();
        w.handle_message(page("https://a.test/1", 200, None), ack)
            .await;
        assert_eq!(cached_storages(&w).await, 1);

        // Idle "forever" but holding a buffered document: kept, and flushed.
        w.flush_tick(Duration::ZERO).await;
        assert_eq!(cached_storages(&w).await, 1, "a buffered document is kept");
        assert!(wait_for(&acked).await, "the buffered document is indexed");

        // Empty, but used recently: kept.
        w.flush_tick(Duration::from_secs(600)).await;
        assert_eq!(cached_storages(&w).await, 1);

        // Empty and idle: dropped (once the flush task let go of it).
        let mut evicted = false;
        for _ in 0..100 {
            w.flush_tick(Duration::ZERO).await;
            if cached_storages(&w).await == 0 {
                evicted = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(evicted, "idle storage dropped");

        // The next page of the job gets a fresh storage and is indexed.
        let (ack, acked) = tracked_ack();
        w.handle_message(page("https://a.test/2", 200, None), ack)
            .await;
        assert_eq!(cached_storages(&w).await, 1);
        w.flush_all_storages().await;
        assert!(wait_for(&acked).await);
    }

    // ---- Accepted pages, slow destinations and panics

    /// `page` with a validator, as a crawler sends it for a page it can ask
    /// for conditionally later.
    fn page_with_etag(url: &str, status: u16) -> RawPageMessage {
        let mut msg = page(url, status, None);
        msg.etag = Some("\"v1\"".into());
        msg
    }

    fn accepted_key(msg: &RawPageMessage) -> String {
        page_key(
            msg.account_id.as_deref(),
            msg.meilisearch_url.as_deref(),
            &msg.index_uid,
            &msg.url,
        )
    }

    fn failed_urls(events: &[CrawlEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                CrawlEvent::DocumentFailed { url, .. } => Some(url.as_str()),
                _ => None,
            })
            .collect()
    }

    /// A Meilisearch that accepts connections and never answers.
    async fn hanging_meilisearch() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                open.push(socket);
            }
        });
        uri
    }

    /// A page is recorded as accepted only once Meilisearch took its
    /// document, never when it was skipped or refused.
    #[tokio::test]
    async fn only_indexed_pages_are_recorded_as_accepted() {
        let ms = meilisearch(task_accepted()).await;
        let refusing = meilisearch(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "message": "bad document", "code": "invalid_document_id",
            "type": "invalid_request", "link": "https://docs.meilisearch.com"})))
        .await;
        let bus = ChannelBus::new();
        let mut w = build_worker(&bus, &ms, &[]);
        let accepted = Arc::new(AcceptedPages::memory());
        w.accepted_pages = Some(accepted.clone());
        let w = started(w);

        let indexed = page_with_etag("https://a.test/1", 200);
        let skipped = page_with_etag("https://a.test/2", 404);
        let mut refused = page_with_etag("https://a.test/3", 200);
        refused.meilisearch_url = Some(refusing.uri());
        let mut acks = Vec::new();
        for msg in [&indexed, &skipped, &refused] {
            let (ack, acked) = tracked_ack();
            w.handle_message(msg.clone(), ack).await;
            acks.push(acked);
        }
        assert_eq!(accepted.get(&accepted_key(&indexed)).await.unwrap(), None);
        w.flush_all_storages().await;
        for acked in &acks {
            assert!(wait_for(acked).await);
        }

        let record = accepted
            .get(&accepted_key(&indexed))
            .await
            .unwrap()
            .expect("recorded before the ack");
        assert_eq!(record.page_message_id, indexed.message_id);
        let sent = ms.received_requests().await.unwrap();
        let sent = sent
            .iter()
            .find(|r| r.url.path().ends_with("/documents"))
            .unwrap();
        let docs: Vec<serde_json::Value> = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(
            record.document_ids,
            vec![docs[0]["uid"].as_str().unwrap().to_string()]
        );
        for msg in [&skipped, &refused] {
            assert_eq!(accepted.get(&accepted_key(msg)).await.unwrap(), None);
        }
    }

    /// A tenant whose Meilisearch never answers does not keep the worker's
    /// `CONCURRENCY` slots from the other tenants' pages.
    #[tokio::test]
    async fn a_hanging_meilisearch_does_not_hold_the_other_tenants_pages() {
        let fast = meilisearch(task_accepted()).await;
        let hanging = hanging_meilisearch().await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(build_worker(&bus, &fast, &["--concurrency", "2"]));
        w.consumer.subscribe(&[topic_names::PAGES_RAW]).unwrap();
        let producer = AnyProducer::from(bus.producer());
        for n in 0..6 {
            let mut msg = page(&format!("https://hanging.test/{n}"), 200, None);
            msg.meilisearch_url = Some(hanging.clone());
            producer
                .send(topic_names::PAGES_RAW, None, &msg)
                .await
                .unwrap();
        }
        let last = page("https://fast.test/1", 200, None);
        producer
            .send(topic_names::PAGES_RAW, None, &last)
            .await
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let running = tokio::spawn(w.clone().process_messages(stop.clone()));

        // Well under one Meilisearch request timeout (30 s).
        let mut indexed = false;
        let deadline = Instant::now() + Duration::from_secs(12);
        while !indexed && Instant::now() < deadline {
            w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
            indexed = drain::<CrawlEvent>(&events)
                .await
                .iter()
                .any(|e| matches!(e, CrawlEvent::DocumentIndexed { url, .. } if *url == last.url));
        }
        stop.store(true, Ordering::Relaxed);
        running.abort();
        assert!(indexed, "the other tenant's page is indexed");
    }

    /// Put a storage for `msg` in the worker's cache with no room left in
    /// memory; what is returned takes it.
    async fn full_storage(
        w: &ContentWorker,
        msg: &RawPageMessage,
        ms: &MockServer,
    ) -> (Arc<MeilisearchStorage>, Reserved) {
        let storage = Arc::new(
            MeilisearchStorageBuilder::new(ms.uri(), "idx")
                .batch_size(1)
                .stalled_after(Duration::ZERO)
                .configurations(w.configurations.clone())
                .backpressure_timeout(w.outage_timeout)
                .connect()
                .unwrap(),
        );
        let waiting = Arc::new(WaitingPages::new(
            w.waiting_space.clone(),
            w.spool_space.clone(),
        ));
        let room = waiting.memory.count(MAX_WAITING_BYTES / 2);
        w.storage_cache.lock().await.insert(
            w.storage_key(msg),
            CachedStorage {
                storage: storage.clone(),
                waiting,
                last_used: Instant::now(),
                flushing: Arc::new(AtomicBool::new(false)),
                following: Arc::new(AtomicBool::new(false)),
            },
        );
        // Meilisearch does not answer.
        assert!(storage.flush().await.is_ok(), "nothing to send");
        storage
            .add_document_to_index(
                Document::new("https://a.test/x", "a.test"),
                "idx",
                Ack::noop(),
            )
            .await
            .unwrap();
        assert!(storage.is_stalled());
        (storage, room)
    }

    /// While a Meilisearch is down, the pages that do not fit in memory wait
    /// on disk, un-acked, without holding the handlers; they are all indexed
    /// when it is back.
    #[tokio::test]
    async fn an_outage_keeps_the_backlog_and_frees_the_handlers() {
        let ms = MockServer::start().await;
        let down = Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(503))
            .with_priority(1)
            .mount_as_scoped(&ms)
            .await;
        mount_meilisearch(&ms, task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = started(build_worker(&bus, &ms, &["--concurrency", "2"]));
        let first = page("https://a.test/0", 200, None);
        let (_storage, room) = full_storage(&w, &first, &ms).await;
        w.consumer.subscribe(&[topic_names::PAGES_RAW]).unwrap();
        let producer = AnyProducer::from(bus.producer());
        for n in 0..40 {
            producer
                .send(
                    topic_names::PAGES_RAW,
                    None,
                    &page(&format!("https://a.test/{n}"), 200, None),
                )
                .await
                .unwrap();
        }
        let other = meilisearch(task_accepted()).await;
        let mut last = page("https://other.test/1", 200, None);
        last.meilisearch_url = Some(other.uri());
        producer
            .send(topic_names::PAGES_RAW, None, &last)
            .await
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let running = tokio::spawn(w.clone().process_messages(stop.clone()));

        // The other tenant's page, behind the whole backlog, is indexed
        // during the outage, and no page fails.
        let mut seen: Vec<CrawlEvent> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while indexed_count(&seen) == 0 && Instant::now() < deadline {
            w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
            seen.extend(drain::<CrawlEvent>(&events).await);
        }
        assert_eq!(indexed_count(&seen), 1, "{seen:?}");
        assert!(failed_urls(&seen).is_empty(), "{seen:?}");
        let used = ContentWorker::wait_until(Duration::from_secs(5), || {
            w.metrics.active_processors.load(Ordering::Acquire) == 0
        })
        .await;
        assert!(used, "no handler waits for the stalled Meilisearch");

        // Meilisearch is back.
        drop(down);
        drop(room);
        let deadline = Instant::now() + Duration::from_secs(30);
        while indexed_count(&seen) < 41 && Instant::now() < deadline {
            w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
            seen.extend(drain::<CrawlEvent>(&events).await);
        }
        stop.store(true, Ordering::Relaxed);
        running.abort();
        assert_eq!(indexed_count(&seen), 41);
        assert!(failed_urls(&seen).is_empty(), "{seen:?}");
    }

    fn no_disk() -> Arc<SpoolSpace> {
        Arc::new(SpoolSpace::new(std::env::temp_dir(), 0))
    }

    /// Give the worker a reader of [`PAGES_WAITING`].
    fn with_waiting_topic(w: &mut ContentWorker, bus: &ChannelBus) {
        let consumer = AnyConsumer::from(bus.consumer());
        consumer.subscribe(&[PAGES_WAITING]).unwrap();
        w.waiting_consumer = Some(Arc::new(consumer));
    }

    /// How many messages were sent to `topic`.
    async fn sent_to(bus: &ChannelBus, topic: &str) -> i64 {
        let producer = AnyProducer::from(bus.producer());
        producer.send(topic, None, &()).await.unwrap().1
    }

    /// With no disk space either, the pages for a Meilisearch that does not
    /// answer wait on a topic of their own, or go around on the raw one
    /// without it: none fails, the other tenants' pages get through, and all
    /// are indexed when it is back. Each page is processed (AI, OCR) once.
    #[tokio::test]
    async fn without_disk_space_pages_wait_on_a_topic() {
        for (concurrency, own_topic) in [("1", true), ("4", true), ("4", false)] {
            let ms = MockServer::start().await;
            let down = Mock::given(wiremock::matchers::any())
                .respond_with(ResponseTemplate::new(503))
                .with_priority(1)
                .mount_as_scoped(&ms)
                .await;
            mount_meilisearch(&ms, task_accepted()).await;
            let bus = ChannelBus::new();
            let events = events_reader(&bus);
            let mut w = build_worker(&bus, &ms, &["--concurrency", concurrency]);
            w.spool_space = no_disk();
            if own_topic {
                with_waiting_topic(&mut w, &bus);
            }
            let w = started(w);
            let first = page("https://a.test/0", 200, None);
            let (_storage, room) = full_storage(&w, &first, &ms).await;
            w.consumer.subscribe(&[topic_names::PAGES_RAW]).unwrap();
            let producer = AnyProducer::from(bus.producer());
            let other = meilisearch(task_accepted()).await;
            for n in 0..11 {
                let mut msg = page(&format!("https://a.test/{n}"), 200, None);
                if n == 10 {
                    msg.meilisearch_url = Some(other.uri());
                }
                producer
                    .send(topic_names::PAGES_RAW, None, &msg)
                    .await
                    .unwrap();
            }
            let stop = Arc::new(AtomicBool::new(false));
            let running = tokio::spawn(w.clone().process_messages(stop.clone()));
            let waiting = tokio::spawn(w.clone().process_waiting(stop.clone()));

            let mut seen: Vec<CrawlEvent> = Vec::new();
            // Long enough to go around more than once after the other
            // tenant's page went through.
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
                seen.extend(drain::<CrawlEvent>(&events).await);
            }
            assert_eq!(indexed_count(&seen), 1, "{seen:?}");
            assert!(failed_urls(&seen).is_empty(), "{seen:?}");

            drop(down);
            drop(room);
            let deadline = Instant::now() + Duration::from_secs(30);
            while indexed_count(&seen) < 11 && Instant::now() < deadline {
                w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
                seen.extend(drain::<CrawlEvent>(&events).await);
            }
            stop.store(true, Ordering::Relaxed);
            running.abort();
            waiting.abort();
            assert_eq!(indexed_count(&seen), 11, "once each");
            if own_topic {
                assert_eq!(sent_to(&bus, topic_names::PAGES_RAW).await, 11);
                // Those that do not keep a handler go around every 3 s.
                let sent = sent_to(&bus, PAGES_WAITING).await;
                assert!((10..=60).contains(&sent), "{sent} sent for 10 pages");
            }
            assert!(failed_urls(&seen).is_empty(), "{seen:?}");
            let processed = w.metrics.pages_succeeded.load(Ordering::Relaxed);
            assert_eq!(processed, 11, "each page is processed once");
        }
    }

    /// The pages of one destination do not keep the others on the waiting
    /// topic: they go around, no faster than [`WAITING_BYTES_PER_SEC`].
    #[tokio::test]
    async fn waiting_pages_let_the_next_ones_through() {
        let down = meilisearch(ResponseTemplate::new(503)).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let mut w = build_worker(&bus, &down, &[]);
        w.spool_space = no_disk();
        w.waiting_round = Duration::from_millis(500);
        with_waiting_topic(&mut w, &bus);
        let w = started(w);
        let first = page("https://a.test/0", 200, None);
        let (_storage, _room) = full_storage(&w, &first, &down).await;
        let (ack, acked) = tracked_ack();
        w.handle_message(first, ack).await;
        assert!(acked.load(Ordering::SeqCst), "it is on the topic");
        assert_eq!(w.metrics.pages_succeeded.load(Ordering::Relaxed), 0);

        let up = meilisearch(task_accepted()).await;
        let producer = AnyProducer::from(bus.producer());
        for n in 1..=(2 * WAITING_HANDLERS) {
            let msg = page(&format!("https://a.test/{n}"), 200, None);
            producer.send(PAGES_WAITING, None, &msg).await.unwrap();
        }
        let mut last = page("https://other.test/1", 200, None);
        last.meilisearch_url = Some(up.uri());
        producer.send(PAGES_WAITING, None, &last).await.unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let waiting = tokio::spawn(w.clone().process_waiting(stop.clone()));

        let mut seen: Vec<CrawlEvent> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        while seen.is_empty() && Instant::now() < deadline {
            w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
            seen.extend(drain::<CrawlEvent>(&events).await);
        }
        stop.store(true, Ordering::Relaxed);
        waiting.abort();
        assert_eq!(indexed_count(&seen), 1, "{seen:?}");
        assert_eq!(w.metrics.pages_succeeded.load(Ordering::Relaxed), 1);

        // Two pages of half a second each, one after the other.
        let mut big = page("https://a.test/big", 200, None);
        big.html = "x".repeat(WAITING_BYTES_PER_SEC as usize / 2);
        let started = Instant::now();
        let long_ago = Some(now_ms() - 60_000);
        tokio::join!(
            w.turn_to_go_around(&big, long_ago),
            w.turn_to_go_around(&big, long_ago)
        );
        assert!(started.elapsed() >= Duration::from_secs(1));
        // From the raw topic, at once.
        let started = Instant::now();
        w.turn_to_go_around(&big, None).await;
        assert!(started.elapsed() < Duration::from_millis(400));
    }

    /// The whole worker reads both topics, and stops while pages wait.
    #[tokio::test]
    async fn a_running_worker_indexes_the_waiting_pages() {
        let ms = meilisearch(task_accepted()).await;
        let down = meilisearch(ResponseTemplate::new(503)).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let mut w = build_worker(&bus, &ms, &[]);
        w.spool_space = no_disk();
        with_waiting_topic(&mut w, &bus);
        let w = Arc::new(w);
        w.consumer.subscribe(&[topic_names::PAGES_RAW]).unwrap();
        let mut stuck = page("https://down.test/1", 200, None);
        stuck.meilisearch_url = Some(down.uri());
        let (_storage, _room) = full_storage(&w, &stuck, &down).await;
        let producer = AnyProducer::from(bus.producer());
        let waiting = page("https://a.test/1", 200, None);
        producer.send(PAGES_WAITING, None, &waiting).await.unwrap();
        producer
            .send(topic_names::PAGES_RAW, None, &stuck)
            .await
            .unwrap();
        let running = {
            let w = w.clone();
            tokio::spawn(async move { w.run().await })
        };
        let mut seen: Vec<CrawlEvent> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while seen.is_empty() && Instant::now() < deadline {
            seen.extend(drain::<CrawlEvent>(&events).await);
        }
        assert_eq!(indexed_count(&seen), 1, "{seen:?}");
        tokio::time::sleep(Duration::from_secs(2)).await;
        // Nothing but a page read from the waiting topic: still not idle.
        assert!(w.in_hand.is_empty());
        assert_ne!(w.activity(), w.activity());
        w.shutdown.store(true, Ordering::Relaxed);
        let stopped = tokio::time::timeout(Duration::from_secs(20), running).await;
        assert!(stopped.is_ok(), "a waiting page does not hold the shutdown");
        seen.extend(drain::<CrawlEvent>(&events).await);
        assert!(failed_urls(&seen).is_empty(), "{seen:?}");
    }

    /// One stuck destination leaves handlers to the others: their pages do
    /// not wait for a whole round.
    #[tokio::test]
    async fn a_stuck_destination_does_not_hold_every_waiting_handler() {
        let down = meilisearch(ResponseTemplate::new(503)).await;
        let up = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let mut w = build_worker(&bus, &down, &[]);
        w.spool_space = no_disk();
        w.waiting_round = Duration::from_secs(20);
        with_waiting_topic(&mut w, &bus);
        let w = started(w);
        let first = page("https://a.test/0", 200, None);
        let (_storage, _room) = full_storage(&w, &first, &down).await;
        let producer = AnyProducer::from(bus.producer());
        for n in 0..(3 * WAITING_HANDLERS) {
            let msg = page(&format!("https://a.test/{n}"), 200, None);
            producer.send(PAGES_WAITING, None, &msg).await.unwrap();
        }
        let mut last = page("https://other.test/1", 200, None);
        last.meilisearch_url = Some(up.uri());
        producer.send(PAGES_WAITING, None, &last).await.unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let waiting = tokio::spawn(w.clone().process_waiting(stop.clone()));

        let mut seen: Vec<CrawlEvent> = Vec::new();
        let started = Instant::now();
        while seen.is_empty() && started.elapsed() < Duration::from_secs(12) {
            w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
            seen.extend(drain::<CrawlEvent>(&events).await);
        }
        stop.store(true, Ordering::Relaxed);
        waiting.abort();
        assert_eq!(indexed_count(&seen), 1, "well before the round is over");
    }

    /// The memory a waiting page takes is that of all its fields, as JSON
    /// text, until Meilisearch accepts it: pages with little text and much
    /// structured data (many small values) go to disk like the others, and
    /// the destinations share one limit.
    #[tokio::test]
    async fn structured_data_counts_in_the_memory_of_waiting_pages() {
        let bus = ChannelBus::new();
        let ms = meilisearch(ResponseTemplate::new(503)).await;
        let others = [
            meilisearch(ResponseTemplate::new(503)).await,
            meilisearch(ResponseTemplate::new(503)).await,
        ];
        let mut w = build_worker(&bus, &ms, &[]);
        const LIMIT: u64 = 16 * 1024 * 1024;
        w.waiting_space = Space::new(LIMIT, MIN_WAITING_BYTES);
        let w = started(w);
        let values = vec!["1"; 512 * 1024].join(",");
        let data = format!(
            r#"<script type="application/ld+json">{{"@type":"Product","sizes":[{values}]}}</script></head>"#
        );
        let msg = |n: usize, target: &MockServer| {
            let mut msg = page(&format!("https://a.test/{n}"), 200, None);
            assert!(msg.html.contains("</head>"));
            msg.html = msg.html.replacen("</head>", &data, 1);
            msg.meilisearch_url = Some(target.uri());
            msg
        };
        let PageOutcome::Index { docs, .. } = w.process_page(&msg(0, &ms)).await else {
            panic!("indexed");
        };
        let docs: Vec<_> = docs.iter().map(|d| JsonDocument::new(d).unwrap()).collect();
        let bytes = waiting_bytes(&docs);
        assert!(bytes >= values.len() as u64);

        let mut left = LIMIT;
        for target in [&ms, &others[0], &others[1]] {
            for n in 0..12 {
                w.handle_message(msg(n, target), tracked_ack().0).await;
            }
            let waiting = w.storage_cache.lock().await[&w.storage_key(&msg(0, target))]
                .waiting
                .clone();
            assert!(!waiting.spool.is_idle(), "the others are on disk");
            let used = w.waiting_space.used();
            let taken = used - (LIMIT - left);
            assert!(taken >= bytes, "each destination gets some");
            assert!(taken <= left / 2 + bytes, "{taken} of {left}");
            assert!(used <= LIMIT);
            left = LIMIT - used;
        }
    }

    /// Nothing is held any more once Meilisearch accepted the pages.
    #[tokio::test]
    async fn accepted_pages_give_their_memory_back() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let (ack, acked) = tracked_ack();
        w.handle_message(page("https://a.test/1", 200, None), ack)
            .await;
        assert!(w.waiting_space.used() > PAGE_OVERHEAD_BYTES);
        w.flush_all_storages().await;
        assert!(wait_for(&acked).await);
        assert_eq!(w.waiting_space.used(), 0);
    }

    /// A page that cannot be written to disk is not processed again: it stays
    /// in memory, and the next ones do not count on the disk.
    #[tokio::test]
    async fn a_failed_disk_write_keeps_the_page_in_memory() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let mut w = build_worker(&bus, &ms, &[]);
        w.spool_space = Arc::new(SpoolSpace::new("/dev/null/spool".into(), 1 << 30));
        with_waiting_topic(&mut w, &bus);
        let w = started(w);
        let first = page("https://a.test/0", 200, None);
        let waiting = w.storage_for(&first).await.unwrap().unwrap().1;
        let room = waiting.memory.count(MAX_WAITING_BYTES / 2);
        for n in 0..2 {
            w.handle_message(page(&format!("https://a.test/{n}"), 200, None), Ack::noop())
                .await;
        }
        assert_eq!(w.metrics.pages_succeeded.load(Ordering::Relaxed), 1);
        assert_eq!(sent_to(&bus, PAGES_WAITING).await, 1);
        drop(room);
        let started = Instant::now();
        while w.waiting_space.used() > 0 && started.elapsed() < Duration::from_secs(5) {
            w.flush_all_storages().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(w.waiting_space.used(), 0);
        assert!(
            ContentWorker::wait_until(Duration::from_secs(5), || {
                w.pending_notices.load(Ordering::Acquire) == 0
            })
            .await
        );
        let seen = drain::<CrawlEvent>(&events).await;
        assert_eq!(indexed_count(&seen), 1, "{seen:?}");
    }

    /// A worker restarted during an outage loses no page, with or without
    /// disk space: each is redelivered, or on a topic.
    #[tokio::test]
    async fn a_restart_during_an_outage_loses_no_page() {
        for (disk, topic_name) in [
            (true, PAGES_WAITING),
            (false, PAGES_WAITING),
            (false, topic_names::PAGES_RAW),
        ] {
            let ms = meilisearch(ResponseTemplate::new(503)).await;
            let bus = ChannelBus::new();
            let events = events_reader(&bus);
            let topic = AnyConsumer::from(bus.consumer());
            topic.subscribe(&[topic_name]).unwrap();
            let mut w = build_worker(&bus, &ms, &["--concurrency", "4"]);
            if topic_name == PAGES_WAITING {
                with_waiting_topic(&mut w, &bus);
            }
            if !disk {
                w.spool_space = no_disk();
            }
            let w = started(w);
            let first = page("https://a.test/0", 200, None);
            let (_storage, _room) = full_storage(&w, &first, &ms).await;
            let mut handlers = JoinSet::new();
            let mut deliveries = Vec::new();
            for n in 0..8 {
                let msg = page(&format!("https://a.test/{n}"), 200, None);
                let (ack, acked) = tracked_ack();
                deliveries.push((msg.clone(), acked));
                let w = w.clone();
                handlers.spawn(async move { w.handle_message(msg, ack).await });
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            w.shutdown.store(true, Ordering::Relaxed);
            w.drain().await;
            while handlers.join_next().await.is_some() {}
            assert!(failed_urls(&drain(&events).await).is_empty());

            let mut left: Vec<RawPageMessage> = drain(&topic).await;
            assert_eq!(left.is_empty(), disk, "put back only without disk");
            left.extend(
                deliveries
                    .into_iter()
                    .filter(|(_, acked)| !acked.load(Ordering::SeqCst))
                    .map(|(msg, _)| msg),
            );
            let back = meilisearch(task_accepted()).await;
            let w = worker(&bus, &back);
            for msg in left {
                w.handle_message(msg, Ack::noop()).await;
            }
            w.flush_all_storages().await;
            let indexed: HashSet<String> = drain::<CrawlEvent>(&events)
                .await
                .into_iter()
                .filter_map(|e| match e {
                    CrawlEvent::DocumentIndexed { url, .. } => Some(url),
                    _ => None,
                })
                .collect();
            assert_eq!(indexed.len(), 8, "disk: {disk}, {indexed:?}");
        }
    }

    /// The copies of a page that was put back, delivered again after a
    /// restart, are not processed again: they go around while the page is in
    /// hand, and are only acked once it is indexed.
    #[tokio::test]
    async fn the_copies_of_a_page_are_processed_once() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let topic = AnyConsumer::from(bus.consumer());
        topic.subscribe(&[topic_names::PAGES_RAW]).unwrap();
        let w = worker(&bus, &ms);
        let msg = page("https://a.test/0", 200, None);
        let (ack, acked) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;
        let (copy_ack, copy_acked) = tracked_ack();
        w.handle_message(msg, copy_ack).await;
        assert!(copy_acked.load(Ordering::SeqCst));
        assert!(!acked.load(Ordering::SeqCst), "the page still waits");
        let mut around: Vec<RawPageMessage> = drain(&topic).await;
        assert_eq!(around.len(), 1, "the copy is on the topic again");

        w.flush_all_storages().await;
        assert!(wait_for(&acked).await);
        let (copy_ack, copy_acked) = tracked_ack();
        w.handle_message(around.remove(0), copy_ack).await;
        assert!(copy_acked.load(Ordering::SeqCst));
        assert!(drain::<RawPageMessage>(&topic).await.is_empty());
        assert_eq!(indexed_count(&drain(&events).await), 1);
        assert_eq!(w.metrics.pages_succeeded.load(Ordering::Relaxed), 1);
    }

    /// A worker whose pages all wait for a Meilisearch is not idle; one that
    /// holds none is.
    #[tokio::test]
    async fn the_idle_watchdog_leaves_waiting_pages_alone() {
        let ms = meilisearch(ResponseTemplate::new(503)).await;
        let bus = ChannelBus::new();
        let (waiting, idle) = (worker(&bus, &ms), worker(&bus, &ms));
        let first = page("https://a.test/0", 200, None);
        let (_storage, _room) = full_storage(&waiting, &first, &ms).await;
        let (ack, acked) = tracked_ack();
        waiting.handle_message(first, ack).await;
        assert_eq!(waiting.metrics.active_processors.load(Ordering::Acquire), 0);

        for w in [&waiting, &idle] {
            let watched = w.clone();
            spawn_idle_watchdog(move || watched.activity(), 0.01, w.shutdown.clone());
        }
        // The watchdog samples every 10 s at most.
        let stopped = ContentWorker::wait_until(Duration::from_secs(15), || {
            idle.shutdown.load(Ordering::Relaxed)
        })
        .await;
        assert!(stopped, "nothing to wait for");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!waiting.shutdown.load(Ordering::Relaxed));
        assert!(!acked.load(Ordering::SeqCst), "the page still waits");
    }

    /// Past the outage timeout, the pages waiting on disk fail and are acked,
    /// so that the job's accounting still balances; so do the next ones. The
    /// same goes for a Meilisearch that answers its index lookups only.
    #[tokio::test]
    async fn a_meilisearch_gone_for_good_fails_the_waiting_pages() {
        for lookups in [false, true] {
            let ms = MockServer::start().await;
            if lookups {
                Mock::given(method("GET"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "uid": "idx", "primaryKey": "uid",
                    "createdAt": "2026-01-01T00:00:00Z",
                    "updatedAt": "2026-01-01T00:00:00Z"})))
                    .mount(&ms)
                    .await;
            }
            Mock::given(wiremock::matchers::any())
                .respond_with(ResponseTemplate::new(503))
                .mount(&ms)
                .await;
            let bus = ChannelBus::new();
            let events = events_reader(&bus);
            let mut w = build_worker(&bus, &ms, &[]);
            // Longer than the time between two flush attempts.
            w.outage_timeout = Duration::from_secs(7);
            let w = started(w);
            let first = page("https://a.test/0", 200, None);
            let (_storage, _room) = full_storage(&w, &first, &ms).await;
            let mut acks = Vec::new();
            for n in 0..3 {
                let (ack, acked) = tracked_ack();
                w.handle_message(page(&format!("https://a.test/{n}"), 200, None), ack)
                    .await;
                acks.push(acked);
            }
            assert!(acks.iter().all(|a| !a.load(Ordering::SeqCst)));
            let deadline = Instant::now() + Duration::from_secs(14);
            while Instant::now() < deadline && acks.iter().any(|a| !a.load(Ordering::SeqCst)) {
                w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            // Not waited for: without flushes the clock would run out anyway.
            assert!(
                acks.iter().all(|a| a.load(Ordering::SeqCst)),
                "acked once reported"
            );
            let (ack, acked) = tracked_ack();
            w.handle_message(page("https://a.test/3", 200, None), ack)
                .await;
            assert!(wait_for(&acked).await);
            let events: Vec<CrawlEvent> = drain(&events).await;
            assert_eq!(failed_urls(&events).len(), 4, "{events:?}");
            assert_eq!(w.metrics.active_processors.load(Ordering::Acquire), 0);
        }
    }

    /// A worker that stops during an outage does not wait for it, and leaves
    /// the waiting pages un-acked and unreported: they are redelivered.
    #[tokio::test]
    async fn a_shutdown_during_an_outage_leaves_the_pages_unacked() {
        let ms = meilisearch(ResponseTemplate::new(503)).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        let first = page("https://a.test/0", 200, None);
        let (storage, room) = full_storage(&w, &first, &ms).await;
        let mut acks = Vec::new();
        // Two wait on disk, the next ones there or in memory.
        for n in 0..2 {
            let (ack, acked) = tracked_ack();
            w.handle_message(page(&format!("https://a.test/{n}"), 200, None), ack)
                .await;
            acks.push(acked);
        }
        drop(room);
        for n in 2..10 {
            let (ack, acked) = tracked_ack();
            w.handle_message(page(&format!("https://a.test/{n}"), 200, None), ack)
                .await;
            acks.push(acked);
        }
        assert!(storage.is_stalled());
        let waits = ContentWorker::wait_until(Duration::from_secs(5), || {
            w.metrics.active_processors.load(Ordering::Acquire) > 0
        });
        assert!(waits.await, "some wait for buffer space");

        w.shutdown.store(true, Ordering::Relaxed);
        let started = Instant::now();
        w.drain().await;
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(w.metrics.active_processors.load(Ordering::Acquire), 0);
        assert!(acks.iter().all(|a| !a.load(Ordering::SeqCst)));
        assert!(failed_urls(&drain(&events).await).is_empty());
    }

    /// A late page of an older job does not put its settings back, even with
    /// another batch size (so another storage).
    #[tokio::test]
    async fn an_older_job_does_not_take_the_index_settings_back() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let send = |job_id: &str, url: &str, batch_size: Option<u32>| {
            let spec = JobSpec {
                batch_size,
                index_settings: Some(scrapix_core::MeilisearchSettings {
                    searchable_attributes: Some(vec![job_id.to_string()]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut msg = page(url, 200, Some(spec));
            msg.job_id = job_id.to_string();
            let w = w.clone();
            async move { w.handle_message(msg, tracked_ack().0).await }
        };
        send("old", "https://a.test/1", Some(10)).await;
        send("new", "https://a.test/2", None).await;
        // The older job's storage was dropped in the meantime.
        w.storage_cache.lock().await.clear();
        send("old", "https://a.test/3", Some(10)).await;
        w.flush_all_storages().await;

        let sent: Vec<serde_json::Value> = ms
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PATCH")
            .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).unwrap())
            .map(|body| body["searchableAttributes"][0].clone())
            .collect();
        assert_eq!(sent, vec!["old", "new"]);
    }

    #[test]
    fn the_outage_timeout_defaults_to_fifteen_minutes() {
        let secs = |raw| outage_timeout(raw).as_secs();
        assert_eq!(secs(None), 900);
        assert_eq!(secs(Some(" 60 ")), 60);
        assert_eq!(secs(Some("0")), 900);
        assert_eq!(secs(Some("soon")), 900);
    }

    /// A panic while a page is processed or indexed ends in one
    /// `DocumentFailed` and an ack, and the page is no longer counted as
    /// being processed; the pages after it are indexed.
    #[tokio::test]
    async fn a_panicking_page_is_reported_and_acked() {
        let ms = meilisearch(task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        for url in [
            "https://a.test/panic-processing",
            "https://a.test/panic-indexing",
        ] {
            let (ack, acked) = tracked_ack();
            w.handle_message(page(url, 200, None), ack).await;
            assert!(wait_for(&acked).await, "{url} acked");
            let events: Vec<CrawlEvent> = drain(&events).await;
            assert_eq!(failed_urls(&events), vec![url]);
            assert_eq!(w.metrics.active_processors.load(Ordering::Acquire), 0);
        }
        let (ack, acked) = tracked_ack();
        w.handle_message(page("https://a.test/ok", 200, None), ack)
            .await;
        w.flush_all_storages().await;
        assert!(wait_for(&acked).await);
    }

    // ---- What happens to documents once accepted

    /// A Meilisearch index that applies what it accepts, unless `broken`.
    #[derive(Default)]
    struct FakeIndex {
        docs: parking_lot::Mutex<std::collections::BTreeMap<String, serde_json::Value>>,
        broken: AtomicBool,
        /// The settings of the job are not applied yet.
        unfilterable: AtomicBool,
    }

    impl FakeIndex {
        async fn start(self: &Arc<Self>) -> MockServer {
            let ms = MockServer::start().await;
            let index = self.clone();
            Mock::given(method("POST"))
                .and(path_regex(r"^/indexes/[^/]+/documents$"))
                .respond_with(move |req: &wiremock::Request| {
                    if !index.broken.load(Ordering::SeqCst) {
                        let docs: Vec<serde_json::Value> = req.body_json().unwrap();
                        let mut stored = index.docs.lock();
                        for doc in docs {
                            stored.insert(doc["uid"].as_str().unwrap().to_string(), doc);
                        }
                    }
                    task_accepted()
                })
                .mount(&ms)
                .await;
            let index = self.clone();
            Mock::given(method("POST"))
                .and(path_regex(r"^/indexes/[^/]+/documents/fetch$"))
                .respond_with(move |req: &wiremock::Request| {
                    let query: serde_json::Value = req.body_json().unwrap();
                    if index.unfilterable.load(Ordering::SeqCst) && query["filter"].is_string() {
                        return ResponseTemplate::new(400).set_body_json(serde_json::json!({
                            "message": "Attribute `parent_document_id` is not filterable.",
                            "code": "invalid_document_filter", "type": "invalid_request",
                            "link": "https://docs.meilisearch.com"}));
                    }
                    let results: Vec<serde_json::Value> = index
                        .docs
                        .lock()
                        .values()
                        .filter(|doc| Self::matches(query["filter"].as_str().unwrap(), doc))
                        .cloned()
                        .collect();
                    let total = results.len();
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "results": results, "limit": 1000, "offset": 0, "total": total}))
                })
                .mount(&ms)
                .await;
            let index = self.clone();
            Mock::given(method("POST"))
                .and(path_regex(r"^/indexes/[^/]+/documents/delete$"))
                .respond_with(move |req: &wiremock::Request| {
                    let query: serde_json::Value = req.body_json().unwrap();
                    let filter = query["filter"].as_str().unwrap();
                    index
                        .docs
                        .lock()
                        .retain(|_, doc| !Self::matches(filter, doc));
                    task_accepted()
                })
                .mount(&ms)
                .await;
            let index = self.clone();
            Mock::given(method("GET"))
                .and(path("/tasks"))
                .respond_with(move |_: &wiremock::Request| {
                    let mut task = serde_json::json!({
                        "uid": 1, "indexUid": "idx", "status": "succeeded",
                        "type": "documentAdditionOrUpdate",
                        "details": {"receivedDocuments": 1, "indexedDocuments": 1},
                        "canceledBy": null, "error": null, "duration": "PT1S",
                        "enqueuedAt": "2026-01-01T00:00:00Z",
                        "startedAt": "2026-01-01T00:00:00Z",
                        "finishedAt": "2026-01-01T00:00:00Z"});
                    if index.broken.load(Ordering::SeqCst) {
                        task["status"] = "failed".into();
                        task["error"] = serde_json::json!({
                            "message": "The embedder is broken.", "code": "vector_embedding_error",
                            "type": "invalid_request", "link": "https://docs.meilisearch.com"});
                    }
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "results": [task], "total": 1, "limit": 20, "from": 1, "next": null}))
                })
                .mount(&ms)
                .await;
            mount_meilisearch(&ms, task_accepted()).await;
            ms
        }

        /// The two filters the worker sends: a scope, then pages or, joined
        /// by OR, a page and jobs.
        fn matches(filter: &str, doc: &serde_json::Value) -> bool {
            let is = |name: &str, clause: &str| {
                clause.contains(name)
                    && clause.contains(&format!("\"{}\"", doc[name].as_str().unwrap_or("-")))
            };
            let (scope, pages) = filter.split_once(" AND ").unwrap();
            is("_crawl_scope", scope)
                && pages.split(" OR ").any(|section| {
                    let (page, jobs) = section.split_once(" AND ").unwrap_or((section, ""));
                    is("parent_document_id", page) && (jobs.is_empty() || is("_crawl_job_id", jobs))
                })
        }

        /// The headings and titles of the documents, by job.
        fn sections(&self) -> Vec<(String, String)> {
            let text = |v: &serde_json::Value| v.as_str().unwrap_or("page").to_string();
            let docs = self.docs.lock();
            let mut all: Vec<_> = docs
                .values()
                .map(|d| (text(&d["_crawl_job_id"]), text(&d["anchor"])))
                .collect();
            all.sort();
            all
        }
    }

    /// `url` split into the blocks `sections` (whole when there is none).
    fn split_page(url: &str, job: &str, sections: &[&str]) -> RawPageMessage {
        let mut msg = page(
            url,
            200,
            Some(JobSpec {
                crawl_scope: Some("scope".into()),
                ..Default::default()
            }),
        );
        msg.job_id = job.into();
        if sections.is_empty() {
            return msg;
        }
        let blocks: String = sections
            .iter()
            .map(|h| {
                format!(
                    "<h2 id=\"{h}\">{h}</h2><p>Section {h} has a long enough paragraph to be \
                     kept as its own block by the splitter, well over fifty characters.</p>"
                )
            })
            .collect();
        msg.html =
            format!("<html><head><title>T</title></head><body><main>{blocks}</main></body></html>");
        msg.features = Some(FeaturesConfig {
            block_split: Some(FeatureToggle {
                enabled: true,
                include_pages: vec![],
                exclude_pages: vec![],
            }),
            ..Default::default()
        });
        msg
    }

    async fn index_now(w: &Arc<ContentWorker>, msg: RawPageMessage) {
        let (ack, acked) = tracked_ack();
        w.handle_message(msg, ack).await;
        w.flush_all_storages().await;
        assert!(wait_for(&acked).await);
    }

    /// Run the periodic flush until `cond` holds, for `secs` at most.
    async fn tick_until(w: &ContentWorker, secs: u64, cond: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !cond() && Instant::now() < deadline {
            w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        cond()
    }

    fn owned(sections: &[(&str, &str)]) -> Vec<(String, String)> {
        sections
            .iter()
            .map(|(job, s)| (job.to_string(), s.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn sections_a_page_no_longer_has_leave_the_index() {
        let index = Arc::new(FakeIndex::default());
        let ms = index.start().await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let (url, other) = ("https://a.test/pricing", "https://a.test/about");
        index_now(&w, split_page(other, "old", &["team"])).await;
        index_now(&w, split_page(url, "old", &["starter", "legacy"])).await;
        // The same page, indexed whole: maybe by another crawl config.
        index_now(&w, split_page(url, "whole", &[])).await;
        // Another crawl's section of the same page.
        let mut foreign = split_page(url, "foreign", &["foreign"]);
        foreign.job.as_mut().unwrap().crawl_scope = Some("other-scope".into());
        index_now(&w, foreign).await;

        index_now(&w, split_page(url, "new", &["starter"])).await;

        let expected = owned(&[
            ("foreign", "foreign"),
            ("new", "starter"),
            ("old", "team"),
            ("whole", "page"),
        ]);
        tick_until(&w, 10, || index.sections() == expected).await;
        assert_eq!(index.sections(), expected);
    }

    /// A page fetched before another one is processed after it (redelivered,
    /// or held back by its Meilisearch).
    #[tokio::test]
    async fn a_page_processed_late_leaves_the_sections_fetched_since() {
        let index = Arc::new(FakeIndex::default());
        let ms = index.start().await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let url = "https://a.test/pricing";
        let late = split_page(url, "first", &["starter"]);
        let mut newer = split_page(url, "second", &["starter", "added"]);
        newer.fetched_at = late.fetched_at + 1_000;
        index_now(&w, newer).await;
        index_now(&w, late).await;

        let expected = owned(&[("first", "starter"), ("second", "added")]);
        assert!(!tick_until(&w, 8, || index.sections() != expected).await);
    }

    /// Until its old sections are gone a page is not known as indexed: the
    /// next crawl fetches it in full if this worker stops.
    #[tokio::test]
    async fn a_split_page_is_recorded_once_its_old_sections_are_gone() {
        let index = Arc::new(FakeIndex::default());
        let ms = index.start().await;
        let bus = ChannelBus::new();
        let mut w = build_worker(&bus, &ms, &[]);
        let accepted = Arc::new(AcceptedPages::memory());
        w.accepted_pages = Some(accepted.clone());
        let w = started(w);
        let url = "https://a.test/pricing";
        index_now(&w, split_page(url, "old", &["starter", "legacy"])).await;
        let mut msg = split_page(url, "new", &["starter"]);
        msg.etag = Some("\"e\"".into());
        msg.fetched_at += 1_000;
        let key = accepted_key(&msg);
        index_now(&w, msg.clone()).await;
        assert_eq!(accepted.get(&key).await.unwrap(), None);

        let deadline = Instant::now() + Duration::from_secs(25);
        let record = loop {
            w.flush_tick(STORAGE_IDLE_EVICT_AFTER).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let record = accepted.get(&key).await.unwrap();
            if record.is_some() || Instant::now() > deadline {
                break record;
            }
        };
        assert_eq!(index.sections(), owned(&[("new", "starter")]));
        let record = record.expect("recorded");
        assert_eq!(record.page_message_id, msg.message_id);
        assert_eq!(record.document_ids.len(), 1);
    }

    #[tokio::test]
    async fn old_sections_stay_while_the_new_ones_are_not_in_the_index() {
        let index = Arc::new(FakeIndex::default());
        let ms = index.start().await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let url = "https://a.test/pricing";
        index_now(&w, split_page(url, "old", &["starter", "legacy"])).await;
        index.broken.store(true, Ordering::SeqCst);
        index_now(&w, split_page(url, "new", &["starter"])).await;

        let before = owned(&[("old", "legacy"), ("old", "starter")]);
        assert!(!tick_until(&w, 8, || index.sections() != before).await);
    }

    #[tokio::test]
    async fn old_sections_are_deleted_once_they_can_be_looked_for() {
        let index = Arc::new(FakeIndex::default());
        let ms = index.start().await;
        let bus = ChannelBus::new();
        let w = worker(&bus, &ms);
        let url = "https://a.test/pricing";
        index_now(&w, split_page(url, "old", &["starter", "legacy"])).await;
        index.unfilterable.store(true, Ordering::SeqCst);
        index_now(&w, split_page(url, "new", &["starter"])).await;

        let expected = owned(&[("new", "starter")]);
        assert!(!tick_until(&w, 7, || index.sections() == expected).await);
        index.unfilterable.store(false, Ordering::SeqCst);
        assert!(tick_until(&w, 20, || index.sections() == expected).await);
    }

    #[tokio::test]
    async fn documents_refused_after_being_accepted_are_a_job_warning() {
        let index = Arc::new(FakeIndex::default());
        index.broken.store(true, Ordering::SeqCst);
        let ms = index.start().await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        index_now(&w, page("https://a.test/1", 200, None)).await;
        tick_until(&w, 3, || false).await;
        index_now(&w, page("https://a.test/2", 200, None)).await;
        tick_until(&w, 3, || false).await;

        let warnings: Vec<String> = drain::<CrawlEvent>(&events)
            .await
            .into_iter()
            .filter_map(|e| match e {
                CrawlEvent::JobWarning {
                    job_id, message, ..
                } if job_id == "job-1" => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("The embedder is broken."),
            "{warnings:?}"
        );
    }

    /// Every document would fail: said before any task is read.
    #[tokio::test]
    async fn an_index_with_another_primary_key_is_a_job_warning() {
        let ms = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/indexes/idx"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "uid": "idx", "primaryKey": "id",
                "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z"})))
            .mount(&ms)
            .await;
        mount_meilisearch(&ms, task_accepted()).await;
        let bus = ChannelBus::new();
        let events = events_reader(&bus);
        let w = worker(&bus, &ms);
        index_now(&w, page("https://a.test/1", 200, None)).await;
        tick_until(&w, 1, || false).await;
        let events: Vec<CrawlEvent> = drain(&events).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, CrawlEvent::JobWarning { message, .. }
                if message.contains("primary key `id`"))),
            "{events:?}"
        );
    }
}
