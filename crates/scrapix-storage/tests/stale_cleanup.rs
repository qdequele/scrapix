//! Replace-strategy stale cleanup is scoped to the crawl: two saved configs
//! writing to one index (a blog crawl and a docs crawl) must not delete each
//! other's documents.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use scrapix_core::{CrawlScope, StalePages};
use scrapix_storage::meilisearch::MeilisearchStorage;
use wiremock::matchers::{body_string_contains, method, path, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const INDEX: &str = "my-crawl";
const JOB: &str = "3703d937-3cf9-41ca-9aee-3df7f4c41fd4";

fn task_accepted(uid: u32) -> ResponseTemplate {
    ResponseTemplate::new(202).set_body_json(serde_json::json!({
        "taskUid": uid, "indexUid": INDEX, "status": "enqueued",
        "type": "documentDeletion", "enqueuedAt": "2026-01-01T00:00:00Z"}))
}

fn task_succeeded(uid: u32) -> serde_json::Value {
    serde_json::json!({
        "uid": uid, "indexUid": INDEX, "status": "succeeded",
        "type": "documentDeletion", "details": null, "canceledBy": null, "error": null,
        "duration": "PT0.001S", "enqueuedAt": "2026-01-01T00:00:00Z",
        "startedAt": "2026-01-01T00:00:00Z", "finishedAt": "2026-01-01T00:00:00Z"})
}

/// A Meilisearch with `filterable` attributes on `my-crawl` whose unscoped
/// documents (no `_crawl_scope`) are `unscoped`.
async fn meilisearch(filterable: serde_json::Value, unscoped: serde_json::Value) -> MockServer {
    let ms = MockServer::start().await;
    mount(&ms, filterable, unscoped).await;
    ms
}

/// The mocks of [`meilisearch`]; those mounted before it come first.
async fn mount(ms: &MockServer, filterable: serde_json::Value, unscoped: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"results": [], "total": 0, "limit": 20, "from": null, "next": null}),
        ))
        .mount(ms)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/tasks/\d+$"))
        .respond_with(|req: &Request| {
            let uid: u32 = req.url.path().rsplit('/').next().unwrap().parse().unwrap();
            ResponseTemplate::new(200).set_body_json(task_succeeded(uid))
        })
        .mount(ms)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/indexes/{INDEX}/settings/filterable-attributes"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(filterable))
        .mount(ms)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!(
            "/indexes/{INDEX}/settings/filterable-attributes"
        )))
        .respond_with(task_accepted(1))
        .mount(ms)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/indexes/{INDEX}/documents/delete")))
        .respond_with(task_accepted(2))
        .mount(ms)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/indexes/{INDEX}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "uid": INDEX, "primaryKey": "uid",
            "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z"})))
        .mount(ms)
        .await;
    let total = unscoped.as_array().map_or(0, Vec::len);
    Mock::given(method("POST"))
        .and(path(format!("/indexes/{INDEX}/documents/fetch")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": unscoped, "limit": 1000, "offset": 0, "total": total})))
        .mount(ms)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/indexes/{INDEX}/documents/delete-batch")))
        .respond_with(task_accepted(3))
        .mount(ms)
        .await;
}

async fn bodies(ms: &MockServer, m: &str, p: &str) -> Vec<serde_json::Value> {
    ms.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == m && r.url.path() == p)
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

async fn cleanup(ms: &MockServer, scope: &CrawlScope, stale: &StalePages) {
    MeilisearchStorage::prepare_stale_cleanup(&ms.uri(), None, INDEX)
        .await
        .unwrap();
    MeilisearchStorage::delete_stale_documents(&ms.uri(), None, INDEX, JOB, scope, stale)
        .await
        .unwrap();
}

/// When some pages could not be checked, the old documents are chosen one by
/// one: nothing is deleted by filter.
#[tokio::test]
async fn keeps_the_documents_of_pages_that_could_not_be_checked() {
    let site = CrawlScope::from_start_urls(&["https://a.test"]);
    let ms = meilisearch(
        serde_json::json!(["_crawl_job_id", "_crawl_scope"]),
        serde_json::json!([]),
    )
    .await;
    // Above the default mock: the scope's old documents.
    Mock::given(method("POST"))
        .and(path(format!("/indexes/{INDEX}/documents/fetch")))
        .and(body_string_contains("_crawl_scope = "))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {"uid": "busy", "url": "https://a.test/busy"},
                {"uid": "below-busy", "url": "https://a.test/busy/child"},
                {"uid": "gone", "url": "https://a.test/busy/gone"},
                {"uid": "unfound", "url": "https://a.test/unfound"},
                {"uid": "no-url"},
            ],
            "limit": 1000, "offset": 0, "total": 5})))
        .with_priority(1)
        .mount(&ms)
        .await;

    let mut stale = StalePages::default();
    stale.keep_unreached("https://a.test/busy");
    stale.add_gone("https://a.test/busy/gone");
    cleanup(&ms, &site, &stale).await;
    stale.keep_unfound();
    cleanup(&ms, &site, &stale).await;

    assert!(
        bodies(&ms, "POST", &format!("/indexes/{INDEX}/documents/delete"))
            .await
            .is_empty()
    );
    let batches = bodies(
        &ms,
        "POST",
        &format!("/indexes/{INDEX}/documents/delete-batch"),
    )
    .await;
    assert_eq!(
        batches,
        vec![
            serde_json::json!(["gone", "unfound"]),
            serde_json::json!(["gone"])
        ]
    );
}

