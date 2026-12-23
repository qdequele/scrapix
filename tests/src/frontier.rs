//! Integration tests for the frontier
//!
//! These tests verify that:
//! - A job crawls each page once, highest priority first
//! - Politeness scheduler enforces rate limits
//! - Both work together

use scrapix_core::CrawlUrl;
use scrapix_frontier::{extract_domain, PolitenessConfig, PolitenessScheduler};
use scrapix_tests::{init_test_tracing, TestFrontier};

// ============================================================================
// Admission Tests
// ============================================================================

#[tokio::test]
async fn test_urls_are_admitted_once() {
    init_test_tracing();
    let frontier = TestFrontier::new().await;

    for _ in 0..2 {
        for i in 0..1000 {
            let url = format!("https://example.com/page/{i}");
            frontier.offer(CrawlUrl::new(url, 1)).await;
        }
    }
    // Exact: no page is lost to a false positive.
    assert_eq!(frontier.queued().await, 1000);
    assert_eq!(frontier.next(2000).await.len(), 1000);

    // A page already handed out is not crawled again either.
    assert!(
        !frontier
            .offer(CrawlUrl::new("https://example.com/page/7", 1))
            .await
    );
    assert!(frontier.next(10).await.is_empty());
}

#[tokio::test]
async fn test_highest_priority_first() {
    init_test_tracing();
    let frontier = TestFrontier::new().await;

    for (path, priority) in [("low", -5), ("high", 10), ("mid", 0), ("mid2", 0)] {
        let url = CrawlUrl::new(format!("https://example.com/{path}"), 1).with_priority(priority);
        assert!(frontier.offer(url).await);
    }
    let order: Vec<String> = frontier.next(4).await.into_iter().map(|u| u.url).collect();
    assert_eq!(
        order,
        ["high", "mid", "mid2", "low"].map(|p| format!("https://example.com/{p}"))
    );
}

// ============================================================================
// Politeness Scheduler Tests
// ============================================================================

#[test]
fn test_politeness_basic() {
    init_test_tracing();

    let config = PolitenessConfig {
        default_delay_ms: 100,
        ..Default::default()
    };
    let scheduler = PolitenessScheduler::new(config);

    // First request should be allowed
    assert!(scheduler.can_fetch("example.com"));

    // Mark request as started
    scheduler.start_request("example.com");

    // Immediately after, should not be allowed (rate limit)
    assert!(!scheduler.can_fetch("example.com"));

    // Complete the request
    scheduler.complete_request("example.com");
}

#[test]
fn test_politeness_different_domains() {
    init_test_tracing();

    let scheduler = PolitenessScheduler::with_defaults();

    // Should allow fetching from different domains independently
    assert!(scheduler.can_fetch("example.com"));
    assert!(scheduler.can_fetch("other-domain.com"));
    assert!(scheduler.can_fetch("third-domain.com"));

    // Start a request for one domain
    scheduler.start_request("example.com");

    // Other domains should still be fetchable
    assert!(scheduler.can_fetch("other-domain.com"));
    assert!(scheduler.can_fetch("third-domain.com"));
}

#[test]
fn test_politeness_concurrent_limit() {
    init_test_tracing();

    let config = PolitenessConfig {
        concurrent_per_domain: 2,
        default_delay_ms: 0, // No delay to test concurrency
        min_delay_ms: 0,
        ..Default::default()
    };
    let scheduler = PolitenessScheduler::new(config);

    // Start two concurrent requests
    scheduler.start_request("example.com");
    scheduler.start_request("example.com");

    // Third request should not be allowed (at concurrent limit)
    assert!(!scheduler.can_fetch("example.com"));

    // Complete one request
    scheduler.complete_request("example.com");

    // Now another request should be allowed
    assert!(scheduler.can_fetch("example.com"));
}

// ============================================================================
// Domain Extraction Tests
// ============================================================================

#[test]
fn test_extract_domain() {
    assert_eq!(extract_domain("https://example.com/page"), "example.com");
    assert_eq!(
        extract_domain("https://www.example.com/page"),
        "www.example.com"
    );
    assert_eq!(
        extract_domain("https://sub.domain.example.com"),
        "sub.domain.example.com"
    );
    assert_eq!(
        extract_domain("http://example.com:8080/path"),
        "example.com"
    );
}

#[test]
fn test_extract_domain_edge_cases() {
    // Invalid URLs should return something reasonable
    let domain = extract_domain("not-a-valid-url");
    assert!(!domain.is_empty());

    // URL with only domain
    assert_eq!(extract_domain("https://example.com"), "example.com");
}

// ============================================================================
// Integration Tests
// ============================================================================

#[tokio::test]
async fn test_frontier_pipeline() {
    init_test_tracing();

    let frontier = TestFrontier::new().await;
    let scheduler = PolitenessScheduler::with_defaults();

    let seeds = [
        "https://example.com/",
        "https://example.com/about",
        "https://other.com/",
    ];
    for seed in seeds.iter().chain(&seeds) {
        frontier.offer(CrawlUrl::seed(*seed)).await;
    }
    assert_eq!(frontier.queued().await, 3);

    let mut fetched = 0;
    for url in frontier.next(10).await {
        let domain = extract_domain(&url.url);
        if scheduler.can_fetch(&domain) {
            scheduler.start_request(&domain);
            // Simulate fetch...
            scheduler.complete_request(&domain);
            fetched += 1;

            // Simulate discovering new URLs
            let new_url = format!("{}/discovered", url.url.trim_end_matches('/'));
            assert!(frontier.offer(CrawlUrl::new(new_url, url.depth + 1)).await);
        }
    }
    // The second page of example.com has to wait for the domain's delay.
    assert_eq!(fetched, 2);
    assert_eq!(frontier.queued().await, 2);
}
