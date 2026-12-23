//! Meilisearch storage backend
//!
//! Primary storage for documents with full-text search, metadata, and vector capabilities.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use meilisearch_sdk::{
    client::{Client, SwapIndexes},
    documents::{DocumentDeletionQuery, DocumentsQuery},
    indexes::Index,
    request::{HttpClient, Method},
    reqwest::ReqwestClient,
    settings::{PaginationSetting, Settings},
    task_info::TaskInfo,
    tasks::TasksSearchQuery,
};
use tracing::{debug, error, info, instrument, warn};

use scrapix_core::config::{FeaturesConfig, MeilisearchSettings};
use scrapix_core::crawl_scope::{CRAWL_JOB_ID_FIELD, CRAWL_SCOPE_FIELD};
use scrapix_core::{Ack, CrawlScope, Document, JobSpec, Result, ScrapixError, StalePages};

use crate::follow_up::{FollowUp, FollowedUp};

/// Field of a section's document holding the uid of its page.
pub(crate) const PARENT_DOCUMENT_ID_FIELD: &str = "parent_document_id";

/// Longest wait for the tasks an index had when a cleanup starts.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(600);

/// Default cap on the serialized size of one document-addition request
/// (20 MiB): well under Meilisearch's default payload limit (100 MB) and
/// small enough to be accepted within the request timeout.
pub const DEFAULT_MAX_BATCH_BYTES: usize = 20 * 1024 * 1024;

/// Meilisearch configuration
#[derive(Debug, Clone)]
pub struct MeilisearchConfig {
    /// Meilisearch URL
    pub url: String,
    /// API key
    pub api_key: Option<String>,
    /// Index UID
    pub index_uid: String,
    /// Primary key field
    pub primary_key: String,
    /// Searchable attributes
    pub searchable_attributes: Vec<String>,
    /// Filterable attributes
    pub filterable_attributes: Vec<String>,
    /// Sortable attributes
    pub sortable_attributes: Vec<String>,
    /// Displayed attributes (None = all)
    pub displayed_attributes: Option<Vec<String>>,
    /// Ranking rules
    pub ranking_rules: Option<Vec<String>>,
    /// Distinct attribute
    pub distinct_attribute: Option<String>,
    /// Max total hits for pagination
    pub max_total_hits: usize,
    /// Batch size for document indexing
    pub batch_size: usize,
    /// Largest serialized size (JSON bytes) of one document-addition
    /// request. A batch is cut at `batch_size` documents or at this many
    /// bytes, whichever comes first (a single larger document is still sent,
    /// alone).
    pub max_batch_bytes: usize,
    /// Timeout for each Meilisearch request (document batches, index
    /// lookups, settings). A timed-out request counts as a retryable failure.
    pub timeout: Duration,
    /// Longest a document waits while Meilisearch takes no batch; past it
    /// the document is rejected ("meilisearch backpressure timeout"),
    /// whether it is buffered or waits for buffer space.
    pub backpressure_timeout: Duration,
    /// How long requests must have failed without one document batch
    /// answered before [`MeilisearchStorage::is_stalled`] reports it.
    pub stalled_after: Duration,
}

impl Default for MeilisearchConfig {
    fn default() -> Self {
        Self {
            url: "http://localhost:7700".to_string(),
            api_key: None,
            index_uid: "documents".to_string(),
            primary_key: "uid".to_string(),
            searchable_attributes: vec![
                "title".to_string(),
                "content".to_string(),
                "h1".to_string(),
                "h2".to_string(),
                "h3".to_string(),
            ],
            filterable_attributes: vec![
                "domain".to_string(),
                "source".to_string(),
                "urls_tags".to_string(),
                "language".to_string(),
                "crawled_at".to_string(),
                "_crawl_job_id".to_string(),
                "_crawl_scope".to_string(),
            ],
            sortable_attributes: vec!["crawled_at".to_string()],
            displayed_attributes: None,
            ranking_rules: None,
            distinct_attribute: None,
            max_total_hits: 10000,
            batch_size: 1000,
            max_batch_bytes: DEFAULT_MAX_BATCH_BYTES,
            timeout: Duration::from_secs(30),
            backpressure_timeout: Duration::from_secs(60),
            stalled_after: Duration::from_secs(30),
        }
    }
}

/// How long pages leave an index configuration alone after a failed attempt.
/// Without it, each page of a job would wait for its own request timeout in
/// turn. A flush of the index's documents still retries it first.
const CONFIGURE_RETRY_AFTER: Duration = Duration::from_secs(5);

/// Reason given for the documents rejected after `backpressure_timeout`.
const BACKPRESSURE_TIMEOUT: &str = "meilisearch backpressure timeout";

/// Longest wait between two attempts to make room in a full buffer.
const MAX_FLUSH_BACKOFF: Duration = Duration::from_secs(10);

/// Called with the reason when Meilisearch permanently refused a document.
pub type RejectFn = Box<dyn FnOnce(String) + Send>;

/// Completion token of one buffered document: `accepted` fires once
/// Meilisearch accepted the batch containing it; `rejected` (if any) fires
/// instead when the batch was refused permanently (non-retryable 4xx) or the
/// document timed out waiting for buffer space. A retryable failure fires
/// neither (the document stays buffered).
pub struct DocAck {
    accepted: Ack,
    rejected: Option<RejectFn>,
    /// The job told when the document's task fails after it was accepted.
    job: Option<Arc<str>>,
}

impl DocAck {
    pub fn new(accepted: Ack) -> Self {
        Self {
            accepted,
            rejected: None,
            job: None,
        }
    }

    /// The job the document belongs to, see [`MeilisearchStorage::follow_up`].
    pub fn for_job(mut self, job_id: Arc<str>) -> Self {
        self.job = Some(job_id);
        self
    }

    /// Set the callback run when the document is permanently rejected.
    pub fn on_reject(mut self, f: impl FnOnce(String) + Send + 'static) -> Self {
        self.rejected = Some(Box::new(f));
        self
    }

    fn accept(self) {
        self.accepted.ack();
    }

    fn reject(self, reason: String) {
        if let Some(f) = self.rejected {
            f(reason);
        }
    }
}

impl From<Ack> for DocAck {
    fn from(ack: Ack) -> Self {
        Self::new(ack)
    }
}

/// A document as the JSON sent to Meilisearch. A [`Document`] holding many
/// small values takes many times the size of its JSON in memory, so documents
/// wait in this form.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct JsonDocument(Box<serde_json::value::RawValue>);

impl JsonDocument {
    pub fn new(doc: &Document) -> Result<Self> {
        serde_json::value::to_raw_value(doc)
            .map(Self)
            .map_err(|e| ScrapixError::Storage(format!("Failed to serialize a document: {e}")))
    }

    pub fn json(&self) -> &str {
        self.0.get()
    }
}

/// One buffered document with its completion token.
struct Pending {
    doc: JsonDocument,
    ack: DocAck,
}

impl Pending {
    /// Size in a JSON array payload: the document plus a separator.
    fn bytes(&self) -> usize {
        self.doc.json().len() + 1
    }
}

/// Documents buffered for one index, oldest first.
#[derive(Default)]
struct IndexBuffer {
    queue: VecDeque<Pending>,
    /// Sum of the queue's [`Pending::bytes`].
    bytes: usize,
}

impl IndexBuffer {
    fn push_back(&mut self, pending: Pending) {
        self.bytes += pending.bytes();
        self.queue.push_back(pending);
    }

    fn push_front(&mut self, pending: Pending) {
        self.bytes += pending.bytes();
        self.queue.push_front(pending);
    }

    /// Take the next batch: up to `max_docs` documents and `max_bytes`
    /// serialized bytes, always at least one document.
    fn take_batch(&mut self, max_docs: usize, max_bytes: usize) -> Vec<Pending> {
        let mut batch = Vec::new();
        let mut bytes = 0usize;
        while batch.len() < max_docs {
            let Some(next) = self.queue.front() else {
                break;
            };
            if !batch.is_empty() && bytes.saturating_add(next.bytes()) > max_bytes {
                break;
            }
            bytes = bytes.saturating_add(next.bytes());
            batch.extend(self.queue.pop_front());
        }
        self.bytes = self.bytes.saturating_sub(bytes);
        batch
    }
}

/// Number of bytes of `value` as JSON, counted without keeping them. A value
/// that does not serialize counts for what was written before the error.
pub fn json_len<T: serde::Serialize + ?Sized>(value: &T) -> usize {
    struct ByteCounter(usize);
    impl std::io::Write for ByteCounter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// Failed document tasks of one index over a period, and the documents
/// they carried (documents Meilisearch refused).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FailedTasks {
    pub tasks: u64,
    pub documents: u64,
}

/// Documents a failed `documentAdditionOrUpdate` task refused: those it
/// received minus any it still indexed (0 for any other task).
fn failed_task_documents(task: &meilisearch_sdk::tasks::Task) -> u64 {
    use meilisearch_sdk::tasks::{Task, TaskType};
    let Task::Failed { content } = task else {
        return 0;
    };
    match &content.task.update_type {
        TaskType::DocumentAdditionOrUpdate {
            details: Some(details),
        } => details
            .received_documents
            .saturating_sub(details.indexed_documents.unwrap_or(0)) as u64,
        _ => 0,
    }
}

/// Whether Meilisearch (or a proxy in front of it) refused a request for
/// its size: HTTP 413 / `payload_too_large`.
fn is_payload_too_large(e: &meilisearch_sdk::errors::Error) -> bool {
    use meilisearch_sdk::errors::{Error, ErrorCode};
    match e {
        Error::Meilisearch(m) => m.error_code == ErrorCode::PayloadTooLarge,
        Error::MeilisearchCommunication(c) => c.status_code == 413,
        _ => false,
    }
}

