//! Per-page history for incremental crawling.
//!
//! After a successful fetch the crawler records, per tenant, destination
//! (Meilisearch URL and index) and URL, the page's validators (`ETag`,
//! `Last-Modified`), its final URL and its in-scope links (after the job's
//! filters, capped). The next crawl by the same tenant into the same index
//! sends them as conditional headers; a page that answers 304 Not Modified
//! is not downloaded again, but its stored links are followed, so an
//! unchanged page never cuts the crawl off from the pages below it.
//!
//! A record only says the page was fetched. It is used only when the page's
//! documents are in the index (see [`PageHistory::is_indexed`]): the content
//! worker recorded that Meilisearch accepted them, and Meilisearch still has
//! them. A page that was never published, was refused, or whose document or
//! index was deleted since is fetched in full.
//!
//! A record without links (written before links were stored) is never
//! used for a conditional request: the page is fetched in full once, which
//! stores them. Nor is a record whose links reached the cap: some may be
//! missing, so such a page is fetched in full at every crawl.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use scrapix_core::{Result, ScrapixError};
use scrapix_crawler::MAX_STORED_LINKS;
use scrapix_queue::UrlMessage;
use scrapix_storage::accepted_pages::{page_key, PAGE_HISTORY_TTL};
use scrapix_storage::{AcceptedPages, MeilisearchStorage, MeilisearchStorageBuilder, RedisStorage};
use serde::{Deserialize, Serialize};
use tracing::debug;

/// What the crawler remembers about a page between crawls.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PageRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// Epoch millis of the fetch that wrote the record.
    #[serde(default)]
    pub crawled_at: i64,
    /// Where the fetch landed after redirects: the page the stored links
    /// were found on, and the URL they are judged from on a 304.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    /// Key of the link filters the stored links passed (the crawler's
    /// `link_scope_key`). The record is used for a conditional request only
    /// by a job with the same key. `None` for a record written before keys
    /// were stored (never matches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_scope: Option<String>,
    /// The page's in-scope links (the job's domain, include/exclude and
    /// non-page filters, any depth), at most
    /// `scrapix_crawler::MAX_STORED_LINKS`
    /// (`UrlExtractor::extract_with_outlinks`). `None` for a record written
    /// before links were stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outlinks: Option<Vec<String>>,
    /// The job that fetched the page: its documents carry it as
    /// `_crawl_job_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// `message_id` of the raw page sent to the content worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_message_id: Option<String>,
    /// Key of the settings that decide what is extracted from the page (the
    /// crawler's `extraction_key`). Like `link_scope`, the record is used
    /// only by a job with the same key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extraction: Option<String>,
}

impl PageRecord {
    /// Whether a conditional request may be sent for this page: it has a
    /// validator and all its outlinks are known (a 304 must not lose them;
    /// a list at the cap may have been cut).
    pub fn usable_for_conditional_request(&self) -> bool {
        (self.etag.is_some() || self.last_modified.is_some())
            && self
                .outlinks
                .as_ref()
                .is_some_and(|links| links.len() < MAX_STORED_LINKS)
    }
}

/// Longest a page waits for Meilisearch to say whether it has the page's
/// documents; past it the page is fetched in full.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a Meilisearch that failed a lookup is not asked again.
const LOOKUP_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Meilisearch clients (and failed lookups) kept at once.
const MAX_DESTINATIONS: usize = 256;

/// Where page records live: Redis in production, memory in tests.
enum Records {
    Redis(Arc<RedisStorage>),
    Memory(Mutex<HashMap<String, PageRecord>>),
}

/// A destination's `(Meilisearch URL, API key)`.
type Destination = (String, String);

/// Page records, and what is needed to tell whether they may be used.
pub struct PageHistory {
    records: Records,
    /// Written by the content worker.
    accepted: AcceptedPages,
    clients: Mutex<HashMap<Destination, Arc<MeilisearchStorage>>>,
    /// When a lookup last failed, by destination.
    failed: Mutex<HashMap<Destination, Instant>>,
}

impl PageHistory {
    pub fn redis(storage: RedisStorage) -> Self {
        let storage = Arc::new(storage);
        Self::new(
            Records::Redis(storage.clone()),
            AcceptedPages::redis(storage),
        )
    }

    pub fn memory() -> Self {
        Self::new(
            Records::Memory(Mutex::new(HashMap::new())),
            AcceptedPages::memory(),
        )
    }

    fn new(records: Records, accepted: AcceptedPages) -> Self {
        Self {
            records,
            accepted,
            clients: Mutex::new(HashMap::new()),
            failed: Mutex::new(HashMap::new()),
        }
    }

    /// The accepted pages this history checks its records against.
    pub fn accepted(&self) -> &AcceptedPages {
        &self.accepted
    }

    /// Stable key of `msg`'s page (see [`page_key`]).
    pub fn page_key(msg: &UrlMessage) -> String {
        page_key(
            msg.account_id.as_deref(),
            msg.meilisearch_url.as_deref(),
            &msg.index_uid,
            &msg.url.url,
        )
    }

    /// Redis key of a record. Records under the older, tenant-less keys
    /// (`crawl_page_history:<index>:<uuid>`) are never read and expire.
    fn redis_key(msg: &UrlMessage) -> String {
        format!("crawl_page_history:v2:{}", Self::page_key(msg))
    }

    /// The record of `msg`'s page.
    pub async fn get(&self, msg: &UrlMessage) -> Result<Option<PageRecord>> {
        match &self.records {
            Records::Redis(storage) => match storage.get(&Self::redis_key(msg)).await? {
                Some(json) => serde_json::from_str(&json).map(Some).map_err(|e| {
                    ScrapixError::Storage(format!("Failed to deserialize page history: {e}"))
                }),
                None => Ok(None),
            },
            Records::Memory(map) => Ok(map.lock().get(&Self::redis_key(msg)).cloned()),
        }
    }