/// Another crawl writing to the index takes over some of the old documents
/// during a cleanup by id: they are not deleted, and no other is skipped.
#[tokio::test]
async fn a_document_indexed_again_during_the_cleanup_is_kept() {
    let site = CrawlScope::from_start_urls(&["https://a.test"]);
    let ms = MockServer::start().await;
    // 2,500 old documents. "d0" cannot be checked, the others are stale.
    let old: Arc<Mutex<Vec<String>>> =
        Arc::new(Mutex::new((0..2500).map(|n| format!("d{n}")).collect()));
    // Those the other crawl has indexed again, once two pages were listed.
    let retaken: Arc<Mutex<Vec<&str>>> = Arc::default();
    let lost: Arc<Mutex<Vec<String>>> = Arc::default();
    let listings = AtomicUsize::new(0);
    let (listed, taken) = (old.clone(), retaken.clone());
    Mock::given(method("POST"))
        .and(path(format!("/indexes/{INDEX}/documents/fetch")))
        .and(body_string_contains("_crawl_scope = "))
        .respond_with(move |req: &Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let offset = body["offset"].as_u64().unwrap_or(0) as usize;
            let mut docs = listed.lock().unwrap();
            let results: Vec<_> = docs
                .iter()
                .skip(offset)
                .take(1000)
                .map(|id| serde_json::json!({"uid": id, "url": format!("https://a.test/{id}")}))
                .collect();
            let total = docs.len();
            if listings.fetch_add(1, Ordering::SeqCst) == 1 {
                *taken.lock().unwrap() = vec!["d5", "d2400"];
                docs.retain(|id| id != "d5" && id != "d2400");
            }
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": results, "limit": 1000, "offset": offset, "total": total}))
        })
        .with_priority(1)
        .mount(&ms)
        .await;
    let (stored, wrong) = (old.clone(), lost.clone());
    Mock::given(method("POST"))
        .and(path(format!("/indexes/{INDEX}/documents/delete-batch")))
        .respond_with(move |req: &Request| {
            let ids: Vec<String> = serde_json::from_slice(&req.body).unwrap();
            stored.lock().unwrap().retain(|id| !ids.contains(id));
            let retaken = retaken.lock().unwrap();
            let fresh = ids.into_iter().filter(|id| retaken.contains(&id.as_str()));
            wrong.lock().unwrap().extend(fresh);
            task_accepted(3)
        })
        .with_priority(1)
        .mount(&ms)
        .await;
    mount(
        &ms,
        serde_json::json!(["_crawl_job_id", "_crawl_scope"]),
        serde_json::json!([]),
    )
    .await;

    let mut stale = StalePages::default();
    stale.keep_unreached("https://a.test/d0");
    cleanup(&ms, &site, &stale).await;

    assert_eq!(*lost.lock().unwrap(), Vec::<String>::new());
    assert_eq!(*old.lock().unwrap(), vec!["d0"], "the others are deleted");
}