/// Whether a Meilisearch error will not go away by retrying the same
/// request: authentication / invalid-request errors and any non-retryable
/// 4xx (everything but 408 and 429). Network errors, timeouts, 5xx and
/// unparseable responses are retryable.
pub(crate) fn is_permanent(e: &meilisearch_sdk::errors::Error) -> bool {
    use meilisearch_sdk::errors::{Error, ErrorType};
    match e {
        Error::Meilisearch(m) => {
            matches!(m.error_type, ErrorType::Auth | ErrorType::InvalidRequest)
        }
        Error::MeilisearchCommunication(c) => {
            (400..500).contains(&c.status_code) && c.status_code != 408 && c.status_code != 429
        }
        Error::InvalidRequest | Error::CantUseWithoutApiKey(_) => true,
        _ => false,
    }
}

/// `filterable` plus the fields the Replace cleanup filters on
/// (`_crawl_job_id`, `_crawl_scope`); `None` when it already had them.
///
/// They go before the first object: Meilisearch applies the first entry that
/// matches a field, and a pattern may turn equality filters off.
fn with_cleanup_fields(mut filterable: Vec<serde_json::Value>) -> Option<Vec<serde_json::Value>> {
    let mut at = filterable
        .iter()
        .position(|f| !f.is_string())
        .unwrap_or(filterable.len());
    let before = filterable.len();
    for field in [CRAWL_JOB_ID_FIELD, CRAWL_SCOPE_FIELD] {
        if !filterable.iter().any(|f| f == field) {
            filterable.insert(at, field.into());
            at += 1;
        }
    }
    (filterable.len() > before).then_some(filterable)
}

/// The filterable attributes of `index` as Meilisearch wrote them: names, and
/// objects (`attributePatterns`, `features`) that are given back unchanged.
async fn filterable_attributes(
    index: &Index,
) -> std::result::Result<Vec<serde_json::Value>, meilisearch_sdk::errors::Error> {
    let method = Method::<(), ()>::Get { query: () };
    filterable_attributes_request(index, method, 200).await
}

/// Replace the filterable attributes of `index`.
async fn set_filterable_attributes(
    index: &Index,
    filterable: Vec<serde_json::Value>,
) -> std::result::Result<TaskInfo, meilisearch_sdk::errors::Error> {
    let method = Method::Put {
        query: (),
        body: filterable,
    };
    filterable_attributes_request(index, method, 202).await
}

async fn filterable_attributes_request<B, T>(
    index: &Index,
    method: Method<(), B>,
    expected_status: u16,
) -> std::result::Result<T, meilisearch_sdk::errors::Error>
where
    B: serde::Serialize + Send + Sync,
    T: serde::de::DeserializeOwned + Send + 'static,
{
    let url = format!(
        "{}/indexes/{}/settings/filterable-attributes",
        index.client.get_host(),
        index.uid
    );
    ReqwestClient::new(index.client.get_api_key())?
        .request(&url, method, expected_status)
        .await
}

/// A Meilisearch filter string literal (double-quoted, `"` and `\` escaped).
pub(crate) fn filter_literal(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Filter for the documents a Replace job deletes outright: the scope's
/// documents that this job did not (re)index.
fn scoped_stale_filter(scope: &CrawlScope, job_id: &str) -> String {
    format!(
        "{CRAWL_SCOPE_FIELD} = {} AND {CRAWL_JOB_ID_FIELD} != {}",
        filter_literal(scope.id()),
        filter_literal(job_id)
    )
}

/// Filter for the documents a job wrote.
fn job_documents_filter(job_id: &str) -> String {
    format!("{CRAWL_JOB_ID_FIELD} = {}", filter_literal(job_id))
}

/// Filter for documents indexed before `_crawl_scope` existed (or by
/// something else than a crawl) and not by this job; the cleanup only
/// deletes those whose URL lies in the crawl's scope.
fn unscoped_candidates_filter(job_id: &str) -> String {
    format!(
        "{CRAWL_SCOPE_FIELD} NOT EXISTS AND {CRAWL_JOB_ID_FIELD} != {}",
        filter_literal(job_id)
    )
}

/// Primary keys of the `docs` (fetched with the primary key and `url`)
/// whose `url` is `selected`. A document without a `url` never is: it was
/// not indexed by a crawl.
fn ids_with_url(
    docs: &[serde_json::Value],
    primary_key: &str,
    selected: impl Fn(&str) -> bool,
) -> Vec<String> {
    docs.iter()
        .filter(|d| d.get("url").and_then(|u| u.as_str()).is_some_and(&selected))
        .filter_map(|d| match d.get(primary_key)? {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .collect()
}

/// JSON text with object keys sorted at every level (array order kept).
pub(crate) fn canonical_json(v: &serde_json::Value) -> String {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let body: Vec<String> = entries
                .into_iter()
                .map(|(k, v)| format!("{}:{}", Value::String(k.clone()), canonical_json(v)))
                .collect();
            format!("{{{}}}", body.join(","))
        }
        Value::Array(items) => {
            let body: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", body.join(","))
        }
        other => other.to_string(),
    }
}

/// Outcome of one bounded Meilisearch call.
enum CallError {
    Permanent(String),
    Retryable(String),
    /// The request was refused for its size (413): permanent for this
    /// payload, but a smaller one may pass.
    TooLarge(String),
}

impl CallError {
    fn message(&self) -> &str {
        match self {
            Self::Permanent(m) | Self::Retryable(m) | Self::TooLarge(m) => m,
        }
    }
}

/// Meilisearch storage backend
///
/// Documents are buffered per target index together with an [`Ack`]. A
/// flush sends each index's buffer in batches of at most `batch_size`
/// documents and `max_batch_bytes` serialized bytes; the acks of a batch
/// fire only once Meilisearch accepted it (HTTP 202 + task uid). A
/// rejected batch keeps its (document, ack) pairs, in order, for the next
/// flush; a batch refused for its size (413) is split in two and retried. A
/// task that fails after being accepted is reported by [`follow_up`](Self::follow_up).
pub struct MeilisearchStorage {
    client: Client,
    config: MeilisearchConfig,
    index: Index,
    pending: parking_lot::Mutex<HashMap<String, IndexBuffer>>,
    /// Serializes flushes so a failed batch is re-queued before the next
    /// attempt reads the buffer (keeps per-index order, no double sends).
    flush_lock: tokio::sync::Mutex<()>,
    /// What each index should be configured with; shared by the storages of
    /// a worker (see [`IndexConfigurations`]).
    configurations: Arc<IndexConfigurations>,
    /// Tells this storage's configuration requests from another storage's.
    id: u64,
    /// The requests that failed since Meilisearch last answered a document
    /// batch (`None` while it does).
    failing: parking_lot::Mutex<Option<Failing>>,
    follow_up: Arc<FollowUp>,
}

/// Requests failing without one document batch answered in between. Other
/// answers do not count: a Meilisearch with a full disk still serves its
/// index lookups.
#[derive(Clone, Copy)]
struct Failing {
    /// Start of the first one.
    since: tokio::time::Instant,
    /// End of the last one.
    last: tokio::time::Instant,
    count: u32,
}

/// Indexes remembered by [`IndexConfigurations`]; past it the least recently
/// used one is forgotten.
const MAX_CONFIGURED_INDEXES: usize = 10_000;

/// Configuration requests remembered per index.
const MAX_REQUESTS_PER_INDEX: usize = 1024;

/// The configuration last requested for each index, by Meilisearch URL and
/// index uid. Jobs that write to one index through different storages
/// (another key, batch size or primary key) must share one of these: only the
/// newest request is ever sent, so an older job cannot put its settings back
/// over a newer job's, whatever failed or arrives late.
#[derive(Default)]
pub struct IndexConfigurations {
    indexes: parking_lot::Mutex<HashMap<(String, String), Arc<IndexConfiguration>>>,
}

struct IndexConfiguration {
    requests: parking_lot::Mutex<ConfigurationRequests>,
    /// Held while a configuration is sent, so that two are never sent at
    /// once or out of order. The request last applied.
    applied: tokio::sync::Mutex<Option<u64>>,
}

struct ConfigurationRequests {
    /// Every request seen, by the hash of its job and settings: a later page
    /// of an older job is not a new request.
    seen: HashSet<u64>,
    order: VecDeque<u64>,
    newest: Option<ConfigurationRequest>,
    last_used: tokio::time::Instant,
}

/// One job's index configuration.
#[derive(Clone)]
struct ConfigurationRequest {
    id: u64,
    /// The storage that asked for it last, the one that sends it.
    storage: u64,
    job_id: Arc<str>,
    features: FeaturesConfig,
    spec: Option<JobSpec>,
    failed_at: Option<tokio::time::Instant>,
}

impl IndexConfigurations {
    fn get(&self, url: &str, index_uid: &str) -> Option<Arc<IndexConfiguration>> {
        let key = (url.trim_end_matches('/').to_string(), index_uid.to_string());
        self.indexes.lock().get(&key).cloned()
    }

    fn get_or_insert(&self, url: &str, index_uid: &str) -> Arc<IndexConfiguration> {
        let key = (url.trim_end_matches('/').to_string(), index_uid.to_string());
        let mut indexes = self.indexes.lock();
        if !indexes.contains_key(&key) && indexes.len() >= MAX_CONFIGURED_INDEXES {
            let oldest = indexes
                .iter()
                .min_by_key(|(_, index)| index.requests.lock().last_used)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                indexes.remove(&oldest);
            }
        }
        indexes
            .entry(key)
            .or_insert_with(|| {
                Arc::new(IndexConfiguration {
                    requests: parking_lot::Mutex::new(ConfigurationRequests {
                        seen: HashSet::new(),
                        order: VecDeque::new(),
                        newest: None,
                        last_used: tokio::time::Instant::now(),
                    }),
                    applied: tokio::sync::Mutex::new(None),
                })
            })
            .clone()
    }
}

