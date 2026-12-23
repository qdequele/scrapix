//! Ack timing of the buffered Meilisearch writer (R2): a document's `Ack`
//! fires only after Meilisearch accepted (HTTP 202 + taskUid) the batch
//! containing it; a failed batch keeps its (document, ack) pairs for the
//! next flush.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use scrapix_core::{Ack, Document};
use scrapix_storage::{JsonDocument, MeilisearchStorageBuilder};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn task_accepted() -> ResponseTemplate {
    ResponseTemplate::new(202).set_body_json(serde_json::json!({
        "taskUid": 1, "indexUid": "i", "status": "enqueued", "type": "documentAdditionOrUpdate",
        "enqueuedAt": "2026-01-01T00:00:00Z"}))
}

fn counting_ack(counter: &Arc<AtomicUsize>) -> Ack {
    let counter = counter.clone();
    Ack::from_fn(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    })
}

fn doc(n: usize) -> Document {
    Document::new(format!("https://a.test/{n}"), "a.test")
}

#[tokio::test]
async fn acks_only_after_meilisearch_accepts_the_batch() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/.*/documents$"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .mount(&ms)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/.*/documents$"))
        .respond_with(task_accepted())
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(10)
        .connect()
        .unwrap();
    let acked = Arc::new(AtomicUsize::new(0));
    for n in 0..3 {
        storage
            .add_document_to_index(doc(n), "i", counting_ack(&acked))
            .await
            .unwrap();
    }
    assert_eq!(acked.load(Ordering::SeqCst), 0, "buffered, not yet sent");

    assert!(storage.flush().await.is_err());
    assert_eq!(
        acked.load(Ordering::SeqCst),
        0,
        "rejected batch is not acked"
    );
    assert_eq!(storage.pending_count(), 3, "rejected batch is kept");

    assert_eq!(storage.flush().await.unwrap(), 3);
    assert_eq!(acked.load(Ordering::SeqCst), 3);
    assert_eq!(storage.pending_count(), 0);
}

#[tokio::test]
async fn full_batch_is_sent_and_acked_by_add() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/.*/documents$"))
        .respond_with(task_accepted())
        .expect(1)
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(2)
        .connect()
        .unwrap();
    let acked = Arc::new(AtomicUsize::new(0));
    storage
        .add_document_to_index(doc(0), "idx", counting_ack(&acked))
        .await
        .unwrap();
    assert_eq!(acked.load(Ordering::SeqCst), 0);
    storage
        .add_document_to_index(doc(1), "idx", counting_ack(&acked))
        .await
        .unwrap();
    assert_eq!(acked.load(Ordering::SeqCst), 2);
}

/// Mocks an existing index `existing` whose filterable attributes are
/// `filterable`; PATCH /settings must never be called.
async fn existing_index(filterable: serde_json::Value) -> MockServer {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/indexes/existing$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "uid": "existing", "primaryKey": "uid",
            "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z"})))
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(
            r"^/indexes/existing/settings/filterable-attributes$",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(filterable))
        .mount(&ms)
        .await;
    Mock::given(method("PATCH"))
        .and(path_regex(r"^/indexes/existing/settings$"))
        .respond_with(task_accepted())
        .expect(0)
        .mount(&ms)
        .await;
    ms
}

