//! Pages whose documents Meilisearch accepted, shared by the two sides of an
//! incremental crawl: the content worker records a page here once Meilisearch
//! accepted all of its documents (for a page split into sections, once its old
//! sections are gone too, see [`FollowUp`](crate::FollowUp)), and the crawler
//! answers a page from its history only when that record is there.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use scrapix_core::{Result, ScrapixError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::meilisearch::canonical_json;
use crate::RedisStorage;

/// How long a page is remembered without a re-crawl: 30 days.
pub const PAGE_HISTORY_TTL: Duration = Duration::from_secs(86400 * 30);

/// Most documents a page may have to be recorded. A page split into more
/// blocks is always fetched in full.
pub const MAX_ACCEPTED_DOCUMENTS: usize = 1000;

/// Hex SHA-256 of `value` as JSON with sorted object keys (maps come in a
/// different order from one message to the next).
pub fn stable_hash(value: &impl Serialize) -> String {
    let json = serde_json::to_value(value)
        .map(|v| canonical_json(&v))
        .unwrap_or_default();
    Sha256::digest(json.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What a page is remembered under: its tenant (`None` in standalone), its
/// destination (Meilisearch URL and index) and its URL.
pub fn page_key(
    tenant: Option<&str>,
    meilisearch_url: Option<&str>,
    index_uid: &str,
    url: &str,
) -> String {
    let tenant = tenant.filter(|t| !t.is_empty());
    let destination = meilisearch_url
        .map(|u| u.trim_end_matches('/'))
        .filter(|u| !u.is_empty());
    let id = stable_hash(&(tenant, destination, index_uid, url));
    format!("{}:{id}", tenant.unwrap_or("standalone"))
}

/// The documents Meilisearch accepted for one fetch of a page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcceptedPage {
    /// `message_id` of the raw page the documents come from.
    pub page_message_id: String,
    /// Their primary key values.
    pub document_ids: Vec<String>,
}

/// Where accepted pages live: Redis in production, memory in tests.
pub enum AcceptedPages {
    Redis(Arc<RedisStorage>),
    Memory(Mutex<HashMap<String, AcceptedPage>>),
}

impl AcceptedPages {
    pub fn redis(storage: Arc<RedisStorage>) -> Self {
        Self::Redis(storage)
    }

    pub fn memory() -> Self {
        Self::Memory(Mutex::new(HashMap::new()))
    }

    fn redis_key(page_key: &str) -> String {
        format!("crawl_page_accepted:v2:{page_key}")
    }

    /// The last accepted fetch of the page `key` (see [`page_key`]).
    pub async fn get(&self, key: &str) -> Result<Option<AcceptedPage>> {
        match self {
            Self::Redis(storage) => match storage.get(&Self::redis_key(key)).await? {
                Some(json) => serde_json::from_str(&json).map(Some).map_err(|e| {
                    ScrapixError::Storage(format!("Failed to deserialize accepted page: {e}"))
                }),
                None => Ok(None),
            },
            Self::Memory(map) => Ok(map.lock().get(key).cloned()),
        }
    }

    pub async fn save(&self, key: &str, page: &AcceptedPage) -> Result<()> {
        match self {
            Self::Redis(storage) => {
                let json = serde_json::to_string(page).map_err(|e| {
                    ScrapixError::Storage(format!("Failed to serialize accepted page: {e}"))
                })?;
                storage
                    .set(&Self::redis_key(key), &json, Some(PAGE_HISTORY_TTL))
                    .await
            }
            Self::Memory(map) => {
                map.lock().insert(key.to_string(), page.clone());
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_key_separates_tenants_destinations_indexes_and_urls() {
        let key = page_key(Some("a"), Some("http://m1"), "idx", "https://s.test/");
        assert_eq!(
            key,
            page_key(Some("a"), Some("http://m1/"), "idx", "https://s.test/")
        );
        for other in [
            page_key(Some("b"), Some("http://m1"), "idx", "https://s.test/"),
            page_key(None, Some("http://m1"), "idx", "https://s.test/"),
            page_key(Some("a"), Some("http://m2"), "idx", "https://s.test/"),
            page_key(Some("a"), None, "idx", "https://s.test/"),
            page_key(Some("a"), Some("http://m1"), "other", "https://s.test/"),
            page_key(Some("a"), Some("http://m1"), "idx", "https://s.test/x"),
        ] {
            assert_ne!(key, other);
        }
    }

    #[test]
    fn a_stable_hash_ignores_map_order() {
        let a: serde_json::Value = serde_json::from_str(r#"{"x":1,"y":{"b":1,"a":2}}"#).unwrap();
        let b: serde_json::Value = serde_json::from_str(r#"{"y":{"a":2,"b":1},"x":1}"#).unwrap();
        assert_eq!(stable_hash(&a), stable_hash(&b));
        assert_ne!(stable_hash(&a), stable_hash(&serde_json::json!({"x": 2})));
    }
}