/// A Meilisearch client. The SDK unwraps the `Authorization` header it
/// builds from the key, so a key that cannot be a header value (a line
/// break, an accent) panics there: refused here instead.
fn new_client(url: &str, api_key: Option<&str>) -> Result<Client> {
    let fits_a_header = |key: &str| {
        key.bytes()
            .all(|b| b == b'\t' || (b' '..=b'~').contains(&b))
    };
    if !api_key.is_none_or(fits_a_header) {
        // `Meilisearch auth:` is what the API reads as a key problem.
        return Err(ScrapixError::Storage(
            "Meilisearch auth: the API key has characters an HTTP header cannot carry".to_string(),
        ));
    }
    Client::new(url, api_key).map_err(|e| ScrapixError::Storage(e.to_string()))
}

impl MeilisearchStorage {
    /// Create a new Meilisearch storage client and initialize the default
    /// index (created if missing, base settings applied).
    pub async fn new(config: MeilisearchConfig) -> Result<Self> {
        let storage = Self::connect(config)?;
        storage.initialize_index().await?;
        Ok(storage)
    }

    /// Create a storage client without touching Meilisearch (no index
    /// creation, no settings). Index setup is left to
    /// [`configure_index`](Self::configure_index), which honors per-job
    /// `keep_settings`.
    pub fn connect(config: MeilisearchConfig) -> Result<Self> {
        Self::connect_with(config, Arc::default())
    }

    /// [`connect`](Self::connect), sharing `configurations` with the other
    /// storages that may write to the same index.
    pub fn connect_with(
        config: MeilisearchConfig,
        configurations: Arc<IndexConfigurations>,
    ) -> Result<Self> {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let client = new_client(&config.url, config.api_key.as_deref()).map_err(|e| {
            ScrapixError::Storage(format!("Failed to create Meilisearch client: {}", e))
        })?;
        let index = client.index(&config.index_uid);

        Ok(Self {
            client,
            config,
            index,
            pending: parking_lot::Mutex::new(HashMap::new()),
            flush_lock: tokio::sync::Mutex::new(()),
            configurations,
            id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            failing: parking_lot::Mutex::new(None),
            follow_up: Arc::default(),
        })
    }

    /// Primary key used for index creation and document additions.
    pub fn primary_key(&self) -> &str {
        &self.config.primary_key
    }

    /// Documents per Meilisearch request.
    pub fn batch_size(&self) -> usize {
        self.config.batch_size.max(1)
    }

    /// Serialized bytes per Meilisearch request (see
    /// [`MeilisearchConfig::max_batch_bytes`]).
    pub fn max_batch_bytes(&self) -> usize {
        self.config.max_batch_bytes.max(1)
    }

    /// Whether Meilisearch has not answered a document batch for
    /// `stalled_after`: those sent since then failed retryably (timeout,
    /// connection error, 5xx).
    pub fn is_stalled(&self) -> bool {
        self.failing_for()
            .is_some_and(|failing| failing >= self.config.stalled_after)
    }

    /// How long Meilisearch has not answered a document batch, counted from
    /// the first failed request (`None` while it does).
    pub fn failing_for(&self) -> Option<Duration> {
        self.failing.lock().map(|f| f.since.elapsed())
    }

    /// Whether that lasts for `backpressure_timeout`.
    fn given_up(&self) -> bool {
        self.failing_for()
            .is_some_and(|failing| failing >= self.config.backpressure_timeout)
    }

    /// Record that a request started at `started` got no answer.
    fn note_failure(&self, started: tokio::time::Instant) {
        let mut failing = self.failing.lock();
        let now = tokio::time::Instant::now();
        let failing = failing.get_or_insert(Failing {
            since: started,
            last: now,
            count: 0,
        });
        failing.last = now;
        failing.count = failing.count.saturating_add(1);
    }

    /// How long to leave Meilisearch alone after its last failure: shared by
    /// all the documents waiting for buffer space, so that they make one
    /// attempt together and not one each.
    fn retry_in(&self) -> Duration {
        self.failing.lock().map_or(Duration::ZERO, |f| {
            let doublings = f.count.saturating_sub(1).min(5);
            (Duration::from_millis(500) * (1 << doublings))
                .min(MAX_FLUSH_BACKOFF)
                .saturating_sub(f.last.elapsed())
        })
    }

    /// The accepted documents still to follow, see
    /// [`follow_up`](Self::follow_up).
    pub fn followed(&self) -> &Arc<FollowUp> {
        &self.follow_up
    }

    /// Whether [`follow_up`](Self::follow_up) has something to do now. While
    /// Meilisearch does not answer, it waits.
    pub fn follow_up_due(&self) -> bool {
        self.failing_for().is_none() && self.follow_up.is_due()
    }

    /// Whether nothing is buffered nor left to follow (which waits for
    /// nothing once Meilisearch does not answer).
    pub fn is_idle(&self) -> bool {
        self.pending_count() == 0 && (self.follow_up.is_empty() || self.failing_for().is_some())
    }

    /// Read how the tasks of the accepted documents ended, delete the
    /// sections that re-indexed pages no longer have, and return what the
    /// jobs should be told and the pages to record as accepted. Call it when [`follow_up_due`](Self::follow_up_due),
    /// one call at a time.
    pub async fn follow_up(&self, index_uid: &str) -> FollowedUp {
        self.follow_up
            .run(&self.client, index_uid, self.config.timeout)
            .await
    }

    /// Whether a request failed since `at`.
    fn failed_since(&self, at: tokio::time::Instant) -> bool {
        self.failing.lock().is_some_and(|f| f.last >= at)
    }

    /// Initialize index with configured settings
    #[instrument(skip(self))]
    async fn initialize_index(&self) -> Result<()> {
        // Create index if it doesn't exist
        let task = self
            .client
            .create_index(&self.config.index_uid, Some(&self.config.primary_key))
            .await
            .map_err(|e| ScrapixError::Storage(format!("Failed to create index: {}", e)))?;

        // Wait for index creation (might already exist, which is fine)
        let _ = self.wait_for_task(task).await;

        // Configure settings
        let mut settings = Settings::new();

        settings = settings
            .with_searchable_attributes(&self.config.searchable_attributes)
            .with_filterable_attributes(&self.config.filterable_attributes)
            .with_sortable_attributes(&self.config.sortable_attributes)
            .with_pagination(PaginationSetting {
                max_total_hits: self.config.max_total_hits,
            });

        if let Some(ref displayed) = self.config.displayed_attributes {
            settings = settings.with_displayed_attributes(displayed);
        }

        if let Some(ref ranking) = self.config.ranking_rules {
            settings = settings.with_ranking_rules(ranking);
        }

        if let Some(ref distinct) = self.config.distinct_attribute {
            settings = settings.with_distinct_attribute(Some(distinct));
        }

        let task =
            self.index.set_settings(&settings).await.map_err(|e| {
                ScrapixError::Storage(format!("Failed to set index settings: {}", e))
            })?;

        self.wait_for_task(task).await?;

        info!(
            index = %self.config.index_uid,
            "Meilisearch index initialized"
        );

        Ok(())
    }

    /// Add a single document to the default index (no ack tracking)
    pub async fn add_document(&self, doc: Document) -> Result<()> {
        let index_uid = self.config.index_uid.clone();
        self.add_document_to_index(doc, &index_uid, Ack::noop())
            .await
    }

    /// Add multiple documents to the default index (no ack tracking)
    pub async fn add_documents(&self, docs: Vec<Document>) -> Result<()> {
        for doc in docs {
            self.add_document(doc).await?;
        }
        Ok(())
    }

    /// Buffer `doc` for `index_uid`; `ack` fires once Meilisearch accepted
    /// the batch containing it (or its reject callback, see [`DocAck`]).
    ///
    /// Reaching `batch_size` buffered documents (or `max_batch_bytes`
    /// buffered bytes) for the index sends them right away. Backpressure:
    /// while `4 * batch_size` documents (or `4 * max_batch_bytes` bytes) are
    /// already buffered for the index (Meilisearch keeps failing them
    /// retryably), this waits and retries the flush before buffering more,
    /// for at most `backpressure_timeout`; then the document is rejected and
    /// an error returned.
    #[instrument(skip(self, doc, ack), fields(url = %doc.url, index = %index_uid))]
    pub async fn add_document_to_index(
        &self,
        doc: Document,
        index_uid: &str,
        ack: impl Into<DocAck>,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + self.config.backpressure_timeout;
        let ack = ack.into();
        let doc = match JsonDocument::new(&doc) {
            Ok(doc) => doc,
            Err(e) => {
                ack.reject(e.to_string());
                return Err(e);
            }
        };
        self.add_before(doc, index_uid, ack, deadline).await
    }

    /// [`add_document_to_index`](Self::add_document_to_index) for all the
    /// documents of one page, which share one backpressure deadline: past
    /// it, the documents still waiting for buffer space are rejected.
    pub async fn add_page_to_index(&self, docs: Vec<(JsonDocument, DocAck)>, index_uid: &str) {
        let deadline = tokio::time::Instant::now() + self.config.backpressure_timeout;
        for (doc, ack) in docs {
            if let Err(e) = self.add_before(doc, index_uid, ack, deadline).await {
                warn!(index = %index_uid, error = %e, "Failed to buffer document for Meilisearch");
            }
        }
    }

