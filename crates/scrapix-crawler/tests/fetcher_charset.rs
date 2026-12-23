//! Pages are decoded with their own charset.

use std::sync::Arc;

use scrapix_core::CrawlUrl;
use scrapix_crawler::{HttpFetcherBuilder, RobotsCache, RobotsConfig};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn fetched(content_type: &str, body: &[u8]) -> String {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body.to_vec(), content_type))
        .mount(&server)
        .await;
    let robots = Arc::new(
        RobotsCache::new(RobotsConfig {
            respect_robots: false,
            allow_private_ips: true,
            ..Default::default()
        })
        .unwrap(),
    );
    let fetcher = HttpFetcherBuilder::new()
        .allow_private_ips(true)
        .build(robots)
        .unwrap();
    let url = server.uri().replace("127.0.0.1", "localhost");
    fetcher.fetch(&CrawlUrl::seed(url)).await.unwrap().html
}

#[tokio::test]
async fn the_content_type_charset_is_used() {
    for (content_type, body, expected) in [
        (
            "text/html; charset=windows-1251",
            &b"\xCF\xF0\xE8\xE2\xE5\xF2"[..],
            "Привет",
        ),
        ("text/html;charset=\"ISO-8859-1\"", b"caf\xE9", "café"),
        ("text/html; Charset=Shift_JIS", b"\x93\xFA\x96\x7B", "日本"),
        ("text/html; charset=utf-16le", b"h\0i\0", "hi"),
        ("text/html; charset=utf-8", "é".as_bytes(), "é"),
        ("text/html", "é".as_bytes(), "é"),
    ] {
        assert_eq!(
            fetched(content_type, body).await,
            expected,
            "{content_type}"
        );
    }
}

#[tokio::test]
async fn a_meta_charset_is_used_without_a_header_one() {
    for (head, expected) in [
        (r#"<meta charset="windows-1251">"#, "Привет"),
        (
            r#"<META http-equiv="Content-Type" content="text/html; charset=windows-1251">"#,
            "Привет",
        ),
        // Commented out, unknown, or none: UTF-8, as before.
        ("<!-- <meta charset=windows-1251> -->", "\u{FFFD}"),
        ("<meta charset=nonsense>", "\u{FFFD}"),
        ("", "\u{FFFD}"),
    ] {
        let mut body = format!("<html><head>{head}</head><body>").into_bytes();
        body.extend_from_slice(b"\xCF\xF0\xE8\xE2\xE5\xF2");
        let html = fetched("text/html", &body).await;
        assert!(html.contains(expected), "{head}: {html}");
    }
}

/// A server that announces a legacy charset for pages in UTF-8.
#[tokio::test]
async fn valid_utf8_is_kept_whatever_is_declared() {
    let body = r#"<meta charset="iso-8859-1"><p>café</p>"#;
    let html = fetched("text/html; charset=iso-8859-1", body.as_bytes()).await;
    assert!(html.contains("café"), "{html}");
}

/// A byte order mark wins over what is declared.
#[tokio::test]
async fn a_byte_order_mark_decides() {
    let html = fetched("text/html; charset=iso-8859-1", b"\xFF\xFEh\0i\0").await;
    assert_eq!(html, "hi");
}