#[tokio::test]
async fn deletes_only_this_scopes_stale_documents() {
    let blog = CrawlScope::from_start_urls(&["https://www.meilisearch.com/blog"]);
    // Documents indexed before `_crawl_scope` existed: the blog's old pages
    // and the docs crawl's pages, side by side in `my-crawl`.
    let unscoped = serde_json::json!([
        {"uid": "old-blog-post", "url": "https://www.meilisearch.com/blog/old-post"},
        {"uid": "docs-page", "url": "https://www.meilisearch.com/docs/learn/getting_started"},
        {"uid": "blogging", "url": "https://www.meilisearch.com/blogging"},
        {"uid": "manual", "title": "added by hand, no url"},
    ]);
    let ms = meilisearch(serde_json::json!(["_crawl_job_id"]), unscoped).await;

    cleanup(&ms, &blog, &StalePages::default()).await;

    // `_crawl_scope` was made filterable before filtering on it.
    let puts = bodies(
        &ms,
        "PUT",
        &format!("/indexes/{INDEX}/settings/filterable-attributes"),
    )
    .await;
    assert_eq!(
        puts,
        vec![serde_json::json!(["_crawl_job_id", "_crawl_scope"])]
    );

    // The filtered delete names this crawl's scope, not the whole index.
    let deletes = bodies(&ms, "POST", &format!("/indexes/{INDEX}/documents/delete")).await;
    assert_eq!(
        deletes,
        vec![serde_json::json!({
            "filter": format!("_crawl_scope = \"{}\" AND _crawl_job_id != \"{JOB}\"", blog.id())
        })]
    );

    // Unscoped documents are listed with the job excluded, and only the
    // blog's own old page is deleted.
    let fetches = bodies(&ms, "POST", &format!("/indexes/{INDEX}/documents/fetch")).await;
    assert_eq!(
        fetches[0]["filter"],
        format!("_crawl_scope NOT EXISTS AND _crawl_job_id != \"{JOB}\"")
    );
    let batch = bodies(
        &ms,
        "POST",
        &format!("/indexes/{INDEX}/documents/delete-batch"),
    )
    .await;
    assert_eq!(batch, vec![serde_json::json!(["old-blog-post"])]);
}

/// An index whose filterable attributes are objects is cleaned up too, and
/// keeps them.
#[tokio::test]
async fn cleans_an_index_with_granular_filterable_attributes() {
    let site = CrawlScope::from_start_urls(&["https://a.test"]);
    let genre = serde_json::json!({"attributePatterns": ["genre"]});
    let ms = meilisearch(serde_json::json!(["a", genre]), serde_json::json!([])).await;

    cleanup(&ms, &site, &StalePages::default()).await;

    let puts = bodies(
        &ms,
        "PUT",
        &format!("/indexes/{INDEX}/settings/filterable-attributes"),
    )
    .await;
    assert_eq!(
        puts,
        vec![serde_json::json!([
            "a",
            "_crawl_job_id",
            "_crawl_scope",
            genre
        ])]
    );
    let deletes = bodies(&ms, "POST", &format!("/indexes/{INDEX}/documents/delete")).await;
    assert_eq!(deletes.len(), 1);
}

#[tokio::test]
async fn already_filterable_and_nothing_unscoped_in_scope() {
    let docs = CrawlScope::from_start_urls(&["https://www.meilisearch.com/docs"]);
    let unscoped = serde_json::json!([
        {"uid": "blog-page", "url": "https://www.meilisearch.com/blog"},
    ]);
    let ms = meilisearch(
        serde_json::json!(["url", "_crawl_job_id", "_crawl_scope"]),
        unscoped,
    )
    .await;

    cleanup(&ms, &docs, &StalePages::default()).await;

    let requests = ms.received_requests().await.unwrap();
    assert!(
        !requests.iter().any(|r| r.method.as_str() == "PUT"),
        "filterable attributes left alone"
    );
    assert!(
        !requests
            .iter()
            .any(|r| r.url.path().ends_with("/documents/delete-batch")),
        "the blog page of another crawl is kept"
    );
}

/// A Replace job counts its own documents (`_crawl_job_id`), not the
/// whole index another crawl shares.
#[tokio::test]
async fn job_document_count_filters_on_the_job() {
    let ms = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/indexes/{INDEX}/documents/fetch")))
        .respond_with(|req: &Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["filter"], format!("_crawl_job_id = \"{JOB}\""));
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"_crawl_job_id": JOB}], "limit": 1, "offset": 0, "total": 7}))
        })
        .mount(&ms)
        .await;
    let n = MeilisearchStorage::count_job_documents(&ms.uri(), None, INDEX, JOB).await;
    assert_eq!(n, Some(7));
}

/// Failed tasks of earlier jobs on the index are not reported: only
/// document tasks enqueued since the job started.
#[tokio::test]
async fn failed_tasks_are_scoped_to_the_job_start() {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(|req: &Request| {
            let query = req.url.query().unwrap_or_default().to_string();
            assert!(query.contains("afterEnqueuedAt="), "{query}");
            assert!(query.contains("types=documentAdditionOrUpdate"), "{query}");
            assert!(query.contains("statuses=failed"), "{query}");
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [], "total": 3, "limit": 20, "from": null, "next": null}))
        })
        .mount(&ms)
        .await;
    let since = time::OffsetDateTime::from_unix_timestamp(1_767_225_600).unwrap();
    let failed = MeilisearchStorage::failed_document_tasks(&ms.uri(), None, INDEX, since)
        .await
        .expect("tasks read");
    assert_eq!(failed.tasks, 3, "the total, not one page of results");
    assert_eq!(failed.documents, 0, "no task details on this page");
}