    async fn add_before(
        &self,
        doc: JsonDocument,
        index_uid: &str,
        ack: DocAck,
        deadline: tokio::time::Instant,
    ) -> Result<()> {
        let batch_size = self.batch_size();
        let max_bytes = self.max_batch_bytes();
        while self.buffer_full(index_uid) {
            let now = tokio::time::Instant::now();
            if now >= deadline || self.given_up() {
                ack.reject(BACKPRESSURE_TIMEOUT.to_string());
                return Err(ScrapixError::Storage(format!(
                    "{BACKPRESSURE_TIMEOUT} ({index_uid})"
                )));
            }
            // Never longer than a second, to see room or a recovery that
            // another task made.
            let step = deadline.min(now + Duration::from_secs(1));
            let retry_in = self.retry_in();
            if !retry_in.is_zero() {
                tokio::time::sleep_until(step.min(now + retry_in)).await;
                continue;
            }
            let Ok(guard) = tokio::time::timeout_at(step, self.flush_lock.lock()).await else {
                continue;
            };
            if !self.buffer_full(index_uid) || !self.retry_in().is_zero() {
                continue;
            }
            if let Err(e) = self.flush_index_locked(index_uid, guard).await {
                warn!(
                    index = %index_uid,
                    error = %e,
                    retry_in_ms = self.retry_in().as_millis() as u64,
                    "Meilisearch buffer full and flush failed"
                );
            }
        }

        let (buffered, buffered_bytes) = {
            let mut pending = self.pending.lock();
            let buffer = pending.entry(index_uid.to_string()).or_default();
            buffer.push_back(Pending { doc, ack });
            (buffer.queue.len(), buffer.bytes)
        };

        if buffered >= batch_size || buffered_bytes >= max_bytes {
            // A retryable failure keeps the documents buffered; the periodic
            // flush (or the next add) retries them.
            if let Err(e) = self.flush_index_before(index_uid, deadline).await {
                warn!(index = %index_uid, error = %e, "Batch flush failed");
            }
        }

        Ok(())
    }

    /// Number of buffered (not yet accepted) documents, all indexes.
    pub fn pending_count(&self) -> usize {
        self.pending.lock().values().map(|b| b.queue.len()).sum()
    }

    /// Whether `index_uid`'s buffer reached the backpressure bound: four
    /// batches' worth of documents or of serialized bytes.
    fn buffer_full(&self, index_uid: &str) -> bool {
        self.pending.lock().get(index_uid).is_some_and(|b| {
            b.queue.len() >= self.batch_size().saturating_mul(4)
                || b.bytes >= self.max_batch_bytes().saturating_mul(4)
        })
    }

    /// Flush every index's buffer. Returns the number of documents accepted
    /// by Meilisearch (and acked); errors if any batch was rejected (its
    /// documents stay buffered, un-acked).
    pub async fn flush(&self) -> Result<usize> {
        let indexes: Vec<String> = self.pending.lock().keys().cloned().collect();
        let mut accepted = 0;
        let mut first_error = None;
        for index_uid in indexes {
            match self.flush_index(&index_uid).await {
                Ok(n) => accepted += n,
                Err(e) => {
                    first_error.get_or_insert(e);
                }
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(accepted),
        }
    }

    /// Send `index_uid`'s buffer in batches of at most `batch_size`
    /// documents and `max_batch_bytes` bytes, acking each batch once
    /// accepted. A permanently refused batch is rejected (its tokens' reject
    /// callbacks run, nothing is kept) and the next batch is tried; a batch
    /// refused for its size (413) is split in two and each half retried (a
    /// single document refused for its size is rejected); a retryable
    /// failure puts the unsent documents back at the front of the buffer and
    /// stops, or rejects the whole buffer once Meilisearch has taken no batch
    /// for `backpressure_timeout`. Returns the accepted count, or the first
    /// error.
    async fn flush_index(&self, index_uid: &str) -> Result<usize> {
        let guard = self.flush_lock.lock().await;
        self.flush_index_locked(index_uid, guard).await
    }

    /// [`flush_index`](Self::flush_index), waiting for a flush already
    /// running until `deadline` at most. Nothing is sent when a request
    /// failed during that wait: it would only fail in turn.
    async fn flush_index_before(
        &self,
        index_uid: &str,
        deadline: tokio::time::Instant,
    ) -> Result<usize> {
        let asked = tokio::time::Instant::now();
        match tokio::time::timeout_at(deadline, self.flush_lock.lock()).await {
            Ok(_) if self.failed_since(asked) => Ok(0),
            Ok(guard) => self.flush_index_locked(index_uid, guard).await,
            Err(_) => Err(ScrapixError::Storage(format!(
                "another flush of {index_uid} is still running"
            ))),
        }
    }

    async fn flush_index_locked(
        &self,
        index_uid: &str,
        _guard: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<usize> {
        self.apply_newest_configuration(index_uid, true).await;
        let batch_size = self.batch_size();
        let max_bytes = self.max_batch_bytes();
        let index = self.client.index(index_uid);
        let mut accepted = 0;
        let mut permanent_error = None;

        loop {
            let batch: Vec<Pending> = {
                let mut pending = self.pending.lock();
                let Some(buffer) = pending.get_mut(index_uid) else {
                    break;
                };
                let batch = buffer.take_batch(batch_size, max_bytes);
                if buffer.queue.is_empty() {
                    pending.remove(index_uid);
                }
                batch
            };
            if batch.is_empty() {
                break;
            }

            // Sub-batches still to send, in buffer order (more than one only
            // after a 413 split).
            let mut work: VecDeque<Vec<Pending>> = VecDeque::from([batch]);
            while let Some(chunk) = work.pop_front() {
                let count = chunk.len();
                debug!(count, index = %index_uid, "Submitting documents to Meilisearch");

                let sent = {
                    let docs: Vec<&JsonDocument> = chunk.iter().map(|p| &p.doc).collect();
                    self.bounded(index.add_documents(&docs, Some(&self.config.primary_key)))
                        .await
                };
                if !matches!(sent, Err(CallError::Retryable(_))) {
                    *self.failing.lock() = None;
                }
                match sent {
                    Ok(task) => {
                        let mut jobs: Vec<Arc<str>> = Vec::new();
                        for mut pending in chunk {
                            if let Some(job) = pending.ack.job.take() {
                                if !jobs.contains(&job) {
                                    jobs.push(job);
                                }
                            }
                            pending.ack.accept();
                        }
                        self.follow_up.task_accepted(task.task_uid, jobs);
                        accepted += count;
                        info!(
                            count,
                            task_uid = task.task_uid,
                            index = %index_uid,
                            "Documents accepted by Meilisearch"
                        );
                    }
                    Err(CallError::TooLarge(e)) if count > 1 => {
                        warn!(
                            count,
                            index = %index_uid,
                            error = %e,
                            "Meilisearch refused a batch for its size; splitting it in two"
                        );
                        let mut first = chunk;
                        let second = first.split_off(count / 2);
                        work.push_front(second);
                        work.push_front(first);
                    }
                    Err(CallError::Permanent(e)) | Err(CallError::TooLarge(e)) => {
                        error!(
                            count,
                            index = %index_uid,
                            error = %e,
                            "Meilisearch permanently refused a batch; its documents are rejected"
                        );
                        let reason = format!("Meilisearch refused documents for {index_uid}: {e}");
                        for pending in chunk {
                            pending.ack.reject(reason.clone());
                        }
                        permanent_error.get_or_insert(reason);
                    }
                    Err(CallError::Retryable(e)) => {
                        let mut pending = self.pending.lock();
                        let buffer = pending.entry(index_uid.to_string()).or_default();
                        for sub in work.into_iter().rev() {
                            for doc in sub.into_iter().rev() {
                                buffer.push_front(doc);
                            }
                        }
                        for doc in chunk.into_iter().rev() {
                            buffer.push_front(doc);
                        }
                        let expired = self.given_up().then(|| pending.remove(index_uid));
                        drop(pending);
                        for expired in expired.flatten().into_iter().flat_map(|b| b.queue) {
                            expired.ack.reject(BACKPRESSURE_TIMEOUT.to_string());
                        }
                        return Err(ScrapixError::Storage(format!(
                            "Failed to add documents to {}: {}",
                            index_uid, e
                        )));
                    }
                }
            }
        }

        match permanent_error {
            Some(e) => Err(ScrapixError::Storage(e)),
            None => Ok(accepted),
        }
    }

    /// Run one Meilisearch call under the configured request timeout and
    /// classify its failure. A retryable one is recorded as such; only the
    /// answer to a document batch ends an outage (see [`Failing`]).
    async fn bounded<T>(
        &self,
        call: impl std::future::Future<Output = std::result::Result<T, meilisearch_sdk::errors::Error>>,
    ) -> std::result::Result<T, CallError> {
        let started = tokio::time::Instant::now();
        let result = match tokio::time::timeout(self.config.timeout, call).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) if is_payload_too_large(&e) => Err(CallError::TooLarge(e.to_string())),
            Ok(Err(e)) if is_permanent(&e) => Err(CallError::Permanent(e.to_string())),
            Ok(Err(e)) => Err(CallError::Retryable(e.to_string())),
            Err(_) => Err(CallError::Retryable(format!(
                "request timed out after {}s",
                self.config.timeout.as_secs()
            ))),
        };
        if matches!(result, Err(CallError::Retryable(_))) {
            self.note_failure(started);
        }
        result
    }

