//! Per-message handler: fetch one `UrlMessage`, classify the result, publish
//! everything that follows from it, and ack only once every publish
//! succeeded.
//!
//! Delivery contract (spec R2, ruling R-5): the handler always ends with an
//! ack once its publishes succeed — retries, dead-lettering and terminal
//! failures are all handled here, so a bad URL never blocks its partition.
//! The single non-ack path is "a publish to the bus failed": the message is
//! left uncommitted and redelivered later.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use scrapix_core::url_normalize::normalize_entry_url;
use scrapix_core::{Ack, CrawlUrl, CrawlerType, RawPage, ScrapixError};
use scrapix_crawler::{
    url_allowed_any_scheme_or_www, ConditionalRequestHeaders, ExtractorConfig, FetchOptions,
    FetchResult, UrlExtractor, MAX_STORED_LINKS,
};
use scrapix_queue::{
    topic_names, CrawlEvent, DlqMessage, FetchFeedback, LinksMessage, RawPageMessage, UrlMessage,
};
use scrapix_storage::accepted_pages::stable_hash;
use tracing::{debug, info, warn};

use crate::job_fetch::{headers_allowed_for, is_proxy_failure};
use crate::outcome::{classify, is_retryable, Outcome};
use crate::page_history::PageRecord;
use crate::publish::{is_message_too_large, send_concurrently, serialized_len, SEND_CONCURRENCY};
use crate::sitemaps::PendingDiscovery;
use crate::CrawlerWorker;

/// `PageSkipped` reason of a page that answered 304 to an incremental crawl.
pub(crate) const NOT_MODIFIED: &str = "304 Not Modified";

/// Accounting fields of a `PageSkipped` event.
#[derive(Debug, Default, Clone, Copy)]
struct Skip {
    links_published: u64,
    not_modified: bool,
    sitemap_pending: bool,
}

/// Reason used when a job needs JS rendering and this worker has no browser.
pub(crate) const BROWSER_UNAVAILABLE: &str = "browser rendering unavailable on this worker";

/// Reason used when a browser job sets a proxy: the worker's browser is
/// shared by every job and has a single worker-level proxy, so a per-job
/// proxy cannot be honored and the job fails closed instead of connecting
/// directly. (Same text as `scrapix_crawler::BROWSER_PROXY_UNSUPPORTED`,
/// which only exists with the `browser` feature.)
pub(crate) const BROWSER_PROXY_UNSUPPORTED: &str =
    "per-job proxy is not supported for browser rendering";

/// Upper bound on the best-effort `FetchFeedback` publish.
const FEEDBACK_SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// Start of the `PageFailed` reason of a page whose message is over the
/// message size limit.
pub(crate) const PAGE_TOO_LARGE: &str = "page too large to publish";

/// Largest page body whose links are extracted on the runtime thread; a
/// larger one is parsed on the blocking pool.
const EXTRACT_INLINE_MAX_BYTES: usize = 32 * 1024;

/// Largest page body sent to the content worker at the same time as the
/// page's links; a larger one is sent first (see `on_crawled`).
const RAW_PAGE_WITH_LINKS_MAX_BYTES: usize = 256 * 1024;

/// The size of `page` as downloaded: a binary document travels base64-encoded
/// in `html`, a third larger.
fn downloaded_bytes(page: &RawPage) -> u64 {
    let html = page.html.as_bytes();
    let content_type = page.content_type.as_deref().unwrap_or_default();
    if !scrapix_core::content_types::is_binary_document(content_type) {
        return html.len() as u64;
    }
    let padding = html.iter().rev().take_while(|b| **b == b'=').count();
    ((html.len() - padding) * 3 / 4) as u64
}

/// The links of `page` to follow and the links to store, with `extractor`'s
/// rules. A binary document is only read for links when it is a PDF (the
/// caller checked that the job extracts PDF links).
fn extract_page_links(
    extractor: &UrlExtractor,
    page: &RawPage,
    depth: u32,
) -> (Vec<CrawlUrl>, Vec<String>) {
    let content_type = page.content_type.as_deref().unwrap_or_default();
    if !scrapix_core::content_types::is_binary_document(content_type) {
        return extractor.extract_with_outlinks(page, depth);
    }
    let Ok(bytes) = BASE64.decode(page.html.as_bytes()) else {
        return (Vec::new(), Vec::new());
    };
    if scrapix_parser::detect_kind(Some(content_type), &bytes)
        != Some(scrapix_parser::DocumentKind::Pdf)
    {
        return (Vec::new(), Vec::new());
    }
    match scrapix_parser::pdf::extract_links(&bytes, &page.final_url) {
        Ok(links) => {
            let discovered = extractor.extract_from_links(&page.final_url, links, depth);
            let stored = discovered
                .iter()
                .take(MAX_STORED_LINKS)
                .map(|u| u.url.clone())
                .collect();
            (discovered, stored)
        }
        Err(e) => {
            debug!(url = %page.final_url, error = %e, "PDF link extraction failed");
            (Vec::new(), Vec::new())
        }
    }
}

/// Stable key of `msg`'s settings that decide which documents its pages
/// become: the features, the pages to index, the documents' primary key and
/// source, and how a page is requested (browser, headers).
fn extraction_key(msg: &UrlMessage) -> String {
    let job = msg.job.as_ref();
    stable_hash(&(
        &msg.features,
        &msg.source,
        job.map(|j| (&j.index_only, &j.primary_key, &j.crawler_type, &j.headers)),
    ))
}

/// The `PageSkipped` event of `msg`.
fn skipped_event(msg: &UrlMessage, reason: &str, skip: Skip) -> CrawlEvent {
    CrawlEvent::PageSkipped {
        job_id: msg.job_id.clone(),
        url: msg.url.url.clone(),
        reason: reason.to_string(),
        timestamp: chrono::Utc::now().timestamp_millis(),
        url_message_id: msg.message_id.clone(),
        links_published: skip.links_published,
        not_modified: skip.not_modified,
        sitemap_pending: skip.sitemap_pending,
    }
}

/// Build the `FetchFeedback` for one handled message (`crawl_delay_ms` is
/// filled in by the caller). `result` is `None` when no fetch was attempted
/// (fail-closed precheck). Transport errors through a job proxy are the
/// proxy's, not the domain's, so they are not flagged as `transport_error`.
fn fetch_feedback(
    msg: &UrlMessage,
    result: Option<&scrapix_core::Result<FetchResult>>,
    via_proxy: bool,
) -> FetchFeedback {
    let mut fb = FetchFeedback::new(
        scrapix_frontier::extract_domain(&msg.url.url),
        msg.job_id.clone(),
        msg.message_id.clone(),
        msg.url.url.clone(),
    );
    fb.proxied = via_proxy;
    match result {
        None => {}
        Some(Ok(FetchResult::Fetched(page))) => {
            fb.status = Some(page.status);
            fb.rendered = page.js_rendered;
            if matches!(page.status, 429 | 503) {
                fb.retry_after_ms = page
                    .headers
                    .get("retry-after")
                    .and_then(|v| scrapix_crawler::parse_retry_after(v, chrono::Utc::now()))
                    .map(|d| d.as_millis() as u64);
            }
        }
        Some(Ok(FetchResult::NotModified { .. })) => fb.status = Some(304),
        Some(Err(ScrapixError::Http { status, .. })) => fb.status = Some(*status),
        Some(Err(ScrapixError::RateLimited { retry_after_secs })) => {
            fb.status = Some(429);
            fb.retry_after_ms = Some(retry_after_secs.saturating_mul(1000));
        }
        Some(Err(
            ScrapixError::Timeout(_) | ScrapixError::Connection(_) | ScrapixError::Network(_),
        )) => fb.transport_error = !via_proxy,
        // Robots disallow, SSRF refusal, invalid URL, ...: no page request.
        Some(Err(_)) => {}
    }
    fb
}

/// Result of one fetch attempt plus the proxy it went through (if any), so
/// the proxy pool can be told whether the proxy worked.
struct FetchAttempt {
    result: scrapix_core::Result<FetchResult>,
    proxy: Option<String>,
}

/// The job (`crawler_type: browser`) or the URL (`requires_js`) needs JS
/// rendering.
fn requires_browser(msg: &UrlMessage) -> bool {
    msg.url.requires_js
        || msg
            .job
            .as_ref()
            .is_some_and(|j| j.crawler_type == CrawlerType::Browser)
}

impl CrawlerWorker {
    /// Handle one URL message end to end. Acks exactly once, after every
    /// publish for the message succeeded; on a publish error the ack is
    /// dropped (message left for redelivery).
    pub(crate) async fn handle_message(self: &Arc<Self>, msg: UrlMessage, ack: Ack) {
        // R5: a cancelled/finished job's message is acked without any work,
        // but its dispatch still holds a politeness slot in the frontier:
        // free it (status None, no request made) before acking.
        if self.cancelled.contains(&msg.job_id) {
            debug!(url = %msg.url.url, job_id = %msg.job_id, "Skipping message of a cancelled job");
            self.published_links.forget(&msg.job_id);
            let feedback = self.feedback(&msg, None, Duration::ZERO);
            self.send_feedback(&msg.url.url, feedback).await;
            ack.ack();
            return;
        }

        let start = Instant::now();
        self.metrics.fetch_started();
        let (outcome, result) = if let Some(reason) = self.precheck(&msg) {
            (
                Outcome::Failed {
                    reason: reason.to_string(),
                    status: None,
                },
                None,
            )
        } else {
            let attempt = self.fetch(&msg).await;
            if let Some(ref proxy) = attempt.proxy {
                self.report_proxy(&msg.job_id, proxy, &attempt.result);
            }
            let outcome = classify(&attempt.result, msg.url.retry_count, self.max_retries);
            (outcome, Some(attempt.result))
        };
        self.metrics.fetch_completed();
        let elapsed = start.elapsed();
        self.metrics.observe_fetch_duration(elapsed);

        // Release the frontier's politeness slot for this dispatch (every
        // handled message, including fail-closed ones that made no request).
        // The feedback is sent while the page's own messages are published,
        // not before them: its delivery report takes a producer linger, and
        // nothing below depends on it. Both are done before the ack.
        let feedback = self.feedback(&msg, result.as_ref(), elapsed);
        let rate_limited = feedback.status == Some(429);
        let feedback_sent = self.send_feedback(&msg.url.url, feedback);

        let outcome_published = async {
            match outcome {
                Outcome::Crawled => match result {
                    Some(Ok(FetchResult::Fetched(page))) => {
                        self.on_fetched(&msg, page, elapsed).await
                    }
                    // `classify` only returns `Crawled` for `Ok(Fetched(2xx))`;
                    // never panic here (a panicking handler would lose the ack).
                    _ => {
                        self.on_failed(
                            &msg,
                            "internal error: crawled outcome without a fetched page",
                            None,
                            false,
                        )
                        .await
                    }
                },
                Outcome::NotModified => self.on_not_modified(&msg).await,
                Outcome::Retry { reason, delay } => {
                    self.on_retry(&msg, &reason, delay, rate_limited).await
                }
                Outcome::Failed { reason, status } => {
                    let exhausted = result.as_ref().is_some_and(is_retryable);
                    self.on_failed(&msg, &reason, status, exhausted).await
                }
                Outcome::Skipped { reason } => {
                    self.metrics.record_skipped();
                    info!(url = %msg.url.url, job_id = %msg.job_id, reason, "URL skipped");
                    self.on_skipped(&msg, &reason, Skip::default()).await
                }
            }
        };
        // The feedback is polled first, so it is queued before the page work.
        let ((), published) = tokio::join!(feedback_sent, outcome_published);

        match published {
            Ok(()) => ack.ack(),
            Err(e) => {
                // Not acked: the offset stays uncommitted and the message is
                // redelivered (after a rebalance/restart).
                warn!(
                    url = %msg.url.url,
                    job_id = %msg.job_id,
                    error = %e,
                    "Failed to publish crawl results; leaving message unacked for redelivery"
                );
            }
        }
    }

    /// The `FetchFeedback` for `msg`: status, timing and robots.txt
    /// `Crawl-delay` of its fetch.
    fn feedback(
        &self,
        msg: &UrlMessage,
        result: Option<&scrapix_core::Result<FetchResult>>,
        elapsed: Duration,
    ) -> FetchFeedback {
        let via_proxy = msg.job.as_ref().is_some_and(|j| j.proxy.is_some());
        let mut feedback = fetch_feedback(msg, result, via_proxy);
        // The server's response time drives the frontier's adaptive delay;
        // only for a response from the domain itself (not a proxy error,
        // not a fail-closed precheck). The page's own fetch/render time
        // when known, else the handler's (an error status).
        if feedback.status.is_some() {
            feedback.fetch_ms = Some(match result {
                Some(Ok(FetchResult::Fetched(page))) => page.fetch_duration_ms,
                Some(Ok(FetchResult::NotModified {
                    fetch_duration_ms, ..
                })) => *fetch_duration_ms,
                _ => elapsed.as_millis() as u64,
            });
        }
        let respects_robots = !matches!(msg.job, Some(ref j) if !j.respect_robots_txt);
        if respects_robots && result.is_some() {
            if let Some(delay) = self.fetcher.cached_crawl_delay(&msg.url.url) {
                feedback.robots_checked = true;
                feedback.crawl_delay_ms = delay;
            }
        }
        feedback
    }

