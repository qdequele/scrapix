//! Meilisearch storage backend
//!
//! Primary storage for documents with full-text search, metadata, and vector capabilities.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use async_trait::async_trait;
use meilisearch_sdk::{
    client::{Client, SwapIndexes},
    documents::{DocumentDeletionQuery, DocumentsQuery},
    indexes::Index,
    settings::{PaginationSetting, Settings},
    task_info::TaskInfo,
    tasks::TasksSearchQuery,
};
use tracing::{debug, error, info, instrument, warn};

use scrapix_core::config::{FeaturesConfig, MeilisearchSettings};
use scrapix_core::crawl_scope::{CRAWL_JOB_ID_FIELD, CRAWL_SCOPE_FIELD};
use scrapix_core::{Ack, CrawlScope, Document, JobSpec, Result, ScrapixError};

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
    /// Longest a document waits for buffer space while Meilisearch keeps
    /// rejecting batches; past it the document is rejected
    /// ("meilisearch backpressure timeout").
    pub backpressure_timeout: Duration,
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
        }
    }
}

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
}

impl DocAck {
    pub fn new(accepted: Ack) -> Self {
        Self {
            accepted,
            rejected: None,
        }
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

/// One buffered document with its completion token and its serialized
/// size (JSON bytes, plus one for the separator).
struct Pending {
    doc: Document,
    ack: DocAck,
    bytes: usize,
}

/// Documents buffered for one index, oldest first.
#[derive(Default)]
struct IndexBuffer {
    queue: VecDeque<Pending>,
    /// Sum of the queue's `bytes`.
    bytes: usize,
}

impl IndexBuffer {
    fn push_back(&mut self, pending: Pending) {
        self.bytes += pending.bytes;
        self.queue.push_back(pending);
    }

    fn push_front(&mut self, pending: Pending) {
        self.bytes += pending.bytes;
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
            if !batch.is_empty() && bytes.saturating_add(next.bytes) > max_bytes {
                break;
            }
            bytes = bytes.saturating_add(next.bytes);
            batch.extend(self.queue.pop_front());
        }
        self.bytes = self.bytes.saturating_sub(bytes);
        batch
    }
}

/// Size of `doc` in a JSON array payload: its JSON bytes plus a separator.
fn serialized_len(doc: &Document) -> usize {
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
    // A document that fails to serialize counts as empty here; the request
    // carrying it fails and is handled there.
    let _ = serde_json::to_writer(&mut counter, doc);
    counter.0 + 1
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
fn is_permanent(e: &meilisearch_sdk::errors::Error) -> bool {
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
fn with_cleanup_fields(mut filterable: Vec<String>) -> Option<Vec<String>> {
    let mut changed = false;
    for field in [CRAWL_JOB_ID_FIELD, CRAWL_SCOPE_FIELD] {
        if !filterable.iter().any(|f| f == field) {
            filterable.push(field.to_string());
            changed = true;
        }
    }
    changed.then_some(filterable)
}

/// A Meilisearch filter string literal (double-quoted, `"` and `\` escaped).
fn filter_literal(value: &str) -> String {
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

/// Primary keys of the unscoped `docs` (fetched with the primary key and
/// `url`) that belong to `scope`. A document without a `url` is never
/// selected: it was not indexed by a crawl.
fn unscoped_ids_in_scope(
    docs: &[serde_json::Value],
    primary_key: &str,
    scope: &CrawlScope,
) -> Vec<String> {
    docs.iter()
        .filter(|d| {
            d.get("url")
                .and_then(|u| u.as_str())
                .is_some_and(|u| scope.contains(u))
        })
        .filter_map(|d| match d.get(primary_key)? {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .collect()
}

/// JSON text with object keys sorted at every level (array order kept).
fn canonical_json(v: &serde_json::Value) -> String {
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
/// flush; a batch refused for its size (413) is split in two and retried. Waiting for the Meilisearch task itself to succeed is out of scope
/// (the API checks failed tasks at job completion).
pub struct MeilisearchStorage {
    client: Client,
    config: MeilisearchConfig,
    index: Index,
    pending: parking_lot::Mutex<HashMap<String, IndexBuffer>>,
    /// Serializes flushes so a failed batch is re-queued before the next
    /// attempt reads the buffer (keeps per-index order, no double sends).
    flush_lock: tokio::sync::Mutex<()>,
    /// Index configurations already applied, keyed by a fingerprint of
    /// (index, keep_settings, derived settings). Concurrent pages of a job
    /// wait on the same cell, so its settings are submitted before any of
    /// its documents.
    configured: parking_lot::Mutex<HashMap<u64, std::sync::Arc<tokio::sync::OnceCell<()>>>>,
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
            configured: parking_lot::Mutex::new(HashMap::new()),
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
        let ack = ack.into();
        let batch_size = self.batch_size();
        let max_bytes = self.max_batch_bytes();
        let bytes = serialized_len(&doc);
        let deadline = tokio::time::Instant::now() + self.config.backpressure_timeout;
        let mut backoff = Duration::from_millis(500);
        while self.buffer_full(index_uid) {
            if tokio::time::Instant::now() >= deadline {
                let reason = "meilisearch backpressure timeout".to_string();
                ack.reject(reason.clone());
                return Err(ScrapixError::Storage(format!("{reason} ({index_uid})")));
            }
            if let Err(e) = self.flush_index(index_uid).await {
                if !self.buffer_full(index_uid) {
                    // A permanently refused batch freed space: re-check now.
                    continue;
                }
                let wait =
                    backoff.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
                warn!(
                    index = %index_uid,
                    error = %e,
                    retry_in_ms = wait.as_millis() as u64,
                    "Meilisearch buffer full and flush failed; waiting before retry"
                );
                tokio::time::sleep(wait).await;
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
        }

        let (buffered, buffered_bytes) = {
            let mut pending = self.pending.lock();
            let buffer = pending.entry(index_uid.to_string()).or_default();
            buffer.push_back(Pending { doc, ack, bytes });
            (buffer.queue.len(), buffer.bytes)
        };

        if buffered >= batch_size || buffered_bytes >= max_bytes {
            // A retryable failure keeps the documents buffered; the periodic
            // flush (or the next add) retries them.
            if let Err(e) = self.flush_index(index_uid).await {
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
    /// stops. Returns the accepted count, or the first error.
    async fn flush_index(&self, index_uid: &str) -> Result<usize> {
        let _guard = self.flush_lock.lock().await;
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
                    let docs: Vec<&Document> = chunk.iter().map(|p| &p.doc).collect();
                    self.bounded(index.add_documents(&docs, Some(&self.config.primary_key)))
                        .await
                };
                match sent {
                    Ok(task) => {
                        for pending in chunk {
                            pending.ack.accept();
                        }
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
    /// classify its failure.
    async fn bounded<T>(
        &self,
        call: impl std::future::Future<Output = std::result::Result<T, meilisearch_sdk::errors::Error>>,
    ) -> std::result::Result<T, CallError> {
        match tokio::time::timeout(self.config.timeout, call).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) if is_payload_too_large(&e) => Err(CallError::TooLarge(e.to_string())),
            Ok(Err(e)) if is_permanent(&e) => Err(CallError::Permanent(e.to_string())),
            Ok(Err(e)) => Err(CallError::Retryable(e.to_string())),
            Err(_) => Err(CallError::Retryable(format!(
                "request timed out after {}s",
                self.config.timeout.as_secs()
            ))),
        }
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

    /// [`configure_index`](Self::configure_index) once per distinct job
    /// configuration: pages of the same (index, keep_settings, settings)
    /// share one attempt (concurrent callers wait for it); a job with other
    /// settings on the same index gets them applied. A failed attempt is
    /// retried by the next page.
    pub async fn ensure_configured(
        &self,
        index_uid: &str,
        features: &FeaturesConfig,
        spec: Option<&JobSpec>,
    ) {
        let fingerprint = self.settings_fingerprint(index_uid, features, spec);
        let cell = self
            .configured
            .lock()
            .entry(fingerprint)
            .or_default()
            .clone();
        let _ = cell
            .get_or_try_init(|| async {
                if self.configure_index(index_uid, features, spec).await {
                    Ok(())
                } else {
                    Err(())
                }
            })
            .await;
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
        let keep_settings = spec.is_some_and(|s| s.keep_settings);
        let index = self.client.index(index_uid);
        let exists =
            match tokio::time::timeout(self.config.timeout, self.client.get_index(index_uid)).await
            {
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
        let filterable = match self.bounded(index.get_filterable_attributes()).await {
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
            .bounded(index.set_filterable_attributes(&filterable))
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
    /// filtering on them).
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
        let filterable = with_cleanup_fields(filterable.clone()).unwrap_or(filterable);

        settings = settings
            .with_searchable_attributes(&searchable)
            .with_filterable_attributes(&filterable)
            .with_sortable_attributes(&sortable);
        if let Some(ref d) = distinct {
            settings = settings.with_distinct_attribute(Some(d));
        }
        settings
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
        Self::wait_for_index_idle_with_client(&client, temp_index, Duration::from_secs(300))
            .await?;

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

    /// Replace index strategy: after a crawl completes, delete the documents
    /// of this crawl's scope that the job did not (re)index, preserving
    /// freshly crawled ones and every other crawl's documents in the same
    /// index.
    ///
    /// 1. Documents carrying `_crawl_scope = scope` and another
    ///    `_crawl_job_id` are deleted by filter.
    /// 2. Documents without `_crawl_scope` (indexed before it existed) are
    ///    deleted only when their `url` lies under one of the crawl's start
    ///    URLs ([`CrawlScope::contains`]); the others are left alone.
    ///
    /// Both fields are made filterable first when the index lacks them.
    pub async fn delete_stale_documents(
        meilisearch_url: &str,
        api_key: Option<&str>,
        index_uid: &str,
        job_id: &str,
        scope: &CrawlScope,
    ) -> Result<()> {
        let client = new_client(meilisearch_url, api_key).map_err(|e| {
            ScrapixError::Storage(format!(
                "Failed to create Meilisearch client for stale cleanup: {}",
                e,
            ))
        })?;

        // Wait for all pending indexing tasks to settle first
        Self::wait_for_index_idle_with_client(&client, index_uid, Duration::from_secs(300)).await?;

        let mut index = client.index(index_uid);
        Self::ensure_cleanup_filterable_with_client(&client, &index).await?;

        info!(
            index = %index_uid,
            job_id = %job_id,
            scope = %scope.id(),
            "Deleting stale documents of this crawl's scope not indexed by this job"
        );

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

        // Documents indexed before `_crawl_scope` existed.
        let primary_key = match index.get_primary_key().await {
            Ok(Some(pk)) => pk.to_string(),
            Ok(None) => {
                info!(index = %index_uid, "Index has no primary key yet, no unscoped documents to clean up");
                return Ok(());
            }
            Err(e) => {
                return Err(ScrapixError::Storage(format!(
                    "Failed to read the primary key of {}: {}",
                    index_uid, e
                )))
            }
        };
        let filter = unscoped_candidates_filter(job_id);
        let mut ids = Vec::new();
        let mut offset = 0usize;
        const PAGE: usize = 1000;
        loop {
            let mut query = DocumentsQuery::new(&index);
            query
                .with_filter(&filter)
                .with_fields([primary_key.as_str(), "url"])
                .with_limit(PAGE)
                .with_offset(offset);
            let page = index
                .get_documents_with::<serde_json::Value>(&query)
                .await
                .map_err(|e| {
                    ScrapixError::Storage(format!(
                        "Failed to list unscoped documents of {}: {}",
                        index_uid, e
                    ))
                })?;
            let n = page.results.len();
            ids.extend(unscoped_ids_in_scope(&page.results, &primary_key, scope));
            offset += n;
            if n < PAGE || offset >= page.total as usize {
                break;
            }
        }
        for chunk in ids.chunks(10_000) {
            let task_info = index.delete_documents(chunk).await.map_err(|e| {
                ScrapixError::Storage(format!(
                    "Failed to delete unscoped stale documents from {}: {}",
                    index_uid, e,
                ))
            })?;
            Self::wait_cleanup_task(&client, task_info, index_uid).await?;
        }

        info!(
            index = %index_uid,
            job_id = %job_id,
            unscoped_deleted = ids.len(),
            "Stale document cleanup completed"
        );
        Ok(())
    }

    /// Make the cleanup's filter fields filterable on `index` when missing,
    /// and wait for the settings task.
    async fn ensure_cleanup_filterable_with_client(client: &Client, index: &Index) -> Result<()> {
        let filterable = index.get_filterable_attributes().await.map_err(|e| {
            ScrapixError::Storage(format!(
                "Failed to read filterable attributes of {}: {}",
                index.uid, e
            ))
        })?;
        let Some(filterable) = with_cleanup_fields(filterable) else {
            return Ok(());
        };
        info!(index = %index.uid, "Making _crawl_job_id and _crawl_scope filterable before stale cleanup");
        let task_info = index
            .set_filterable_attributes(&filterable)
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

    /// Wait until all tasks for a specific index are finished (no enqueued/processing tasks).
    async fn wait_for_index_idle_with_client(
        client: &Client,
        index_uid: &str,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            if tokio::time::Instant::now() > deadline {
                return Err(ScrapixError::Storage(format!(
                    "Timed out waiting for index {} tasks to settle ({}s)",
                    index_uid,
                    timeout.as_secs()
                )));
            }

            let mut query = TasksSearchQuery::new(client);
            query
                .with_index_uids([index_uid])
                .with_statuses(["enqueued", "processing"]);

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
                        return Ok(());
                    }
                    return Err(ScrapixError::Storage(format!(
                        "Failed to query tasks for index {}: {}",
                        index_uid, e
                    )));
                }
            };

            let pending_count = result.results.len();
            if pending_count == 0 {
                return Ok(());
            }

            debug!(
                index = %index_uid,
                pending = pending_count,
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
}

impl MeilisearchStorageBuilder {
    pub fn new(url: impl Into<String>, index_uid: impl Into<String>) -> Self {
        Self {
            config: MeilisearchConfig {
                url: url.into(),
                index_uid: index_uid.into(),
                ..Default::default()
            },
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

    pub async fn build(self) -> Result<MeilisearchStorage> {
        MeilisearchStorage::new(self.config).await
    }

    /// Build without touching Meilisearch (see [`MeilisearchStorage::connect`]).
    pub fn connect(self) -> Result<MeilisearchStorage> {
        MeilisearchStorage::connect(self.config)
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