    pub async fn save(&self, msg: &UrlMessage, record: &PageRecord) -> Result<()> {
        match &self.records {
            Records::Redis(storage) => {
                let json = serde_json::to_string(record).map_err(|e| {
                    ScrapixError::Storage(format!("Failed to serialize page history: {e}"))
                })?;
                storage
                    .set(&Self::redis_key(msg), &json, Some(PAGE_HISTORY_TTL))
                    .await
            }
            Records::Memory(map) => {
                map.lock().insert(Self::redis_key(msg), record.clone());
                Ok(())
            }
        }
    }

    /// Whether the documents of the fetch `record` describes are in `msg`'s
    /// index: Meilisearch accepted them all, and still holds them as written
    /// by that fetch's job. `false` whenever that cannot be told.
    pub async fn is_indexed(&self, msg: &UrlMessage, record: &PageRecord) -> bool {
        let (Some(job_id), Some(page_message_id)) = (&record.job_id, &record.page_message_id)
        else {
            return false;
        };
        let accepted = match self.accepted.get(&Self::page_key(msg)).await {
            Ok(Some(accepted)) if accepted.page_message_id == *page_message_id => accepted,
            Ok(_) => return false,
            Err(e) => {
                debug!(url = %msg.url.url, error = %e, "Failed to look up the accepted page");
                return false;
            }
        };
        let Some(url) = msg.meilisearch_url.clone().filter(|u| !u.is_empty()) else {
            return false;
        };
        let destination = (url, msg.meilisearch_api_key.clone().unwrap_or_default());
        let failed_recently = self
            .failed
            .lock()
            .get(&destination)
            .is_some_and(|at| at.elapsed() < LOOKUP_RETRY_AFTER);
        if failed_recently {
            return false;
        }
        let held = match self.client(&destination) {
            Ok(client) => {
                client
                    .holds_job_documents(&msg.index_uid, &accepted.document_ids, job_id)
                    .await
            }
            Err(e) => Err(e),
        };
        held.unwrap_or_else(|e| {
            debug!(url = %msg.url.url, error = %e, "Failed to look up the page's documents");
            let mut failed = self.failed.lock();
            if failed.len() >= MAX_DESTINATIONS {
                failed.clear();
            }
            failed.insert(destination, Instant::now());
            false
        })
    }

    /// The client of `destination`, reused from page to page.
    fn client(&self, destination: &Destination) -> Result<Arc<MeilisearchStorage>> {
        let mut clients = self.clients.lock();
        if let Some(client) = clients.get(destination) {
            return Ok(client.clone());
        }
        let (url, api_key) = destination;
        let mut builder = MeilisearchStorageBuilder::new(url, "").timeout(LOOKUP_TIMEOUT);
        if !api_key.is_empty() {
            builder = builder.api_key(api_key);
        }
        let client = Arc::new(builder.connect()?);
        if clients.len() >= MAX_DESTINATIONS {
            clients.clear();
        }
        clients.insert(destination.clone(), client.clone());
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrapix_core::CrawlUrl;

    fn page(tenant: Option<&str>, meilisearch: &str, index: &str) -> UrlMessage {
        let mut msg = UrlMessage::new(CrawlUrl::seed("https://a.test/"), "job-1", index)
            .with_meilisearch(Some(meilisearch.into()), None);
        msg.account_id = tenant.map(Into::into);
        msg
    }

    #[tokio::test]
    async fn records_round_trip_per_tenant_destination_and_url() {
        let h = PageHistory::memory();
        let rec = PageRecord {
            etag: Some("\"e\"".into()),
            outlinks: Some(vec!["https://a.test/x".into()]),
            ..Default::default()
        };
        let own = page(Some("a"), "http://m1", "idx");
        h.save(&own, &rec).await.unwrap();
        assert_eq!(h.get(&own).await.unwrap(), Some(rec));
        for other in [
            page(Some("a"), "http://m1", "other"),
            page(Some("b"), "http://m1", "idx"),
            page(Some("a"), "http://m2", "idx"),
            page(None, "http://m1", "idx"),
        ] {
            assert_eq!(h.get(&other).await.unwrap(), None);
        }
    }

    /// Records of older crawlers live under another key and are not read.
    #[test]
    fn older_keys_are_not_read() {
        let key = PageHistory::redis_key(&page(Some("a"), "http://m1", "idx"));
        assert!(key.starts_with("crawl_page_history:v2:a:"), "{key}");
    }

    #[test]
    fn a_record_without_outlinks_is_not_used_for_conditional_requests() {
        let old: PageRecord = serde_json::from_str(r#"{"etag":"\"e\"","crawled_at":1}"#).unwrap();
        assert!(!old.usable_for_conditional_request());
        let new = PageRecord {
            outlinks: Some(vec![]),
            ..old
        };
        assert!(new.usable_for_conditional_request());
        assert!(!PageRecord {
            outlinks: Some(vec![]),
            ..Default::default()
        }
        .usable_for_conditional_request());
    }

    #[test]
    fn a_record_with_cut_outlinks_is_not_used_for_conditional_requests() {
        let with_links = |count: usize| PageRecord {
            etag: Some("\"e\"".into()),
            outlinks: Some(vec!["https://a.test/x".into(); count]),
            ..Default::default()
        };
        assert!(with_links(MAX_STORED_LINKS - 1).usable_for_conditional_request());
        assert!(!with_links(MAX_STORED_LINKS).usable_for_conditional_request());
    }
}
