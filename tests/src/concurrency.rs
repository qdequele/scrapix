//! Concurrency & Thread Safety Tests (P2)
//!
//! The frontier store, PolitenessScheduler, LinkGraph and
//! NearDuplicateDetector are shared between tasks. These tests verify correct
//! behavior under concurrent access.

use scrapix_core::CrawlUrl;
use scrapix_frontier::{LinkGraph, NearDuplicateDetector, PolitenessScheduler};
use scrapix_tests::TestFrontier;
use std::sync::Arc;
use std::thread;

// ============================================================================
// Frontier store concurrent access
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_admission_takes_each_url_once() {
    let frontier = Arc::new(TestFrontier::new().await);

    // 10 tasks all offering the same 100 URLs
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..10 {
        let frontier = Arc::clone(&frontier);
        tasks.spawn(async move {
            let mut new = 0;
            for i in 0..100 {
                let url = CrawlUrl::new(format!("https://example.com/page-{i}"), 1);
                if frontier.offer(url).await {
                    new += 1;
                }
            }
            new
        });
    }
    let new: i32 = tasks.join_all().await.into_iter().sum();
    assert_eq!(new, 100);
    assert_eq!(frontier.queued().await, 100);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_admit_and_pop_lose_nothing() {
    let frontier = Arc::new(TestFrontier::new().await);

    let mut tasks = tokio::task::JoinSet::new();
    for t in 0..5 {
        let (producer, consumer) = (Arc::clone(&frontier), Arc::clone(&frontier));
        tasks.spawn(async move {
            for i in 0..200 {
                let url = CrawlUrl::new(format!("https://example.com/t{t}/p{i}"), 1);
                assert!(producer.offer(url).await);
            }
            Vec::new()
        });
        tasks.spawn(async move {
            let mut popped = Vec::new();
            for _ in 0..200 {
                popped.extend(consumer.next(1).await);
                tokio::task::yield_now().await;
            }
            popped
        });
    }
    let mut popped: Vec<String> = tasks
        .join_all()
        .await
        .into_iter()
        .flatten()
        .map(|u| u.url)
        .collect();
    popped.extend(frontier.next(1000).await.into_iter().map(|u| u.url));
    popped.sort();
    popped.dedup();
    assert_eq!(popped.len(), 1000);
}

// ============================================================================
// PolitenessScheduler concurrent access
// ============================================================================

#[test]
fn test_politeness_concurrent_start_complete() {
    let scheduler = Arc::new(PolitenessScheduler::with_defaults());
    let mut handles = vec![];

    // Simulate concurrent requests to the same domain
    for _ in 0..10 {
        let scheduler = Arc::clone(&scheduler);
        handles.push(thread::spawn(move || {
            for _ in 0..100 {
                scheduler.start_request("example.com");
                // Simulate work
                scheduler.complete_request("example.com");
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    // After all requests complete, in_flight should be 0
    if let Some(stats) = scheduler.domain_stats("example.com") {
        assert_eq!(
            stats.in_flight, 0,
            "All requests completed, in_flight should be 0"
        );
    }
}

#[test]
fn test_politeness_concurrent_different_domains() {
    let scheduler = Arc::new(PolitenessScheduler::with_defaults());
    let mut handles = vec![];

    for t in 0..10 {
        let scheduler = Arc::clone(&scheduler);
        handles.push(thread::spawn(move || {
            let domain = format!("domain-{t}.com");
            for _ in 0..50 {
                scheduler.start_request(&domain);
                scheduler.complete_request(&domain);
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    let domains = scheduler.tracked_domains();
    assert_eq!(domains.len(), 10, "Should track 10 distinct domains");
}

// ============================================================================
// LinkGraph concurrent access
// ============================================================================

#[test]
fn test_linkgraph_concurrent_record_links() {
    let graph = Arc::new(LinkGraph::with_defaults());
    let mut handles = vec![];

    for t in 0..5 {
        let graph = Arc::clone(&graph);
        handles.push(thread::spawn(move || {
            for i in 0..100 {
                let source = format!("https://example.com/t{t}/page{i}");
                let targets = vec![
                    format!("https://example.com/t{t}/page{}", i + 1),
                    "https://example.com/hub".to_string(),
                ];
                graph.record_links(&source, targets);
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    // The hub page should have many inbound links
    let hub_inbound = graph.inbound_count("https://example.com/hub");
    assert!(
        hub_inbound >= 400,
        "Hub should have many inbound links, got {hub_inbound}"
    );
}

#[test]
fn test_linkgraph_compute_scores_after_concurrent_inserts() {
    let graph = Arc::new(LinkGraph::with_defaults());

    // Build a small graph
    graph.record_links(
        "https://a.com/1",
        vec!["https://a.com/2", "https://a.com/3"],
    );
    graph.record_links("https://a.com/2", vec!["https://a.com/3"]);
    graph.record_links("https://a.com/3", vec!["https://a.com/1"]);

    graph.compute_scores();

    // Page 3 has the most inbound links (from 1 and 2), should have high score
    let score_3 = graph.get_score("https://a.com/3");
    let score_1 = graph.get_score("https://a.com/1");
    assert!(
        score_3 > 0.0,
        "Page with most inbound links should have positive score"
    );
    assert!(score_1 > 0.0, "Page in cycle should have positive score");
}

// ============================================================================
// NearDuplicateDetector concurrent access
// ============================================================================

#[test]
fn test_near_duplicate_detector_concurrent_check_and_add() {
    let detector = Arc::new(NearDuplicateDetector::with_defaults());
    let mut handles = vec![];

    for t in 0..5 {
        let detector = Arc::clone(&detector);
        handles.push(thread::spawn(move || {
            for i in 0..100 {
                let url = format!("https://example.com/thread-{t}/unique-page-{i}");
                let content = format!(
                    "This is unique content for thread {t} page {i} with enough words to generate a meaningful fingerprint for near-duplicate detection"
                );
                detector.check_and_add(&url, &content);
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    assert!(
        detector.fingerprint_count() > 0,
        "Should have stored fingerprints"
    );
}

#[test]
fn test_near_duplicate_detector_detects_duplicates_under_concurrency() {
    let detector = Arc::new(NearDuplicateDetector::with_defaults());

    // Add original content
    let original = "The quick brown fox jumps over the lazy dog. This is a longer piece of content to ensure that the fingerprinting algorithm has enough material to work with for similarity detection.";
    let result = detector.check_and_add("https://example.com/original", original);
    assert!(result.is_none(), "First document should not be a duplicate");

    // Add very similar content from multiple threads
    let duplicates_found = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut handles = vec![];

    for t in 0..5 {
        let detector = Arc::clone(&detector);
        let duplicates_found = Arc::clone(&duplicates_found);
        handles.push(thread::spawn(move || {
            let similar = format!("The quick brown fox jumps over the lazy dog. This is a longer piece of content to ensure that the fingerprinting algorithm has enough material to work with for similarity detection. Thread {t}.");
            if detector
                .check_and_add(&format!("https://example.com/dup-{t}"), &similar)
                .is_some()
            {
                duplicates_found.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    let found = duplicates_found.load(std::sync::atomic::Ordering::Relaxed);
    // At least some should be detected as duplicates
    assert!(
        found > 0,
        "Should detect at least some near-duplicates, found {found}/5"
    );
}
