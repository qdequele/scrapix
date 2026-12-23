//! A discovery reads a limited number of sitemaps, and stops on request
//! with what it has.

use std::sync::Arc;
use std::time::{Duration, Instant};

use scrapix_crawler::sitemap::DiscoveryControl;
use scrapix_crawler::{SitemapConfig, SitemapParser};
use tokio::sync::{watch, Semaphore};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CHILDREN: usize = 200;

/// An index of [`CHILDREN`] sitemaps: the first holds one URL, the others
/// are empty and answer after `delay`.
async fn site(delay: Duration) -> (MockServer, String) {
    let server = MockServer::start().await;
    let root = server.uri().replace("127.0.0.1", "localhost");
    let entries: String = (0..CHILDREN)
        .map(|i| format!("<sitemap><loc>{root}/s{i}.xml</loc></sitemap>"))
        .collect();
    for (at, body) in [
        (
            "/sitemap.xml",
            format!("<sitemapindex>{entries}</sitemapindex>"),
        ),
        (
            "/s0.xml",
            format!("<urlset><url><loc>{root}/page</loc></url></urlset>"),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path_regex(r"^/s\d+\.xml$"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("<urlset></urlset>")
                .set_delay(delay),
        )
        .mount(&server)
        .await;
    (server, root)
}

fn parser(max_files: usize) -> SitemapParser {
    SitemapParser::new(SitemapConfig {
        allow_private_ips: true, // wiremock listens on 127.0.0.1
        max_files,
        ..Default::default()
    })
}

fn control(files: Vec<Arc<Semaphore>>) -> (watch::Sender<bool>, DiscoveryControl) {
    let (sender, stop) = watch::channel(false);
    (sender, DiscoveryControl { stop, files })
}

async fn children_read(server: &MockServer) -> usize {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|r| r.url.path().starts_with("/s") && r.url.path() != "/sitemap.xml")
        .count()
}

#[tokio::test]
async fn the_number_of_files_is_limited() {
    let (server, root) = site(Duration::ZERO).await;
    let read = parser(50).read(&format!("{root}/sitemap.xml")).await;
    assert_eq!(read.urls.len(), 1);
    assert!(read.incomplete);
    assert_eq!(children_read(&server).await, 49, "50 with the index");

    let (server, root) = site(Duration::ZERO).await;
    let read = parser(1_000).read(&format!("{root}/sitemap.xml")).await;
    assert!(!read.incomplete);
    assert_eq!(children_read(&server).await, CHILDREN);
}

/// The limit holds over all the sitemaps a job names.
#[tokio::test]
async fn named_sitemaps_share_the_limit() {
    let (server, root) = site(Duration::ZERO).await;
    let named: Vec<String> = (0..20).map(|i| format!("{root}/s{i}.xml")).collect();
    let (_stop, control) = control(Vec::new());
    let read = parser(10).read_all_with(&named, control).await;
    assert_eq!(read.urls.len(), 1);
    assert!(read.incomplete);
    assert_eq!(children_read(&server).await, 10);
}

#[tokio::test]
async fn a_stopped_discovery_keeps_what_it_read() {
    let (server, root) = site(Duration::from_secs(20)).await;
    let (stop, control) = control(Vec::new());
    let started = Instant::now();
    let parser = parser(1_000);
    let (found, ()) = tokio::join!(parser.discover_with(&root, control), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        stop.send(true).unwrap();
    });
    let found = found.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(found.urls.len(), 1, "{found:?}");
    assert!(found.incomplete);
    assert!(children_read(&server).await < 20);
}

/// Files take their permits one by one, so a single permit is enough for an
/// index and its children, and discoveries sharing it never read two at once.
#[tokio::test]
async fn files_are_read_within_the_shared_permits() {
    let (server, root) = site(Duration::from_millis(10)).await;
    let shared = Arc::new(Semaphore::new(1));
    let (_stop_a, a) = control(vec![shared.clone()]);
    let (_stop_b, b) = control(vec![shared.clone()]);
    let parser = parser(1_000);
    let index = [format!("{root}/sitemap.xml")];
    let started = Instant::now();
    let (a, b) = tokio::join!(
        parser.read_all_with(&index, a),
        parser.read_all_with(&index, b),
    );
    assert!(!a.incomplete && !b.incomplete);
    assert_eq!(children_read(&server).await, 2 * CHILDREN);
    assert!(started.elapsed() >= Duration::from_millis(10 * 2 * (CHILDREN as u64 - 1)));
    assert_eq!(shared.available_permits(), 1);
}

/// Without a permit nothing is requested, and the wait can be stopped.
#[tokio::test]
async fn waiting_for_a_permit_can_be_stopped() {
    let (server, root) = site(Duration::ZERO).await;
    let (stop, control) = control(vec![Arc::new(Semaphore::new(0))]);
    let parser = parser(1_000);
    let index = [format!("{root}/sitemap.xml")];
    let (read, ()) = tokio::join!(parser.read_all_with(&index, control), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.send(true).unwrap();
    });
    assert!(read.urls.is_empty() && read.incomplete);
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// Huge URLs are bounded by their size, not only by their number.
#[tokio::test]
async fn the_memory_of_the_urls_is_limited() {
    let server = MockServer::start().await;
    let root = server.uri().replace("127.0.0.1", "localhost");
    let long = "a".repeat(60 * 1024);
    let entry = |i: usize| format!("<url><loc>{root}/{i}/{long}</loc></url>");
    let too_long = format!("<url><loc>{root}/{long}{long}</loc></url>");
    let urls: String = std::iter::once(too_long)
        .chain((0..700).map(entry))
        .collect();
    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(format!("<urlset>{urls}</urlset>")),
        )
        .mount(&server)
        .await;
    let read = parser(10).read(&format!("{root}/sitemap.xml")).await;
    assert!(read.incomplete);
    let kept: usize = read.urls.iter().map(|url| url.loc.len()).sum();
    assert!((30 << 20..=32 << 20).contains(&kept), "{kept}");
    assert!(
        read.urls[0].loc.contains("/0/"),
        "the longest one is left out"
    );
}

/// robots.txt names no more sitemaps than are read, each once.
#[tokio::test]
async fn the_sitemaps_robots_txt_declares_are_limited() {
    let server = MockServer::start().await;
    let root = server.uri().replace("127.0.0.1", "localhost");
    let lines: String = (0..45_000)
        .map(|i| format!("Sitemap:{:x}\n", i / 2))
        .collect();
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_string(lines))
        .mount(&server)
        .await;
    let parser = parser(50);
    let declared = parser.discover_from_robots(&root).await.unwrap();
    assert_eq!(declared.len(), 50);
    assert_eq!(declared[49], format!("{root}/31"));
    let found = parser.discover(&root).await.unwrap();
    assert!(found.incomplete);
}

/// As many declared sitemaps as may be read, some twice, are all read.
#[tokio::test]
async fn sitemaps_declared_up_to_the_limit_are_complete() {
    let (server, root) = site(Duration::ZERO).await;
    let lines: String = (0..100)
        .map(|i| format!("Sitemap: /s{}.xml\n", i % 50))
        .collect();
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_string(lines))
        .mount(&server)
        .await;
    let found = parser(50).discover(&root).await.unwrap();
    assert_eq!(found.urls.len(), 1);
    assert!(!found.incomplete);
    assert_eq!(children_read(&server).await, 50);
}