fn keep_settings() -> scrapix_core::JobSpec {
    scrapix_core::JobSpec {
        keep_settings: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn keep_settings_skips_settings_on_existing_index() {
    let ms = existing_index(serde_json::json!([
        "domain",
        "_crawl_job_id",
        "_crawl_scope"
    ]))
    .await;
    Mock::given(method("PUT"))
        .and(path_regex(
            r"^/indexes/existing/settings/filterable-attributes$",
        ))
        .respond_with(task_accepted())
        .expect(0)
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "existing")
        .connect()
        .unwrap();
    assert!(
        storage
            .configure_index("existing", &Default::default(), Some(&keep_settings()))
            .await
    );
}

#[tokio::test]
async fn keep_settings_still_makes_cleanup_fields_filterable() {
    let ms = existing_index(serde_json::json!(["domain"])).await;
    Mock::given(method("PUT"))
        .and(path_regex(
            r"^/indexes/existing/settings/filterable-attributes$",
        ))
        .respond_with(task_accepted())
        .expect(1)
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "existing")
        .connect()
        .unwrap();
    assert!(
        storage
            .configure_index("existing", &Default::default(), Some(&keep_settings()))
            .await
    );

    let requests = ms.received_requests().await.unwrap();
    let put = requests
        .iter()
        .find(|r| r.method.as_str() == "PUT")
        .expect("filterable attributes updated");
    let body: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!(["domain", "_crawl_job_id", "_crawl_scope"])
    );
}

/// The entries of the index that are objects are given back as they were, and
/// the cleanup fields come before them: the first entry that matches wins.
#[tokio::test]
async fn keep_settings_preserves_granular_filterable_attributes() {
    let genre = serde_json::json!({"attributePatterns": ["genre"]});
    let all = serde_json::json!({
        "attributePatterns": ["*"],
        "features": {
            "facetSearch": true,
            "filter": {"equality": false, "comparison": true},
            "added_later": [1]
        }
    });
    let ms = existing_index(serde_json::json!(["domain", genre, "year", all])).await;
    Mock::given(method("PUT"))
        .and(path_regex(
            r"^/indexes/existing/settings/filterable-attributes$",
        ))
        .respond_with(task_accepted())
        .expect(1)
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "existing")
        .api_key("masterKey")
        .connect()
        .unwrap();
    assert!(
        storage
            .configure_index("existing", &Default::default(), Some(&keep_settings()))
            .await
    );

    let requests = ms.received_requests().await.unwrap();
    let put = requests
        .iter()
        .find(|r| r.method.as_str() == "PUT")
        .expect("filterable attributes updated");
    assert_eq!(put.headers["authorization"], "Bearer masterKey");
    let body: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!([
            "domain",
            "_crawl_job_id",
            "_crawl_scope",
            genre,
            "year",
            all
        ])
    );
}

#[tokio::test]
async fn permanently_refused_batch_is_rejected_not_retried() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/.*/documents$"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "message": "The provided API key is invalid.", "code": "invalid_api_key",
            "type": "auth", "link": "https://docs.meilisearch.com/errors#invalid_api_key"})))
        .expect(1)
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(10)
        .connect()
        .unwrap();
    let acked = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(AtomicUsize::new(0));
    for n in 0..2 {
        let r = rejected.clone();
        let ack = scrapix_storage::DocAck::new(counting_ack(&acked)).on_reject(move |_| {
            r.fetch_add(1, Ordering::SeqCst);
        });
        storage
            .add_document_to_index(doc(n), "i", ack)
            .await
            .unwrap();
    }

    assert!(storage.flush().await.is_err());
    assert_eq!(acked.load(Ordering::SeqCst), 0);
    assert_eq!(rejected.load(Ordering::SeqCst), 2);
    assert_eq!(storage.pending_count(), 0, "refused batch is not kept");
    // Nothing left to send: the next flush makes no request (expect(1)).
    assert_eq!(storage.flush().await.unwrap(), 0);
}