fn failed_addition(uid: u32, received: u64) -> serde_json::Value {
    serde_json::json!({
        "uid": uid, "batchUid": uid, "indexUid": INDEX, "status": "failed",
        "type": "documentAdditionOrUpdate", "canceledBy": null,
        "details": {"receivedDocuments": received, "indexedDocuments": 0},
        "error": {"message": "bad", "code": "invalid_document_id",
                  "type": "invalid_request", "link": "https://docs.meilisearch.com"},
        "duration": "PT1S", "enqueuedAt": "2026-01-01T00:00:00Z",
        "startedAt": "2026-01-01T00:00:00Z", "finishedAt": "2026-01-01T00:00:01Z",
    })
}

/// The documents of every failed task are summed, page after page.
#[tokio::test]
async fn failed_document_tasks_sum_the_refused_documents_across_pages() {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(|req: &Request| {
            let query = req.url.query().unwrap_or_default().to_string();
            let body = if query.contains("from=7") {
                serde_json::json!({"results": [failed_addition(7, 5)],
                                   "total": 3, "limit": 1000, "from": 7, "next": null})
            } else {
                serde_json::json!({"results": [failed_addition(9, 10), failed_addition(8, 2)],
                                   "total": 3, "limit": 1000, "from": 9, "next": 7})
            };
            ResponseTemplate::new(200).set_body_json(body)
        })
        .mount(&ms)
        .await;
    let since = time::OffsetDateTime::from_unix_timestamp(1_767_225_600).unwrap();
    let failed = MeilisearchStorage::failed_document_tasks(&ms.uri(), None, INDEX, since)
        .await
        .expect("tasks read");
    assert_eq!(failed.tasks, 3);
    assert_eq!(failed.documents, 17);
}

/// Unreadable tasks are unknown (`None`), not zero.
#[tokio::test]
async fn failed_document_tasks_are_unknown_when_the_tasks_cannot_be_read() {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&ms)
        .await;
    let since = time::OffsetDateTime::from_unix_timestamp(1_767_225_600).unwrap();
    assert!(
        MeilisearchStorage::failed_document_tasks(&ms.uri(), None, INDEX, since)
            .await
            .is_none()
    );
}

/// Another crawl keeps writing to the index: the cleanup waits for the tasks
/// queued when it starts, not for those sent since.
#[tokio::test]
async fn the_cleanup_does_not_wait_for_the_tasks_of_later_writers() {
    let ms = MockServer::start().await;
    let asked = AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(move |req: &Request| {
            // Task 10 ends after two reads; a newer one is always queued.
            let reads = asked.fetch_add(1, Ordering::SeqCst) as u32;
            let mut pending = vec![11 + reads];
            if reads < 2 {
                pending.push(10);
            }
            if reads == 0 {
                pending.retain(|uid| *uid == 10);
            }
            let from = req
                .url
                .query_pairs()
                .find(|(k, _)| k == "from")
                .and_then(|(_, v)| v.parse::<u32>().ok())
                .unwrap_or(u32::MAX);
            let results: Vec<_> = pending
                .into_iter()
                .filter(|uid| *uid <= from)
                .map(|uid| {
                    serde_json::json!({
                        "uid": uid, "indexUid": INDEX, "status": "enqueued",
                        "type": "documentAdditionOrUpdate",
                        "details": {"receivedDocuments": 1, "indexedDocuments": null},
                        "canceledBy": null, "error": null, "duration": null,
                        "enqueuedAt": "2026-01-01T00:00:00Z",
                        "startedAt": null, "finishedAt": null})
                })
                .collect();
            let total = results.len();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": results, "total": total, "limit": 20, "from": null, "next": null}))
        })
        .with_priority(1)
        .mount(&ms)
        .await;
    mount(
        &ms,
        serde_json::json!(["_crawl_job_id", "_crawl_scope"]),
        serde_json::json!([]),
    )
    .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        MeilisearchStorage::prepare_stale_cleanup(&ms.uri(), None, INDEX),
    )
    .await
    .expect("the job's own tasks are done")
    .unwrap();
}

/// Tasks that never end leave the documents of earlier runs alone.
#[tokio::test(start_paused = true)]
async fn the_cleanup_gives_up_on_an_index_that_does_not_settle() {
    let ms = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "uid": 2, "indexUid": INDEX, "status": "enqueued",
                "type": "documentAdditionOrUpdate",
                "details": {"receivedDocuments": 1, "indexedDocuments": null},
                "canceledBy": null, "error": null, "duration": null,
                "enqueuedAt": "2026-01-01T00:00:00Z",
                "startedAt": null, "finishedAt": null}],
            "total": 1, "limit": 1, "from": 2, "next": null})))
        .mount(&ms)
        .await;
    let settled = MeilisearchStorage::prepare_stale_cleanup(&ms.uri(), None, INDEX).await;
    assert!(!settled.unwrap());
}
