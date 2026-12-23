//! The old sections of re-indexed pages leave the index, all of them and
//! nothing else, on a fake Meilisearch that honours `limit`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use scrapix_storage::{
    AcceptedPage, IndexedPageDocuments, MeilisearchStorage, MeilisearchStorageBuilder,
};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const PAGES: usize = 100;
const SECTIONS: usize = 60;

type Docs = Arc<Mutex<BTreeMap<String, Value>>>;

fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

fn uid(page: usize, section: usize) -> String {
    format!("p{page:03}-{section}")
}

fn write(docs: &Docs, job: &str, fetched: i64, page: usize, sections: std::ops::Range<usize>) {
    let mut docs = docs.lock().unwrap();
    for section in sections {
        let uid = uid(page, section);
        docs.insert(
            uid.clone(),
            json!({"uid": uid, "parent_document_id": format!("p{page:03}"),
                "_crawl_job_id": job, "_crawl_scope": "s", "crawled_at": at(fetched).to_rfc3339()}),
        );
    }
}

/// `field = "v"` or `field IN ["v", ..]`, joined by AND, then by OR.
fn matches(filter: &str, doc: &Value) -> bool {
    let holds = |clause: &str| {
        ["_crawl_scope", "parent_document_id", "_crawl_job_id"]
            .iter()
            .filter(|field| clause.contains(*field))
            .all(|field| clause.contains(&format!("\"{}\"", doc[*field].as_str().unwrap())))
    };
    let (scope, pages) = filter.split_once(" AND ").unwrap();
    holds(scope)
        && pages
            .split(" OR ")
            .any(|page| page.split(" AND ").all(holds))
}

async fn meilisearch(docs: &Docs) -> MockServer {
    let ms = MockServer::start().await;
    let held = docs.clone();
    Mock::given(method("POST"))
        .and(path("/indexes/i/documents/fetch"))
        .respond_with(move |req: &Request| {
            let query: Value = req.body_json().unwrap();
            let filter = query["filter"].as_str().unwrap();
            let docs = held.lock().unwrap();
            let found: Vec<&Value> = docs.values().filter(|d| matches(filter, d)).collect();
            let limit = query["limit"].as_u64().unwrap() as usize;
            ResponseTemplate::new(200).set_body_json(json!({
                "results": &found[..found.len().min(limit)],
                "limit": limit, "offset": 0, "total": found.len()}))
        })
        .mount(&ms)
        .await;
    let held = docs.clone();
    Mock::given(method("POST"))
        .and(path("/indexes/i/documents/delete"))
        .respond_with(move |req: &Request| {
            let query: Value = req.body_json().unwrap();
            let filter = query["filter"].as_str().unwrap();
            held.lock().unwrap().retain(|_, d| !matches(filter, d));
            ResponseTemplate::new(202).set_body_json(json!({
                "taskUid": 1, "indexUid": "i", "status": "enqueued",
                "type": "documentDeletion", "enqueuedAt": "2026-01-01T00:00:00Z"}))
        })
        .mount(&ms)
        .await;
    ms
}

fn accepted(storage: &MeilisearchStorage, page: usize, sections: usize) {
    let document_ids: Vec<String> = (0..sections).map(|s| uid(page, s)).collect();
    storage.followed().page_accepted(IndexedPageDocuments {
        page_id: format!("p{page:03}"),
        document_ids: document_ids.clone(),
        job_id: "new".into(),
        crawl_scope: "s".into(),
        fetched_at: at(2_000),
        records: vec![(
            format!("page-{page}"),
            AcceptedPage {
                page_message_id: "m".into(),
                document_ids,
            },
        )],
    });
}

/// Follow up for `secs` or until `pages` are given back, and return how many
/// were.
async fn follow(storage: &MeilisearchStorage, secs: u64, pages: usize) -> usize {
    let mut clean = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while tokio::time::Instant::now() < deadline && clean < pages {
        if storage.follow_up_due() {
            clean += storage.follow_up("i").await.clean.len();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    clean
}

#[tokio::test]
async fn long_pages_lose_all_their_old_sections_however_late_the_new_ones() {
    let docs = Docs::default();
    for page in 0..PAGES {
        write(&docs, "old", 1_000, page, 0..SECTIONS);
    }
    let ms = meilisearch(&docs).await;
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .connect()
        .unwrap();
    for page in 0..PAGES {
        accepted(&storage, page, SECTIONS - 1);
    }
    // Accepted, not indexed: nothing goes.
    assert_eq!(follow(&storage, 4, PAGES).await, 0);
    assert_eq!(docs.lock().unwrap().len(), PAGES * SECTIONS);

    for page in 0..PAGES {
        write(&docs, "new", 2_000, page, 0..SECTIONS - 1);
    }
    // Another run fetched the first page since, with a section of its own.
    write(&docs, "later", 3_000, 0, SECTIONS + 1..SECTIONS + 2);
    assert_eq!(follow(&storage, 40, PAGES).await, PAGES);
    let docs = docs.lock().unwrap();
    assert_eq!(docs.len(), PAGES * (SECTIONS - 1) + 1);
    assert!(docs.values().all(|d| d["_crawl_job_id"] != "old"));
}

/// Meilisearch can accept documents, then fail to index them.
#[tokio::test]
async fn pages_that_never_reach_the_index_do_not_hold_back_the_next_ones() {
    const LOST: usize = 2_000;
    let docs = Docs::default();
    write(&docs, "old", 1_000, LOST, 0..2);
    let ms = meilisearch(&docs).await;
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .connect()
        .unwrap();
    for page in 0..LOST {
        accepted(&storage, page, 1);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    write(&docs, "new", 2_000, LOST, 0..1);
    accepted(&storage, LOST, 1);

    assert_eq!(follow(&storage, 60, 1).await, 1);
    let left: Vec<String> = docs.lock().unwrap().keys().cloned().collect();
    assert_eq!(left, [uid(LOST, 0)]);
    // Nor are they all looked for at once: 5 requests every 5 s at most, and
    // those of the page itself.
    assert!(ms.received_requests().await.unwrap().len() <= 65);
}