#[tokio::test]
async fn backpressure_wait_is_time_boxed() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/.*/documents$"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(1)
        .backpressure_timeout(std::time::Duration::from_millis(300))
        .connect()
        .unwrap();
    let acked = Arc::new(AtomicUsize::new(0));
    // 4 * batch_size documents fill the buffer (every flush fails retryably).
    for n in 0..4 {
        storage
            .add_document_to_index(doc(n), "i", counting_ack(&acked))
            .await
            .unwrap();
    }
    assert_eq!(storage.pending_count(), 4);

    let reason = Arc::new(parking_lot::Mutex::new(None::<String>));
    let r = reason.clone();
    let ack = scrapix_storage::DocAck::new(counting_ack(&acked)).on_reject(move |why| {
        *r.lock() = Some(why);
    });
    let started = std::time::Instant::now();
    assert!(storage
        .add_document_to_index(doc(9), "i", ack)
        .await
        .is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(
        reason.lock().as_deref(),
        Some("meilisearch backpressure timeout")
    );
    assert_eq!(acked.load(Ordering::SeqCst), 0);
    // The next attempt gives the buffered ones up too.
    assert!(storage.flush().await.is_err());
    assert_eq!(storage.pending_count(), 0);
    assert_eq!(acked.load(Ordering::SeqCst), 0);
}

/// A Meilisearch that answers its index lookups and refuses every write (a
/// full disk) is not answering: the documents are given up in the end.
#[tokio::test]
async fn answered_lookups_do_not_hide_refused_writes() {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "uid": "i", "primaryKey": "uid",
            "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z"})))
        .mount(&ms)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "message": "No space left on device", "code": "no_space_left_on_device",
            "type": "system", "link": "https://docs.meilisearch.com"})))
        .with_priority(6)
        .mount(&ms)
        .await;
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .stalled_after(std::time::Duration::from_millis(500))
        .backpressure_timeout(std::time::Duration::from_secs(1))
        .connect()
        .unwrap();
    storage
        .ensure_configured("i", "job", &markdown(true), None)
        .await;
    let rejected = Arc::new(AtomicUsize::new(0));
    let r = rejected.clone();
    let ack = scrapix_storage::DocAck::new(Ack::noop()).on_reject(move |_| {
        r.fetch_add(1, Ordering::SeqCst);
    });
    storage
        .add_document_to_index(doc(1), "i", ack)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let mut stalled = false;
    while storage.pending_count() > 0 && started.elapsed() < std::time::Duration::from_secs(5) {
        assert!(storage.flush().await.is_err());
        stalled |= storage.is_stalled();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(stalled);
    assert_eq!(rejected.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn job_settings_are_merged_over_feature_defaults() {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/indexes/fresh$"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "message": "Index `fresh` not found.", "code": "index_not_found",
            "type": "invalid_request", "link": "https://docs.meilisearch.com/errors#index_not_found"})))
        .mount(&ms)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes$"))
        .respond_with(task_accepted())
        .expect(1)
        .mount(&ms)
        .await;
    Mock::given(method("PATCH"))
        .and(path_regex(r"^/indexes/fresh/settings$"))
        .respond_with(task_accepted())
        .expect(1)
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "fresh")
        .primary_key("id")
        .connect()
        .unwrap();
    let spec = scrapix_core::JobSpec {
        keep_settings: true, // index does not exist yet → settings still applied
        index_settings: Some(scrapix_core::MeilisearchSettings {
            searchable_attributes: Some(vec!["title".into()]),
            filterable_attributes: Some(vec!["lang".into()]),
            stop_words: Some(vec!["the".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    storage
        .configure_index("fresh", &Default::default(), Some(&spec))
        .await;

    let requests = ms.received_requests().await.unwrap();
    let create = requests
        .iter()
        .find(|r| r.method.as_str() == "POST" && r.url.path() == "/indexes")
        .expect("index created");
    let body: serde_json::Value = serde_json::from_slice(&create.body).unwrap();
    assert_eq!(body["primaryKey"], "id");
    let settings = requests
        .iter()
        .find(|r| r.method.as_str() == "PATCH")
        .expect("settings applied");
    let body: serde_json::Value = serde_json::from_slice(&settings.body).unwrap();
    assert_eq!(body["searchableAttributes"], serde_json::json!(["title"]));
    // Job's filterable list replaces the defaults, but `_crawl_job_id` and
    // `_crawl_scope` stay filterable: the Replace index strategy's
    // stale-document cleanup needs them.
    let filterable: Vec<String> =
        serde_json::from_value(body["filterableAttributes"].clone()).unwrap();
    assert!(filterable.contains(&"lang".to_string()));
    assert!(filterable.contains(&"_crawl_job_id".to_string()));
    assert!(filterable.contains(&"_crawl_scope".to_string()));
    assert!(!filterable.contains(&"domain".to_string()));
    assert_eq!(body["stopWords"], serde_json::json!(["the"]));
    assert_eq!(body["pagination"]["maxTotalHits"], 10000);
}

/// Settings JSON with synonyms keys in the given order.
fn spec_with_synonyms(keys: &[&str]) -> scrapix_core::JobSpec {
    let synonyms: Vec<String> = keys
        .iter()
        .map(|k| format!("\"{k}\": [\"{k}-alt\", \"{k}-other\"]"))
        .collect();
    let json = format!(
        r#"{{"index_settings": {{"synonyms": {{{}}}, "stop_words": ["a"]}}}}"#,
        synonyms.join(",")
    );
    serde_json::from_str(&json).unwrap()
}

#[tokio::test]
async fn settings_fingerprint_is_independent_of_map_order() {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/indexes/syn$"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "message": "not found", "code": "index_not_found",
            "type": "invalid_request", "link": "https://docs.meilisearch.com"})))
        .mount(&ms)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes$"))
        .respond_with(task_accepted())
        .mount(&ms)
        .await;
    Mock::given(method("PATCH"))
        .and(path_regex(r"^/indexes/syn/settings$"))
        .respond_with(task_accepted())
        .expect(1)
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "syn")
        .connect()
        .unwrap();
    let keys = [
        "car", "phone", "house", "tv", "laptop", "shoe", "bike", "book",
    ];
    let mut reversed = keys;
    reversed.reverse();
    let features = Default::default();
    let first = spec_with_synonyms(&keys);
    let fp = storage.settings_fingerprint("syn", &features, Some(&first));
    // Many independent deserializations (fresh HashMap seeds each time).
    for i in 0..20 {
        let spec = spec_with_synonyms(if i % 2 == 0 { &keys } else { &reversed });
        assert_eq!(
            storage.settings_fingerprint("syn", &features, Some(&spec)),
            fp
        );
    }

    storage
        .ensure_configured("syn", "job", &features, Some(&first))
        .await;
    storage
        .ensure_configured(
            "syn",
            "job",
            &features,
            Some(&spec_with_synonyms(&reversed)),
        )
        .await;
    // PATCH expect(1) is verified when the mock server drops.
}