    /// Wait for a Meilisearch task to complete by polling.
    ///
    /// This is public so callers can optionally wait for task completion
    /// in cases where it matters (e.g., shutdown flushes, index initialization).
    /// For normal indexing operations, tasks are submitted fire-and-forget.
    pub async fn wait_for_task(&self, task_info: TaskInfo) -> Result<()> {
        loop {
            let task =
                self.client.get_task(&task_info).await.map_err(|e| {
                    ScrapixError::Storage(format!("Failed to get task status: {}", e))
                })?;

            match task {
                meilisearch_sdk::tasks::Task::Succeeded { .. } => {
                    return Ok(());
                }
                meilisearch_sdk::tasks::Task::Failed { content } => {
                    return Err(ScrapixError::Storage(format!(
                        "Task failed: {:?}",
                        content.error
                    )));
                }
                _ => {
                    // Still processing (Enqueued or Processing)
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    /// Configure `index_uid` for a job, once per job and settings: records
    /// the request, then [`apply_configuration`](Self::apply_configuration).
    pub async fn ensure_configured(
        &self,
        index_uid: &str,
        job_id: &str,
        features: &FeaturesConfig,
        spec: Option<&JobSpec>,
    ) {
        self.request_configuration(index_uid, job_id, features, spec);
        self.apply_configuration(index_uid).await;
    }

    /// Record, without calling Meilisearch, that a page of `job_id` asks for
    /// this configuration of `index_uid`. The first page of a job replaces
    /// what older jobs asked for; their later pages change nothing.
    pub fn request_configuration(
        &self,
        index_uid: &str,
        job_id: &str,
        features: &FeaturesConfig,
        spec: Option<&JobSpec>,
    ) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (job_id, self.settings_fingerprint(index_uid, features, spec)).hash(&mut hasher);
        let id = hasher.finish();

        let index = self
            .configurations
            .get_or_insert(&self.config.url, index_uid);
        let mut requests = index.requests.lock();
        requests.last_used = tokio::time::Instant::now();
        if let Some(newest) = requests.newest.as_mut().filter(|r| r.id == id) {
            newest.storage = self.id;
            return;
        }
        if !requests.seen.insert(id) {
            return;
        }
        requests.order.push_back(id);
        if requests.order.len() > MAX_REQUESTS_PER_INDEX {
            if let Some(oldest) = requests.order.pop_front() {
                requests.seen.remove(&oldest);
            }
        }
        requests.newest = Some(ConfigurationRequest {
            id,
            storage: self.id,
            job_id: job_id.into(),
            features: features.clone(),
            spec: spec.cloned(),
            failed_at: None,
        });
    }

    /// Send the newest configuration requested for `index_uid`, if this
    /// storage asked for it and it is not applied yet. Concurrent callers
    /// share one attempt. A failed one is retried before the index's next
    /// flush, and by the calls made `CONFIGURE_RETRY_AFTER` later; until then
    /// they do not wait for it.
    pub async fn apply_configuration(&self, index_uid: &str) {
        self.apply_newest_configuration(index_uid, false).await;
    }

    /// Unless `retry_now`, a recent failed attempt is not repeated. Best
    /// effort: the documents are sent either way.
    async fn apply_newest_configuration(&self, index_uid: &str, retry_now: bool) {
        let Some(index) = self.configurations.get(&self.config.url, index_uid) else {
            return;
        };
        let mine = || {
            index
                .requests
                .lock()
                .newest
                .as_ref()
                .is_some_and(|r| r.storage == self.id)
        };
        if !mine() {
            return;
        }
        let mut applied = index.applied.lock().await;
        // Read under the lock: a newer job may have asked in the meantime.
        let newest = index.requests.lock().newest.clone();
        let Some(request) = newest.filter(|r| r.storage == self.id && *applied != Some(r.id))
        else {
            return;
        };
        let failed_recently = request
            .failed_at
            .is_some_and(|at| at.elapsed() < CONFIGURE_RETRY_AFTER);
        if failed_recently && !retry_now {
            return;
        }
        let (configured, primary_key) = self
            .configure(index_uid, &request.features, request.spec.as_ref())
            .await;
        if let Some(pk) = primary_key.filter(|pk| *pk != self.config.primary_key) {
            self.follow_up.report(
                &request.job_id,
                "index_primary_key_already_exists",
                format!(
                    "The index `{index_uid}` has the primary key `{pk}`: Meilisearch cannot \
                     index the documents of this crawl into it, their primary key is `{}`",
                    self.config.primary_key
                ),
            );
        }
        if configured {
            *applied = Some(request.id);
        } else if let Some(newest) = index
            .requests
            .lock()
            .newest
            .as_mut()
            .filter(|r| r.id == request.id)
        {
            newest.failed_at = Some(tokio::time::Instant::now());
        }
    }

    /// Stable fingerprint of a job's index configuration: (index,
    /// keep_settings, derived settings). Settings are hashed in a canonical
    /// form (object keys sorted recursively) so maps such as `synonyms`,
    /// deserialized into a freshly seeded `HashMap` per message, fingerprint
    /// identically whatever their iteration order (serde_json's
    /// `preserve_order` is enabled in this workspace, so `to_value` alone
    /// would keep that order).
    pub fn settings_fingerprint(
        &self,
        index_uid: &str,
        features: &FeaturesConfig,
        spec: Option<&JobSpec>,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let overrides = spec.and_then(|s| s.index_settings.as_ref());
        let settings = serde_json::to_value(self.job_settings(features, overrides))
            .map(|v| canonical_json(&v))
            .unwrap_or_default();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (index_uid, spec.is_some_and(|s| s.keep_settings), settings).hash(&mut hasher);
        hasher.finish()
    }

    /// Prepare `index_uid` for a job: create it (with this storage's
    /// primary key) when missing, then apply settings derived from the
    /// job's features with the job's `index_settings` merged over them.
    ///
    /// With `spec.keep_settings` an already existing index keeps its
    /// settings, except that `_crawl_job_id` and `_crawl_scope` are added to
    /// its filterable attributes when missing (the Replace strategy deletes
    /// stale documents by those filters). Failures are logged and reported as `false`:
    /// documents are still indexed with whatever settings the index has.
    pub async fn configure_index(
        &self,
        index_uid: &str,
        features: &FeaturesConfig,
        spec: Option<&JobSpec>,
    ) -> bool {
        self.configure(index_uid, features, spec).await.0
    }

    /// [`configure_index`](Self::configure_index), also returning the primary
    /// key of an index that already has one.
    async fn configure(
        &self,
        index_uid: &str,
        features: &FeaturesConfig,
        spec: Option<&JobSpec>,
    ) -> (bool, Option<String>) {
        let started = tokio::time::Instant::now();
        let found =
            tokio::time::timeout(self.config.timeout, self.client.get_index(index_uid)).await;
        let primary_key = match &found {
            Ok(Ok(index)) => index.primary_key.clone(),
            _ => None,
        };
        let configured = self
            .configure_found(index_uid, features, spec, started, found)
            .await;
        (configured, primary_key)
    }

    async fn configure_found(
        &self,
        index_uid: &str,
        features: &FeaturesConfig,
        spec: Option<&JobSpec>,
        started: tokio::time::Instant,
        found: std::result::Result<
            std::result::Result<Index, meilisearch_sdk::errors::Error>,
            tokio::time::error::Elapsed,
        >,
    ) -> bool {
        let keep_settings = spec.is_some_and(|s| s.keep_settings);
        let index = self.client.index(index_uid);
        let answered = match &found {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => is_permanent(e),
            Err(_) => false,
        };
        if !answered {
            self.note_failure(started);
        }
        let exists = match found {
            Ok(Ok(_)) => true,
            Ok(Err(meilisearch_sdk::errors::Error::Meilisearch(e)))
                if e.error_code == meilisearch_sdk::errors::ErrorCode::IndexNotFound =>
            {
                false
            }
            Ok(Err(e)) => {
                warn!(index = %index_uid, error = %e, "Failed to look up index");
                return false;
            }
            Err(_) => {
                warn!(index = %index_uid, "Timed out looking up index");
                return false;
            }
        };

        if !exists {
            // Tasks on one index run in order, so settings and documents
            // submitted after this are applied to the created index.
            if let Err(e) = self
                .bounded(
                    self.client
                        .create_index(index_uid, Some(&self.config.primary_key)),
                )
                .await
            {
                warn!(index = %index_uid, error = %e.message(), "Failed to create index");
                return false;
            }
        } else if keep_settings {
            info!(index = %index_uid, "keep_settings: leaving existing index settings untouched");
            return self.ensure_cleanup_filterable(&index).await;
        }

        let overrides = spec.and_then(|s| s.index_settings.as_ref());
        let settings = self.job_settings(features, overrides);
        match self.bounded(index.set_settings(&settings)).await {
            Ok(_) => {
                info!(index = %index_uid, "Configured index settings for job");
                true
            }
            Err(e) => {
                warn!(
                    index = %index_uid,
                    error = %e.message(),
                    "Failed to configure index settings for job"
                );
                false
            }
        }
    }

    /// Add the fields the Replace cleanup filters on (`_crawl_job_id`,
    /// `_crawl_scope`) to an existing index's filterable attributes when
    /// missing, leaving every other setting as is.
    async fn ensure_cleanup_filterable(&self, index: &Index) -> bool {
        let filterable = match self.bounded(filterable_attributes(index)).await {
            Ok(f) => f,
            Err(e) => {
                warn!(index = %index.uid, error = %e.message(), "Failed to read filterable attributes");
                return false;
            }
        };
        let Some(filterable) = with_cleanup_fields(filterable) else {
            return true;
        };
        match self
            .bounded(set_filterable_attributes(index, filterable))
            .await
        {
            Ok(_) => {
                info!(index = %index.uid, "keep_settings: made _crawl_job_id and _crawl_scope filterable");
                true
            }
            Err(e) => {
                warn!(index = %index.uid, error = %e.message(), "Failed to make the cleanup fields filterable");
                false
            }
        }
    }

    /// Settings for a job: attributes dynamically derived from the enabled
    /// features, then each field the job set in `overrides` replaces the
    /// derived value. `_crawl_job_id` and `_crawl_scope` always stay
    /// filterable (the Replace index strategy deletes stale documents by
    /// filtering on them), and `parent_document_id` for a job that splits its
    /// pages (see [`FollowUp::page_accepted`]).
    fn job_settings(
        &self,
        features: &FeaturesConfig,
        overrides: Option<&MeilisearchSettings>,
    ) -> Settings {
        // Start from the base configured attributes
        let mut searchable = self.config.searchable_attributes.clone();
        let mut filterable = self.config.filterable_attributes.clone();
        let mut sortable = self.config.sortable_attributes.clone();

        // Markdown is an alternative text representation — searchable when enabled
        if features.markdown_enabled() {
            searchable.push("markdown".to_string());
        }

        // AI summary is free-text, good for search
        if features.ai_summary_enabled() {
            searchable.push("ai_summary".to_string());
        }

        // AI extraction is structured but may contain searchable text
        if features.ai_extraction_enabled() {
            searchable.push("ai_extraction".to_string());
        }

        // Schema.org/JSON-LD is structured data — filterable for faceting
        if features.schema_enabled() {
            filterable.push("schema".to_string());
        }

        // Custom CSS selectors produce named fields under `custom.*`
        // Each custom field should be both searchable and filterable
        if let Some(ref selectors_config) = features.custom_selectors {
            if selectors_config.enabled {
                for key in selectors_config.selectors.keys() {
                    let field = format!("custom.{}", key);
                    searchable.push(field.clone());
                    filterable.push(field);
                }
            }
        }

        // Block split: add heading sub-levels, block navigation fields, and distinct
        let mut distinct = None;
        if features.block_split_enabled() {
            searchable.extend(["h4".to_string(), "h5".to_string(), "h6".to_string()]);
            filterable.extend([
                "parent_document_id".to_string(),
                "page_block".to_string(),
                "anchor".to_string(),
            ]);
            sortable.push("page_block".to_string());
            distinct = Some("parent_document_id".to_string());
        }

        let mut settings = Settings::new().with_pagination(PaginationSetting {
            max_total_hits: self.config.max_total_hits,
        });
        if let Some(o) = overrides {
            if let Some(ref v) = o.searchable_attributes {
                searchable = v.clone();
            }
            if let Some(ref v) = o.filterable_attributes {
                filterable = v.clone();
            }
            if let Some(ref v) = o.sortable_attributes {
                sortable = v.clone();
            }
            if let Some(ref v) = o.distinct_attribute {
                distinct = Some(v.clone());
            }
            if let Some(ref v) = o.ranking_rules {
                settings = settings.with_ranking_rules(v);
            }
            if let Some(ref v) = o.stop_words {
                settings = settings.with_stop_words(v);
            }
            if let Some(ref v) = o.synonyms {
                settings = settings.with_synonyms(v.clone());
            }
        }
        let parent = features
            .block_split_enabled()
            .then_some(PARENT_DOCUMENT_ID_FIELD);
        for field in [CRAWL_JOB_ID_FIELD, CRAWL_SCOPE_FIELD]
            .into_iter()
            .chain(parent)
        {
            if !filterable.iter().any(|f| f == field) {
                filterable.push(field.to_string());
            }
        }

        settings = settings
            .with_searchable_attributes(&searchable)
            .with_filterable_attributes(&filterable)
            .with_sortable_attributes(&sortable);
        if let Some(ref d) = distinct {
            settings = settings.with_distinct_attribute(Some(d));
        }
        settings
    }

    /// Whether `index_uid` holds every document of `ids`, each written by
    /// `job_id` (its `_crawl_job_id`). An index or a document that is gone
    /// is `Ok(false)`; an error means Meilisearch could not say.
    pub async fn holds_job_documents(
        &self,
        index_uid: &str,
        ids: &[String],
        job_id: &str,
    ) -> Result<bool> {
        let index = self.client.index(index_uid);
        let mut query = DocumentsQuery::new(&index);
        query
            .with_ids(ids.iter().map(String::as_str))
            .with_fields([CRAWL_JOB_ID_FIELD])
            .with_limit(ids.len());
        match self
            .bounded(index.get_documents_with::<serde_json::Value>(&query))
            .await
        {
            Ok(page) => Ok(!ids.is_empty()
                && page
                    .results
                    .iter()
                    .filter(|d| d.get(CRAWL_JOB_ID_FIELD).and_then(|v| v.as_str()) == Some(job_id))
                    .count()
                    == ids.len()),
            Err(e) if e.message().contains("index_not_found") => Ok(false),
            Err(e) => Err(ScrapixError::Storage(format!(
                "Failed to look up documents in {index_uid}: {}",
                e.message()
            ))),
        }
    }

    /// Get document count in the index
    pub async fn count(&self) -> Result<u64> {
        let stats = self
            .index
            .get_stats()
            .await
            .map_err(|e| ScrapixError::Storage(format!("Failed to get stats: {}", e)))?;

        Ok(stats.number_of_documents as u64)
    }

    /// Delete a document by UID
    pub async fn delete(&self, uid: &str) -> Result<()> {
        let task = self
            .index
            .delete_document(uid)
            .await
            .map_err(|e| ScrapixError::Storage(format!("Failed to delete document: {}", e)))?;

        self.wait_for_task(task).await
    }

    /// Delete all documents
    pub async fn delete_all(&self) -> Result<()> {
        let task =
            self.index.delete_all_documents().await.map_err(|e| {
                ScrapixError::Storage(format!("Failed to delete all documents: {}", e))
            })?;

        self.wait_for_task(task).await
    }

    /// Search for documents
    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<Document>> {
        let results = self
            .index
            .search()
            .with_query(query)
            .with_limit(limit)
            .execute::<Document>()
            .await
            .map_err(|e| ScrapixError::Storage(format!("Search failed: {}", e)))?;

        Ok(results.hits.into_iter().map(|h| h.result).collect())
    }

    /// Get a document by UID
    pub async fn get(&self, uid: &str) -> Result<Option<Document>> {
        match self.index.get_document::<Document>(uid).await {
            Ok(doc) => Ok(Some(doc)),
            Err(meilisearch_sdk::errors::Error::Meilisearch(e))
                if e.error_code == meilisearch_sdk::errors::ErrorCode::DocumentNotFound =>
            {
                Ok(None)
            }
            Err(e) => Err(ScrapixError::Storage(format!(
                "Failed to get document: {}",
                e
            ))),
        }
    }

    /// Get index health status
    pub async fn health(&self) -> Result<bool> {
        match self.client.health().await {
            Ok(_) => Ok(true),
            Err(_) => Ok(false),
        }
    }

    /// Perform an atomic index swap between two indexes, then delete the old one.
    ///
    /// This is a static helper that creates a throwaway Meilisearch client,
    /// waits for all pending tasks on the temp index to settle, performs the
    /// atomic swap, and deletes the temp index (which now holds old data).
    pub async fn perform_swap(
        meilisearch_url: &str,
        api_key: Option<&str>,
        target_index: &str,
        temp_index: &str,
    ) -> Result<()> {
        let client = new_client(meilisearch_url, api_key).map_err(|e| {
            ScrapixError::Storage(format!(
                "Failed to create Meilisearch client for swap: {}",
                e
            ))
        })?;

        // Ensure the target index exists (first crawl case)
        let _ = client.create_index(target_index, Some("uid")).await;

        // Wait for all pending indexing tasks on the temp index to complete
        if !Self::wait_for_queued_tasks(&client, temp_index, Duration::from_secs(300)).await? {
            return Err(ScrapixError::Storage(format!(
                "Timed out waiting for the tasks of {temp_index}"
            )));
        }

        info!(
            target = %target_index,
            temp = %temp_index,
            "All indexing tasks settled, performing atomic swap"
        );

        // Perform the atomic swap
        let swap = SwapIndexes {
            indexes: (target_index.to_string(), temp_index.to_string()),
            // A swap, not a rename: both indexes exist.
            rename: None,
        };
        let task_info = client.swap_indexes([&swap]).await.map_err(|e| {
            ScrapixError::Storage(format!(
                "Failed to swap indexes {} <-> {}: {}",
                target_index, temp_index, e
            ))
        })?;

        // Wait for swap to complete
        task_info
            .wait_for_completion(
                &client,
                Some(Duration::from_millis(200)),
                Some(Duration::from_secs(60)),
            )
            .await
            .map_err(|e| ScrapixError::Storage(format!("Swap task failed: {}", e)))?;

        info!(
            target = %target_index,
            temp = %temp_index,
            "Index swap completed successfully"
        );

        // Delete the temp index (which now holds old data)
        if let Err(e) = Self::delete_index_with_client(&client, temp_index).await {
            warn!(
                temp = %temp_index,
                error = %e,
                "Failed to delete temp index after swap (non-fatal)"
            );
        }

        Ok(())
    }

    /// First step of the Replace cleanup: wait for the tasks the index has
    /// now, the job's among them, so that its documents can be counted, and
    /// make the fields the cleanup filters on filterable when the index lacks
    /// them. `false` = the tasks are not done after [`SETTLE_TIMEOUT`]:
    /// nothing may be deleted.
    pub async fn prepare_stale_cleanup(
        meilisearch_url: &str,
        api_key: Option<&str>,
        index_uid: &str,
    ) -> Result<bool> {
        let client = Self::cleanup_client(meilisearch_url, api_key)?;
        if !Self::wait_for_queued_tasks(&client, index_uid, SETTLE_TIMEOUT).await? {
            return Ok(false);
        }
        Self::ensure_cleanup_filterable_with_client(&client, &client.index(index_uid)).await?;
        Ok(true)
    }

    fn cleanup_client(meilisearch_url: &str, api_key: Option<&str>) -> Result<Client> {
        new_client(meilisearch_url, api_key).map_err(|e| {
            ScrapixError::Storage(format!(
                "Failed to create Meilisearch client for stale cleanup: {}",
                e,
            ))
        })
    }

    /// Replace index strategy: after a crawl completes, delete the documents
    /// of this crawl's scope that the job did not (re)index, preserving
    /// freshly crawled ones and every other crawl's documents in the same
    /// index. Only documents `stale` allows are deleted. Runs after
    /// [`Self::prepare_stale_cleanup`].
    ///
    /// 1. Documents carrying `_crawl_scope = scope` and another
    ///    `_crawl_job_id` are deleted, by filter when all of them are stale,
    ///    else one by one from their `url`.
    /// 2. Documents without `_crawl_scope` (indexed before it existed) are
    ///    deleted only when their `url` lies under one of the crawl's start
    ///    URLs ([`CrawlScope::contains`]); the others are left alone.
    pub async fn delete_stale_documents(
        meilisearch_url: &str,
        api_key: Option<&str>,
        index_uid: &str,
        job_id: &str,
        scope: &CrawlScope,
        stale: &StalePages,
    ) -> Result<()> {
        let client = Self::cleanup_client(meilisearch_url, api_key)?;
        let mut index = client.index(index_uid);

        info!(
            index = %index_uid,
            job_id = %job_id,
            scope = %scope.id(),
            all = stale.is_everything(),
            "Deleting stale documents of this crawl's scope not indexed by this job"
        );

        if stale.is_everything() {
            let filter = scoped_stale_filter(scope, job_id);
            let mut query = DocumentDeletionQuery::new(&index);
            query.with_filter(&filter);
            let task_info = index.delete_documents_with(&query).await.map_err(|e| {
                ScrapixError::Storage(format!(
                    "Failed to delete stale documents from {}: {}",
                    index_uid, e,
                ))
            })?;
            Self::wait_cleanup_task(&client, task_info, index_uid).await?;
        }

        let primary_key = match index.get_primary_key().await {
            Ok(Some(pk)) => pk.to_string(),
            Ok(None) => {
                info!(index = %index_uid, "Index has no primary key yet, no other documents to clean up");
                return Ok(());
            }
            Err(e) => {
                return Err(ScrapixError::Storage(format!(
                    "Failed to read the primary key of {}: {}",
                    index_uid, e
                )))
            }
        };
        let mut deleted = 0;
        if !stale.is_everything() {
            let filter = scoped_stale_filter(scope, job_id);
            deleted += Self::delete_listed(&client, &index, &filter, &primary_key, |url| {
                stale.is_stale(url)
            })
            .await?;
        }
        // Documents indexed before `_crawl_scope` existed.
        let filter = unscoped_candidates_filter(job_id);
        deleted += Self::delete_listed(&client, &index, &filter, &primary_key, |url| {
            scope.contains(url) && stale.is_stale(url)
        })
        .await?;

        info!(
            index = %index_uid,
            job_id = %job_id,
            deleted_by_id = deleted,
            "Stale document cleanup completed"
        );
        Ok(())
    }

    /// Delete the documents matching `filter` whose `url` is `selected`, and
    /// return how many. Each page of them is deleted as soon as it is listed,
    /// before the next one is: a deletion by id has no condition, so a
    /// document that another crawl indexes again during the cleanup must no
    /// longer match the filter when its page is read.
    async fn delete_listed(
        client: &Client,
        index: &Index,
        filter: &str,
        primary_key: &str,
        selected: impl Fn(&str) -> bool,
    ) -> Result<usize> {
        const PAGE: usize = 1000;
        let mut deleted = 0;
        // The documents kept so far, which the next listing returns again.
        let mut kept = 0usize;
        loop {
            let mut query = DocumentsQuery::new(index);
            query
                .with_filter(filter)
                .with_fields([primary_key, "url"])
                .with_limit(PAGE)
                .with_offset(kept);
            let page = index
                .get_documents_with::<serde_json::Value>(&query)
                .await
                .map_err(|e| {
                    ScrapixError::Storage(format!(
                        "Failed to list the documents to clean up of {}: {}",
                        index.uid, e
                    ))
                })?;
            let ids = ids_with_url(&page.results, primary_key, &selected);
            if !ids.is_empty() {
                let task_info = index.delete_documents(&ids).await.map_err(|e| {
                    ScrapixError::Storage(format!(
                        "Failed to delete stale documents from {}: {}",
                        index.uid, e,
                    ))
                })?;
                Self::wait_cleanup_task(client, task_info, &index.uid).await?;
            }
            deleted += ids.len();
            kept += page.results.len() - ids.len();
            if page.results.len() < PAGE {
                return Ok(deleted);
            }
        }
    }

    /// Make the cleanup's filter fields filterable on `index` when missing,
    /// and wait for the settings task.
    async fn ensure_cleanup_filterable_with_client(client: &Client, index: &Index) -> Result<()> {
        let filterable = filterable_attributes(index).await.map_err(|e| {
            ScrapixError::Storage(format!(
                "Failed to read filterable attributes of {}: {}",
                index.uid, e
            ))
        })?;
        let Some(filterable) = with_cleanup_fields(filterable) else {
            return Ok(());
        };
        info!(index = %index.uid, "Making _crawl_job_id and _crawl_scope filterable before stale cleanup");
        let task_info = set_filterable_attributes(index, filterable)
            .await
            .map_err(|e| {
                ScrapixError::Storage(format!(
                    "Failed to update filterable attributes of {}: {}",
                    index.uid, e
                ))
            })?;
        Self::wait_cleanup_task(client, task_info, &index.uid).await
    }

    /// Wait (up to 5 min) for a cleanup task and fail on a failed task.
    async fn wait_cleanup_task(
        client: &Client,
        task_info: TaskInfo,
        index_uid: &str,
    ) -> Result<()> {
        let task = task_info
            .wait_for_completion(
                client,
                Some(Duration::from_millis(200)),
                Some(Duration::from_secs(300)),
            )
            .await
            .map_err(|e| {
                ScrapixError::Storage(format!(
                    "Stale cleanup task failed for {}: {}",
                    index_uid, e,
                ))
            })?;
        if let meilisearch_sdk::tasks::Task::Failed { content } = task {
            return Err(ScrapixError::Storage(format!(
                "Stale cleanup task failed for {}: {}",
                index_uid, content.error
            )));
        }
        Ok(())
    }

    /// Delete a temp index (best-effort cleanup, e.g. on job failure).
    pub async fn cleanup_temp_index(
        meilisearch_url: &str,
        api_key: Option<&str>,
        index_uid: &str,
    ) -> Result<()> {
        let client = new_client(meilisearch_url, api_key).map_err(|e| {
            ScrapixError::Storage(format!(
                "Failed to create Meilisearch client for cleanup: {}",
                e
            ))
        })?;

        Self::delete_index_with_client(&client, index_uid).await
    }

    /// Delete an index via the given client.
    async fn delete_index_with_client(client: &Client, index_uid: &str) -> Result<()> {
        let task_info = client.index(index_uid).delete().await.map_err(|e| {
            ScrapixError::Storage(format!("Failed to delete index {}: {}", index_uid, e))
        })?;

        task_info
            .wait_for_completion(
                client,
                Some(Duration::from_millis(200)),
                Some(Duration::from_secs(30)),
            )
            .await
            .map_err(|e| {
                ScrapixError::Storage(format!("Delete index task failed for {}: {}", index_uid, e))
            })?;

        info!(index = %index_uid, "Index deleted");
        Ok(())
    }

    /// The number of documents in `index_uid` written by `job_id` (its
    /// `_crawl_job_id`), counted by Meilisearch. `None` if the index is
    /// missing, `_crawl_job_id` is not filterable or the query fails.
    pub async fn count_job_documents(
        meilisearch_url: &str,
        api_key: Option<&str>,
        index_uid: &str,
        job_id: &str,
    ) -> Option<u64> {
        let client = new_client(meilisearch_url, api_key).ok()?;
        let index = client.index(index_uid);
        let filter = job_documents_filter(job_id);
        let mut query = DocumentsQuery::new(&index);
        query
            .with_filter(&filter)
            .with_fields([CRAWL_JOB_ID_FIELD])
            .with_limit(1);
        let page = index
            .get_documents_with::<serde_json::Value>(&query)
            .await
            .map_err(
                |e| warn!(index = %index_uid, error = %e, "Failed to count the job's documents"),
            )
            .ok()?;
        Some(page.total as u64)
    }

    /// Count (and log) the failed document tasks of `index_uid` enqueued
    /// since `since` (the job's start), so tasks of earlier jobs are not
    /// counted, and the documents they carried. `None` when the tasks
    /// cannot be read (best effort). Reads at most
    /// `FAILED_TASK_PAGES` pages of `FAILED_TASK_PAGE` tasks; `tasks` is
    /// still Meilisearch's exact total.
    pub async fn failed_document_tasks(
        meilisearch_url: &str,
        api_key: Option<&str>,
        index_uid: &str,
        since: time::OffsetDateTime,
    ) -> Option<FailedTasks> {
        const FAILED_TASK_PAGE: u32 = 1000;
        const FAILED_TASK_PAGES: usize = 20;
        const LOGGED_TASKS: usize = 20;

        let client = new_client(meilisearch_url, api_key).ok()?;
        let mut failed = FailedTasks::default();
        let mut from = None;
        let mut logged = 0usize;
        for _ in 0..FAILED_TASK_PAGES {
            let mut query = TasksSearchQuery::new(&client);
            query
                .with_index_uids([index_uid])
                .with_statuses(["failed"])
                .with_types(["documentAdditionOrUpdate"])
                .with_after_enqueued_at(&since)
                .with_limit(FAILED_TASK_PAGE);
            if let Some(f) = from {
                query.with_from(f);
            }
            let page = match client.get_tasks_with(&query).await {
                Ok(r) => r,
                Err(e) => {
                    warn!(index = %index_uid, error = %e, "Failed to query failed tasks");
                    return None;
                }
            };
            failed.tasks = page.total;
            for task in &page.results {
                failed.documents += failed_task_documents(task);
                if logged < LOGGED_TASKS {
                    error!(index = %index_uid, task = ?task, "Failed Meilisearch task detail");
                    logged += 1;
                }
            }
            match page.next {
                Some(next) if !page.results.is_empty() => from = Some(next),
                _ => break,
            }
        }
        if failed.tasks > 0 {
            error!(
                index = %index_uid,
                failed_task_count = failed.tasks,
                failed_documents = failed.documents,
                "Meilisearch indexing tasks failed — documents may not have been indexed"
            );
        }
        Some(failed)
    }

    /// Wait until the tasks an index has now are finished, whatever other
    /// writers send to it in the meantime. `false` = not within `timeout`.
    async fn wait_for_queued_tasks(
        client: &Client,
        index_uid: &str,
        timeout: Duration,
    ) -> Result<bool> {
        let deadline = tokio::time::Instant::now() + timeout;
        // The newest task to wait for, known from the first answer.
        let mut newest: Option<u32> = None;

        loop {
            if tokio::time::Instant::now() > deadline {
                return Ok(false);
            }

            let mut query = TasksSearchQuery::new(client);
            query
                .with_index_uids([index_uid])
                .with_statuses(["enqueued", "processing"])
                .with_limit(1);
            if let Some(uid) = newest {
                query.with_from(uid);
            }

            let result = match client.get_tasks_with(&query).await {
                Ok(r) => r,
                Err(e) => {
                    let msg = e.to_string();
                    // If the key lacks tasks.get permission, we can't poll — but Meilisearch
                    // processes tasks sequentially per index, so the delete filter submitted
                    // next will naturally queue after any pending indexing tasks.
                    if msg.contains("invalid_api_key")
                        || msg.contains("missing_authorization_header")
                        || msg.contains("auth")
                    {
                        warn!(
                            index = %index_uid,
                            "API key lacks task-query permission; skipping idle wait and relying on Meilisearch task ordering"
                        );
                        return Ok(true);
                    }
                    return Err(ScrapixError::Storage(format!(
                        "Failed to query tasks for index {}: {}",
                        index_uid, e
                    )));
                }
            };

            // Listed from the newest to the oldest.
            let Some(task) = result.results.first() else {
                return Ok(true);
            };
            newest.get_or_insert(task.get_uid());

            debug!(
                index = %index_uid,
                pending = result.total,
                "Waiting for index tasks to settle"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// Implementation of core Storage trait
#[async_trait]
impl scrapix_core::traits::Storage for MeilisearchStorage {
    async fn add(&self, doc: Document) -> Result<()> {
        self.add_document(doc).await
    }

    async fn add_batch(&self, docs: Vec<Document>) -> Result<()> {
        self.add_documents(docs).await
    }

    async fn flush(&self) -> Result<usize> {
        MeilisearchStorage::flush(self).await
    }

    async fn count(&self) -> Result<u64> {
        MeilisearchStorage::count(self).await
    }
}

/// Builder for MeilisearchStorage
pub struct MeilisearchStorageBuilder {
    config: MeilisearchConfig,
    configurations: Arc<IndexConfigurations>,
}

impl MeilisearchStorageBuilder {
    pub fn new(url: impl Into<String>, index_uid: impl Into<String>) -> Self {
        Self {
            config: MeilisearchConfig {
                url: url.into(),
                index_uid: index_uid.into(),
                ..Default::default()
            },
            configurations: Arc::default(),
        }
    }

    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.config.api_key = Some(key.into());
        self
    }

    pub fn primary_key(mut self, key: impl Into<String>) -> Self {
        self.config.primary_key = key.into();
        self
    }

    pub fn searchable_attributes(mut self, attrs: Vec<String>) -> Self {
        self.config.searchable_attributes = attrs;
        self
    }

    pub fn filterable_attributes(mut self, attrs: Vec<String>) -> Self {
        self.config.filterable_attributes = attrs;
        self
    }

    pub fn sortable_attributes(mut self, attrs: Vec<String>) -> Self {
        self.config.sortable_attributes = attrs;
        self
    }

    pub fn distinct_attribute(mut self, attr: impl Into<String>) -> Self {
        self.config.distinct_attribute = Some(attr.into());
        self
    }

    pub fn batch_size(mut self, size: usize) -> Self {
        self.config.batch_size = size;
        self
    }

    /// Cap on the serialized size of one document-addition request
    /// (default [`DEFAULT_MAX_BATCH_BYTES`]).
    pub fn max_batch_bytes(mut self, bytes: usize) -> Self {
        self.config.max_batch_bytes = bytes;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.timeout = timeout;
        self
    }

    pub fn backpressure_timeout(mut self, timeout: Duration) -> Self {
        self.config.backpressure_timeout = timeout;
        self
    }

    /// See [`MeilisearchConfig::stalled_after`].
    pub fn stalled_after(mut self, after: Duration) -> Self {
        self.config.stalled_after = after;
        self
    }

    /// Share `configurations` with the other storages that may write to the
    /// same index (see [`IndexConfigurations`]).
    pub fn configurations(mut self, configurations: Arc<IndexConfigurations>) -> Self {
        self.configurations = configurations;
        self
    }

    pub async fn build(self) -> Result<MeilisearchStorage> {
        let storage = self.connect()?;
        storage.initialize_index().await?;
        Ok(storage)
    }

    /// Build without touching Meilisearch (see [`MeilisearchStorage::connect`]).
    pub fn connect(self) -> Result<MeilisearchStorage> {
        MeilisearchStorage::connect_with(self.config, self.configurations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The SDK panics on such a key.
    #[test]
    fn a_key_that_is_not_a_header_value_is_an_error() {
        for bad in ["abc\n", "aaaaaaa\u{e9}1234", "a\u{0}"] {
            let result = MeilisearchStorageBuilder::new("http://127.0.0.1:1", "docs")
                .api_key(bad)
                .connect();
            let error = result.err().expect("must be refused").to_string();
            assert!(error.contains("Meilisearch auth:"), "{error}");
        }
        assert!(MeilisearchStorageBuilder::new("http://127.0.0.1:1", "docs")
            .api_key("masterKey")
            .connect()
            .is_ok());
    }

    fn task(status: &str, kind: &str, details: serde_json::Value) -> meilisearch_sdk::tasks::Task {
        let mut t = serde_json::json!({
            "uid": 1, "batchUid": 1, "indexUid": "docs", "status": status, "type": kind,
            "canceledBy": null, "details": details,
            "duration": "PT1S", "enqueuedAt": "2026-01-01T00:00:00Z",
            "startedAt": "2026-01-01T00:00:00Z", "finishedAt": "2026-01-01T00:00:01Z",
        });
        if status == "failed" {
            t["error"] = serde_json::json!({
                "message": "bad", "code": "invalid_document_id",
                "type": "invalid_request", "link": "https://docs.meilisearch.com"
            });
        }
        serde_json::from_value(t).unwrap()
    }

    #[test]
    fn failed_task_documents_counts_the_documents_a_failed_addition_refused() {
        let add = "documentAdditionOrUpdate";
        assert_eq!(
            failed_task_documents(&task(
                "failed",
                add,
                serde_json::json!({"receivedDocuments": 12, "indexedDocuments": 0})
            )),
            12
        );
        assert_eq!(
            failed_task_documents(&task(
                "failed",
                add,
                serde_json::json!({"receivedDocuments": 12, "indexedDocuments": null})
            )),
            12
        );
        assert_eq!(
            failed_task_documents(&task(
                "succeeded",
                add,
                serde_json::json!({"receivedDocuments": 12, "indexedDocuments": 12})
            )),
            0
        );
        assert_eq!(
            failed_task_documents(&task(
                "failed",
                "documentDeletion",
                serde_json::json!({"providedIds": 3, "deletedDocuments": 0})
            )),
            0
        );
    }

    #[test]
    fn test_config_default() {
        let config = MeilisearchConfig::default();
        assert_eq!(config.url, "http://localhost:7700");
        assert_eq!(config.index_uid, "documents");
        assert_eq!(config.primary_key, "uid");
        assert_eq!(config.batch_size, 1000);
    }

    #[test]
    fn test_builder() {
        let builder = MeilisearchStorageBuilder::new("http://localhost:7700", "test_index")
            .api_key("my_key")
            .batch_size(500);

        assert_eq!(builder.config.url, "http://localhost:7700");
        assert_eq!(builder.config.index_uid, "test_index");
        assert_eq!(builder.config.api_key, Some("my_key".to_string()));
        assert_eq!(builder.config.batch_size, 500);
    }
}
