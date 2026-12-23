use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tracing::debug;

use scrapix_core::CrawlConfig;
use scrapix_extractor::Extractor;
use scrapix_parser::{extract_content, html_to_markdown};

use crate::error::CodedError;
use crate::output::{print_info, print_json, print_success};
use crate::types::{LocalCrawlDocument, LocalCrawlResult};

pub async fn handle_local(
    config_path: Option<String>,
    config_json: Option<String>,
    output: Option<String>,
    concurrency: usize,
    verbose: bool,
    json: bool,
) -> Result<()> {
    if verbose {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("scrapix=debug,info")
            .try_init();
    }

    let config: CrawlConfig = if let Some(path) = config_path {
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read config file: {}", path))?;
        serde_json::from_str(&content).with_context(|| {
            CodedError::validation(format!("Failed to parse config file: {}", path))
        })?
    } else if let Some(json_str) = config_json {
        serde_json::from_str(&json_str)
            .context(CodedError::validation("Failed to parse inline config"))?
    } else {
        anyhow::bail!("Either config file path or --inline JSON required");
    };

    if config.start_urls.is_empty() {
        return Err(
            CodedError::validation("Configuration must include at least one start_url").into(),
        );
    }

    if !json {
        print_info(&format!(
            "Starting local crawl of {} URL(s)",
            config.start_urls.len()
        ));
    }

    let start_time = std::time::Instant::now();

    let http_client = reqwest::Client::builder()
        .user_agent("Scrapix/1.0 (Local Crawl)")
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()?;

    let feature_extractor = Arc::new(Extractor::with_all_features());
    let visited: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let queue: Arc<Mutex<VecDeque<(String, u32)>>> = Arc::new(Mutex::new(VecDeque::new()));
    let documents: Arc<Mutex<Vec<LocalCrawlDocument>>> = Arc::new(Mutex::new(Vec::new()));
    let pages_crawled = Arc::new(AtomicU64::new(0));
    let pages_failed = Arc::new(AtomicU64::new(0));

    {
        let mut q = queue.lock().await;
        let mut v = visited.lock().await;
        for url in &config.start_urls {
            if let Ok(parsed) = url::Url::parse(url) {
                let normalized = parsed.to_string();
                if v.insert(normalized.clone()) {
                    q.push_back((normalized, 0));
                }
            }
        }
    }

    let max_depth = config.max_depth.unwrap_or(2);
    let max_pages = config.max_pages.unwrap_or(100);

    let base_domains: HashSet<String> = config
        .start_urls
        .iter()
        .filter_map(|u| url::Url::parse(u).ok())
        .filter_map(|u| u.host_str().map(|h| h.to_string()))
        .collect();

    let progress = if !json {
        let pb = ProgressBar::new(max_pages);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("{spinner:.green} [{elapsed_precise}] {bar:40.cyan/blue} {pos}/{len} pages ({msg})")
                .unwrap()
                .progress_chars("##-"),
        );
        Some(pb)
    } else {
        None
    };

    let concurrency = concurrency.max(1);
    let mut fetches = JoinSet::new();

    loop {
        // Fetches in flight may each become a page: past `max_pages`, wait.
        let expected = pages_crawled.load(Ordering::Relaxed) + fetches.len() as u64;
        let next = if fetches.len() < concurrency && expected < max_pages {
            queue.lock().await.pop_front()
        } else {
            None
        };

        let Some((url, depth)) = next else {
            // A fetch in flight can still queue links.
            match fetches.join_next().await {
                Some(Ok(())) => continue,
                Some(Err(e)) => {
                    debug!(error = %e, "Page processing failed");
                    pages_failed.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                None => break,
            }
        };

        if depth > max_depth {
            continue;
        }

        let http_client = http_client.clone();
        let feature_extractor = feature_extractor.clone();
        let visited = visited.clone();
        let queue = queue.clone();
        let documents = documents.clone();
        let pages_crawled = pages_crawled.clone();
        let pages_failed = pages_failed.clone();
        let base_domains = base_domains.clone();
        let progress = progress.clone();

        fetches.spawn(async move {
            debug!(url = %url, depth, "Fetching");

            match http_client.get(&url).send().await {
                Ok(response) if !response.status().is_success() => {
                    debug!(url = %url, status = %response.status(), "Not a page");
                    pages_failed.fetch_add(1, Ordering::Relaxed);

                    if let Some(ref pb) = progress {
                        pb.set_message(format!("{} errors", pages_failed.load(Ordering::Relaxed)));
                    }
                }
                Ok(response) => {
                    let status_code = response.status().as_u16();
                    match response.text().await {
                        Ok(html) => {
                            let content = extract_content(&html);
                            let features = feature_extractor.extract(&html).ok();
                            let markdown = html_to_markdown(&html);

                            let title = features
                                .as_ref()
                                .and_then(|f| f.metadata.as_ref())
                                .and_then(|m| m.title.clone());
                            let description = features
                                .as_ref()
                                .and_then(|f| f.metadata.as_ref())
                                .and_then(|m| m.description.clone());

                            let doc = LocalCrawlDocument {
                                url: url.clone(),
                                title,
                                description,
                                content,
                                markdown: Some(markdown),
                                crawled_at: chrono::Utc::now().to_rfc3339(),
                                status_code,
                                depth,
                            };

                            documents.lock().await.push(doc);
                            pages_crawled.fetch_add(1, Ordering::Relaxed);

                            let new_urls = extract_urls_from_html(&html, &url, &base_domains);
                            queue_urls(new_urls, depth, &visited, &queue).await;

                            if let Some(ref pb) = progress {
                                pb.set_position(pages_crawled.load(Ordering::Relaxed));
                                pb.set_message(format!(
                                    "{} errors",
                                    pages_failed.load(Ordering::Relaxed)
                                ));
                            }
                        }
                        Err(e) => {
                            debug!(url = %url, error = %e, "Failed to read response body");
                            pages_failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                Err(e) => {
                    debug!(url = %url, error = %e, "Fetch failed");
                    pages_failed.fetch_add(1, Ordering::Relaxed);

                    if let Some(ref pb) = progress {
                        pb.set_message(format!("{} errors", pages_failed.load(Ordering::Relaxed)));
                    }
                }
            }
        });
    }

    if let Some(pb) = progress {
        pb.finish_with_message("done");
    }

    let duration = start_time.elapsed();

    let docs = documents.lock().await.clone();
    let result = LocalCrawlResult {
        index_uid: config.index_uid.clone(),
        pages_crawled: pages_crawled.load(Ordering::Relaxed),
        pages_failed: pages_failed.load(Ordering::Relaxed),
        duration_seconds: duration.as_secs_f64(),
        documents: docs,
    };

    if let Some(output_path) = output {
        let json_str = serde_json::to_string_pretty(&result)?;
        std::fs::write(&output_path, json_str)?;

        if !json {
            print_success(&format!("Results written to {}", output_path.cyan()));
        }
    }

    if json {
        print_json(&result);
    } else {
        eprintln!();
        eprintln!("{}", "Crawl Summary".bold().underline());
        eprintln!();
        eprintln!(
            "  {} {}",
            "Pages Crawled:".dimmed(),
            result.pages_crawled.to_string().green()
        );
        eprintln!(
            "  {} {}",
            "Pages Failed:".dimmed(),
            if result.pages_failed > 0 {
                result.pages_failed.to_string().red().to_string()
            } else {
                result.pages_failed.to_string()
            }
        );
        eprintln!("  {} {:.2}s", "Duration:".dimmed(), result.duration_seconds);
        eprintln!(
            "  {} {:.2}/s",
            "Rate:".dimmed(),
            result.pages_crawled as f64 / result.duration_seconds
        );
        eprintln!();
    }

    if result.pages_crawled == 0 {
        anyhow::bail!("No page could be crawled");
    }
    Ok(())
}

fn extract_urls_from_html(
    html: &str,
    base_url: &str,
    base_domains: &HashSet<String>,
) -> Vec<String> {
    use scraper::{Html, Selector};

    let Ok(base) = url::Url::parse(base_url) else {
        return vec![];
    };

    let document = Html::parse_document(html);
    let Ok(selector) = Selector::parse("a[href]") else {
        return vec![];
    };

    let mut urls = Vec::new();
    for element in document.select(&selector) {
        if let Some(href) = element.value().attr("href") {
            if let Ok(mut resolved) = base.join(href) {
                resolved.set_fragment(None);
                if let Some(host) = resolved.host_str() {
                    if base_domains.contains(host) {
                        urls.push(resolved.to_string());
                    }
                }
            }
        }
    }
    urls
}

async fn queue_urls(
    urls: Vec<String>,
    depth: u32,
    visited: &Arc<Mutex<HashSet<String>>>,
    queue: &Arc<Mutex<VecDeque<(String, u32)>>>,
) {
    let mut q = queue.lock().await;
    let mut v = visited.lock().await;

    for url_str in urls {
        if v.insert(url_str.clone()) {
            q.push_back((url_str, depth + 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn page(server: &MockServer, at: &str, status: u16, html: &str, delay_ms: u64) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_raw(html.to_string(), "text/html")
                    .set_delay(Duration::from_millis(delay_ms)),
            )
            .mount(server)
            .await;
    }

    /// Runs `scrapix local` on `server`: its outcome and the written result.
    async fn local(server: &MockServer, max_pages: u64) -> (Result<()>, serde_json::Value) {
        let out = tempfile::NamedTempFile::new().unwrap();
        let config = serde_json::json!({
            "start_urls": [server.uri()],
            "index_uid": "t",
            "max_depth": 2,
            "max_pages": max_pages,
        });
        let outcome = handle_local(
            None,
            Some(config.to_string()),
            Some(out.path().to_string_lossy().into_owned()),
            4,
            false,
            true,
        )
        .await;
        let written = std::fs::read_to_string(out.path()).unwrap();
        (outcome, serde_json::from_str(&written).unwrap())
    }

    #[tokio::test]
    async fn waits_for_slow_pages_and_follows_their_links() {
        let server = MockServer::start().await;
        let start = r##"<a href="/a">a</a><a href="/b">b</a><a href="/a#part">a</a>"##;
        page(&server, "/", 200, start, 700).await;
        page(&server, "/a", 200, "<p>a</p>", 300).await;
        page(&server, "/b", 200, "<p>b</p>", 700).await;

        let (outcome, result) = local(&server, 100).await;
        outcome.unwrap();
        assert_eq!(result["pages_crawled"], 3);
        assert_eq!(result["pages_failed"], 0);
        assert_eq!(result["documents"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn an_error_page_is_a_failure_and_max_pages_is_a_limit() {
        let server = MockServer::start().await;
        let links: String = std::iter::once("<a href=\"/gone\">x</a>".to_string())
            .chain((0..10).map(|n| format!("<a href=\"/p{n}\">p</a>")))
            .collect();
        page(&server, "/", 200, &links, 0).await;
        page(&server, "/gone", 404, "<a href=\"/hidden\">no</a>", 0).await;
        for n in 0..10 {
            page(&server, &format!("/p{n}"), 200, "<p>p</p>", 50).await;
        }

        let (outcome, result) = local(&server, 4).await;
        outcome.unwrap();
        assert_eq!(result["pages_crawled"], 4);
        assert_eq!(result["pages_failed"], 1);
    }

    #[tokio::test]
    async fn a_crawl_without_any_page_is_an_error() {
        let server = MockServer::start().await;
        page(&server, "/", 500, "down", 0).await;

        let (outcome, result) = local(&server, 4).await;
        assert!(outcome.is_err());
        assert_eq!(result["pages_failed"], 1);
    }
}