/// Number of documents in each document-addition request received so far.
async fn batch_sizes(ms: &MockServer) -> Vec<usize> {
    ms.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/documents"))
        .map(|r| {
            serde_json::from_slice::<Vec<serde_json::Value>>(&r.body)
                .unwrap()
                .len()
        })
        .collect()
}

/// A document whose JSON is a little over `bytes` bytes.
fn big_doc(n: usize, bytes: usize) -> Document {
    let mut doc = doc(n);
    doc.content = Some("x".repeat(bytes));
    doc
}

#[tokio::test]
async fn batches_are_cut_by_serialized_size() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/.*/documents$"))
        .respond_with(task_accepted())
        .mount(&ms)
        .await;

    // Each document is ~10 KB; 25 KB per request holds two of them.
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(100)
        .max_batch_bytes(25_000)
        .connect()
        .unwrap();
    let acked = Arc::new(AtomicUsize::new(0));
    for n in 0..5 {
        storage
            .add_document_to_index(big_doc(n, 10_000), "i", counting_ack(&acked))
            .await
            .unwrap();
    }
    storage.flush().await.unwrap();

    let sizes = batch_sizes(&ms).await;
    assert_eq!(sizes.iter().sum::<usize>(), 5, "every document sent once");
    assert!(
        sizes.iter().all(|n| *n <= 2),
        "no request above the byte cap: {sizes:?}"
    );
    assert_eq!(acked.load(Ordering::SeqCst), 5);
    assert_eq!(storage.pending_count(), 0);
    for request in ms.received_requests().await.unwrap() {
        assert!(request.body.len() <= 25_000 + 2, "request over the cap");
    }
}

