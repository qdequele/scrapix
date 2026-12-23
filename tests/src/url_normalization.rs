//! URL Normalization Consistency Tests (P1)
//!
//! URLs are normalized in multiple places: frontier admission, link extractor,
//! partition key computation. If these normalize differently, URLs get crawled
//! twice or dedup misses them.

use scrapix_core::{CrawlUrl, RawPage};
use scrapix_crawler::UrlExtractor;
use scrapix_queue::UrlMessage;
use scrapix_tests::TestFrontier;
use std::collections::HashMap;

fn make_page(url: &str, html: &str) -> RawPage {
    RawPage {
        url: url.to_string(),
        final_url: url.to_string(),
        status: 200,
        headers: HashMap::new(),
        html: html.to_string(),
        content_type: Some("text/html".to_string()),
        js_rendered: false,
        fetched_at: chrono::Utc::now(),
        fetch_duration_ms: 100,
    }
}

/// Whether a frontier that admitted `first` takes `second` for the same page.
async fn same_page(first: &str, second: &str) -> bool {
    let frontier = TestFrontier::new().await;
    assert!(frontier.offer(CrawlUrl::seed(first)).await);
    !frontier.offer(CrawlUrl::seed(second)).await
}

// ============================================================================
// Dedup normalization
// ============================================================================

#[tokio::test]
async fn test_dedup_spellings_of_one_page() {
    for (first, second) in [
        ("https://example.com/page/", "https://example.com/page"),
        ("https://example.com/other", "https://example.com/other/"),
        ("https://EXAMPLE.COM/page", "https://Example.Com/page"),
        ("https://example.com/page#a", "https://example.com/page#b"),
        ("https://example.com:443/page", "https://example.com/page"),
        ("http://example.com/page", "https://example.com/page"),
    ] {
        assert!(same_page(first, second).await, "{first} and {second}");
    }
}

#[tokio::test]
async fn test_dedup_different_pages() {
    for (first, second) in [
        ("https://example.com/Page", "https://example.com/page"),
        // A query names that exact page (links arrive without one).
        ("https://example.com/p?id=1", "https://example.com/p?id=2"),
    ] {
        assert!(!same_page(first, second).await, "{first} and {second}");
    }
}

// ============================================================================
// Dedup ↔ Extractor consistency
// ============================================================================

#[tokio::test]
async fn test_dedup_and_extractor_agree() {
    let extractor = UrlExtractor::with_defaults();
    for (href, page) in [
        ("https://example.com/docs/", "https://example.com/docs"),
        (
            "https://example.com/page#section",
            "https://example.com/page",
        ),
        (
            "https://example.com/search?q=test&page=2",
            "https://example.com/search",
        ),
    ] {
        let html = format!(r#"<html><body><a href="{href}">Link</a></body></html>"#);
        let extracted = extractor.extract_urls(&make_page("https://example.com", &html));
        assert_eq!(extracted.len(), 1);
        assert!(!extracted[0].contains('#'));
        assert!(same_page(&extracted[0], page).await, "{href} and {page}");
    }
}

// ============================================================================
// Partition key consistency
// ============================================================================

#[test]
fn test_partition_key_consistent_for_same_domain() {
    let urls = vec![
        "https://example.com/",
        "https://example.com/page",
        "https://example.com/deep/nested/path",
        "https://example.com/page?q=1",
        "https://example.com/page#section",
    ];

    let keys: Vec<String> = urls
        .into_iter()
        .map(|u| UrlMessage::new(CrawlUrl::seed(u), "j", "i").partition_key())
        .collect();

    let first = &keys[0];
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(
            key, first,
            "Partition key mismatch at index {i}: {key} != {first}"
        );
    }
}

#[test]
fn test_partition_key_different_for_different_domains() {
    let key1 =
        UrlMessage::new(CrawlUrl::seed("https://example.com/page"), "j", "i").partition_key();
    let key2 = UrlMessage::new(CrawlUrl::seed("https://other.com/page"), "j", "i").partition_key();

    assert_ne!(key1, key2);
}

#[test]
fn test_partition_key_handles_ip_addresses() {
    let msg = UrlMessage::new(CrawlUrl::seed("http://192.168.1.1:8080/api"), "j", "i");
    let key = msg.partition_key();
    assert_eq!(key, "192.168.1.1");
}

#[test]
fn test_partition_key_handles_localhost() {
    let msg = UrlMessage::new(CrawlUrl::seed("http://localhost:3000/page"), "j", "i");
    let key = msg.partition_key();
    assert_eq!(key, "localhost");
}

// ============================================================================
// Extractor normalization edge cases
// ============================================================================

#[test]
fn test_extractor_skips_non_http_schemes() {
    let extractor = UrlExtractor::with_defaults();
    let page = make_page(
        "https://example.com",
        r#"<html><body>
            <a href="ftp://files.example.com/doc">FTP</a>
            <a href="file:///tmp/local">Local</a>
            <a href="https://example.com/valid">Valid</a>
        </body></html>"#,
    );

    let urls = extractor.extract_urls(&page);
    assert_eq!(urls.len(), 1);
    assert!(urls[0].contains("example.com/valid"));
}

#[test]
fn test_extractor_handles_empty_href() {
    let extractor = UrlExtractor::with_defaults();
    let page = make_page(
        "https://example.com",
        r#"<html><body>
            <a href="">Empty</a>
            <a href="   ">Whitespace</a>
            <a href="https://example.com/valid">Valid</a>
        </body></html>"#,
    );

    let urls = extractor.extract_urls(&page);
    assert_eq!(urls.len(), 1);
}

#[test]
fn test_extractor_deduplicates_within_page() {
    let extractor = UrlExtractor::with_defaults();
    let page = make_page(
        "https://example.com",
        r#"<html><body>
            <a href="https://example.com/page">Link 1</a>
            <a href="https://example.com/page">Link 2</a>
            <a href="https://example.com/page?ref=nav">Link 3</a>
        </body></html>"#,
    );

    let urls = extractor.extract_urls(&page);
    // All three should normalize to the same URL (query params stripped)
    assert_eq!(urls.len(), 1, "Should deduplicate within page: {:?}", urls);
}

#[test]
fn test_extractor_depth_increments() {
    let extractor = UrlExtractor::with_defaults();
    let page = make_page(
        "https://example.com",
        r#"<html><body><a href="https://example.com/child">Child</a></body></html>"#,
    );

    let urls = extractor.extract(&page, 3);
    assert_eq!(urls.len(), 1);
    assert_eq!(urls[0].depth, 4, "Depth should be parent_depth + 1");
}

#[test]
fn test_extractor_respects_max_depth() {
    let extractor = UrlExtractor::new(scrapix_crawler::ExtractorConfig {
        max_depth: 3,
        ..Default::default()
    });

    let page = make_page(
        "https://example.com",
        r#"<html><body><a href="https://example.com/deep">Deep</a></body></html>"#,
    );

    // At depth 3 (== max_depth), should return nothing
    let urls = extractor.extract(&page, 3);
    assert!(urls.is_empty(), "Should not extract at max depth");

    // At depth 2, should extract (child will be depth 3)
    let urls = extractor.extract(&page, 2);
    assert_eq!(urls.len(), 1);
}