    /// Publish `feedback` (keyed by domain). Best-effort: a failed or slow
    /// publish is logged and never blocks the ack — the frontier's slot
    /// expiry covers lost feedback.
    async fn send_feedback(&self, url: &str, feedback: FetchFeedback) {
        let send = self.producer.send(
            topic_names::FETCH_FEEDBACK,
            Some(&feedback.domain),
            &feedback,
        );
        match tokio::time::timeout(FEEDBACK_SEND_TIMEOUT, send).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                warn!(url, error = %e, "Failed to publish fetch feedback")
            }
            Err(_) => warn!(url, "Timed out publishing fetch feedback"),
        }
    }

    /// Terminal failures decided before fetching. A job (or URL) that
    /// requires JS rendering fails instead of being silently fetched over
    /// plain HTTP when:
    /// - it also sets a per-job proxy (the shared browser cannot use it), or
    /// - this worker has no browser renderer.
    fn precheck(&self, msg: &UrlMessage) -> Option<&'static str> {
        if !requires_browser(msg) {
            return None;
        }
        if msg.job.as_ref().is_some_and(|j| j.proxy.is_some()) {
            return Some(BROWSER_PROXY_UNSUPPORTED);
        }
        if !self.has_browser() {
            return Some(BROWSER_UNAVAILABLE);
        }
        None
    }

    fn has_browser(&self) -> bool {
        #[cfg(feature = "browser")]
        {
            self.browser_renderer.is_some() || self.lightpanda.is_some()
        }
        #[cfg(not(feature = "browser"))]
        {
            false
        }
    }

    /// Fetch the URL over the browser (job/URL requires it, or a worker-level
    /// `BROWSER_RENDER_PATTERNS` match) or over HTTP with per-job options.
    async fn fetch(&self, msg: &UrlMessage) -> FetchAttempt {
        let url = &msg.url;

        // PDF/document support travels with the UrlMessage so the fetcher
        // can stay a long-lived per-worker singleton while honoring per-job
        // opt-ins.
        let base = match msg.features {
            Some(ref features) => FetchOptions::for_features(features),
            None => FetchOptions::default(),
        };
        let mut options = self.shaper.options_for(&msg.job_id, msg.job.as_ref(), base);
        let allowed_domains = msg
            .url_patterns
            .as_ref()
            .map(|p| p.allowed_domains.as_slice())
            .unwrap_or_default();
        if !options.extra_headers.is_empty() && !headers_allowed_for(&url.url, allowed_domains) {
            debug!(url = %url.url, "Host not in allowed_domains; not sending job headers");
            options.extra_headers.clear();
        }
        // In a browser they also go with what the page loads from these.
        if !options.extra_headers.is_empty() {
            options.header_domains = allowed_domains.to_vec();
        }

        #[cfg(feature = "browser")]
        if self.has_browser() {
            // A worker-level pattern match only routes to the browser when the
            // job has no proxy (the browser cannot honor it; HTTP can).
            let job_has_proxy = msg.job.as_ref().is_some_and(|j| j.proxy.is_some());
            let pattern_match =
                !job_has_proxy && self.browser_patterns.iter().any(|p| p.is_match(&url.url));
            if requires_browser(msg) || pattern_match {
                return FetchAttempt {
                    result: self.browser_fetch(url, &options).await,
                    proxy: None,
                };
            }
        }

        // The job configured proxies but all of them are in cooldown: never
        // fall back to a direct connection. Transient → re-queued.
        if msg.job.as_ref().is_some_and(|j| j.proxy.is_some()) && options.proxy.is_none() {
            return FetchAttempt {
                result: Err(ScrapixError::Connection(
                    "no proxy available for this job (all proxies in cooldown)".to_string(),
                )),
                proxy: None,
            };
        }

        let conditional_headers = self.conditional_headers(msg).await;
        let proxy = options.proxy.clone();

        self.metrics.record_http_fetch();
        let mut result = self
            .fetcher
            .fetch_conditional_with_options(url, &conditional_headers, options)
            .await;

        // A proxy-generated error response (407, or 5xx with Proxy-Status)
        // is the proxy's failure, not the origin's: make it a transient error
        // so the URL is retried (through another proxy) instead of failing.
        if proxy.is_some() {
            if let Ok(FetchResult::Fetched(ref page)) = result {
                if is_proxy_failure(page) {
                    result = Err(ScrapixError::Connection(format!(
                        "proxy error: HTTP {}",
                        page.status
                    )));
                }
            }
        }

        if let Some(dns_stats) = self.fetcher.dns_cache_stats() {
            self.metrics
                .record_dns_stats(dns_stats.hits, dns_stats.misses);
        }

        FetchAttempt { result, proxy }
    }

    /// Render `url` in a browser: Lightpanda first when configured, Chrome
    /// when Lightpanda fails (except on a refusal, which is final) or the
    /// page looks unrendered. Without Chrome, Lightpanda's answer stands.
    #[cfg(feature = "browser")]
    async fn browser_fetch(
        &self,
        url: &scrapix_core::CrawlUrl,
        options: &scrapix_crawler::FetchOptions,
    ) -> scrapix_core::Result<FetchResult> {
        let chrome = self.browser_renderer.as_ref();
        if let Some(lightpanda) = &self.lightpanda {
            self.metrics.record_lightpanda_render();
            match lightpanda.fetch_with_options(url, options).await {
                Ok(render) => match render.fallback_reason() {
                    Some(reason) if chrome.is_some() => {
                        debug!(url = %url.url, reason, "Lightpanda render rejected; re-rendering in Chrome");
                        self.metrics.record_lightpanda_fallback();
                    }
                    _ => {
                        debug!(url = %url.url, "Rendered with Lightpanda");
                        return Ok(FetchResult::Fetched(render.raw_page(url)));
                    }
                },
                Err(e) if chrome.is_none() || !scrapix_crawler::should_retry_in_chrome(&e) => {
                    return Err(e);
                }
                Err(e) => {
                    debug!(url = %url.url, error = %e, "Lightpanda render failed; re-rendering in Chrome");
                    self.metrics.record_lightpanda_fallback();
                }
            }
        }
        let Some(chrome) = chrome else {
            return Err(ScrapixError::Config(BROWSER_UNAVAILABLE.to_string()));
        };
        debug!(url = %url.url, "Using browser rendering");
        self.metrics.record_browser_render();
        chrome
            .fetch_with_options(url, options)
            .await
            .map(FetchResult::Fetched)
    }

    /// Conditional headers for incremental crawling — only when both the
    /// worker flag and the job's `incremental` flag are on (the Replace
    /// index strategy sets `incremental = false` to force a full re-crawl).
    async fn conditional_headers(&self, msg: &UrlMessage) -> ConditionalRequestHeaders {
        let url = &msg.url;
        if !(self.incremental_crawl && msg.incremental) {
            return ConditionalRequestHeaders::new();
        }
        let mut headers = ConditionalRequestHeaders::new();
        if let Some(ref etag) = url.etag {
            headers = headers.with_etag(etag);
        }
        if let Some(ref last_modified) = url.last_modified {
            headers = headers.with_last_modified(last_modified);
        }
        // No in-message headers: look up the page history. A record without
        // stored links, or stored under other link filters (another job, a
        // widened config, a record older than scope keys), is not used: a
        // 304 would replay the wrong links. Neither is a record written for
        // other extraction settings, by this same job (a redelivered page
        // was maybe never published), or whose documents are not in the
        // index. The full fetch rewrites it.
        if !headers.has_headers() {
            if let Some(ref history) = self.crawl_history {
                match history.get(msg).await {
                    Ok(Some(record))
                        if record.usable_for_conditional_request()
                            && record.link_scope.as_deref()
                                == Some(self.link_scope_key(msg).as_str())
                            && record.extraction.as_deref()
                                == Some(extraction_key(msg).as_str())
                            && record.job_id.as_deref() != Some(msg.job_id.as_str())
                            && history.is_indexed(msg, &record).await =>
                    {
                        if let Some(ref etag) = record.etag {
                            headers = headers.with_etag(etag);
                        }
                        if let Some(ref lm) = record.last_modified {
                            headers = headers.with_last_modified(lm);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        debug!(url = %url.url, error = %e, "Failed to look up crawl history");
                    }
                }
            }
        }
        headers
    }

    /// Tell the job's proxy pool whether the proxy worked: an origin HTTP
    /// response is a success; a transport-level error, or a proxy-generated
    /// error response (turned into `Connection` in [`Self::fetch`]), counts
    /// against the proxy so it enters cooldown.
    fn report_proxy(&self, job_id: &str, proxy: &str, result: &scrapix_core::Result<FetchResult>) {
        match result {
            Ok(_) => self.shaper.report_proxy(job_id, proxy, true),
            Err(
                ScrapixError::Connection(_) | ScrapixError::Timeout(_) | ScrapixError::Network(_),
            ) => self.shaper.report_proxy(job_id, proxy, false),
            Err(_) => {}
        }
    }

    /// 2xx: publish the page, the discovered links and `PageCrawled`.
    async fn on_crawled(
        self: &Arc<Self>,
        msg: &UrlMessage,
        page: RawPage,
        elapsed: Duration,
    ) -> scrapix_core::Result<()> {
        let url = &msg.url;
        let page_size = downloaded_bytes(&page);
        let status = page.status;
        let js_rendered = page.js_rendered;

        info!(
            url = %url.url,
            status,
            size_kb = page_size / 1024,
            duration_ms = elapsed.as_millis(),
            js_rendered,
            "Page fetched successfully"
        );

        let (page, discovered_urls, outlinks) = self.extract_links(msg, page).await;
        let page_final_url = page.final_url.clone();
        let etag = page.headers.get("etag").cloned();
        let last_modified = page.headers.get("last-modified").cloned();
        let mut raw_page_msg =
            RawPageMessage::from_url_message(msg, page, etag.clone(), last_modified.clone());
        raw_page_msg.content_length = page_size;

        // A page whose message the producer can never accept (a document is
        // base64-encoded, 4/3 of its size; JSON escaping grows HTML) is a
        // failed page, not a send to retry: left unacked it would be
        // redelivered forever, stall its partition's commits and end the job
        // `FailStalled`. Decided before anything is published for the page
        // (links, sitemap discovery), since `PageFailed` counts none of it.
        if let Some(reason) = self.too_large_to_publish(&raw_page_msg) {
            return self.on_failed(msg, &reason, None, false).await;
        }

        // A large page is sent before its links: if the broker still refuses
        // it as too large (a topic limit below the producer's), it can fail
        // the same way. Small pages are sent along with their links.
        let raw_page_first = raw_page_msg.html.len() > RAW_PAGE_WITH_LINKS_MAX_BYTES;
        if raw_page_first {
            if let Err(e) = self.send_raw_page(msg, &raw_page_msg).await {
                if is_message_too_large(&e) {
                    let reason = format!("{PAGE_TOO_LARGE}: refused by the message broker");
                    return self.on_failed(msg, &reason, None, false).await;
                }
                return Err(e);
            }
        }

        self.metrics.record_success(page_size);
        self.metrics.record_discovered(discovered_urls.len() as u64);

        // Whether *this* message is the one that owns (job, domain)'s
        // one-time sitemap discovery (R-18). This must be decided
        // synchronously, before `PageCrawled` is published below, because
        // `PageCrawled.sitemap_pending` tells job-completion accounting
        // whether to wait for a matching `SitemapPublished` — and because
        // deciding is itself the (one-shot) dedup side effect, so it must
        // happen at most once per page, and only for a page that is
        // reported `PageCrawled` (past the failures above). The discovery
        // itself starts with that event, not before: a page that must be
        // redelivered first would run it twice.
        let discovery = self.claim_sitemap_discovery(msg, &page_final_url);

        let target_urls: Vec<String> = discovered_urls.iter().map(|u| u.url.clone()).collect();
        if let Some(ref graph) = self.link_graph {
            let target_refs: Vec<&str> = target_urls.iter().map(|s| s.as_str()).collect();
            graph.record_links(&url.url, target_refs);
            let processed = self.metrics.urls_processed.load(Ordering::Relaxed);
            if processed > 0 && processed.is_multiple_of(self.link_graph_interval) {
                graph.compute_scores_if_dirty();
                debug!(processed, "Recomputed link graph scores");
            }
        }

        // The page, its links, the PageRank input and the page history are
        // independent: published together, each send's delivery report is
        // awaited once for all of them instead of one after the other.
        let raw_page_sent = async {
            if raw_page_first {
                return Ok(());
            }
            self.send_raw_page(msg, &raw_page_msg).await
        };
        // Best effort: centralized PageRank input, not part of the page's
        // delivery guarantee.
        let pagerank_links_sent = async {
            if !self.publish_links || target_urls.is_empty() {
                return;
            }
            let links_msg = LinksMessage::new(&url.url, target_urls, &msg.job_id);
            if let Err(e) = self
                .producer
                .send(topic_names::LINKS, Some(&msg.job_id), &links_msg)
                .await
            {
                debug!(error = %e, "Failed to publish links to frontier");
            }
        };
        // Save the page history for future incremental crawls (Update
        // strategy only), with the page's in-scope links and final URL so a
        // later 304 can still follow them. Best effort. Saved before the
        // page is known to be indexed: the record is not used until it is.
        let history_saved = async {
            if !(msg.incremental && (etag.is_some() || last_modified.is_some())) {
                return;
            }
            let Some(ref history) = self.crawl_history else {
                return;
            };
            let record = PageRecord {
                etag,
                last_modified,
                crawled_at: chrono::Utc::now().timestamp_millis(),
                final_url: Some(page_final_url),
                link_scope: Some(self.link_scope_key(msg)),
                outlinks: Some(outlinks),
                job_id: Some(msg.job_id.clone()),
                page_message_id: Some(raw_page_msg.message_id.clone()),
                extraction: Some(extraction_key(msg)),
            };
            if let Err(e) = history.save(msg, &record).await {
                debug!(url = %url.url, error = %e, "Failed to save crawl history to Redis");
            }
        };
        let (raw_page_sent, links_sent, (), ()) = tokio::join!(
            raw_page_sent,
            self.publish_links(msg, discovered_urls),
            pagerank_links_sent,
            history_saved,
        );
        let links_sent = match raw_page_sent.and(links_sent) {
            Ok(links_sent) => links_sent,
            Err(e) => {
                self.release_sitemap_discovery(discovery);
                return Err(e);
            }
        };
        drop(raw_page_msg);

        // `PageCrawled` is the page's accounting event: published only once
        // the page and its links are durably sent, and counting the links
        // actually sent.
        let event = CrawlEvent::PageCrawled {
            job_id: msg.job_id.clone(),
            account_id: msg.account_id.clone(),
            url: url.url.clone(),
            status,
            content_length: page_size,
            duration_ms: elapsed.as_millis() as u64,
            timestamp: chrono::Utc::now().timestamp_millis(),
            links_published: links_sent.len() as u64,
            url_message_id: msg.message_id.clone(),
            js_rendered,
            sitemap_pending: discovery.is_some(),
        };
        self.publish_outcome_and_discover(msg, links_sent, &event, discovery)
            .await
    }

    async fn send_raw_page(
        &self,
        msg: &UrlMessage,
        raw_page_msg: &RawPageMessage,
    ) -> scrapix_core::Result<()> {
        self.producer
            .send(topic_names::PAGES_RAW, Some(&msg.job_id), raw_page_msg)
            .await?;
        Ok(())
    }

    /// Why `raw_page_msg` cannot be published, when its serialized size is
    /// over the producer's message size limit.
    fn too_large_to_publish(&self, raw_page_msg: &RawPageMessage) -> Option<String> {
        let limit = self.max_publish_bytes?;
        // JSON escaping grows a string at most six times (`\u00XX`): a body
        // this far under the limit fits without being measured.
        if raw_page_msg.html.len() < limit / 8 {
            return None;
        }
        let size = serialized_len(raw_page_msg)?;
        (size > limit).then(|| {
            format!("{PAGE_TOO_LARGE}: {size} bytes once encoded, the limit is {limit} bytes")
        })
    }

    /// Publish a page's accounting `event` (`PageCrawled`, `PageSkipped`),
    /// and `UrlsDiscovered` for the links `links_sent` that were just sent
    /// to the frontier, then record those links as published by this worker.
    ///
    /// The links are recorded last, once the event counting them is sent:
    /// if anything fails before, the redelivered page finds none of them
    /// recorded, sends them again and counts them again, so a link is never
    /// skipped without an accounting event that covers it.
    async fn publish_outcome(
        &self,
        msg: &UrlMessage,
        links_sent: Vec<u64>,
        event: &CrawlEvent,
    ) -> scrapix_core::Result<()> {
        let discovered = async {
            if links_sent.is_empty() {
                return Ok(());
            }
            let event = CrawlEvent::UrlsDiscovered {
                job_id: msg.job_id.clone(),
                source_url: msg.url.url.clone(),
                count: links_sent.len(),
                timestamp: chrono::Utc::now().timestamp_millis(),
            };
            self.publish_event(&msg.job_id, &event).await
        };
        let (discovered, outcome) =
            tokio::join!(discovered, self.publish_event(&msg.job_id, event));
        discovered?;
        outcome?;
        self.record_published_links(&msg.job_id, &links_sent);
        Ok(())
    }

    /// Extract links with the job's URL patterns and per-job `max_depth`.
    /// Links to documents the job parses (`features.pdf`,
    /// `features.documents`) are followed; a PDF's own hyperlinks are
    /// followed when the job sets `features.pdf.extract_links`.
    ///
    /// Also returns the links to store in the page history: the in-scope
    /// links (the job's domain, include/exclude and non-page filters),
    /// whatever the depth, at most [`MAX_STORED_LINKS`].
    ///
    /// Parsing a page into a DOM (or decoding a PDF) is CPU work: past
    /// [`EXTRACT_INLINE_MAX_BYTES`] it runs on the blocking pool, so a large
    /// page does not hold a runtime thread the other fetches need. The page
    /// is handed back unchanged.
    async fn extract_links(
        &self,
        msg: &UrlMessage,
        page: RawPage,
    ) -> (RawPage, Vec<CrawlUrl>, Vec<String>) {
        let depth = msg.url.depth;
        let pdf_links = msg.features.as_ref().is_some_and(|f| f.pdf_extract_links());
        let content_type = page.content_type.as_deref().unwrap_or_default();
        // A binary document: its body is base64, not HTML. Only PDFs carry
        // followable links, and only when the job asks for them.
        if scrapix_core::content_types::is_binary_document(content_type) && !pdf_links {
            return (page, Vec::new(), Vec::new());
        }
        let extractor = self.job_extractor(msg);
        if page.html.len() <= EXTRACT_INLINE_MAX_BYTES {
            let (discovered, stored) = extract_page_links(&extractor, &page, depth);
            return (page, discovered, stored);
        }
        let page = Arc::new(page);
        let shared = page.clone();
        let extracted =
            tokio::task::spawn_blocking(move || extract_page_links(&extractor, &shared, depth))
                .await;
        let (discovered, stored) = extracted.unwrap_or_else(|e| {
            warn!(url = %msg.url.url, error = %e, "Link extraction failed; the page's links are not followed");
            (Vec::new(), Vec::new())
        });
        // The task is done and dropped its handle: the page is ours again.
        let page = Arc::try_unwrap(page).unwrap_or_else(|shared| (*shared).clone());
        (page, discovered, stored)
    }

    /// The link extractor for `msg`'s job: its URL patterns, `max_depth`
    /// and document opt-ins.
    fn job_extractor(&self, msg: &UrlMessage) -> UrlExtractor {
        let (config, follow_pdf, follow_documents) = self.job_extractor_config(msg);
        UrlExtractor::new(config).follow_document_links(follow_pdf, follow_documents)
    }

    /// The extractor configuration of `msg`'s job, with its PDF and office
    /// document link opt-ins.
    fn job_extractor_config(&self, msg: &UrlMessage) -> (ExtractorConfig, bool, bool) {
        let effective_max_depth = msg.max_depth.unwrap_or(self.extractor.config().max_depth);
        let (follow_pdf, follow_documents) = msg.features.as_ref().map_or((false, false), |f| {
            (f.is_pdf_enabled(), f.is_documents_enabled())
        });
        let config = if let Some(ref patterns) = msg.url_patterns {
            // With an allowed_domains whitelist, use strict domain filtering.
            ExtractorConfig {
                patterns: Some(patterns.clone()),
                max_depth: effective_max_depth,
                follow_external: false,
                follow_subdomains: patterns.allowed_domains.is_empty(),
                extract_from_data_attrs: false,
                allowed_domains: patterns.allowed_domains.clone(),
            }
        } else {
            let mut config = self.extractor.config().clone();
            config.max_depth = effective_max_depth;
            config
        };
        (config, follow_pdf, follow_documents)
    }

    /// Stable key of the filters `msg`'s job applies to a page's links
    /// (allowed domains, include/exclude patterns, external/subdomain
    /// following, document link opt-ins, PDF link extraction), not of
    /// `max_depth` or other per-run settings. A page's stored links are only
    /// replayed on a 304 for a job with the same key: a job with other
    /// filters (a widened saved config) fetches the page in full instead.
    fn link_scope_key(&self, msg: &UrlMessage) -> String {
        let (config, follow_pdf, follow_documents) = self.job_extractor_config(msg);
        let sorted = |v: &[String]| {
            let mut v = v.to_vec();
            v.sort();
            v.dedup();
            v
        };
        let (include, exclude) = config
            .patterns
            .as_ref()
            .map(|p| (sorted(&p.include), sorted(&p.exclude)))
            .unwrap_or_default();
        let pdf_links = msg.features.as_ref().is_some_and(|f| f.pdf_extract_links());
        let canonical = format!(
            "links-v1|include={include:?}|exclude={exclude:?}|domains={:?}|external={}|subdomains={}|data_attrs={}|pdf={follow_pdf}|documents={follow_documents}|pdf_links={pdf_links}",
            sorted(&config.allowed_domains),
            config.follow_external,
            config.follow_subdomains,
            config.extract_from_data_attrs,
        );
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, canonical.as_bytes())
            .simple()
            .to_string()
    }

    /// 304 under incremental crawling: the page is unchanged and already
    /// indexed, but its links are followed again from the page history
    /// (filtered by this job's rules), so the crawl still reaches the pages
    /// below it. Also starts the domain's sitemap discovery, like a crawled
    /// page would.
    async fn on_not_modified(self: &Arc<Self>, msg: &UrlMessage) -> scrapix_core::Result<()> {
        self.metrics.record_not_modified();
        let record = match self.crawl_history {
            Some(ref history) => match history.get(msg).await {
                Ok(record) => record,
                Err(e) => {
                    warn!(url = %msg.url.url, error = %e, "Failed to read the stored links of a 304 page");
                    None
                }
            },
            None => None,
        };
        let page_url = record
            .as_ref()
            .and_then(|r| r.final_url.clone())
            .unwrap_or_else(|| msg.url.url.clone());
        let links = self.stored_links(msg, record);
        debug!(url = %msg.url.url, links = links.len(), "Page not modified (304), following its stored links");
        let discovery = self.claim_sitemap_discovery(msg, &page_url);
        let links_sent = match self.publish_links(msg, links).await {
            Ok(links_sent) => links_sent,
            Err(e) => {
                self.release_sitemap_discovery(discovery);
                return Err(e);
            }
        };
        let event = skipped_event(
            msg,
            NOT_MODIFIED,
            Skip {
                links_published: links_sent.len() as u64,
                not_modified: true,
                sitemap_pending: discovery.is_some(),
            },
        );
        self.publish_outcome_and_discover(msg, links_sent, &event, discovery)
            .await
    }

    /// The links to follow from a 304 page's history `record`, re-filtered by
    /// `msg`'s job. They are judged from the page's final URL (where the
    /// first fetch landed, possibly another host after a redirect), not from
    /// the requested URL.
    fn stored_links(&self, msg: &UrlMessage, record: Option<PageRecord>) -> Vec<CrawlUrl> {
        let Some(record) = record else {
            return Vec::new();
        };
        let page_url = record.final_url.unwrap_or_else(|| msg.url.url.clone());
        self.job_extractor(msg).extract_from_links(
            &page_url,
            record.outlinks.unwrap_or_default(),
            msg.url.depth,
        )
    }

    /// A fetched 2xx page: skipped when a redirect took it out of the
    /// crawl's scope, else crawled. The final URL of an in-scope redirect is
    /// marked seen in the frontier, so a direct link to it is not fetched a
    /// second time.
    async fn on_fetched(
        self: &Arc<Self>,
        msg: &UrlMessage,
        page: RawPage,
        elapsed: Duration,
    ) -> scrapix_core::Result<()> {
        let requested = normalize_entry_url(&msg.url.url);
        let target = normalize_entry_url(&page.final_url);
        if let Some(target) = target.filter(|t| Some(t) != requested.as_ref()) {
            if let Some(reason) = self.redirect_out_of_scope(msg, &target).await {
                self.metrics.record_skipped();
                info!(url = %msg.url.url, final_url = %page.final_url, reason, "Redirect target skipped");
                return self.on_skipped(msg, &reason, Skip::default()).await;
            }
            let seen = msg.seen_only_child(target);
            self.producer
                .send(
                    topic_names::URL_FRONTIER,
                    Some(&seen.partition_key()),
                    &seen,
                )
                .await?;
        }
        self.on_crawled(msg, page, elapsed).await
    }

    /// Why the redirect target `target` of `msg` must not be crawled, if it
    /// must not: robots.txt disallows it (unless the job ignores robots.txt),
    /// or, for a discovered URL (not a start URL, which may legitimately
    /// redirect anywhere), it is outside the job's allowed domains or
    /// include/exclude patterns. `http`/`https` and a leading `www.` count
    /// as the same site there: a `https://example.com/docs/*` include keeps
    /// a redirect to `https://www.example.com/docs/a`.
    async fn redirect_out_of_scope(&self, msg: &UrlMessage, target: &str) -> Option<String> {
        let respects_robots = !matches!(msg.job, Some(ref j) if !j.respect_robots_txt);
        if respects_robots {
            match self.fetcher.is_allowed(target).await {
                Ok(false) => {
                    return Some(format!(
                        "Redirect target disallowed by robots.txt: {target}"
                    ));
                }
                Ok(true) => {}
                Err(e) => {
                    debug!(target, error = %e, "robots.txt check of a redirect target failed")
                }
            }
        }
        let discovered = msg.url.parent_url.is_some();
        match msg.url_patterns {
            Some(ref patterns)
                if discovered && !url_allowed_any_scheme_or_www(patterns, target) =>
            {
                Some(format!(
                    "Redirect target outside the crawl's scope: {target}"
                ))
            }
            _ => None,
        }
    }

    /// Publish `PageSkipped` for `msg`.
    async fn on_skipped(
        &self,
        msg: &UrlMessage,
        reason: &str,
        skip: Skip,
    ) -> scrapix_core::Result<()> {
        let event = skipped_event(msg, reason, skip);
        self.publish_event(&msg.job_id, &event).await
    }

    /// Publish `links` to the frontier as children of `msg` (with the link
    /// graph's priority boost), all at once, and wait for every send.
    /// Links this worker already published for the job are skipped (see
    /// [`PublishedLinks`](crate::publish::PublishedLinks)).
    ///
    /// Returns the keys of the links sent, for [`Self::publish_outcome`] to
    /// count and record. Any failed send is an error: the message is then
    /// not acked and the page redelivered.
    async fn publish_links(
        &self,
        msg: &UrlMessage,
        mut links: Vec<CrawlUrl>,
    ) -> scrapix_core::Result<Vec<u64>> {
        if links.is_empty() {
            return Ok(Vec::new());
        }
        if crate::products::product_job(msg) {
            for link in &mut links {
                link.priority = link
                    .priority
                    .saturating_add(crate::products::boost(&link.url));
            }
            links.sort_by_key(|link| std::cmp::Reverse(link.priority));
        }
        let keys: Vec<u64> = links
            .iter()
            .map(|link| self.published_links.key(&link.url))
            .collect();
        let published = self.published_links.published(&msg.job_id, &keys);
        let (keys, links): (Vec<u64>, Vec<CrawlUrl>) = keys
            .into_iter()
            .zip(links)
            .zip(published)
            .filter(|(_, published)| !published)
            .map(|(link, _)| link)
            .unzip();

        let messages = links.into_iter().map(|mut discovered| {
            if let Some(ref graph) = self.link_graph {
                discovered.priority += graph.get_priority_boost(&discovered.url);
            }
            let child = msg.child(discovered);
            (child.partition_key(), child)
        });
        let results = send_concurrently(
            &self.producer,
            topic_names::URL_FRONTIER,
            messages,
            SEND_CONCURRENCY,
        )
        .await;
        for result in results {
            result?;
        }
        Ok(keys)
    }

    /// Claim `(job, host)`'s one-time sitemap discovery for a page served
    /// at `page_url`, on that page's scheme, host and port. `Some` when this
    /// message owns it (the `sitemap_pending` its event must carry): it is
    /// then started by [`Self::publish_outcome_and_discover`], or released.
    ///
    /// Once started, `discover_sitemaps` publishes a `SitemapPublished` for
    /// `msg.message_id` on every path (disabled parser, no sitemaps, fetch
    /// error, worker stop), so accounting never waits forever for it.
    fn claim_sitemap_discovery(
        &self,
        msg: &UrlMessage,
        page_url: &str,
    ) -> Option<PendingDiscovery> {
        let parsed = url::Url::parse(page_url).ok()?;
        let domain = parsed.host_str()?.to_string();
        self.sitemap_discovery_should_run(&msg.job_id, &domain, msg)
            .then(|| PendingDiscovery {
                origin: parsed.origin().ascii_serialization(),
                domain,
                parent: msg.clone(),
            })
    }

    /// Give back a claim whose page could not be published: the page is
    /// redelivered, or another one of the host claims it.
    fn release_sitemap_discovery(&self, discovery: Option<PendingDiscovery>) {
        if let Some(PendingDiscovery { domain, parent, .. }) = discovery {
            self.sitemap_seen.forget(&parent.job_id, &domain);
        }
    }

    /// [`Self::publish_outcome`], then start the page's sitemap discovery
    /// (apart from the page, see [`crate::sitemaps`]). Also after an error:
    /// the event may be out, and the job then waits for the discovery.
    async fn publish_outcome_and_discover(
        self: &Arc<Self>,
        msg: &UrlMessage,
        links_sent: Vec<u64>,
        event: &CrawlEvent,
        discovery: Option<PendingDiscovery>,
    ) -> scrapix_core::Result<()> {
        let published = self.publish_outcome(msg, links_sent, event).await;
        if let Some(discovery) = discovery {
            self.start_discovery(discovery);
        }
        published
    }

    /// Transient failure: re-queue with `retry_count + 1` and a
    /// `not_before_ms` backoff, then publish `PageRetried`.
    async fn on_retry(
        &self,
        msg: &UrlMessage,
        reason: &str,
        delay: Duration,
        rate_limited: bool,
    ) -> scrapix_core::Result<()> {
        self.metrics.record_retry();
        // Known gap (deferred): if a later publish for this message fails, the
        // redelivered message re-queues the retry again (duplicate re-queue).
        let mut url = msg.url.clone();
        url.retry_count += 1;
        let timestamp = chrono::Utc::now().timestamp_millis();
        url.not_before_ms = Some(timestamp + delay.as_millis() as i64);
        let retry_count = url.retry_count;
        let retry = msg.child(url);

        info!(
            url = %msg.url.url,
            job_id = %msg.job_id,
            retry_count,
            delay_secs = delay.as_secs(),
            reason,
            "Re-queueing URL for retry"
        );

        self.producer
            .send(
                topic_names::URL_FRONTIER,
                Some(&retry.partition_key()),
                &retry,
            )
            .await?;

        let event = CrawlEvent::PageRetried {
            job_id: msg.job_id.clone(),
            url: msg.url.url.clone(),
            url_message_id: msg.message_id.clone(),
            retry_count,
            error: reason.to_string(),
            timestamp: chrono::Utc::now().timestamp_millis(),
        };
        self.publish_event(&msg.job_id, &event).await?;
        if rate_limited {
            // The retry above was already committed. Losing its diagnostic
            // must never requeue the page a second time.
            let event = CrawlEvent::RateLimited {
                job_id: msg.job_id.clone(),
                domain: scrapix_frontier::extract_domain(&msg.url.url),
                wait_ms: delay.as_millis() as u64,
                timestamp,
            };
            if let Err(e) = self.publish_event(&msg.job_id, &event).await {
                warn!(job_id = %msg.job_id, error = %e, "Failed to publish rate limit diagnostic");
            }
        }
        Ok(())
    }

    /// Terminal failure: dead-letter it when the retry budget was exhausted,
    /// then publish `PageFailed` (carrying the status, if any).
    async fn on_failed(
        &self,
        msg: &UrlMessage,
        reason: &str,
        status: Option<u16>,
        retries_exhausted: bool,
    ) -> scrapix_core::Result<()> {
        self.metrics.record_failure();
        warn!(
            url = %msg.url.url,
            job_id = %msg.job_id,
            status,
            retry_count = msg.url.retry_count,
            reason,
            "URL failed"
        );

        // Known gap (deferred): if the PageFailed publish below fails, the
        // redelivered message publishes this DLQ entry again (duplicate).
        if retries_exhausted {
            let mut dlq = DlqMessage::new(
                serde_json::to_string(msg)?,
                topic_names::URL_PROCESSING,
                reason,
            )
            .with_job_id(&msg.job_id);
            dlq.retry_count = msg.url.retry_count;
            self.producer
                .send(topic_names::DLQ_URLS, Some(&msg.job_id), &dlq)
                .await?;
        }

        let event = CrawlEvent::PageFailed {
            job_id: msg.job_id.clone(),
            account_id: msg.account_id.clone(),
            url: msg.url.url.clone(),
            error: reason.to_string(),
            retry_count: msg.url.retry_count,
            timestamp: chrono::Utc::now().timestamp_millis(),
            status,
            url_message_id: msg.message_id.clone(),
        };
        self.publish_event(&msg.job_id, &event).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sitemaps::Timing;
    use crate::Args;
    use clap::Parser;
    use scrapix_core::JobSpec;
    use scrapix_queue::{AnyConsumer, AnyProducer, ChannelBus, FetchFeedback};
    use serde::de::DeserializeOwned;
    use std::sync::atomic::AtomicBool;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const MAX_RETRIES: u32 = 2;

    async fn worker(bus: &ChannelBus) -> Arc<CrawlerWorker> {
        worker_with_robots(bus, false).await
    }

    async fn worker_with_robots(bus: &ChannelBus, respect_robots: bool) -> Arc<CrawlerWorker> {
        let mut args = Args::parse_from(["scrapix-worker-crawler"]);
        args.allow_private_ips = true; // wiremock listens on 127.0.0.1
        args.respect_robots = respect_robots;
        args.sitemap_discovery = false;
        args.redis_url = None;
        args.browser_render = false;
        args.max_retries = MAX_RETRIES;
        Arc::new(
            CrawlerWorker::build(
                &args,
                "test".into(),
                AnyConsumer::from(bus.consumer()),
                AnyProducer::from(bus.producer()),
            )
            .await
            .unwrap(),
        )
    }

    /// A worker with an in-memory page history (incremental crawling).
    async fn worker_with_history(bus: &ChannelBus) -> Arc<CrawlerWorker> {
        let mut args = Args::parse_from(["scrapix-worker-crawler"]);
        args.allow_private_ips = true; // wiremock listens on 127.0.0.1
        args.respect_robots = false;
        args.sitemap_discovery = false;
        args.redis_url = None;
        args.browser_render = false;
        args.max_retries = MAX_RETRIES;
        let mut w = CrawlerWorker::build(
            &args,
            "test".into(),
            AnyConsumer::from(bus.consumer()),
            AnyProducer::from(bus.producer()),
        )
        .await
        .unwrap();
        w.crawl_history = Some(Arc::new(crate::page_history::PageHistory::memory()));
        Arc::new(w)
    }

    /// A Meilisearch that answers a lookup of documents by id with one
    /// document, written by `job` (`None`: no such document).
    async fn index_holding(job: Option<&str>) -> MockServer {
        let ms = MockServer::start().await;
        let results: Vec<_> = job
            .iter()
            .map(|job| serde_json::json!({"_crawl_job_id": job}))
            .collect();
        Mock::given(method("POST"))
            .and(path("/indexes/idx/documents/fetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": results, "offset": 0, "limit": 1, "total": results.len()})))
            .mount(&ms)
            .await;
        ms
    }

    /// What the content worker does once Meilisearch accepted the document
    /// of the page fetched for `msg`.
    async fn accept_page(w: &CrawlerWorker, msg: &UrlMessage) {
        let history = w.crawl_history.as_ref().unwrap();
        let record = history.get(msg).await.unwrap().unwrap();
        let page = scrapix_storage::AcceptedPage {
            page_message_id: record.page_message_id.unwrap(),
            document_ids: vec!["doc-1".into()],
        };
        let key = crate::page_history::PageHistory::page_key(msg);
        history.accepted().save(&key, &page).await.unwrap();
    }

    /// `target` crawled by `job` for `tenant` into `ms`.
    fn incremental(target: &str, job: &str, tenant: &str, ms: &MockServer) -> UrlMessage {
        let mut msg = UrlMessage::new(CrawlUrl::seed(target), job, "idx")
            .account(tenant)
            .with_meilisearch(Some(ms.uri()), None);
        msg.incremental = true;
        msg
    }

    /// A site whose `/` has an `ETag` and answers 304 to it.
    async fn site_with_etag() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header("if-none-match", "\"v1\""))
            .respond_with(ResponseTemplate::new(304))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"v1\"")
                    .set_body_raw("<p>hello</p>", "text/html"),
            )
            .with_priority(2)
            .mount(&server)
            .await;
        server
    }

    /// Crawl `msg` and return how many raw pages it sent to the content
    /// worker: 1 for a full fetch, 0 when the page was answered from the
    /// history.
    async fn pages_sent(w: &Arc<CrawlerWorker>, pages: &AnyConsumer, msg: &UrlMessage) -> usize {
        let (ack, acked) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));
        drain::<RawPageMessage>(pages).await.len()
    }

    /// Two tenants crawling one URL into indexes of the same name do not
    /// share history, whatever Meilisearch they index into.
    #[tokio::test]
    async fn page_history_is_not_shared_between_tenants() {
        let server = site_with_etag().await;
        let target = url(&server, "/");
        let ms = index_holding(Some("job-1")).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_history(&bus).await;

        let first = incremental(&target, "job-1", "tenant-a", &ms);
        assert_eq!(pages_sent(&w, &t.pages, &first).await, 1);
        accept_page(&w, &first).await;

        let other = incremental(&target, "job-2", "tenant-b", &ms);
        assert_eq!(pages_sent(&w, &t.pages, &other).await, 1);
        let requests = server.received_requests().await.unwrap();
        assert!(!requests
            .last()
            .unwrap()
            .headers
            .contains_key("if-none-match"));

        // The tenant that has the page still gets its 304.
        let own = incremental(&target, "job-3", "tenant-a", &ms);
        assert_eq!(pages_sent(&w, &t.pages, &own).await, 0);
    }

    /// The record is saved while the page is being published, before anyone
    /// knows it will be indexed: until its documents are accepted, and for a
    /// redelivery within the job, the page is fetched in full.
    #[tokio::test]
    async fn a_page_never_accepted_is_fetched_in_full() {
        let server = site_with_etag().await;
        let target = url(&server, "/");
        let ms = index_holding(Some("job-1")).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_history(&bus).await;

        let first = incremental(&target, "job-1", "a", &ms);
        assert_eq!(pages_sent(&w, &t.pages, &first).await, 1);
        let again = incremental(&target, "job-2", "a", &ms);
        assert_eq!(pages_sent(&w, &t.pages, &again).await, 1);

        // An acceptance of an older fetch says nothing about the last one.
        accept_page(&w, &again).await;
        let third = incremental(&target, "job-2", "a", &ms);
        assert_eq!(pages_sent(&w, &t.pages, &third).await, 1, "same job");
        let fourth = incremental(&target, "job-4", "a", &ms);
        assert_eq!(pages_sent(&w, &t.pages, &fourth).await, 1, "older fetch");
    }

    /// An index that was deleted, recreated or emptied since no longer holds
    /// the page's document: the page is fetched in full.
    #[tokio::test]
    async fn a_page_missing_from_its_index_is_fetched_in_full() {
        let server = site_with_etag().await;
        let target = url(&server, "/");
        let emptied = index_holding(None).await;
        // Another job's document under the same id.
        let replaced = index_holding(Some("job-9")).await;
        let deleted = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "message": "Index `idx` not found.", "code": "index_not_found",
                "type": "invalid_request", "link": "https://docs.meilisearch.com"})))
            .mount(&deleted)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_history(&bus).await;
        for ms in [&emptied, &replaced, &deleted] {
            let first = incremental(&target, "job-1", "a", ms);
            assert_eq!(pages_sent(&w, &t.pages, &first).await, 1);
            accept_page(&w, &first).await;
            let again = incremental(&target, "job-2", "a", ms);
            assert_eq!(pages_sent(&w, &t.pages, &again).await, 1);
            assert_eq!(ms.received_requests().await.unwrap().len(), 1, "asked");
        }
    }

    /// A job that extracts something else from the pages gets them in full.
    #[tokio::test]
    async fn changed_extraction_settings_fetch_in_full() {
        let server = site_with_etag().await;
        let target = url(&server, "/");
        let ms = index_holding(Some("job-1")).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_history(&bus).await;

        let first = incremental(&target, "job-1", "a", &ms);
        assert_eq!(pages_sent(&w, &t.pages, &first).await, 1);
        accept_page(&w, &first).await;
        // Unchanged settings: answered from the history.
        let same = incremental(&target, "job-2", "a", &ms);
        assert_eq!(pages_sent(&w, &t.pages, &same).await, 0);

        let mut other = incremental(&target, "job-3", "a", &ms);
        other.features = Some(scrapix_core::FeaturesConfig {
            markdown: Some(scrapix_core::FeatureToggle {
                enabled: true,
                include_pages: vec![],
                exclude_pages: vec![],
            }),
            ..Default::default()
        });
        assert_eq!(pages_sent(&w, &t.pages, &other).await, 1);
    }

    async fn worker_with_sitemaps(bus: &ChannelBus) -> Arc<CrawlerWorker> {
        let mut args = Args::parse_from(["scrapix-worker-crawler"]);
        args.allow_private_ips = true; // wiremock listens on 127.0.0.1
        args.sitemap_discovery = true;
        args.redis_url = None;
        args.browser_render = false;
        args.max_retries = MAX_RETRIES;
        Arc::new(
            CrawlerWorker::build(
                &args,
                "test".into(),
                AnyConsumer::from(bus.consumer()),
                AnyProducer::from(bus.producer()),
            )
            .await
            .unwrap(),
        )
    }

    fn reader(bus: &ChannelBus, topic: &str) -> AnyConsumer {
        let c = AnyConsumer::from(bus.consumer());
        c.subscribe(&[topic]).unwrap();
        c
    }

    async fn drain<T: DeserializeOwned + Send>(c: &AnyConsumer) -> Vec<T> {
        let mut out = Vec::new();
        while let Some(m) = c.poll_one::<T>(Duration::from_millis(50)).await.unwrap() {
            out.push(m);
        }
        out
    }

    /// Poll `c` until an item matching `pred` is seen, or `overall` elapses,
    /// returning every item observed along the way (matched or not) for use
    /// in assertion failure messages. Needed for events published from a
    /// task the handler spawns and detaches (e.g. background sitemap
    /// discovery, R-18): `handle_message` can return, and this function's
    /// caller can start draining, before that task's publish lands.
    async fn wait_for_event<T, F>(c: &AnyConsumer, overall: Duration, mut pred: F) -> Vec<T>
    where
        T: DeserializeOwned + Send,
        F: FnMut(&T) -> bool,
    {
        let deadline = Instant::now() + overall;
        let mut seen = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return seen;
            }
            match c
                .poll_one::<T>(remaining.min(Duration::from_millis(100)))
                .await
                .unwrap()
            {
                Some(item) => {
                    let matched = pred(&item);
                    seen.push(item);
                    if matched {
                        return seen;
                    }
                }
                None if Instant::now() >= deadline => return seen,
                None => {}
            }
        }
    }

    fn tracked_ack() -> (Ack, Arc<AtomicBool>) {
        let acked = Arc::new(AtomicBool::new(false));
        let flag = acked.clone();
        (
            Ack::from_fn(move || flag.store(true, Ordering::SeqCst)),
            acked,
        )
    }

    fn url(server: &MockServer, p: &str) -> String {
        format!("{}{}", server.uri().replace("127.0.0.1", "localhost"), p)
    }

    fn message(target: String, job: Option<JobSpec>) -> UrlMessage {
        UrlMessage::new(CrawlUrl::seed(target), "job-1", "idx")
            .account("acct")
            .with_job(job)
    }

    struct Topics {
        pages: AnyConsumer,
        frontier: AnyConsumer,
        events: AnyConsumer,
        dlq: AnyConsumer,
    }

    fn topics(bus: &ChannelBus) -> Topics {
        Topics {
            pages: reader(bus, topic_names::PAGES_RAW),
            frontier: reader(bus, topic_names::URL_FRONTIER),
            events: reader(bus, topic_names::EVENTS),
            dlq: reader(bus, topic_names::DLQ_URLS),
        }
    }

    /// An unchanged page (304 to the conditional request built from the
    /// page history) is not downloaded again, but its stored links are
    /// followed, so an incremental re-crawl still reaches the pages below
    /// it; its `PageSkipped` counts those links and marks it unchanged.
    #[tokio::test]
    async fn not_modified_page_still_follows_its_stored_links() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .and(header("if-none-match", "\"v1\""))
            .respond_with(ResponseTemplate::new(304))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"v1\"")
                    .set_body_raw(
                        r#"<a href="/next/">n</a><a href="https://elsewhere.test/x">x</a>"#,
                        "text/html",
                    ),
            )
            .with_priority(2)
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_history(&bus).await;
        let ms = index_holding(Some("job-1")).await;
        let first = message(url(&server, "/"), None).with_meilisearch(Some(ms.uri()), None);

        // First crawl: full fetch, stores the validator, the final URL and
        // the in-scope links only (the external link is not stored).
        let (ack, _) = tracked_ack();
        w.handle_message(first.clone(), ack).await;
        assert_eq!(drain::<RawPageMessage>(&t.pages).await.len(), 1);
        let record = w
            .crawl_history
            .as_ref()
            .unwrap()
            .get(&first)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.outlinks, Some(vec![url(&server, "/next")]));
        assert_eq!(record.final_url, Some(url(&server, "/")));
        drain::<UrlMessage>(&t.frontier).await;
        drain::<CrawlEvent>(&t.events).await;

        // Re-crawl once the page is indexed (another job: within one job
        // this worker publishes a link once): 304, no page, but the link is
        // followed again.
        accept_page(&w, &first).await;
        let mut msg = first.clone();
        msg.job_id = "job-2".into();
        let (ack, acked) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        let children: Vec<UrlMessage> = drain(&t.frontier).await;
        let urls: Vec<_> = children.iter().map(|c| c.url.url.clone()).collect();
        assert_eq!(urls, vec![url(&server, "/next")]);
        assert_eq!(children[0].url.depth, 1);
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::PageSkipped { not_modified: true, links_published: 1, url_message_id, .. }
                    if *url_message_id == msg.message_id
            )),
            "{events:?}"
        );
    }

    /// A 304 page's stored links are judged from the page's final URL: a
    /// first fetch that redirected to another host stored that host's
    /// links, and they are followed (not rejected as external).
    #[tokio::test]
    async fn stored_links_are_judged_from_the_final_url() {
        let bus = ChannelBus::new();
        let w = worker(&bus).await;
        let msg = message("https://a.test/".into(), None);
        let record = PageRecord {
            etag: Some("\"e\"".into()),
            final_url: Some("https://b.test/".into()),
            outlinks: Some(vec!["https://b.test/x".into()]),
            ..Default::default()
        };
        let links: Vec<_> = w
            .stored_links(&msg, Some(record.clone()))
            .into_iter()
            .map(|u| u.url)
            .collect();
        assert_eq!(links, vec!["https://b.test/x"]);
        // Without a final URL (older record) the requested URL is used.
        let old = PageRecord {
            final_url: None,
            ..record
        };
        assert!(w.stored_links(&msg, Some(old)).is_empty());
        assert!(w.stored_links(&msg, None).is_empty());
    }

    /// Conditional headers are sent only for a record stored under the
    /// same link filters: a widened config fetches the page in full (so its
    /// new links are found and the record rewritten); a record without a
    /// scope key (older) counts as a mismatch.
    #[tokio::test]
    async fn conditional_request_only_for_the_same_link_scope() {
        let bus = ChannelBus::new();
        let w = worker_with_history(&bus).await;
        let ms = index_holding(Some("job-0")).await;
        let target = "https://a.test/docs".to_string();
        let scoped = |include: &str| {
            UrlMessage::with_patterns(
                CrawlUrl::seed(target.clone()),
                "job-1",
                "idx",
                scrapix_core::UrlPatterns {
                    include: vec![include.into()],
                    allowed_domains: vec!["a.test".into()],
                    ..Default::default()
                },
            )
            .with_meilisearch(Some(ms.uri()), None)
        };
        let narrow = scoped("https://a.test/docs/*");
        let wide = scoped("https://a.test/*");
        let history = w.crawl_history.as_ref().unwrap();
        let mut record = PageRecord {
            etag: Some("\"v1\"".into()),
            outlinks: Some(vec![]),
            job_id: Some("job-0".into()),
            page_message_id: Some("page-0".into()),
            extraction: Some(extraction_key(&narrow)),
            ..Default::default()
        };
        // No scope key: a mismatch.
        history.save(&narrow, &record).await.unwrap();
        accept_page(&w, &narrow).await;
        assert!(!w.conditional_headers(&narrow).await.has_headers());

        record.link_scope = Some(w.link_scope_key(&narrow));
        history.save(&narrow, &record).await.unwrap();
        assert!(w.conditional_headers(&narrow).await.has_headers());
        // Same filters, another max_depth: still the same scope.
        let deeper = scoped("https://a.test/docs/*").with_limits(Some(9), None);
        assert!(w.conditional_headers(&deeper).await.has_headers());
        // Widened include patterns: full fetch.
        assert!(!w.conditional_headers(&wide).await.has_headers());
    }

    /// A redirect target is matched against the user's include/exclude
    /// patterns with `http`/`https` and `www.` treated as the same site.
    #[tokio::test]
    async fn redirect_scope_check_ignores_scheme_and_www() {
        let bus = ChannelBus::new();
        let w = worker(&bus).await;
        let patterns = scrapix_core::UrlPatterns {
            include: vec!["https://example.com/docs/*".into()],
            ..Default::default()
        };
        let msg = UrlMessage::with_patterns(
            CrawlUrl::new("https://example.com/docs/old", 1)
                .with_parent("https://example.com/docs"),
            "job-1",
            "idx",
            patterns,
        );
        assert_eq!(
            w.redirect_out_of_scope(&msg, "https://www.example.com/docs/a")
                .await,
            None
        );
        assert!(w
            .redirect_out_of_scope(&msg, "https://www.example.com/blog/a")
            .await
            .is_some());
    }

    fn scoped_message(server: &MockServer, target: &str) -> UrlMessage {
        let patterns = scrapix_core::UrlPatterns {
            include: vec![format!("{}/*", url(server, "/docs"))],
            ..Default::default()
        };
        UrlMessage::with_patterns(
            CrawlUrl::new(url(server, target), 1).with_parent(url(server, "/docs")),
            "job-1",
            "idx",
            patterns,
        )
    }

    /// A discovered URL that redirects out of the job's include patterns is
    /// skipped, not indexed; one that redirects inside them is crawled and
    /// its final URL marked seen in the frontier (so a direct link to it is
    /// not fetched again).
    #[tokio::test]
    async fn redirect_targets_are_scope_checked_and_marked_seen() {
        let server = MockServer::start().await;
        for (from, to) in [("/docs/old", "/blog/new"), ("/docs/a", "/docs/b/")] {
            Mock::given(method("GET"))
                .and(path(from))
                .respond_with(ResponseTemplate::new(301).insert_header("location", to))
                .mount(&server)
                .await;
        }
        for p in ["/blog/new", "/docs/b/"] {
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_raw("<p>x</p>", "text/html"))
                .mount(&server)
                .await;
        }
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;

        let out = scoped_message(&server, "/docs/old");
        let (ack, acked) = tracked_ack();
        w.handle_message(out.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::PageSkipped { reason, url_message_id, .. }
                    if *url_message_id == out.message_id && reason.contains("outside the crawl's scope")
            )),
            "{events:?}"
        );
        assert!(!events.iter().any(|e| matches!(
            e,
            CrawlEvent::PageCrawled { .. } | CrawlEvent::PageFailed { .. }
        )));

        let inside = scoped_message(&server, "/docs/a");
        let (ack, _) = tracked_ack();
        w.handle_message(inside, ack).await;
        assert_eq!(drain::<RawPageMessage>(&t.pages).await.len(), 1);
        let frontier: Vec<UrlMessage> = drain(&t.frontier).await;
        assert!(
            frontier
                .iter()
                .any(|m| m.seen_only && m.url.url == url(&server, "/docs/b")),
            "{frontier:?}"
        );
    }

    /// robots.txt disallows and unsupported content types are skipped with
    /// their reason, not reported as failed pages.
    #[tokio::test]
    async fn robots_disallowed_and_unsupported_content_are_skipped() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/robots.txt"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("User-agent: *\nDisallow: /private\n", "text/plain"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/llms.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("# llms", "text/plain"))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_robots(&bus, true).await;

        for (target, expected) in [
            ("/private/x", crate::outcome::ROBOTS_DISALLOWED),
            ("/llms.txt", "Unsupported content type: text/plain"),
        ] {
            let msg = message(url(&server, target), None);
            let (ack, acked) = tracked_ack();
            w.handle_message(msg.clone(), ack).await;
            assert!(acked.load(Ordering::SeqCst));
            let events: Vec<CrawlEvent> = drain(&t.events).await;
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    CrawlEvent::PageSkipped { reason, url_message_id, .. }
                        if *url_message_id == msg.message_id && reason.starts_with(expected)
                )),
                "{target}: {events:?}"
            );
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, CrawlEvent::PageFailed { .. })),
                "{target}: {events:?}"
            );
        }
        assert!(drain::<DlqMessage>(&t.dlq).await.is_empty());
    }

    #[tokio::test]
    async fn product_crawl_prefers_detail_pages_from_both_links_and_sitemaps() {
        let server = MockServer::start().await;
        let base = url(&server, "");
        Mock::given(method("GET"))
            .and(path("/robots.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("User-agent: *\nSitemap: {base}/sitemap.xml\n"),
                "text/plain",
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET")).and(path("/sitemap.xml"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!(r#"<?xml version="1.0"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
                    <url><loc>{base}/about</loc><priority>1.0</priority></url>
                    <url><loc>{base}/en-fr/products/jacket</loc><priority>0.1</priority></url>
                </urlset>"#), "application/xml"))
            .mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/en-fr"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"<a href="/pages/news">News</a><a href="/en-fr/collections/ski">Ski</a>
                <a href="/en-fr/products/hat">Hat</a>"#,
                "text/html",
            ))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_sitemaps(&bus).await;
        let mut msg = message(url(&server, "/en-fr"), None);
        msg.features = Some(
            serde_json::from_str(
                r#"{"schema":{"enabled":true,"only_types":["Product","ProductGroup"]}}"#,
            )
            .unwrap(),
        );
        let (ack, _) = tracked_ack();
        w.handle_message(msg, ack).await;
        wait_for_event(&t.events, Duration::from_secs(10), |e| {
            matches!(e, CrawlEvent::SitemapPublished { .. })
        })
        .await;
        let frontier: Vec<UrlMessage> = drain(&t.frontier).await;
        let priority = |path: &str| {
            frontier
                .iter()
                .find(|m| m.url.url.ends_with(path))
                .unwrap()
                .url
                .priority
        };
        assert_eq!(frontier.len(), 5);
        assert!(priority("/hat") > priority("/ski"));
        assert!(priority("/jacket") > priority("/ski"));
        assert!(priority("/ski") > priority("/about"));
        assert_eq!(priority("/news"), 0);
    }

    /// Sitemap discovery uses the crawled page's scheme and port, and its
    /// entries are normalized like links (`/post/` -> `/post`).
    #[tokio::test]
    async fn sitemap_discovery_keeps_the_origin_and_normalizes_entries() {
        let server = MockServer::start().await;
        let base = url(&server, "");
        Mock::given(method("GET"))
            .and(path("/robots.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("User-agent: *\nSitemap: {base}/sitemap.xml\n"),
                "text/plain",
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/sitemap.xml"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!(
                    r#"<?xml version="1.0"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"><url><loc>{base}/post/</loc></url></urlset>"#
                ),
                "application/xml",
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<p>home</p>", "text/html"))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_sitemaps(&bus).await;
        let msg = message(url(&server, "/"), None);
        let (ack, _) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;

        let events: Vec<CrawlEvent> = wait_for_event(&t.events, Duration::from_secs(10), |e| {
            matches!(e, CrawlEvent::SitemapPublished { url_message_id, .. } if *url_message_id == msg.message_id)
        })
        .await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, CrawlEvent::SitemapPublished { count: 1, .. })),
            "{events:?}"
        );
        let frontier: Vec<UrlMessage> = drain(&t.frontier).await;
        let urls: Vec<_> = frontier.iter().map(|m| m.url.url.clone()).collect();
        assert_eq!(urls, vec![format!("{base}/post")]);
    }

    #[tokio::test]
    async fn success_publishes_page_links_and_event_then_acks() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"<html><body><a href="/next">next</a></body></html>"#,
                "text/html",
            ))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        let job = JobSpec {
            user_agents: vec!["UA".into()],
            ..Default::default()
        };
        let msg = message(url(&server, "/"), Some(job.clone()));
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;

        assert!(acked.load(Ordering::SeqCst));
        let pages: Vec<RawPageMessage> = drain(&t.pages).await;
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].status, 200);
        assert_eq!(pages[0].url_message_id, msg.message_id);
        assert_eq!(pages[0].job.as_ref(), Some(&job));

        let children: Vec<UrlMessage> = drain(&t.frontier).await;
        assert_eq!(children.len(), 1);
        assert!(children[0].url.url.ends_with("/next"));
        assert_eq!(children[0].job.as_ref(), Some(&job));
        assert_eq!(children[0].account_id.as_deref(), Some("acct"));
        assert_ne!(children[0].message_id, msg.message_id);

        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert!(events.iter().any(|e| matches!(
            e,
            CrawlEvent::PageCrawled { links_published: 1, js_rendered: false, url_message_id, status: 200, .. }
                if *url_message_id == msg.message_id
        )));
        assert!(drain::<DlqMessage>(&t.dlq).await.is_empty());
    }

    /// A worker whose producer refuses messages over `limit` bytes.
    async fn worker_with_message_limit(bus: &ChannelBus, limit: usize) -> Arc<CrawlerWorker> {
        let mut args = Args::parse_from(["scrapix-worker-crawler"]);
        args.allow_private_ips = true; // wiremock listens on 127.0.0.1
        args.respect_robots = false;
        args.sitemap_discovery = true;
        args.redis_url = None;
        args.browser_render = false;
        args.max_retries = MAX_RETRIES;
        let mut w = CrawlerWorker::build(
            &args,
            "test".into(),
            AnyConsumer::from(bus.consumer()),
            AnyProducer::from(bus.producer()),
        )
        .await
        .unwrap();
        w.max_publish_bytes = Some(limit);
        Arc::new(w)
    }

    fn html_page(server: &MockServer, links: &[&str], padding: usize) -> String {
        let anchors: String = links
            .iter()
            .map(|l| format!(r#"<a href="{}">l</a>"#, url(server, l)))
            .collect();
        format!(
            "<html><body>{anchors}<p>{}</p></body></html>",
            "x".repeat(padding)
        )
    }

    async fn mount_html(server: &MockServer, at: &str, body: String) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/html"))
            .mount(server)
            .await;
    }

    fn links_published_of(events: &[CrawlEvent], msg: &UrlMessage) -> Option<u64> {
        events.iter().find_map(|e| match e {
            CrawlEvent::PageCrawled {
                links_published,
                url_message_id,
                ..
            } if *url_message_id == msg.message_id => Some(*links_published),
            _ => None,
        })
    }

    /// A link every page repeats (navigation) is published to the frontier
    /// once per job by a worker; `links_published` and `UrlsDiscovered`
    /// count the links actually sent. Another job publishes it again.
    #[tokio::test]
    async fn a_link_repeated_across_pages_is_published_once_per_job() {
        let server = MockServer::start().await;
        mount_html(&server, "/a", html_page(&server, &["/nav", "/only-a"], 0)).await;
        mount_html(&server, "/b", html_page(&server, &["/nav", "/only-b"], 0)).await;
        mount_html(&server, "/c", html_page(&server, &["/nav"], 0)).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;

        let sent = |children: Vec<UrlMessage>| {
            let mut paths: Vec<String> = children
                .iter()
                .map(|c| url::Url::parse(&c.url.url).unwrap().path().to_string())
                .collect();
            paths.sort();
            paths
        };

        let a = message(url(&server, "/a"), None);
        let (ack, acked) = tracked_ack();
        w.handle_message(a.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));
        assert_eq!(sent(drain(&t.frontier).await), vec!["/nav", "/only-a"]);
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert_eq!(links_published_of(&events, &a), Some(2), "{events:?}");

        let b = message(url(&server, "/b"), None);
        let (ack, acked) = tracked_ack();
        w.handle_message(b.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));
        assert_eq!(sent(drain(&t.frontier).await), vec!["/only-b"]);
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert_eq!(links_published_of(&events, &b), Some(1), "{events:?}");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, CrawlEvent::UrlsDiscovered { count: 1, .. })),
            "{events:?}"
        );

        // Nothing new: no link message, no `UrlsDiscovered`, and the page
        // is still crawled and acked.
        let c = message(url(&server, "/c"), None);
        let (ack, acked) = tracked_ack();
        w.handle_message(c.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<UrlMessage>(&t.frontier).await.is_empty());
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert_eq!(links_published_of(&events, &c), Some(0), "{events:?}");
        assert!(!events
            .iter()
            .any(|e| matches!(e, CrawlEvent::UrlsDiscovered { .. })));
        assert_eq!(drain::<RawPageMessage>(&t.pages).await.len(), 3);

        // Another job has published nothing yet.
        let mut other = message(url(&server, "/c"), None);
        other.job_id = "job-2".into();
        let (ack, _) = tracked_ack();
        w.handle_message(other.clone(), ack).await;
        assert_eq!(sent(drain(&t.frontier).await), vec!["/nav"]);
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert_eq!(links_published_of(&events, &other), Some(1), "{events:?}");
    }

    /// A page with many links (parsed on the blocking pool, sent a bounded
    /// number at a time) publishes every one of them, then `PageCrawled`.
    #[tokio::test]
    async fn a_page_with_many_links_publishes_them_all() {
        let server = MockServer::start().await;
        let paths: Vec<String> = (0..700).map(|i| format!("/p/{i}")).collect();
        let links: Vec<&str> = paths.iter().map(String::as_str).collect();
        let body = html_page(&server, &links, RAW_PAGE_WITH_LINKS_MAX_BYTES + 1);
        mount_html(&server, "/", body).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        let msg = message(url(&server, "/"), None);
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;

        assert!(acked.load(Ordering::SeqCst));
        let children: Vec<UrlMessage> = drain(&t.frontier).await;
        let mut got: Vec<String> = children
            .iter()
            .map(|c| url::Url::parse(&c.url.url).unwrap().path().to_string())
            .collect();
        got.sort();
        let mut expected = paths.clone();
        expected.sort();
        assert_eq!(got, expected);
        assert!(children.iter().all(|c| c.url.depth == 1));
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert_eq!(links_published_of(&events, &msg), Some(700), "{events:?}");
        assert_eq!(drain::<RawPageMessage>(&t.pages).await.len(), 1);
    }

    fn assert_failed_as_too_large(events: &[CrawlEvent], msg: &UrlMessage) {
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::PageFailed { error, status: None, url_message_id, .. }
                    if *url_message_id == msg.message_id && error.starts_with(PAGE_TOO_LARGE)
            )),
            "{events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                CrawlEvent::PageCrawled { .. } | CrawlEvent::UrlsDiscovered { .. }
            )),
            "{events:?}"
        );
    }

    /// A document that fits the body limit but not the message limit once
    /// base64-encoded (4/3 of its size) is a failed page: `PageFailed`,
    /// acked, nothing sent to the content worker. It used to be retried
    /// forever, unacked, until the job ended `FailStalled`.
    #[tokio::test]
    async fn a_document_too_large_once_encoded_fails_instead_of_blocking() {
        const LIMIT: usize = 64 * 1024;
        let server = MockServer::start().await;
        // 60 KiB of PDF: under the limit raw, 80 KiB in base64.
        let mut pdf = pdf_with_text("big");
        pdf.resize(60 * 1024, b' ');
        Mock::given(method("GET"))
            .and(path("/big.pdf"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(pdf, "application/pdf"))
            .mount(&server)
            .await;
        // The same document, small enough: published as usual.
        let mut small = pdf_with_text("small");
        small.resize(30 * 1024, b' ');
        Mock::given(method("GET"))
            .and(path("/small.pdf"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(small, "application/pdf"))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_message_limit(&bus, LIMIT).await;

        let mut msg = message(url(&server, "/big.pdf"), None);
        msg.features = Some(features(true, false, false));
        let (ack, acked) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;

        assert!(acked.load(Ordering::SeqCst), "a terminal failure is acked");
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        assert!(drain::<UrlMessage>(&t.frontier).await.is_empty());
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert_failed_as_too_large(&events, &msg);
        // The fetch itself went well: the frontier's slot is freed as usual.
        assert_eq!(feedback_for(&bus, &msg).await.status, Some(200));

        let mut msg = message(url(&server, "/small.pdf"), None);
        msg.features = Some(features(true, false, false));
        let (ack, acked) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));
        assert_eq!(drain::<RawPageMessage>(&t.pages).await.len(), 1);
    }

    /// An HTML page over the message limit fails the same way, before any
    /// of its links is published or its sitemap discovery started (a
    /// `PageFailed` counts neither).
    #[tokio::test]
    async fn an_html_page_too_large_to_publish_publishes_nothing_else() {
        const LIMIT: usize = 64 * 1024;
        let server = MockServer::start().await;
        mount_html(&server, "/", html_page(&server, &["/next"], LIMIT)).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_message_limit(&bus, LIMIT).await;
        let msg = message(url(&server, "/"), None);
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;

        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        assert!(drain::<UrlMessage>(&t.frontier).await.is_empty());
        // Give a (wrongly) started sitemap discovery the time to settle.
        let events: Vec<CrawlEvent> = wait_for_event(&t.events, Duration::from_secs(1), |e| {
            matches!(e, CrawlEvent::SitemapPublished { .. })
        })
        .await;
        assert_failed_as_too_large(&events, &msg);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, CrawlEvent::SitemapPublished { .. })),
            "{events:?}"
        );
    }

    /// A sitemap that fails is reported apart from a site without one,
    /// whether it was discovered or named by the job.
    #[tokio::test]
    async fn a_failed_sitemap_is_reported_as_incomplete() {
        for (named, status, expected) in [
            (false, 503, true),
            (false, 404, false),
            (true, 503, true),
            (true, 404, false),
        ] {
            let server = MockServer::start().await;
            mount_html(&server, "/", "<p>home</p>".to_string()).await;
            Mock::given(method("GET"))
                .and(path("/sitemap.xml"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let bus = ChannelBus::new();
            let t = topics(&bus);
            let w = worker_with_sitemaps(&bus).await;
            let mut msg = message(url(&server, "/"), None);
            if named {
                let mut job = JobSpec::default();
                job.sitemap.urls = vec![url(&server, "/sitemap.xml")];
                msg.job = Some(job);
            }
            let (ack, _) = tracked_ack();
            w.handle_message(msg.clone(), ack).await;
            let events: Vec<CrawlEvent> = wait_for_event(&t.events, Duration::from_secs(10), |e| {
                matches!(e, CrawlEvent::SitemapPublished { .. })
            })
            .await;
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    CrawlEvent::SitemapPublished { count: 0, incomplete, .. }
                        if *incomplete == expected
                )),
                "named {named}, {status}: {events:?}"
            );
        }
    }

    /// A page without links, and a sitemap index of two sitemaps with one
    /// URL each: the second one answers after `delay`.
    async fn site_with_slow_sitemap(delay: Duration) -> MockServer {
        let server = MockServer::start().await;
        mount_html(&server, "/", "<p>home</p>".to_string()).await;
        let base = url(&server, "");
        for (at, body, delay) in [
            (
                "/sitemap.xml",
                format!("<sitemapindex><sitemap><loc>{base}/s1.xml</loc></sitemap><sitemap><loc>{base}/s2.xml</loc></sitemap></sitemapindex>"),
                Duration::ZERO,
            ),
            (
                "/s1.xml",
                format!("<urlset><url><loc>{base}/one</loc></url></urlset>"),
                Duration::ZERO,
            ),
            (
                "/s2.xml",
                format!("<urlset><url><loc>{base}/two</loc></url></urlset>"),
                delay,
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(at))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(body)
                        .set_delay(delay),
                )
                .mount(&server)
                .await;
        }
        server
    }

    fn settled(events: &[CrawlEvent], id: &str) -> Option<(usize, bool)> {
        events.iter().find_map(|e| match e {
            CrawlEvent::SitemapPublished {
                count,
                url_message_id,
                incomplete,
                ..
            } if url_message_id == id => Some((*count, *incomplete)),
            _ => None,
        })
    }

    fn is_settled(event: &CrawlEvent) -> bool {
        matches!(event, CrawlEvent::SitemapPublished { .. })
    }

    async fn worker_with_timing(bus: &ChannelBus, timing: Timing) -> Arc<CrawlerWorker> {
        let mut w = Arc::into_inner(worker_with_sitemaps(bus).await).unwrap();
        w.discoveries.timing = timing;
        Arc::new(w)
    }

    fn timing() -> Timing {
        Timing::new(Duration::from_secs(90))
    }

    /// A stopping worker settles its discoveries with what they found, and
    /// the job balances.
    #[tokio::test]
    async fn a_stopping_worker_settles_its_discoveries() {
        let server = site_with_slow_sitemap(Duration::from_secs(20)).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let grace = Duration::from_millis(500);
        let w = worker_with_timing(&bus, Timing { grace, ..timing() }).await;
        let msg = message(url(&server, "/"), None);
        let (ack, acked) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));
        assert!(w.discoveries.any());

        w.shutdown.store(true, Ordering::SeqCst);
        let started = Instant::now();
        w.finish_discoveries().await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!w.discoveries.any());
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert_eq!(settled(&events, &msg.message_id), Some((1, true)));
        assert_eq!(drain::<UrlMessage>(&t.frontier).await.len(), 1);

        let mut accounting = scrapix_queue::JobAccounting::default();
        accounting.seeds_published = 1;
        for event in &events {
            accounting.apply(event);
        }
        accounting.content_outcomes = 1;
        // The seed and the entry went through the frontier.
        accounting.crawl_outcomes += 1;
        accounting.apply(&CrawlEvent::FrontierProgress {
            job_id: msg.job_id.clone(),
            instance_id: "f".into(),
            received: 2,
            admitted: 2,
            dispatched: 2,
            rejected: 0,
            dropped: 0,
            queued: 0,
            timestamp: 1,
        });
        assert!(accounting.is_balanced(), "{accounting:?}");
    }

    /// One that ends soon is read whole before the worker stops.
    #[tokio::test]
    async fn a_stopping_worker_lets_a_short_discovery_end() {
        let server = site_with_slow_sitemap(Duration::from_secs(1)).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_sitemaps(&bus).await;
        let msg = message(url(&server, "/"), None);
        w.shutdown.store(true, Ordering::SeqCst);
        w.handle_message(msg.clone(), tracked_ack().0).await;
        w.finish_discoveries().await;
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert_eq!(settled(&events, &msg.message_id), Some((2, false)));
    }

    #[tokio::test]
    async fn a_discovery_ends_at_its_deadline_with_what_it_found() {
        let server = site_with_slow_sitemap(Duration::from_secs(20)).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let read = Duration::from_millis(500);
        let w = worker_with_timing(&bus, Timing { read, ..timing() }).await;
        let msg = message(url(&server, "/"), None);
        w.handle_message(msg.clone(), tracked_ack().0).await;
        let events = wait_for_event(&t.events, Duration::from_secs(5), is_settled).await;
        assert_eq!(settled(&events, &msg.message_id), Some((1, true)));
    }

    /// A cancelled job's sitemaps are not read further, nor published.
    #[tokio::test]
    async fn a_discovery_ends_with_its_job() {
        let server = site_with_slow_sitemap(Duration::from_secs(20)).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_sitemaps(&bus).await;
        let msg = message(url(&server, "/"), None);
        w.handle_message(msg.clone(), tracked_ack().0).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        w.cancelled.insert("job-1");
        let events = wait_for_event(&t.events, Duration::from_secs(5), is_settled).await;
        assert_eq!(settled(&events, &msg.message_id), Some((0, true)));
        assert!(drain::<UrlMessage>(&t.frontier).await.is_empty());
    }

    /// A discovery on `server` started by a page of `account`'s job.
    fn discovery_of(account: &str, server: &MockServer) -> PendingDiscovery {
        let mut parent = message(url(server, "/"), None).account(account);
        parent.job_id = format!("job-of-{account}");
        PendingDiscovery {
            origin: url(server, ""),
            domain: "localhost".into(),
            parent,
        }
    }

    /// However many slow discoveries one tenant has, another's is read at
    /// once; its own wait their turn, then are settled unread.
    #[tokio::test]
    async fn a_tenant_with_many_slow_sitemaps_does_not_hold_back_another() {
        let slow = site_with_slow_sitemap(Duration::from_secs(20)).await;
        let quick = site_with_slow_sitemap(Duration::ZERO).await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let limits = Timing {
            wait: Duration::from_millis(1_500),
            read: Duration::from_secs(4),
            ..timing()
        };
        let w = worker_with_timing(&bus, limits).await;
        for _ in 0..200 {
            w.start_discovery(discovery_of("a", &slow));
        }
        let mine = discovery_of("b", &quick);
        let id = mine.parent.message_id.clone();
        w.start_discovery(mine);

        let mut events = wait_for_event(&t.events, Duration::from_millis(1_400), is_settled).await;
        assert_eq!(settled(&events, &id), Some((2, false)), "{events:?}");

        // All of the first tenant's are settled, once each.
        w.shutdown.store(true, Ordering::SeqCst);
        w.finish_discoveries().await;
        events.extend(drain::<CrawlEvent>(&t.events).await);
        let ids: std::collections::HashSet<&String> = events
            .iter()
            .filter_map(|e| match e {
                CrawlEvent::SitemapPublished { url_message_id, .. } => Some(url_message_id),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 201);
        assert_eq!(events.iter().filter(|e| is_settled(e)).count(), 201);
    }

    /// The host's discovery is claimed once, and again only when the page
    /// that claimed it could not be published.
    #[tokio::test]
    async fn a_released_sitemap_discovery_can_be_claimed_again() {
        let bus = ChannelBus::new();
        let w = worker_with_sitemaps(&bus).await;
        let msg = message("https://a.test/x".into(), None);
        let claim = || w.claim_sitemap_discovery(&msg, "https://a.test/x");
        let first = claim();
        assert!(first.is_some());
        assert!(claim().is_none());
        w.release_sitemap_discovery(first);
        assert!(claim().is_some());
        assert!(claim().is_none());
    }

    /// R-18: even when the domain's sitemap discovery finds nothing (here,
    /// neither `robots.txt` nor `sitemap.xml` are mounted, so both fetches
    /// 404), the crawler still publishes `SitemapPublished { count: 0 }` for
    /// the page that spawned it, and that page's `PageCrawled` carries
    /// `sitemap_pending: true` — the two events job-completion accounting
    /// needs to ever stop waiting on this domain's discovery.
    #[tokio::test]
    async fn sitemap_discovery_publishes_settled_event_even_when_it_finds_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("<html><body>no links here</body></html>", "text/html"),
            )
            .mount(&server)
            .await;
        // Discovery targets the crawled page's own origin (scheme, host and
        // port): neither robots.txt nor sitemap.xml is mounted there, so
        // both 404 and discovery finds nothing.
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker_with_sitemaps(&bus).await;
        let msg = message(url(&server, "/"), None);
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));

        // `SitemapPublished` comes from a task `on_crawled` spawns and
        // detaches, so it can still be in flight after `handle_message`
        // returns — poll with a bounded timeout instead of draining once.
        let events: Vec<CrawlEvent> = wait_for_event(&t.events, Duration::from_secs(10), |e| {
            matches!(
                e,
                CrawlEvent::SitemapPublished { url_message_id, .. }
                    if *url_message_id == msg.message_id
            )
        })
        .await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::PageCrawled { sitemap_pending: true, url_message_id, .. }
                    if *url_message_id == msg.message_id
            )),
            "expected PageCrawled.sitemap_pending=true for {msg:?}: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::SitemapPublished { count: 0, url_message_id, .. }
                    if *url_message_id == msg.message_id
            )),
            "expected a settling SitemapPublished{{count:0}} for {msg:?}: {events:?}"
        );
    }

    #[tokio::test]
    async fn not_found_fails_with_status_and_is_not_indexed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_raw("nope", "text/html"))
            .expect(1)
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        let msg = message(url(&server, "/missing"), None);
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;

        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        assert!(drain::<UrlMessage>(&t.frontier).await.is_empty());
        assert!(drain::<DlqMessage>(&t.dlq).await.is_empty());
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                CrawlEvent::PageFailed { status: Some(404), url_message_id, account_id: Some(_), .. }
                    if *url_message_id == msg.message_id
            )),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn unavailable_is_requeued_with_backoff() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/busy"))
            .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "120"))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        let job = JobSpec {
            headers: [("X-Job".to_string(), "1".to_string())].into(),
            ..Default::default()
        };
        let msg = message(url(&server, "/busy"), Some(job.clone()));
        let (ack, acked) = tracked_ack();
        let before = chrono::Utc::now().timestamp_millis();

        w.handle_message(msg.clone(), ack).await;

        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        let requeued: Vec<UrlMessage> = drain(&t.frontier).await;
        assert_eq!(requeued.len(), 1);
        let r = &requeued[0];
        assert_eq!(r.url.url, msg.url.url);
        assert_eq!(r.url.retry_count, 1);
        assert_eq!(r.job.as_ref(), Some(&job));
        assert_ne!(r.message_id, msg.message_id);
        let not_before = r.url.not_before_ms.expect("not_before_ms set");
        assert!(not_before >= before + 119_000, "{not_before} vs {before}");

        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert!(events.iter().any(|e| matches!(
            e,
            CrawlEvent::PageRetried { retry_count: 1, url_message_id, .. }
                if *url_message_id == msg.message_id
        )));
        assert!(!events
            .iter()
            .any(|e| matches!(e, CrawlEvent::PageFailed { .. })));
        assert!(drain::<DlqMessage>(&t.dlq).await.is_empty());
    }

    #[tokio::test]
    async fn exhausted_retries_are_dead_lettered() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/down"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        let mut msg = message(url(&server, "/down"), None);
        msg.url.retry_count = MAX_RETRIES;
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;

        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<UrlMessage>(&t.frontier).await.is_empty());
        let dlq: Vec<DlqMessage> = drain(&t.dlq).await;
        assert_eq!(dlq.len(), 1);
        assert_eq!(dlq[0].original_topic, topic_names::URL_PROCESSING);
        assert_eq!(dlq[0].job_id.as_deref(), Some("job-1"));
        assert_eq!(dlq[0].retry_count, MAX_RETRIES);
        let original: UrlMessage = serde_json::from_str(&dlq[0].original_message).unwrap();
        assert_eq!(original.message_id, msg.message_id);

        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert!(events.iter().any(|e| matches!(
            e,
            CrawlEvent::PageFailed {
                status: Some(503),
                ..
            }
        )));
    }

    #[tokio::test]
    async fn job_headers_and_user_agent_reach_the_origin() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/h"))
            .and(header("user-agent", "JobBot/2"))
            .and(header("x-api-key", "k"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<p>ok</p>", "text/html"))
            .expect(1)
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        let job = JobSpec {
            user_agents: vec!["JobBot/2".into()],
            headers: [("X-Api-Key".to_string(), "k".to_string())].into(),
            ..Default::default()
        };
        let (ack, acked) = tracked_ack();

        w.handle_message(message(url(&server, "/h"), Some(job)), ack)
            .await;

        assert!(acked.load(Ordering::SeqCst));
        assert_eq!(drain::<RawPageMessage>(&t.pages).await.len(), 1);
    }

    #[tokio::test]
    async fn browser_job_without_renderer_fails_instead_of_http() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<p>ok</p>", "text/html"))
            .expect(0)
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        let job = JobSpec {
            crawler_type: CrawlerType::Browser,
            ..Default::default()
        };
        let (ack, acked) = tracked_ack();

        w.handle_message(message(url(&server, "/spa"), Some(job)), ack)
            .await;

        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert!(events.iter().any(|e| matches!(
            e,
            CrawlEvent::PageFailed { error, status: None, .. } if error == BROWSER_UNAVAILABLE
        )));
        assert!(drain::<DlqMessage>(&t.dlq).await.is_empty());
    }

    fn proxy_spec(urls: Vec<String>) -> scrapix_core::ProxyConfig {
        scrapix_core::ProxyConfig {
            urls,
            rotation: scrapix_core::ProxyRotation::RoundRobin,
            tiered: None,
        }
    }

    fn events_have_retry_with(events: &[CrawlEvent], needle: &str) -> bool {
        events
            .iter()
            .any(|e| matches!(e, CrawlEvent::PageRetried { error, .. } if error.contains(needle)))
    }

    #[tokio::test]
    async fn browser_job_with_proxy_fails_closed() {
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        let job = JobSpec {
            crawler_type: CrawlerType::Browser,
            proxy: Some(proxy_spec(vec!["http://proxy.test:8080".into()])),
            ..Default::default()
        };
        let (ack, acked) = tracked_ack();

        w.handle_message(message("https://spa.test/".into(), Some(job)), ack)
            .await;

        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        assert!(drain::<UrlMessage>(&t.frontier).await.is_empty());
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert!(events.iter().any(|e| matches!(
            e,
            CrawlEvent::PageFailed { error, status: None, .. } if error == BROWSER_PROXY_UNSUPPORTED
        )));
    }

    #[tokio::test]
    async fn all_proxies_in_cooldown_retries_instead_of_direct_fetch() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<p>ok</p>", "text/html"))
            .expect(0) // never fetched directly
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        let proxy = "http://proxy.test:8080".to_string();
        let job = JobSpec {
            proxy: Some(proxy_spec(vec![proxy.clone()])),
            ..Default::default()
        };
        // Populate the job's pool, then put its only proxy in cooldown.
        w.shaper
            .options_for("job-1", Some(&job), FetchOptions::default());
        for _ in 0..crate::job_fetch::PROXY_MAX_FAILURES {
            w.shaper.report_proxy("job-1", &proxy, false);
        }
        let (ack, acked) = tracked_ack();

        w.handle_message(message(url(&server, "/p"), Some(job)), ack)
            .await;

        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        let requeued: Vec<UrlMessage> = drain(&t.frontier).await;
        assert_eq!(requeued.len(), 1);
        assert_eq!(requeued[0].url.retry_count, 1);
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert!(
            events_have_retry_with(&events, "no proxy available"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn proxy_auth_failure_is_retried_not_indexed() {
        // wiremock plays the proxy and answers 407 for everything.
        let proxy = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(407))
            .mount(&proxy)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        let job = JobSpec {
            proxy: Some(proxy_spec(vec![proxy
                .uri()
                .replace("127.0.0.1", "localhost")])),
            ..Default::default()
        };
        let (ack, acked) = tracked_ack();

        w.handle_message(message("http://origin.invalid/x".into(), Some(job)), ack)
            .await;

        assert!(acked.load(Ordering::SeqCst));
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        let events: Vec<CrawlEvent> = drain(&t.events).await;
        assert!(
            events_have_retry_with(&events, "proxy error: HTTP 407"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn job_headers_not_sent_to_hosts_outside_allowed_domains() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<p>ok</p>", "text/html"))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let w = worker(&bus).await;
        let job = JobSpec {
            headers: [("X-Api-Key".to_string(), "secret".to_string())].into(),
            ..Default::default()
        };
        let send = |allowed: Vec<String>| {
            let mut m = message(url(&server, "/h"), Some(job.clone()));
            m.url_patterns = Some(scrapix_core::UrlPatterns {
                allowed_domains: allowed,
                ..Default::default()
            });
            m
        };

        let (ack, _) = tracked_ack();
        w.handle_message(send(vec!["docs.example.com".into()]), ack)
            .await;
        let (ack, _) = tracked_ack();
        w.handle_message(send(vec!["localhost".into()]), ack).await;

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(!requests[0].headers.contains_key("x-api-key"));
        assert_eq!(requests[1].headers.get("x-api-key").unwrap(), "secret");
    }

    /// The single `FetchFeedback` published for `msg` (fails on 0 or 2+).
    async fn feedback_for(bus: &ChannelBus, msg: &UrlMessage) -> FetchFeedback {
        let c = reader(bus, topic_names::FETCH_FEEDBACK);
        let all: Vec<FetchFeedback> = drain(&c).await;
        let mine: Vec<_> = all
            .into_iter()
            .filter(|f| f.message_id == msg.message_id)
            .collect();
        assert_eq!(mine.len(), 1, "exactly one feedback per message: {mine:?}");
        let fb = mine.into_iter().next().unwrap();
        assert_eq!(fb.job_id, msg.job_id);
        assert_eq!(fb.url, msg.url.url);
        assert_eq!(fb.domain, "localhost");
        assert!(fb.timestamp > 0);
        fb
    }

    #[tokio::test]
    async fn success_publishes_fetch_feedback_keyed_by_domain() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("<p>ok</p>", "text/html")
                    .set_delay(Duration::from_millis(120)),
            )
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let w = worker(&bus).await;
        let msg = message(url(&server, "/ok"), None);
        let (ack, acked) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));

        let fb = feedback_for(&bus, &msg).await;
        assert_eq!(fb.status, Some(200));
        assert!(!fb.transport_error);
        assert_eq!(fb.retry_after_ms, None);
        assert_eq!(fb.crawl_delay_ms, None, "robots not consulted");
        assert!(!fb.robots_checked);
        // The response time, for the frontier's adaptive delay.
        let fetch_ms = fb.fetch_ms.expect("fetch time reported");
        assert!((120..5_000).contains(&fetch_ms), "{fetch_ms}");
    }

    #[tokio::test]
    async fn rate_limited_feedback_carries_retry_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "120"))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let w = worker(&bus).await;
        let msg = message(url(&server, "/slow"), None);
        let (ack, _) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;

        let fb = feedback_for(&bus, &msg).await;
        assert_eq!(fb.status, Some(429));
        assert_eq!(fb.retry_after_ms, Some(120_000));
        let events: Vec<CrawlEvent> = drain(&reader(&bus, topic_names::EVENTS)).await;
        let requeued: Vec<UrlMessage> = drain(&reader(&bus, topic_names::URL_FRONTIER)).await;
        assert_eq!(requeued.len(), 1);
        assert!(events.iter().any(|e| matches!(
            e,
            CrawlEvent::RateLimited { domain, wait_ms: 120_000, timestamp, .. }
                if domain == "localhost" && Some(timestamp + 120_000) == requeued[0].url.not_before_ms
        )));
    }

    /// The frontier is told when an answer came through the job's proxies.
    #[tokio::test]
    async fn feedback_says_whether_the_job_uses_its_own_proxies() {
        let proxy = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "600"))
            .mount(&proxy)
            .await;
        let bus = ChannelBus::new();
        let job = JobSpec {
            proxy: Some(proxy_spec(vec![proxy.uri()])),
            ..JobSpec::default()
        };
        let w = worker(&bus).await;
        let msg = message("http://localhost/p".to_string(), Some(job));
        w.handle_message(msg.clone(), tracked_ack().0).await;
        let fb = feedback_for(&bus, &msg).await;
        assert_eq!((fb.status, fb.proxied), (Some(429), true), "{fb:?}");
        assert_eq!(fb.retry_after_ms, Some(600_000));

        let direct = message(url(&proxy, "/p"), None);
        w.handle_message(direct.clone(), tracked_ack().0).await;
        assert!(!feedback_for(&bus, &direct).await.proxied);
    }

    #[tokio::test]
    async fn fail_closed_before_fetch_still_sends_feedback_without_status() {
        let bus = ChannelBus::new();
        let w = worker(&bus).await;
        let job = JobSpec {
            crawler_type: CrawlerType::Browser,
            ..Default::default()
        };
        let msg = message("http://localhost:1/spa".into(), Some(job));
        let (ack, acked) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;
        assert!(acked.load(Ordering::SeqCst));

        let fb = feedback_for(&bus, &msg).await;
        assert_eq!(fb.status, None);
        assert!(!fb.transport_error, "no request was made");
        assert_eq!(fb.fetch_ms, None, "no response time without a request");
    }

    #[tokio::test]
    async fn transport_error_feedback_is_flagged() {
        let bus = ChannelBus::new();
        let w = worker(&bus).await;
        // Nothing listens on port 1: connection refused.
        let msg = message("http://localhost:1/x".into(), None);
        let (ack, _) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;

        let fb = feedback_for(&bus, &msg).await;
        assert_eq!(fb.status, None);
        assert!(fb.transport_error);
        assert_eq!(fb.fetch_ms, None, "no response from the domain");
    }

    #[tokio::test]
    async fn robots_crawl_delay_is_reported_only_for_jobs_respecting_robots() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/robots.txt"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("User-agent: *\nCrawl-delay: 2\n", "text/plain"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/page"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<p>ok</p>", "text/html"))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let w = worker_with_robots(&bus, true).await;

        let respects = message(url(&server, "/page"), Some(JobSpec::default()));
        let (ack, _) = tracked_ack();
        w.handle_message(respects.clone(), ack).await;
        let fb = feedback_for(&bus, &respects).await;
        assert_eq!(fb.status, Some(200));
        assert_eq!(fb.crawl_delay_ms, Some(2_000));
        assert!(fb.robots_checked);

        let ignores = message(
            url(&server, "/page"),
            Some(JobSpec {
                respect_robots_txt: false,
                ..Default::default()
            }),
        );
        let (ack, _) = tracked_ack();
        w.handle_message(ignores.clone(), ack).await;
        let fb = feedback_for(&bus, &ignores).await;
        assert_eq!(fb.crawl_delay_ms, None);
        assert!(!fb.robots_checked, "job ignores robots.txt");
    }

    #[tokio::test]
    async fn robots_without_crawl_delay_is_reported_as_checked() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/robots.txt"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("User-agent: *\nAllow: /\n", "text/plain"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/page"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<p>ok</p>", "text/html"))
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let w = worker_with_robots(&bus, true).await;
        let msg = message(url(&server, "/page"), Some(JobSpec::default()));
        let (ack, _) = tracked_ack();
        w.handle_message(msg.clone(), ack).await;
        let fb = feedback_for(&bus, &msg).await;
        assert!(fb.robots_checked);
        assert_eq!(fb.crawl_delay_ms, None);
    }

    /// R5: a message of a cancelled (or finished) job is acked without any
    /// fetch or publish, except the FetchFeedback that frees the frontier's
    /// politeness slot for this dispatch.
    #[tokio::test]
    async fn cancelled_job_message_is_acked_without_fetching_and_frees_its_slot() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<html></html>", "text/html"))
            .expect(0)
            .mount(&server)
            .await;
        let bus = ChannelBus::new();
        let t = topics(&bus);
        let w = worker(&bus).await;
        w.cancelled.insert("job-1");
        let msg = message(url(&server, "/"), None);
        let (ack, acked) = tracked_ack();

        w.handle_message(msg.clone(), ack).await;

        assert!(acked.load(Ordering::SeqCst), "acked");
        let fb = feedback_for(&bus, &msg).await;
        assert_eq!(fb.status, None, "no request was made");
        assert!(!fb.transport_error);
        assert!(drain::<RawPageMessage>(&t.pages).await.is_empty());
        assert!(drain::<UrlMessage>(&t.frontier).await.is_empty());
        assert!(drain::<CrawlEvent>(&t.events).await.is_empty());
        assert!(drain::<DlqMessage>(&t.dlq).await.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A one-page text PDF whose text layer is `text` (Helvetica).
    fn pdf_with_text(text: &str) -> Vec<u8> {
        let content = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
                .to_string(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn features(pdf: bool, extract_links: bool, documents: bool) -> scrapix_core::FeaturesConfig {
        scrapix_core::FeaturesConfig {
            pdf: pdf.then(|| scrapix_core::PdfConfig {
                enabled: true,
                extract_links,
                ..Default::default()
            }),
            documents: documents.then_some(scrapix_core::DocumentsConfig {
                enabled: true,
                max_size_mb: None,
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn pdf_links_are_followed_only_with_extract_links() {
        let server = MockServer::start().await;
        let next = url(&server, "/next");
        Mock::given(method("GET"))
            .and(path("/doc.pdf"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                pdf_with_text(&format!("Read more at {next} today")),
                "application/pdf",
            ))
            .mount(&server)
            .await;

        for (extract_links, expected) in [(false, 0usize), (true, 1)] {
            let bus = ChannelBus::new();
            let t = topics(&bus);
            let w = worker(&bus).await;
            let mut msg = message(url(&server, "/doc.pdf"), None);
            msg.features = Some(features(true, extract_links, false));
            let (ack, acked) = tracked_ack();

            w.handle_message(msg.clone(), ack).await;

            assert!(acked.load(Ordering::SeqCst));
            let pages: Vec<RawPageMessage> = drain(&t.pages).await;
            assert_eq!(pages.len(), 1, "the PDF is forwarded to the content worker");
            // Its size is that of the file, not of its base64 form.
            let size = pdf_with_text(&format!("Read more at {next} today")).len() as u64;
            assert_eq!(pages[0].content_length, size);
            let events: Vec<CrawlEvent> = drain(&t.events).await;
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    CrawlEvent::PageCrawled { content_length, .. } if *content_length == size
                )),
                "{events:?}"
            );
            let children: Vec<UrlMessage> = drain(&t.frontier).await;
            assert_eq!(children.len(), expected, "extract_links={extract_links}");
            if expected == 1 {
                assert_eq!(children[0].url.url, next);
            }
        }
    }

    #[tokio::test]
    async fn document_links_are_followed_when_the_job_parses_them() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"<a href="/a.pdf">a</a><a href="/b.docx">b</a><a href="/c.png">c</a>"#,
                "text/html",
            ))
            .mount(&server)
            .await;

        for (pdf, documents, expected) in [
            (false, false, vec![]),
            (true, false, vec!["/a.pdf"]),
            (true, true, vec!["/a.pdf", "/b.docx"]),
        ] {
            let bus = ChannelBus::new();
            let t = topics(&bus);
            let w = worker(&bus).await;
            let mut msg = message(url(&server, "/"), None);
            msg.features = Some(features(pdf, false, documents));
            let (ack, _) = tracked_ack();
            w.handle_message(msg, ack).await;
            let children: Vec<UrlMessage> = drain(&t.frontier).await;
            let mut got: Vec<String> = children
                .iter()
                .map(|c| url::Url::parse(&c.url.url).unwrap().path().to_string())
                .collect();
            got.sort();
            assert_eq!(got, expected, "pdf={pdf} documents={documents}");
        }
    }
}