#[tokio::test]
async fn a_document_larger_than_the_byte_cap_is_sent_alone() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/.*/documents$"))
        .respond_with(task_accepted())
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(100)
        .max_batch_bytes(1_000)
        .connect()
        .unwrap();
    let acked = Arc::new(AtomicUsize::new(0));
    for n in 0..3 {
        storage
            .add_document_to_index(big_doc(n, 5_000), "i", counting_ack(&acked))
            .await
            .unwrap();
    }
    storage.flush().await.unwrap();
    assert_eq!(batch_sizes(&ms).await, vec![1, 1, 1]);
    assert_eq!(acked.load(Ordering::SeqCst), 3);
}

fn payload_too_large() -> ResponseTemplate {
    ResponseTemplate::new(413).set_body_json(serde_json::json!({
        "message": "The provided payload reached the size limit.",
        "code": "payload_too_large", "type": "invalid_request",
        "link": "https://docs.meilisearch.com/errors#payload_too_large"}))
}

/// Documents in a document-addition request body.
fn docs_in(request: &wiremock::Request) -> Vec<serde_json::Value> {
    serde_json::from_slice(&request.body).unwrap()
}

#[tokio::test]
async fn payload_too_large_splits_the_batch_and_retries_the_halves() {
    let ms = MockServer::start().await;
    // Meilisearch accepts at most one document per request here.
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/.*/documents$"))
        .respond_with(|request: &wiremock::Request| {
            if docs_in(request).len() > 1 {
                payload_too_large()
            } else {
                task_accepted()
            }
        })
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(10)
        .connect()
        .unwrap();
    let acked = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(AtomicUsize::new(0));
    for n in 0..4 {
        let r = rejected.clone();
        let ack = scrapix_storage::DocAck::new(counting_ack(&acked)).on_reject(move |_| {
            r.fetch_add(1, Ordering::SeqCst);
        });
        storage
            .add_document_to_index(doc(n), "i", ack)
            .await
            .unwrap();
    }

    assert_eq!(storage.flush().await.unwrap(), 4);
    assert_eq!(acked.load(Ordering::SeqCst), 4, "every document accepted");
    assert_eq!(rejected.load(Ordering::SeqCst), 0, "none rejected");
    assert_eq!(storage.pending_count(), 0);
    // 4 -> 2 + 2 -> 1 + 1 + 1 + 1, halves in buffer order.
    assert_eq!(batch_sizes(&ms).await, vec![4, 2, 1, 1, 2, 1, 1]);
    let single: Vec<String> = ms
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(docs_in)
        .filter(|docs| docs.len() == 1)
        .map(|docs| docs[0]["url"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        single,
        (0..4)
            .map(|n| format!("https://a.test/{n}"))
            .collect::<Vec<_>>(),
        "documents are accepted in buffer order"
    );
}

#[tokio::test]
async fn a_single_document_refused_for_its_size_is_rejected() {
    let ms = MockServer::start().await;
    // A proxy's bare 413 (no Meilisearch error body) for the oversized
    // document only.
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/.*/documents$"))
        .respond_with(|request: &wiremock::Request| {
            if request.body.len() > 5_000 {
                ResponseTemplate::new(413)
            } else {
                task_accepted()
            }
        })
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(10)
        .connect()
        .unwrap();
    let acked = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(std::sync::Mutex::new(Vec::new()));
    for (n, size) in [(0, 10), (1, 6_000), (2, 10)] {
        let r = rejected.clone();
        let ack = scrapix_storage::DocAck::new(counting_ack(&acked))
            .on_reject(move |reason| r.lock().unwrap().push((n, reason)));
        storage
            .add_document_to_index(big_doc(n, size), "i", ack)
            .await
            .unwrap();
    }

    assert!(storage.flush().await.is_err(), "the refusal is reported");
    assert_eq!(acked.load(Ordering::SeqCst), 2, "the small documents pass");
    let rejected = rejected.lock().unwrap();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].0, 1, "only the oversized document is rejected");
    assert!(rejected[0].1.contains("413"), "{}", rejected[0].1);
    assert_eq!(storage.pending_count(), 0);
}

