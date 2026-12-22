//! Where sitemap discovery looks, and what it accepts as a sitemap.

use scrapix_crawler::{SitemapConfig, SitemapParser};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn base(server: &MockServer) -> String {
    server.uri().replace("127.0.0.1", "localhost")
}

fn parser() -> SitemapParser {
    SitemapParser::new(SitemapConfig {
        allow_private_ips: true, // wiremock listens on 127.0.0.1
        ..Default::default()
    })
}

fn urlset(urls: &[String]) -> String {
    let entries: String = urls
        .iter()
        .map(|u| format!("<url><loc>{u}</loc></url>"))
        .collect();
    format!(
        r#"<?xml version="1.0"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">{entries}</urlset>"#
    )
}

async fn serve(server: &MockServer, at: &str, body: String) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(server)
        .await;
}

fn locs(urls: Vec<scrapix_crawler::SitemapUrl>) -> Vec<String> {
    urls.into_iter().map(|u| u.loc).collect()
}

/// No robots.txt and no `/sitemap.xml`: the other usual names are tried.
#[tokio::test]
async fn finds_a_sitemap_at_another_usual_name() {
    let server = MockServer::start().await;
    let root = base(&server);
    serve(
        &server,
        "/sitemap_index.xml",
        urlset(&[format!("{root}/a")]),
    )
    .await;

    let found = parser().discover(&root).await.unwrap();
    assert_eq!(found.sitemaps, vec![format!("{root}/sitemap_index.xml")]);
    assert_eq!(locs(found.urls), vec![format!("{root}/a")]);
}

/// A sitemap declared in robots.txt that does not exist does not stop
/// discovery.
#[tokio::test]
async fn falls_back_when_the_declared_sitemap_is_broken() {
    let server = MockServer::start().await;
    let root = base(&server);
    serve(
        &server,
        "/robots.txt",
        format!("User-agent: *\nSitemap: {root}/gone.xml\n"),
    )
    .await;
    serve(&server, "/sitemap.xml", urlset(&[format!("{root}/a")])).await;

    let found = parser().discover(&root).await.unwrap();
    assert_eq!(found.sitemaps, vec![format!("{root}/sitemap.xml")]);
    assert_eq!(locs(found.urls), vec![format!("{root}/a")]);
}

/// A declared sitemap that works is enough: the usual names are not
/// requested.
#[tokio::test]
async fn declared_sitemaps_are_not_second_guessed() {
    let server = MockServer::start().await;
    let root = base(&server);
    serve(
        &server,
        "/robots.txt",
        format!("Sitemap: {root}/custom.xml\n"),
    )
    .await;
    serve(&server, "/custom.xml", urlset(&[format!("{root}/a")])).await;
    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(urlset(&[format!("{root}/b")])))
        .expect(0)
        .mount(&server)
        .await;

    let found = parser().discover(&root).await.unwrap();
    assert_eq!(locs(found.urls), vec![format!("{root}/a")]);
}