#[tokio::test]
async fn retryable_failure_after_a_split_keeps_the_unsent_documents_in_order() {
    let ms = MockServer::start().await;
    // First: the batch of 4 is too large. Then the first half passes and
    // the second half hits a 500.
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/.*/documents$"))
        .respond_with(
            move |_: &wiremock::Request| match seen.fetch_add(1, Ordering::SeqCst) {
                0 => payload_too_large(),
                1 => task_accepted(),
                2 => ResponseTemplate::new(500),
                _ => task_accepted(),
            },
        )
        .mount(&ms)
        .await;

    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(10)
        .connect()
        .unwrap();
    let acked = Arc::new(AtomicUsize::new(0));
    for n in 0..4 {
        storage
            .add_document_to_index(doc(n), "i", counting_ack(&acked))
            .await
            .unwrap();
    }

    assert!(storage.flush().await.is_err());
    assert_eq!(acked.load(Ordering::SeqCst), 2, "first half accepted");
    assert_eq!(storage.pending_count(), 2, "second half kept for retry");

    assert_eq!(storage.flush().await.unwrap(), 2);
    assert_eq!(acked.load(Ordering::SeqCst), 4);
    let last = ms.received_requests().await.unwrap().pop().unwrap();
    let urls: Vec<String> = docs_in(&last)
        .iter()
        .map(|d| d["url"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(urls, vec!["https://a.test/2", "https://a.test/3"]);
}

/// While Meilisearch does not answer, the pages of a job wait for one
/// attempt at its settings, not for one each; the settings are sent before
/// the documents once it is back.
#[tokio::test]
async fn a_failed_configuration_is_tried_once_and_sent_before_the_documents() {
    let ms = MockServer::start().await;
    // Down: the index lookup hangs past the client's timeout.
    Mock::given(method("GET"))
        .and(path_regex(r"^/indexes/[^/]+$"))
        .respond_with(ResponseTemplate::new(500).set_delay(std::time::Duration::from_secs(5)))
        .up_to_n_times(1)
        .mount(&ms)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "message": "not found", "code": "index_not_found",
            "type": "invalid_request", "link": "https://docs.meilisearch.com"})))
        .mount(&ms)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(task_accepted())
        .with_priority(6)
        .mount(&ms)
        .await;
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .timeout(std::time::Duration::from_millis(400))
        .stalled_after(std::time::Duration::ZERO)
        .connect()
        .unwrap();
    let features = scrapix_core::FeaturesConfig::default();

    let started = std::time::Instant::now();
    let page = || storage.ensure_configured("i", "job", &features, None);
    tokio::join!(page(), page(), page(), page(), page());
    assert!(started.elapsed() < std::time::Duration::from_millis(1200));
    assert_eq!(ms.received_requests().await.unwrap().len(), 1, "one try");
    assert!(storage.is_stalled());

    storage
        .add_document_to_index(doc(1), "i", Ack::noop())
        .await
        .unwrap();
    assert_eq!(storage.flush().await.unwrap(), 1);
    assert!(!storage.is_stalled());
    let paths: Vec<String> = ms
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_string())
        .collect();
    let at = |suffix: &str| paths.iter().position(|p| p.ends_with(suffix));
    assert!(
        at("/settings").unwrap() < at("/documents").unwrap(),
        "{paths:?}"
    );
}

/// The documents of a page share one backpressure deadline.
#[tokio::test]
async fn a_page_waits_for_buffer_space_once() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&ms)
        .await;
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(1)
        .backpressure_timeout(std::time::Duration::from_millis(500))
        .connect()
        .unwrap();
    let rejected = Arc::new(AtomicUsize::new(0));
    let docs = (0..12)
        .map(|n| {
            let rejected = rejected.clone();
            let ack = scrapix_storage::DocAck::new(Ack::noop()).on_reject(move |_| {
                rejected.fetch_add(1, Ordering::SeqCst);
            });
            (JsonDocument::new(&doc(n)).unwrap(), ack)
        })
        .collect();
    let started = std::time::Instant::now();
    storage.add_page_to_index(docs, "i").await;
    // Eight documents past the buffer: 4 s if each had its own deadline.
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(rejected.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn holds_job_documents_needs_every_document_of_the_job() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/indexes/i/documents/fetch$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{"_crawl_job_id": "j1"}, {"_crawl_job_id": "j1"}],
            "offset": 0, "limit": 2, "total": 2})))
        .mount(&ms)
        .await;
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .connect()
        .unwrap();
    let ids = |n: usize| (0..n).map(|i| format!("d{i}")).collect::<Vec<_>>();
    let holds = |n, job| {
        let (storage, ids) = (&storage, ids(n));
        async move { storage.holds_job_documents("i", &ids, job).await.unwrap() }
    };
    assert!(holds(2, "j1").await);
    assert!(!holds(3, "j1").await, "one is gone");
    assert!(!holds(2, "j2").await, "written by another job");
    let body: serde_json::Value =
        serde_json::from_slice(&ms.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(body["ids"], serde_json::json!(["d0", "d1"]));
}

/// Features whose settings make `markdown` searchable, or not.
fn markdown(enabled: bool) -> scrapix_core::FeaturesConfig {
    scrapix_core::FeaturesConfig {
        markdown: Some(scrapix_core::FeatureToggle {
            enabled,
            include_pages: vec![],
            exclude_pages: vec![],
        }),
        ..Default::default()
    }
}

/// Whether each settings request received so far made `markdown` searchable.
async fn settings_sent(ms: &MockServer) -> Vec<bool> {
    ms.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "PATCH")
        .map(|r| {
            let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            body["searchableAttributes"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("markdown"))
        })
        .collect()
}

/// A Meilisearch whose first `failures` settings requests answer 503.
async fn settings_failing(failures: u64) -> MockServer {
    let ms = MockServer::start().await;
    if failures > 0 {
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(failures)
            .mount(&ms)
            .await;
    }
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "message": "not found", "code": "index_not_found",
            "type": "invalid_request", "link": "https://docs.meilisearch.com"})))
        .mount(&ms)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(task_accepted())
        .with_priority(6)
        .mount(&ms)
        .await;
    ms
}

/// The settings of a job that failed are not sent over a newer job's, by a
/// flush or by a late page of the older job, whichever storage it uses.
#[tokio::test]
async fn an_older_jobs_failed_settings_never_replace_a_newer_jobs() {
    // The second round gives the newer job another batch size, so a storage
    // of its own.
    for same_storage in [true, false] {
        let ms = settings_failing(2).await;
        let shared = Arc::new(scrapix_storage::meilisearch::IndexConfigurations::default());
        let connect = || {
            MeilisearchStorageBuilder::new(ms.uri(), "i")
                .configurations(shared.clone())
                .connect()
                .unwrap()
        };
        let older = connect();
        let other = connect();
        let newer = if same_storage { &older } else { &other };

        older
            .ensure_configured("i", "a", &markdown(false), None)
            .await;
        older
            .add_document_to_index(doc(1), "i", Ack::noop())
            .await
            .unwrap();
        assert_eq!(older.flush().await.unwrap(), 1);
        assert_eq!(settings_sent(&ms).await, vec![false, false], "both failed");

        newer
            .ensure_configured("i", "b", &markdown(true), None)
            .await;
        for (n, storage) in [(2, newer), (3, &older)] {
            storage
                .add_document_to_index(doc(n), "i", Ack::noop())
                .await
                .unwrap();
            assert_eq!(storage.flush().await.unwrap(), 1);
        }
        older
            .ensure_configured("i", "a", &markdown(false), None)
            .await;
        assert_eq!(settings_sent(&ms).await, vec![false, false, true]);
    }
}