/// A site that serves its HTML 404 page with a 200 on `/sitemap.xml`.
#[tokio::test]
async fn an_html_page_is_not_a_sitemap() {
    let server = MockServer::start().await;
    let root = base(&server);
    serve(
        &server,
        "/sitemap.xml",
        format!(r#"<!DOCTYPE html><html><body><a href="{root}/x">x</a></body></html>"#),
    )
    .await;
    serve(&server, "/wp-sitemap.xml", urlset(&[format!("{root}/a")])).await;

    let found = parser().discover(&root).await.unwrap();
    assert_eq!(found.sitemaps, vec![format!("{root}/wp-sitemap.xml")]);
    assert_eq!(locs(found.urls), vec![format!("{root}/a")]);
}

/// A start URL inside the site also reads the section's own sitemap,
/// before the site-wide ones.
#[tokio::test]
async fn reads_the_sitemap_of_the_start_urls_folder() {
    let server = MockServer::start().await;
    let root = base(&server);
    serve(&server, "/sitemap.xml", urlset(&[format!("{root}/home")])).await;
    serve(
        &server,
        "/docs/sitemap.xml",
        urlset(&[format!("{root}/docs/a")]),
    )
    .await;

    let found = parser()
        .discover(&format!("{root}/docs/guide/intro.html"))
        .await
        .unwrap();
    assert_eq!(
        locs(found.urls),
        vec![format!("{root}/docs/a"), format!("{root}/home")]
    );
}

/// The same URL listed by two sitemaps comes out once.
#[tokio::test]
async fn urls_are_deduplicated_across_sitemaps() {
    let server = MockServer::start().await;
    let root = base(&server);
    let urls = [format!("{root}/a"), format!("{root}/b")];
    serve(&server, "/sitemap.xml", urlset(&urls)).await;
    serve(&server, "/sitemap_index.xml", urlset(&urls)).await;

    let found = parser().discover(&root).await.unwrap();
    assert_eq!(locs(found.urls), urls.to_vec());
    assert_eq!(found.sitemaps, vec![format!("{root}/sitemap.xml")]);
}

#[tokio::test]
async fn reads_text_rss_and_atom_sitemaps() {
    let server = MockServer::start().await;
    let root = base(&server);
    serve(
        &server,
        "/robots.txt",
        format!("Sitemap: {root}/urls.txt\nsitemap: {root}/rss.xml\nSITEMAP: /atom.xml\n"),
    )
    .await;
    serve(&server, "/urls.txt", format!("{root}/t1\n\n{root}/t2\n")).await;
    serve(
        &server,
        "/rss.xml",
        format!(
            r#"<?xml version="1.0"?><rss version="2.0"><channel><link>{root}/</link>
            <item><title>One</title><link>{root}/r1</link><pubDate>Mon, 15 Jan 2024 10:00:00 GMT</pubDate></item>
            <item><link><![CDATA[{root}/r2]]></link></item></channel></rss>"#
        ),
    )
    .await;
    serve(
        &server,
        "/atom.xml",
        format!(
            r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><link href="{root}/"/>
            <entry><link rel="self" href="{root}/self"/><link href="{root}/a1"/><updated>2024-01-15T10:00:00Z</updated></entry>
            <entry><link rel="alternate" href="{root}/a2"></link></entry></feed>"#
        ),
    )
    .await;

    let found = parser().discover(&root).await.unwrap();
    assert_eq!(found.sitemaps.len(), 3);
    let rss_first = found.urls.iter().find(|u| u.loc.ends_with("/r1")).unwrap();
    assert!(rss_first.lastmod.is_some());
    let atom_first = found.urls.iter().find(|u| u.loc.ends_with("/a1")).unwrap();
    assert!(atom_first.lastmod.is_some());
    assert_eq!(
        locs(found.urls),
        ["t1", "t2", "r1", "r2", "a1", "a2"].map(|p| format!("{root}/{p}"))
    );
}

/// robots.txt redirecting to the `www.` host tells where the site lives:
/// the usual locations are tried there.
#[tokio::test]
async fn follows_the_site_to_its_www_host() {
    let server = MockServer::start().await;
    let root = base(&server);
    let port = server.address().port();
    let bare = format!("localhost:{port}");
    let www = format!("http://www.localhost:{port}");
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .and(header("host", bare.as_str()))
        .respond_with(
            ResponseTemplate::new(301).insert_header("location", format!("{www}/robots.txt")),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .and(header("host", format!("www.localhost:{port}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_string(urlset(&[format!("{www}/a")])))
        .mount(&server)
        .await;

    let found = parser().discover(&root).await.unwrap();
    assert_eq!(found.origin, www);
    assert_eq!(found.sitemaps, vec![format!("{www}/sitemap.xml")]);
    assert_eq!(locs(found.urls), vec![format!("{www}/a")]);
}

/// Nothing anywhere: an empty result, not an error.
#[tokio::test]
async fn a_site_without_sitemap_gives_an_empty_result() {
    let server = MockServer::start().await;
    let found = parser().discover(&base(&server)).await.unwrap();
    assert!(found.urls.is_empty());
    assert!(found.sitemaps.is_empty());
}

#[tokio::test]
async fn raw_ip_start_urls_are_refused() {
    assert!(parser().discover("http://127.0.0.1:9/").await.is_err());
}

fn gzip(content: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(content).unwrap();
    encoder.finish().unwrap()
}

/// `count` URLs, then `padding` spaces inside the document.
fn padded(root: &str, count: usize, padding: usize) -> String {
    let urls: Vec<String> = (0..count).map(|i| format!("{root}/p{i}")).collect();
    let document = urlset(&urls);
    let end = document.rfind("</urlset>").unwrap();
    format!("{}{}</urlset>", &document[..end], " ".repeat(padding))
}

/// The limit is on what the body holds once decompressed, whichever way it
/// was compressed.
#[tokio::test]
async fn a_sitemap_too_large_once_decompressed_is_refused() {
    let server = MockServer::start().await;
    let root = base(&server);
    let body = gzip(padded(&root, 1, 1024 * 1024).as_bytes());
    assert!(body.len() < 4096);
    let served = [
        (
            "/encoded.xml",
            ResponseTemplate::new(200).insert_header("content-encoding", "gzip"),
        ),
        ("/file.xml.gz", ResponseTemplate::new(200)),
    ];
    for (at, response) in served {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(response.set_body_bytes(body.clone()))
            .mount(&server)
            .await;
        let url = format!("{root}{at}");
        let limited = SitemapParser::new(SitemapConfig {
            max_size: 4096,
            allow_private_ips: true,
            ..Default::default()
        });
        let error = limited.fetch_and_parse(&url).await.unwrap_err();
        assert!(error.to_string().contains("too large"), "{at}: {error}");
        assert_eq!(parser().fetch_and_parse(&url).await.unwrap().len(), 1);
    }
}

/// All the sitemaps of a discovery share one limit; what was read before it
/// is kept, without half a URL.
#[tokio::test]
async fn a_discovery_stops_at_its_total_size() {
    let server = MockServer::start().await;
    let root = base(&server);
    let lines: String = (0..100).map(|i| format!("{root}/text/{i:04}\n")).collect();
    let children = ["a.xml", "b.xml.gz", "c.txt", "d.xml"];
    let index: String = children
        .iter()
        .map(|name| format!("<sitemap><loc>{root}/{name}</loc></sitemap>"))
        .collect();
    serve(
        &server,
        "/sitemap.xml",
        format!("<sitemapindex>{index}</sitemapindex>"),
    )
    .await;
    serve(&server, "/a.xml", padded(&root, 10, 2_000)).await;
    Mock::given(method("GET"))
        .and(path("/b.xml.gz"))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(gzip(padded(&root, 10, 2_000).as_bytes())),
        )
        .mount(&server)
        .await;
    serve(&server, "/c.txt", lines).await;
    serve(&server, "/d.xml", padded(&root, 10, 2_000)).await;

    for max_total_size in [1_500, 3_000, 5_000, 7_000, 9_000] {
        let limited = SitemapParser::new(SitemapConfig {
            max_total_size,
            allow_private_ips: true,
            ..Default::default()
        });
        let found = limited.discover(&root).await.unwrap();
        for url in locs(found.urls) {
            let name = url.strip_prefix(&root).unwrap();
            let whole = name
                .strip_prefix("/text/")
                .map_or(name.starts_with("/p"), |n| n.len() == 4);
            assert!(whole, "{url} at {max_total_size}");
        }
    }
    let all = parser().discover(&root).await.unwrap();
    assert_eq!(all.urls.len(), 110);

    // One file, cut: its first URLs are kept.
    let one = SitemapParser::new(SitemapConfig {
        max_total_size: 300,
        allow_private_ips: true,
        ..Default::default()
    });
    for name in ["a.xml", "b.xml.gz", "c.txt"] {
        let urls = one
            .fetch_and_parse(&format!("{root}/{name}"))
            .await
            .unwrap();
        assert!((2..20).contains(&urls.len()), "{name}: {}", urls.len());
    }
}

/// robots.txt is read up to the size [`scrapix_crawler`] reads for its rules.
#[tokio::test]
async fn an_oversized_robots_txt_is_read_up_to_its_limit() {
    let server = MockServer::start().await;
    let root = base(&server);
    serve(
        &server,
        "/robots.txt",
        format!(
            "Sitemap: {root}/first.xml\n{}Sitemap: {root}/last.xml\n",
            "# padding\n".repeat(100_000)
        ),
    )
    .await;
    let declared = parser().discover_from_robots(&root).await.unwrap();
    assert_eq!(declared, vec![format!("{root}/first.xml")]);
}

/// Text is read whole across references, and trimmed.
#[tokio::test]
async fn references_in_urls_are_resolved() {
    let server = MockServer::start().await;
    let root = base(&server);
    serve(
        &server,
        "/sitemap.xml",
        format!(
            "<urlset><url><loc>\n {root}/?a=1&amp;b=2&#38;c=&#x33;\n</loc><priority>0.8</priority></url>\
             <url><loc>{root}/?a=1&b=2</loc></url><url><loc>{root}/&unknown;</loc></url>\
             <url><loc>{root}/last</loc></url></urlset>"
        ),
    )
    .await;
    serve(
        &server,
        "/feed.xml",
        format!(
            "<rss><channel><item><link>{root}/?p=1&amp;q=2</link></item>\
             <item><link><![CDATA[{root}/?p=3&q=4]]></link></item></channel></rss>"
        ),
    )
    .await;
    serve(
        &server,
        "/atom.xml",
        format!("<feed><entry><link href=\"{root}/?p=5&amp;q=6\"/></entry></feed>"),
    )
    .await;

    let urls = parser()
        .fetch_and_parse(&format!("{root}/sitemap.xml"))
        .await
        .unwrap();
    assert_eq!(urls[0].priority, Some(0.8));
    // An unescaped `&` or an unknown reference is not XML: no URL.
    assert_eq!(
        locs(urls),
        vec![format!("{root}/?a=1&b=2&c=3"), format!("{root}/last")]
    );
    let feed = parser()
        .fetch_and_parse(&format!("{root}/feed.xml"))
        .await
        .unwrap();
    assert_eq!(
        locs(feed),
        vec![format!("{root}/?p=1&q=2"), format!("{root}/?p=3&q=4")]
    );
    let atom = parser()
        .fetch_and_parse(&format!("{root}/atom.xml"))
        .await
        .unwrap();
    assert_eq!(locs(atom), vec![format!("{root}/?p=5&q=6")]);
}

async fn serve_status(server: &MockServer, at: &str, status: u16) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(ResponseTemplate::new(status))
        .mount(server)
        .await;
}

fn index(urls: &[String]) -> String {
    let entries: String = urls
        .iter()
        .map(|u| format!("<sitemap><loc>{u}</loc></sitemap>"))
        .collect();
    format!("<sitemapindex>{entries}</sitemapindex>")
}

/// A sitemap that fails is not a site without one; one that answers 404 or
/// 410 is.
#[tokio::test]
async fn a_failed_sitemap_makes_the_discovery_incomplete() {
    for (status, incomplete) in [
        (404, false),
        (410, false),
        (403, true),
        (429, true),
        (503, true),
    ] {
        // Declared in robots.txt.
        let server = MockServer::start().await;
        let root = base(&server);
        serve(
            &server,
            "/robots.txt",
            format!("Sitemap: {root}/pages.xml\n"),
        )
        .await;
        serve_status(&server, "/pages.xml", status).await;
        let found = parser().discover(&root).await.unwrap();
        assert!(found.urls.is_empty());
        assert_eq!(found.incomplete, incomplete, "declared, {status}");

        // A child of an index; the others are still read.
        let server = MockServer::start().await;
        let root = base(&server);
        serve(
            &server,
            "/sitemap.xml",
            index(&[format!("{root}/1.xml"), format!("{root}/2.xml")]),
        )
        .await;
        serve_status(&server, "/1.xml", status).await;
        serve(&server, "/2.xml", urlset(&[format!("{root}/a")])).await;
        let found = parser().discover(&root).await.unwrap();
        assert_eq!(found.urls.len(), 1);
        assert_eq!(found.incomplete, incomplete, "child, {status}");

        // Named by the caller.
        let read = parser().read(&format!("{root}/1.xml")).await;
        assert!(read.urls.is_empty());
        assert_eq!(read.incomplete, incomplete, "named, {status}");
    }
}

/// The usual locations are only tried: many sites refuse a file they do not
/// have, but an overloaded one may have it.
#[tokio::test]
async fn a_tried_location_counts_only_when_its_failure_may_pass() {
    for (at, status, incomplete) in [
        ("/sitemap.xml", 403, false),
        ("/sitemap.xml", 503, true),
        ("/robots.txt", 403, false),
        ("/robots.txt", 503, true),
        ("/robots.txt", 429, true),
    ] {
        let server = MockServer::start().await;
        serve_status(&server, at, status).await;
        let found = parser().discover(&base(&server)).await.unwrap();
        assert_eq!(found.incomplete, incomplete, "{at} {status}");
    }
    // A page served for every address.
    let server = MockServer::start().await;
    serve(&server, "/sitemap.xml", "<html></html>".into()).await;
    let found = parser().discover(&base(&server)).await.unwrap();
    assert!(!found.incomplete);
}

#[tokio::test]
async fn a_sitemap_cut_by_a_limit_or_by_the_server_is_incomplete() {
    let server = MockServer::start().await;
    let root = base(&server);
    let three: Vec<String> = (0..3).map(|i| format!("{root}/{i}")).collect();
    serve(&server, "/sitemap.xml", urlset(&three)).await;
    for (max_urls, incomplete) in [(2, true), (3, false)] {
        let parser = SitemapParser::new(SitemapConfig {
            allow_private_ips: true,
            max_urls,
            ..Default::default()
        });
        let read = parser.read(&format!("{root}/sitemap.xml")).await;
        assert_eq!(read.urls.len(), max_urls);
        assert_eq!(read.incomplete, incomplete, "{max_urls}");
    }

    let half = urlset(&three).split_at(180).0.to_string();
    serve(&server, "/half.xml", half).await;
    let read = parser().read(&format!("{root}/half.xml")).await;
    assert!(read.incomplete && read.urls.len() < 3, "{read:?}");

    let small = SitemapParser::new(SitemapConfig {
        allow_private_ips: true,
        max_total_size: 100,
        ..Default::default()
    });
    assert!(small.read(&format!("{root}/sitemap.xml")).await.incomplete);
}