/// When several jobs failed to configure an index, only the newest one's
/// settings are sent once Meilisearch is back.
#[tokio::test]
async fn after_an_outage_only_the_newest_settings_are_sent() {
    let ms = settings_failing(8).await;
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .connect()
        .unwrap();
    for n in 0..8 {
        storage
            .ensure_configured("i", &format!("job-{n}"), &markdown(n == 7), None)
            .await;
    }
    storage
        .add_document_to_index(doc(1), "i", Ack::noop())
        .await
        .unwrap();
    assert_eq!(storage.flush().await.unwrap(), 1);
    assert_eq!(settings_sent(&ms).await[8..], [true]);
}

/// A job asking again for settings an earlier job applied gets them, even
/// when another job changed them in between.
#[tokio::test]
async fn a_new_job_gets_its_settings_back() {
    let ms = settings_failing(0).await;
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .connect()
        .unwrap();
    for (job, enabled) in [("a", false), ("b", true), ("a", false), ("c", false)] {
        storage
            .ensure_configured("i", job, &markdown(enabled), None)
            .await;
    }
    assert_eq!(settings_sent(&ms).await, vec![false, true, false]);
}

/// Documents waiting for buffer space make one attempt together, and are
/// indexed when Meilisearch is back before the timeout.
#[tokio::test]
async fn documents_waiting_for_a_full_buffer_share_their_attempts() {
    let ms = MockServer::start().await;
    let down = Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount_as_scoped(&ms)
        .await;
    Mock::given(method("POST"))
        .respond_with(task_accepted())
        .mount(&ms)
        .await;
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .batch_size(1)
        .backpressure_timeout(std::time::Duration::from_secs(20))
        .connect()
        .unwrap();
    let storage = Arc::new(storage);
    let acked = Arc::new(AtomicUsize::new(0));
    for n in 0..4 {
        storage
            .add_document_to_index(doc(n), "i", counting_ack(&acked))
            .await
            .unwrap();
    }
    let mut waiting = tokio::task::JoinSet::new();
    for n in 4..60 {
        let (storage, ack) = (storage.clone(), counting_ack(&acked));
        waiting.spawn(async move { storage.add_document_to_index(doc(n), "i", ack).await });
    }
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    let attempts = down.received_requests().await.len();
    assert!(attempts < 12, "{attempts} attempts");
    drop(down);
    while let Some(added) = waiting.join_next().await {
        added.unwrap().unwrap();
    }
    storage.flush().await.unwrap();
    assert_eq!(acked.load(Ordering::SeqCst), 60);
}

/// The old blocks of a page are found by it, whatever list the job sends.
#[tokio::test]
async fn the_page_of_a_block_stays_filterable() {
    let ms = settings_failing(0).await;
    let storage = MeilisearchStorageBuilder::new(ms.uri(), "i")
        .connect()
        .unwrap();
    let spec = scrapix_core::JobSpec {
        index_settings: Some(scrapix_core::MeilisearchSettings {
            filterable_attributes: Some(vec!["url".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    for (job, enabled) in [("whole", false), ("split", true)] {
        let features = scrapix_core::FeaturesConfig {
            block_split: Some(scrapix_core::FeatureToggle {
                enabled,
                include_pages: vec![],
                exclude_pages: vec![],
            }),
            ..Default::default()
        };
        storage
            .ensure_configured("i", job, &features, Some(&spec))
            .await;
    }
    let sent: Vec<bool> = ms
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "PATCH")
        .map(|r| {
            let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            let filterable = body["filterableAttributes"].as_array().unwrap();
            filterable.iter().any(|f| f == "parent_document_id")
        })
        .collect();
    assert_eq!(sent, [false, true]);
}
