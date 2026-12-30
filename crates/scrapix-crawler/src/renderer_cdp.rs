//! Chrome DevTools Protocol renderer using chromiumoxide
//!
//! This module provides browser-based page rendering using Chrome/Chromium
//! via the Chrome DevTools Protocol (CDP). This is the most mature and
//! feature-rich option for JavaScript rendering.
//!
//! ## Features
//!
//! - Full JavaScript execution
//! - Network interception
//! - Screenshot capture
//! - PDF generation
//! - Cookie management
//! - Browser pool for concurrency
//!
//! ## Usage
//!
//! Enable the `browser-cdp` feature:
//!
//! ```toml
//! scrapix-crawler = { version = "0.1", features = ["browser-cdp"] }
//! ```

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::browser::{
    BrowserContextId, CloseParams as CloseBrowserParams,
};
use chromiumoxide::cdp::browser_protocol::network::{
    CookieParam, EventResponseReceived, LoaderId, ResourceType, SetBlockedUrLsParams,
    SetBlockedUrLsReturns, SetCookiesParams,
};
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams, Frame, FrameId, GetFrameTreeParams,
    Viewport as ClipRect,
};
use chromiumoxide::cdp::browser_protocol::target::{
    CreateBrowserContextParams, CreateTargetParams,
};
use chromiumoxide::handler::HandlerConfig;
use chromiumoxide::Page;
use chrono::Utc;
use futures::StreamExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{debug, info, instrument, warn, Instrument};

use scrapix_core::{CrawlUrl, RawPage, Result, ScrapixError};

use scrapix_core::browser::Action;

use scrapix_core::browser::RequestCookie;

use crate::cdp_actions::{
    eval_isolated, execute_actions, install_request_interception, BlockedResources, SiteHeaders,
    ACTIONS_BUDGET,
};
use crate::cdp_egress::{EgressProxy, Lookups};
use crate::cdp_relay::Relay;
use crate::cdp_stealth::{
    chrome_major, emulate_desktop, emulate_mobile, stealth_script, BrowserIdentity, LAUNCH_ARGS,
    MOBILE_SCALE,
};
use crate::fetcher::FetchOptions;
use crate::robots::RobotsCache;
use crate::safe_client::reject_ip_host;
use crate::safe_dns::{is_link_local_or_metadata, is_public_ip};

/// Reason a browser render is refused when the job sets a proxy: the
/// shared browser has a single, worker-level proxy.
pub const BROWSER_PROXY_UNSUPPORTED: &str = "per-job proxy is not supported for browser rendering";

/// Tallest full-page screenshot captured, in CSS pixels. Longer pages are
/// cropped to this height (Chrome cannot rasterize arbitrarily tall
/// surfaces, and the base64 payload would be unbounded).
pub const MAX_SCREENSHOT_HEIGHT: f64 = 16_384.0;

/// Widest full-page screenshot captured, in CSS pixels. Wider pages are
/// cropped.
pub const MAX_SCREENSHOT_WIDTH: f64 = 4096.0;

/// Most device pixels of a full-page screenshot (4 bytes each while it is
/// taken): the tallest one at the usual widths, desktop (1920) and mobile.
/// Wider pages are cropped sooner.
const MAX_SCREENSHOT_PIXELS: f64 = 48_000_000.0;

/// The part of a page of `width` x `height` CSS pixels, drawn at `scale`
/// device pixels each, that a full-page screenshot shows.
fn screenshot_size(width: f64, height: f64, scale: f64) -> (f64, f64) {
    let width = width.ceil().min(MAX_SCREENSHOT_WIDTH);
    let tallest = (MAX_SCREENSHOT_PIXELS / (width.max(1.0) * scale * scale)).floor();
    let height = height.ceil().min(MAX_SCREENSHOT_HEIGHT).min(tallest);
    (width, height)
}

/// Screenshot capture options for [`CdpRenderer::render_page`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenshotOptions {
    /// Capture the whole scrollable page (up to [`MAX_SCREENSHOT_HEIGHT`])
    /// instead of only the viewport.
    pub full_page: bool,
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self { full_page: true }
    }
}

/// Chrome's bypass list for a proxy that everything goes through: it
/// connects to loopback names directly otherwise.
const BYPASS_NOTHING: &str = "<-loopback>";

/// Per-page options for one render. Everything here is applied to the
/// single page opened for the render — the browser itself is shared (by
/// every job on a worker, or every `/scrape` request on the API), so no
/// per-request setting may be applied browser-wide.
#[derive(Debug, Clone)]
pub struct PageOptions {
    /// User agent for this page (`None` keeps the browser's).
    pub user_agent: Option<String>,
    /// Extra request headers for this page: the document and what it loads
    /// from its own host (with or without `www.`) or from `header_domains`.
    /// Other hosts never get them, redirects included.
    pub extra_headers: Vec<(String, String)>,
    /// More domains `extra_headers` go to, matched as a job's
    /// `allowed_domains`.
    pub header_domains: Vec<String>,
    /// `Some(false)` skips the robots.txt check (the SSRF check always runs).
    pub respect_robots: Option<bool>,
    /// Capture a PNG screenshot after the page loaded (and after
    /// `actions`).
    pub screenshot: Option<ScreenshotOptions>,
    /// Page actions run after load, before content/screenshot capture
    /// (validate them with `scrapix_core::browser::validate_actions`).
    /// Their total run time is bounded by [`ACTIONS_BUDGET`].
    pub actions: Vec<Action>,
    /// Project only these CSS subtrees in the isolated browser world after
    /// actions. Empty keeps the original full-document capture.
    pub browser_projection: Vec<String>,
    /// Overrides [`ACTIONS_BUDGET`] for this render.
    pub actions_budget: Option<Duration>,
    /// Intercept every request the page makes and fail those to non-public
    /// addresses (see `install_request_interception`). On by default: every
    /// rendered page is untrusted.
    pub guard_requests: bool,
    /// Emulate a phone: mobile viewport and device metrics, touch, and an
    /// Android Chrome user agent (unless `user_agent` is set).
    pub mobile: bool,
    /// Cookies set for this page before navigating (validate them with
    /// `RequestCookie::validate_for`). Host-only cookies are scoped to the
    /// target URL.
    pub cookies: Vec<RequestCookie>,
    /// Bound the whole render, from waiting for a browser slot (unless
    /// `timeout_after_slot`) to capturing the page (actions and screenshot
    /// included). On expiry the render fails with
    /// [`ScrapixError::Timeout`]; the page and its context are still closed.
    /// `None` leaves only the renderer's own timeouts.
    pub timeout: Option<Duration>,
    /// Start `timeout` once the render holds its browser slot instead of
    /// when it starts waiting for one, so time queued behind other renders
    /// is not taken from the page's own budget. The wait for a slot is then
    /// unbounded: the caller bounds it (by dropping the render).
    pub timeout_after_slot: bool,
    /// Download every subresource, whatever the renderer's `block_*`
    /// settings. A render with a `screenshot` or `actions` always does; set
    /// this for any other render whose result depends on images, fonts,
    /// media or styles being loaded.
    pub load_all_resources: bool,
}

impl Default for PageOptions {
    fn default() -> Self {
        Self {
            user_agent: None,
            extra_headers: Vec::new(),
            header_domains: Vec::new(),
            respect_robots: None,
            screenshot: None,
            actions: Vec::new(),
            browser_projection: Vec::new(),
            actions_budget: None,
            guard_requests: true,
            mobile: false,
            cookies: Vec::new(),
            timeout: None,
            timeout_after_slot: false,
            load_all_resources: false,
        }
    }
}

/// Aborts its task when dropped, so a page's event tasks never outlive the
/// render that started them.
pub(crate) struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl From<tokio::task::JoinHandle<()>> for AbortOnDrop {
    fn from(task: tokio::task::JoinHandle<()>) -> Self {
        Self(task)
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// HTTP response of a document the main frame loaded.
#[derive(Debug, Clone, Default)]
pub(crate) struct DocumentResponse {
    loader_id: LoaderId,
    url: String,
    pub status: Option<u16>,
    pub headers: HashMap<String, String>,
    mime_type: String,
}

impl DocumentResponse {
    /// Its `Content-Type` header, else the MIME type the browser gave it.
    pub(crate) fn content_type(&self) -> Option<String> {
        self.headers
            .get("content-type")
            .cloned()
            .or_else(|| Some(self.mime_type.clone()).filter(|m| !m.is_empty()))
    }
}

/// Main-frame document responses kept per render (a page can navigate many
/// times; only the document that is returned matters).
const MAX_DOCUMENT_RESPONSES: usize = 16;

/// Longest wait for the response event of a document already captured (the
/// event is normally delivered first).
const DOCUMENT_RESPONSE_WAIT: Duration = Duration::from_secs(1);

/// The responses of the documents the page's main frame loaded, from
/// `Network.responseReceived`. (The request chromiumoxide 0.9 reports for a
/// navigation carries neither its resource type nor whether it is a
/// navigation, and can be one of the page's subresources.)
pub(crate) struct DocumentResponses {
    seen: tokio::sync::watch::Receiver<Vec<DocumentResponse>>,
    _task: AbortOnDrop,
}

impl DocumentResponses {
    /// Start recording. Call it before navigating.
    pub(crate) async fn watch(
        page: &Page,
        main_frame: FrameId,
    ) -> std::result::Result<Self, String> {
        let mut events = page
            .event_listener::<EventResponseReceived>()
            .await
            .map_err(|e| format!("document response listener: {e}"))?;
        let (tx, seen) = tokio::sync::watch::channel(Vec::new());
        let task = tokio::spawn(async move {
            while let Some(event) = events.next().await {
                if event.r#type != ResourceType::Document
                    || event.frame_id.as_ref() != Some(&main_frame)
                {
                    continue;
                }
                let response = DocumentResponse {
                    loader_id: event.loader_id.clone(),
                    url: event.response.url.clone(),
                    status: document_status(Some(event.response.status)),
                    headers: response_headers(event.response.headers.inner()),
                    mime_type: event.response.mime_type.clone(),
                };
                tx.send_modify(|seen: &mut Vec<DocumentResponse>| {
                    if seen.len() == MAX_DOCUMENT_RESPONSES {
                        seen.remove(0);
                    }
                    seen.push(response);
                });
            }
        });
        Ok(Self {
            seen,
            _task: task.into(),
        })
    }

    /// The last document response seen so far.
    pub(crate) fn last(&self) -> Option<DocumentResponse> {
        self.seen.borrow().last().cloned()
    }

    /// The response of the document `loader_id` loaded, else the last one
    /// seen (a document made by a script has none of its own).
    async fn for_document(&self, loader_id: &LoaderId) -> Option<DocumentResponse> {
        let mut seen = self.seen.clone();
        let found = tokio::time::timeout(
            DOCUMENT_RESPONSE_WAIT,
            seen.wait_for(|seen| seen.iter().any(|r| r.loader_id == *loader_id)),
        )
        .await;
        if let Ok(Ok(seen)) = found {
            return seen
                .iter()
                .rev()
                .find(|r| r.loader_id == *loader_id)
                .cloned();
        }
        self.last()
    }
}

/// The script that reads the current document: its URL, MIME type and HTML,
/// one per line (the first two cannot hold a line break). HTML of more than
/// `max_length` UTF-16 units is not returned, only its length, a number.
///
/// One evaluation runs inside one document, so the URL is always that of
/// the document the HTML comes from: a page that navigates while it is
/// being read cannot pair its own URL with another page's content.
///
/// The value is a plain string, so nothing the page defines (`toJSON`) takes
/// part in serializing it. The DOM's own accessors are called directly: an
/// element named `documentElement` hides the property of that name.
pub(crate) fn capture_script(max_length: usize) -> String {
    CAPTURE_DOCUMENT.replace("MAX_LENGTH", &max_length.to_string())
}

fn snapshot_script(max_length: usize, projection: &[String]) -> String {
    if projection.is_empty() {
        return capture_script(max_length);
    }
    // Insert the JSON last: selector text must never be treated as source.
    include_str!("project_document.js")
        .replace("MAX_LENGTH", &max_length.to_string())
        .replace(
            "PROJECTION_SELECTORS",
            &serde_json::to_string(projection).expect("string list"),
        )
}

const CAPTURE_DOCUMENT: &str = r"(() => {
    const get = (type, node, name) => {
        const own = Object.getOwnPropertyDescriptor(type.prototype, name);
        return own && own.get ? own.get.call(node) : node[name];
    };
    const doctype = get(Document, document, 'doctype');
    const root = get(Document, document, 'documentElement');
    const html = (doctype ? new XMLSerializer().serializeToString(doctype) : '') +
        (root ? get(Element, root, 'outerHTML') : '');
    if (html.length > MAX_LENGTH) return html.length;
    return location.href + '\n' + (get(Document, document, 'contentType') || '') + '\n' +
        (typeof html.toWellFormed === 'function' ? html.toWellFormed() : html);
})()";

/// What [`capture_script`] read of a document.
#[derive(Debug, PartialEq)]
pub(crate) enum Captured {
    /// `(url, html, content type)`
    Document(String, String, Option<String>),
    /// The size of a document that is over the limit.
    TooLarge(usize),
}

/// The error of a document over the size limit: like the HTTP fetcher's, it
/// is final.
pub(crate) fn document_too_large(size: usize, max: usize) -> ScrapixError {
    ScrapixError::Crawl(format!(
        "Rendered page too large: {size} (max: {max} bytes)"
    ))
}

/// Parse the value of [`capture_script`]`(max_bytes)`.
pub(crate) fn parse_captured_document(
    value: &serde_json::Value,
    max_bytes: usize,
) -> std::result::Result<Captured, String> {
    if let Some(length) = value.as_f64() {
        return Ok(Captured::TooLarge(length as usize));
    }
    let value = value.as_str().ok_or("the page returned no content")?;
    let mut lines = value.splitn(3, '\n');
    let (Some(url), Some(content_type), Some(html)) = (lines.next(), lines.next(), lines.next())
    else {
        return Err("unreadable page content".to_string());
    };
    if html.len() > max_bytes {
        return Ok(Captured::TooLarge(html.len()));
    }
    Ok(Captured::Document(
        url.to_string(),
        html.to_string(),
        Some(content_type.to_string()).filter(|ct| !ct.is_empty()),
    ))
}

/// How far the current document got: `parsing` while part of it may be
/// missing, `parsed` while it waits for subresources, else `loaded`. A
/// document a script reopened (`document.write` after the load) stays
/// "loading" until it is closed, often for ever: it counts as loaded.
const DOCUMENT_PROGRESS: &str = "(() => {
    const own = Object.getOwnPropertyDescriptor(Document.prototype, 'readyState');
    const state = own.get.call(document);
    if (state === 'interactive') return 'parsed';
    const [navigation] = performance.getEntriesByType('navigation');
    return state === 'loading' && navigation && navigation.domContentLoadedEventEnd === 0
        ? 'parsing' : 'loaded';
})()";

/// What a render returns of the page: one document, with the screenshot
/// taken of that same document.
struct Snapshot {
    loader_id: LoaderId,
    url: String,
    html: String,
    content_type: Option<String>,
    screenshot: Option<Vec<u8>>,
}

/// Times a page is read again because it navigated while being captured.
const SNAPSHOT_ATTEMPTS: usize = 3;

/// How often a document that is still loading is looked at again.
const LOAD_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Load `url` in `page`, until `deadline`.
///
/// `Page::goto` gives up after 30 s, but only on its side: the browser goes
/// on loading, and past that the document itself is asked.
async fn navigate(
    page: &Page,
    url: &str,
    deadline: tokio::time::Instant,
) -> std::result::Result<(), chromiumoxide::error::CdpError> {
    use chromiumoxide::error::CdpError::Timeout;
    let load = async {
        match page.goto(url).await {
            Err(Timeout) => {}
            navigation => return navigation.map(|_| ()),
        }
        loop {
            // A tab still on its first document waits for an answer.
            match document_progress(page).await {
                Ok((frame, _)) if frame.unreachable_url.is_some() => return Err(Timeout),
                Ok((frame, progress)) if frame.url != "about:blank" && progress == "loaded" => {
                    return Ok(())
                }
                _ => tokio::time::sleep(REPLACED_POLL_INTERVAL).await,
            }
        }
    };
    tokio::time::timeout_at(deadline, load)
        .await
        .unwrap_or(Err(Timeout))
}

/// How often a page is checked for a new document while its screenshot is
/// taken.
const REPLACED_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Longest a parsed document is given to load its subresources.
const SUBRESOURCES_TIMEOUT: Duration = Duration::from_secs(5);

/// The main frame, with the identifier of the document it shows now.
async fn current_frame(page: &Page) -> std::result::Result<Frame, String> {
    page.execute(GetFrameTreeParams::default())
        .await
        .map(|r| r.result.frame_tree.frame)
        .map_err(|e| e.to_string())
}

/// The main frame and the [`DOCUMENT_PROGRESS`] of its document.
async fn document_progress(page: &Page) -> std::result::Result<(Frame, String), String> {
    let frame = current_frame(page).await?;
    let progress = eval_isolated(page, frame.id.clone(), DOCUMENT_PROGRESS).await?;
    let progress = progress.as_str().unwrap_or_default().to_string();
    Ok((frame, progress))
}

/// Resolves once the main frame shows another document than `loader_id`.
async fn document_replaced(page: &Page, loader_id: &LoaderId) {
    loop {
        tokio::time::sleep(REPLACED_POLL_INTERVAL).await;
        if current_frame(page)
            .await
            .is_ok_and(|frame| frame.loader_id != *loader_id)
        {
            return;
        }
    }
}

/// Wait until the document of `page` has loaded and return the main frame
/// showing it. A document that is not even parsed at `deadline` is an
/// error: part of it would be missing.
async fn wait_until_loaded(page: &Page, deadline: tokio::time::Instant) -> Result<Frame> {
    let mut parsed_at = None;
    loop {
        let failure = match document_progress(page).await {
            Ok((frame, progress)) => {
                let now = tokio::time::Instant::now();
                match progress.as_str() {
                    "loaded" => return Ok(frame),
                    "parsed" => {
                        let limit = *parsed_at.get_or_insert(now) + SUBRESOURCES_TIMEOUT;
                        if now >= limit.min(deadline) {
                            return Ok(frame);
                        }
                    }
                    _ => parsed_at = None,
                }
                CdpError::Timeout(
                    "the page navigated to a document that did not finish loading".to_string(),
                )
            }
            // Most likely replaced by another document meanwhile.
            Err(e) => {
                parsed_at = None;
                CdpError::NavigationFailed(format!("Failed to get content: {e}"))
            }
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(failure.into());
        }
        tokio::time::sleep(LOAD_POLL_INTERVAL).await;
    }
}

/// Capture `page` (see [`Snapshot`]) once its document has loaded, within
/// the renderer's timeout. The document must be the same before and after, else it
/// is captured again.
async fn capture_snapshot(
    page: &Page,
    screenshot: Option<ScreenshotOptions>,
    scale: f64,
    config: &CdpConfig,
    projection: &[String],
) -> Result<Snapshot> {
    let max_bytes = config.max_html_bytes;
    let script = snapshot_script(max_bytes, projection);
    let failed = |e: String| CdpError::NavigationFailed(format!("Failed to get content: {e}"));
    let deadline = tokio::time::Instant::now() + config.timeout;
    let mut last_error = "the page kept navigating".to_string();
    for _ in 0..SNAPSHOT_ATTEMPTS {
        let frame = wait_until_loaded(page, deadline).await?;
        let screenshot = match screenshot {
            Some(opts) => {
                // Chrome may never answer when the page is replaced under
                // the capture.
                let shot = tokio::select! {
                    shot = capture_screenshot(page, opts, scale) => shot,
                    () = document_replaced(page, &frame.loader_id) => continue,
                };
                match shot {
                    Ok(png) => Some(png),
                    Err(e)
                        if current_frame(page).await.map_err(failed)?.loader_id
                            == frame.loader_id =>
                    {
                        return Err(e);
                    }
                    Err(_) => continue,
                }
            }
            None => None,
        };
        // In an isolated world: the page's scripts share the document, not
        // the functions that read it.
        let captured = eval_isolated(page, frame.id, &script).await;
        if current_frame(page).await.map_err(failed)?.loader_id != frame.loader_id {
            continue;
        }
        if matches!(&captured, Ok(serde_json::Value::Bool(false))) {
            return Err(ScrapixError::Config(
                "Invalid browser_projection CSS selector".into(),
            ));
        }
        match captured.and_then(|value| parse_captured_document(&value, max_bytes)) {
            Ok(Captured::TooLarge(size)) => return Err(document_too_large(size, max_bytes)),
            Ok(Captured::Document(url, html, content_type)) => {
                return Ok(Snapshot {
                    loader_id: frame.loader_id,
                    url,
                    html,
                    content_type,
                    screenshot,
                })
            }
            // The page can be replaced under the evaluation.
            Err(e) => last_error = e,
        }
    }
    Err(failed(last_error).into())
}

/// HTTP status of the main document as reported by CDP (`Network.Response.status`),
/// if it is a valid HTTP status code.
pub(crate) fn document_status(status: Option<i64>) -> Option<u16> {
    status
        .and_then(|s| u16::try_from(s).ok())
        .filter(|s| (100..=599).contains(s))
}

/// CDP response headers (a JSON object) as a lowercase-keyed map, so e.g.
/// `retry-after` is found the same way as on the HTTP path.
pub(crate) fn response_headers(headers: &serde_json::Value) -> HashMap<String, String> {
    headers
        .as_object()
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| {
                    let value = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    (k.to_ascii_lowercase(), value)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Check a URL before handing it to the browser: the same SSRF rules as the
/// HTTP fetcher (raw-IP hosts refused; hostnames must resolve only to public
/// addresses unless `allow_private_ips`) and, when `robots` is given,
/// robots.txt.
///
/// The browser does its own DNS resolution, so unlike `SafeResolver` we
/// cannot pin the checked addresses: any non-public address in the answer
/// refuses the URL outright.
pub(crate) async fn check_render_target(
    url: &str,
    allow_private_ips: bool,
    robots: Option<&RobotsCache>,
) -> Result<()> {
    let parsed = url::Url::parse(url)?;
    check_ssrf_target(&parsed, allow_private_ips).await?;

    if let Some(cache) = robots {
        if !cache.is_allowed(url).await? {
            return Err(ScrapixError::RobotsDisallowed {
                url: url.to_string(),
            });
        }
    }
    Ok(())
}

/// The SSRF half of [`check_render_target`]: raw-IP hosts are refused
/// (always), and a hostname must resolve only to public addresses (unless
/// `allow_private_ips`, which still never admits a link-local or metadata
/// address, see [`is_link_local_or_metadata`]).
async fn check_ssrf_target(parsed: &url::Url, allow_private_ips: bool) -> Result<()> {
    reject_ip_host(parsed)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| ScrapixError::Crawl(format!("URL has no host: {parsed}")))?;
    let port = parsed.port_or_known_default().unwrap_or(443);
    let lookup = Lookups::of(parsed.as_str()).resolve(host, port).await;
    if allow_private_ips {
        // With the opt-out a DNS failure is left to the browser; only a
        // resolved link-local or metadata address is refused.
        if let Ok(addrs) = lookup {
            if addrs.into_iter().any(|a| is_link_local_or_metadata(a.ip())) {
                return Err(ScrapixError::Refused(format!(
                    "{host} resolves to a link-local address"
                )));
            }
        }
        return Ok(());
    }
    let addrs = lookup
        .map_err(|e| ScrapixError::Connection(format!("DNS lookup failed for {host}: {e}")))?;
    if addrs.is_empty() || addrs.iter().any(|a| !is_public_ip(a.ip())) {
        return Err(ScrapixError::Refused(format!(
            "{host} resolves to a non-public address"
        )));
    }
    Ok(())
}

/// URL patterns (`Network.setBlockedURLs`, `*` wildcards) every rendered
/// page is barred from requesting, whatever its options: link-local and
/// cloud metadata IP literals (169.254.0.0/16, which holds the EC2 metadata
/// endpoint 169.254.169.254 and the ECS/Fargate credentials endpoint
/// 169.254.170.2, IPv6 link-local fe80::/10, IPv4-mapped 169.254.x.x, and
/// the EC2 IPv6 metadata endpoint fd00:ec2::254). Chromium matches them
/// against the canonical URL, where decimal, octal or hex IPv4 hosts are
/// already rewritten to dotted quads.
///
/// This is defense in depth for subresources, fetch/XHR and JS navigations
/// the request guard cannot pause. The guard (`PageOptions::guard_requests`,
/// on by default) is the full check, and hostnames that resolve to these
/// ranges are left to it, to the navigation checks and to the network layer.
pub(crate) const LINK_LOCAL_URL_PATTERNS: &[&str] = &[
    "*://169.254.*",
    "*@169.254.*",
    "*://[fe8*",
    "*://[fe9*",
    "*://[fea*",
    "*://[feb*",
    "*://[::ffff:a9fe:*",
    "*://[fd00:ec2::254]*",
];

/// `Network.setBlockedURLs` with its wildcard `urls` list. chromiumoxide
/// 0.9's generated `SetBlockedUrLsParams` only has the newer `urlPatterns`
/// (URLPattern syntax, not these `*` wildcards), so the command is sent as
/// chromiumoxide 0.7 sent it.
#[derive(Debug, Clone, serde::Serialize)]
struct SetBlockedUrls {
    urls: Vec<String>,
}

impl chromiumoxide::Method for SetBlockedUrls {
    fn identifier(&self) -> chromiumoxide::types::MethodId {
        SetBlockedUrLsParams::IDENTIFIER.into()
    }
}

impl chromiumoxide::Command for SetBlockedUrls {
    type Response = SetBlockedUrLsReturns;
}

/// Install [`LINK_LOCAL_URL_PATTERNS`] on `page`. A failure is logged, not
/// fatal: the navigation checks still run on every render.
pub(crate) async fn block_link_local_urls(page: &Page) {
    let params = SetBlockedUrls {
        urls: LINK_LOCAL_URL_PATTERNS
            .iter()
            .map(|p| (*p).to_string())
            .collect(),
    };
    if let Err(e) = page.execute(params).await {
        warn!(error = %e, "Could not block link-local URLs on the page");
    }
}

/// Check the URL the browser ended on after navigating to `requested`
/// (server redirects, meta refresh, JS `location` changes): the same SSRF
/// rules as [`check_render_target`], failing closed with
/// `ScrapixError::Refused` so the content of an internal page is never
/// returned. `requested` itself was checked before navigating, and pages
/// without a network origin (`about:blank`, `chrome-error://`, `data:`)
/// have nothing to check.
///
/// This covers where the main frame landed only. The browser may still have
/// *requested* an internal URL on the way (a redirect hop, a subresource, a
/// fetch/XHR, an iframe, a JS navigation that was redirected again). Those
/// are the request guard's (`PageOptions::guard_requests`, CDP `Fetch`
/// interception of every request, on by default); it
/// still checks DNS separately from the browser's own resolution, so
/// workers that render untrusted pages should also run the browser in a
/// network namespace without access to internal addresses.
pub(crate) async fn check_render_final_url(
    final_url: &str,
    requested: &str,
    allow_private_ips: bool,
) -> Result<()> {
    if final_url == requested {
        return Ok(());
    }
    let parsed = url::Url::parse(final_url)
        .map_err(|e| ScrapixError::Refused(format!("browser ended on an unparsable URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https" | "ws" | "wss") {
        return Ok(());
    }
    check_ssrf_target(&parsed, allow_private_ips)
        .await
        .map_err(|e| match e {
            ScrapixError::Refused(msg) => {
                ScrapixError::Refused(format!("redirected to a refused target: {msg}"))
            }
            // A DNS failure on the final host: we cannot tell it is public.
            other => ScrapixError::Refused(format!(
                "redirected to a target that could not be checked: {other}"
            )),
        })
}

/// Capture a PNG of `page` as it is now.
///
/// Full-page captures use `captureBeyondViewport` with a clip of the
/// document's content size instead of resizing the emulated viewport (as
/// chromiumoxide's `Page::screenshot` does), so the page layout — e.g. a
/// mobile emulation — is not disturbed by the capture. `scale` is the page's
/// device pixels per CSS pixel.
async fn capture_screenshot(page: &Page, opts: ScreenshotOptions, scale: f64) -> Result<Vec<u8>> {
    let _ = page.bring_to_front().await;
    let mut params = CaptureScreenshotParams::builder().format(CaptureScreenshotFormat::Png);
    if opts.full_page {
        let metrics = page
            .layout_metrics()
            .await
            .map_err(|e| CdpError::ScreenshotFailed(format!("layout metrics: {e}")))?;
        let size = metrics.css_content_size;
        let (width, height) = screenshot_size(size.width, size.height, scale);
        if width >= 1.0 && height >= 1.0 {
            params = params.capture_beyond_viewport(true).clip(ClipRect {
                x: 0.0,
                y: 0.0,
                width,
                height,
                scale: 1.0,
            });
        }
    }
    let shot = page
        .execute(params.build())
        .await
        .map_err(|e| CdpError::ScreenshotFailed(e.to_string()))?;
    let data: &str = shot.result.data.as_ref();
    BASE64
        .decode(data)
        .map_err(|e| CdpError::ScreenshotFailed(format!("invalid screenshot data: {e}")).into())
}

/// A request cookie as a CDP `CookieParam`: host-only cookies are scoped to
/// the target URL, domain cookies to their (already validated) domain.
fn browser_cookie(cookie: &RequestCookie, target_url: &str) -> CookieParam {
    let mut param = CookieParam::new(cookie.name.clone(), cookie.value.clone());
    match cookie.normalized_domain() {
        Some(domain) => param.domain = Some(format!(".{domain}")),
        None => param.url = Some(target_url.to_string()),
    }
    param.path = Some(cookie.path.clone().unwrap_or_else(|| "/".to_string()));
    param.secure = cookie.secure;
    param.http_only = cookie.http_only;
    param
}

/// Errors specific to CDP rendering
#[derive(Debug, Error)]
pub enum CdpError {
    #[error("Browser launch failed: {0}")]
    LaunchFailed(String),

    #[error("Navigation failed: {0}")]
    NavigationFailed(String),

    #[error("Page timeout: {0}")]
    Timeout(String),

    #[error("JavaScript execution failed: {0}")]
    JsExecutionFailed(String),

    #[error("Screenshot failed: {0}")]
    ScreenshotFailed(String),

    #[error("Browser connection lost")]
    ConnectionLost,

    #[error("The browser is restarting")]
    Restarting,

    #[error("Pool exhausted")]
    PoolExhausted,
}

impl From<CdpError> for ScrapixError {
    /// Keeps apart what may work another time, which a crawl retries.
    fn from(err: CdpError) -> Self {
        match err {
            CdpError::Timeout(_) => ScrapixError::Timeout(err.to_string()),
            CdpError::ConnectionLost | CdpError::Restarting => {
                ScrapixError::Connection(err.to_string())
            }
            _ => ScrapixError::Crawl(err.to_string()),
        }
    }
}

/// Chrome's network errors that say nothing lasting about the page: the ones
/// the HTTP fetcher reports as connection errors. A certificate, a URL or a
/// response Chrome refuses is not among them.
const TRANSIENT_NET_ERRORS: &[&str] = &[
    "net::ERR_ADDRESS_UNREACHABLE",
    "net::ERR_CONNECTION_",
    "net::ERR_EMPTY_RESPONSE",
    "net::ERR_HTTP2_PING_FAILED",
    "net::ERR_INTERNET_DISCONNECTED",
    "net::ERR_NAME_",
    "net::ERR_NETWORK_",
    "net::ERR_PROXY_CONNECTION_FAILED",
    "net::ERR_SOCKET_NOT_CONNECTED",
    // The egress proxy could not connect.
    "net::ERR_SOCKS_CONNECTION_",
    "net::ERR_TIMED_OUT",
    "net::ERR_TUNNEL_CONNECTION_FAILED",
];

/// The error of a navigation Chrome reports as failed.
pub(crate) fn navigation_error(err: &chromiumoxide::error::CdpError) -> ScrapixError {
    let message = err.to_string();
    if matches!(err, chromiumoxide::error::CdpError::Timeout) {
        CdpError::Timeout(message).into()
    } else if TRANSIENT_NET_ERRORS.iter().any(|e| message.starts_with(e)) {
        ScrapixError::Connection(format!("Navigation failed: {message}"))
    } else {
        CdpError::NavigationFailed(message).into()
    }
}

/// Wait condition for page loading
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WaitUntil {
    /// Wait for load event
    #[default]
    Load,
    /// Wait for DOMContentLoaded event
    DomContentLoaded,
    /// Wait for network to be idle (no requests for 500ms)
    NetworkIdle,
    /// Wait for network to be mostly idle (max 2 requests for 500ms)
    NetworkAlmostIdle,
}

/// Configuration for the CDP renderer
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpConfig {
    /// Path to Chrome/Chromium executable (None = auto-detect)
    #[serde(default)]
    pub executable_path: Option<String>,

    /// Whether to run in headless mode
    #[serde(default = "default_true")]
    pub headless: bool,

    /// Whether to disable GPU acceleration
    #[serde(default = "default_true")]
    pub disable_gpu: bool,

    /// Whether to disable sandbox (required for Docker)
    #[serde(default)]
    pub no_sandbox: bool,

    /// Viewport width
    #[serde(default = "default_viewport_width")]
    pub viewport_width: u32,

    /// Viewport height
    #[serde(default = "default_viewport_height")]
    pub viewport_height: u32,

    /// Page load timeout, whatever a render's own `timeout`
    #[serde(default = "default_timeout")]
    pub timeout: Duration,

    /// Wait condition for page loading
    #[serde(default)]
    pub wait_until: WaitUntil,

    /// Additional wait time after page load (for dynamic content)
    #[serde(default)]
    pub extra_wait: Option<Duration>,

    /// Maximum concurrent pages
    #[serde(default = "default_max_pages")]
    pub max_concurrent_pages: usize,

    /// User agent string
    #[serde(default)]
    pub user_agent: Option<String>,

    /// Do not download images. Like the other `block_*` settings it only
    /// applies to renders that need no pixels: a render that takes a
    /// screenshot, runs actions or sets `PageOptions::load_all_resources`
    /// always loads everything.
    #[serde(default)]
    pub block_images: bool,

    /// Do not download stylesheets. Riskier than the other types: a page
    /// whose scripts wait on styles, or that hides or reveals content with
    /// CSS, can render differently without them.
    #[serde(default)]
    pub block_stylesheets: bool,

    /// Do not download web fonts.
    #[serde(default)]
    pub block_fonts: bool,

    /// Do not download audio and video.
    #[serde(default)]
    pub block_media: bool,

    /// Custom JavaScript to inject before page load
    #[serde(default)]
    pub inject_script: Option<String>,

    /// Proxy server URL
    #[serde(default)]
    pub proxy: Option<String>,

    /// Additional Chrome arguments
    #[serde(default)]
    pub extra_args: Vec<String>,

    /// Allow rendering hosts that resolve to private/internal addresses.
    /// Defaults to `false` (SSRF protection); tests/self-hosting only.
    #[serde(default)]
    pub allow_private_ips: bool,

    /// Largest rendered HTML returned, in bytes; a larger document is an
    /// error.
    #[serde(default = "default_max_html_bytes")]
    pub max_html_bytes: usize,
}

/// Largest message the browser may send, a screenshot aside: the largest HTML
/// (JSON takes up to three times the size of a text that is not ASCII), and
/// at least what a request or an answer of an ordinary page can take.
fn max_message_bytes(config: &CdpConfig) -> u64 {
    let html = (config.max_html_bytes as u64).saturating_mul(3);
    html.saturating_add(1024 * 1024).max(32 * 1024 * 1024)
}

fn default_max_html_bytes() -> usize {
    10 * 1024 * 1024
}
fn default_true() -> bool {
    true
}
fn default_viewport_width() -> u32 {
    1920
}
fn default_viewport_height() -> u32 {
    1080
}
fn default_timeout() -> Duration {
    Duration::from_secs(30)
}
fn default_max_pages() -> usize {
    5
}

impl Default for CdpConfig {
    fn default() -> Self {
        Self {
            executable_path: None,
            headless: true,
            disable_gpu: true,
            no_sandbox: false,
            viewport_width: default_viewport_width(),
            viewport_height: default_viewport_height(),
            timeout: default_timeout(),
            wait_until: WaitUntil::default(),
            extra_wait: None,
            max_concurrent_pages: default_max_pages(),
            user_agent: None,
            block_images: false,
            block_stylesheets: false,
            block_fonts: false,
            block_media: false,
            inject_script: None,
            proxy: None,
            extra_args: Vec::new(),
            allow_private_ips: false,
            max_html_bytes: default_max_html_bytes(),
        }
    }
}

/// Result of rendering a page
#[derive(Debug)]
pub struct RenderResult {
    /// The rendered HTML
    pub html: String,

    /// Final URL after redirects
    pub final_url: String,

    /// HTTP status code
    pub status: u16,

    /// Response headers
    pub headers: HashMap<String, String>,

    /// Content type
    pub content_type: Option<String>,

    /// Screenshot (if requested)
    pub screenshot: Option<Vec<u8>>,

    /// Values of the `execute_javascript` actions, in order, as JSON text
    pub javascript_returns: Vec<Box<serde_json::value::RawValue>>,

    /// Console log messages
    pub console_logs: Vec<String>,

    /// JavaScript errors
    pub js_errors: Vec<String>,

    /// Render duration
    pub render_duration: Duration,
}

/// CDP-based browser renderer
pub struct CdpRenderer {
    /// Shared with the renders in flight: each runs in its own task, which
    /// outlives a caller that went away until its tab is closed.
    inner: Arc<Inner>,
}

struct Inner {
    config: CdpConfig,
    semaphore: Arc<Semaphore>,
    robots_cache: Option<Arc<RobotsCache>>,
    console_logs: Arc<Mutex<Vec<String>>>,
    js_errors: Arc<Mutex<Vec<String>>>,
    /// The browser to render with; `None` from its loss until another one
    /// runs.
    browser: Arc<BrowserSlot>,
    /// The [`keep_running`] task, until the renderer is closed.
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

type BrowserSlot = watch::Sender<Option<Arc<Launched>>>;

/// One browser process and what depends on it. A render keeps the one it
/// started on, so a replaced browser goes away with its last render.
struct Launched {
    /// The connection to the browser, through `_relay`.
    browser: Browser,
    /// The browser's process, killed when dropped.
    process: Browser,
    /// Holds back the messages that are too large.
    _relay: Relay,
    /// Set once the connection is gone, before the commands waiting for an
    /// answer are told.
    lost: Arc<AtomicBool>,
    /// The task that drives the connection.
    handler: AbortHandle,
    /// This browser's own profile directory.
    _profile: ProfileDir,
    /// The way out of what belongs to no render, unless the operator
    /// configured a proxy. Each render has its own (`with_tab`).
    _egress: Option<EgressProxy>,
    /// Identity applied to every page without a per-request user agent:
    /// the browser's UA without "HeadlessChrome", with matching client
    /// hints. `None` when the operator configured a user agent.
    desktop_identity: Option<BrowserIdentity>,
    /// The browser's Chrome major version (for the mobile identity).
    chrome_major: String,
    /// Fingerprint patches for desktop and mobile pages.
    desktop_stealth: String,
    mobile_stealth: String,
}

impl Launched {
    /// Start a browser. The task returned ends when its connection does.
    async fn start(config: &CdpConfig) -> Result<(Self, JoinHandle<()>)> {
        let profile = ProfileDir(unique_user_data_dir());
        // An operator's proxy decides for itself what it connects to.
        let egress = match config.proxy {
            Some(_) => None,
            None => Some(
                EgressProxy::start(config.allow_private_ips, Lookups::new())
                    .await
                    .map_err(|e| CdpError::LaunchFailed(format!("egress proxy: {e}")))?,
            ),
        };
        let browser_config =
            CdpRenderer::build_browser_config(config, &profile.0, egress.as_ref())?;

        // chromiumoxide connects to the browser it launches: that connection
        // is dropped for one through the relay.
        let failed = |e: String| CdpError::LaunchFailed(e);
        let (process, _) = Browser::launch(browser_config)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let relay = Relay::start(process.websocket_address(), max_message_bytes(config))
            .await
            .map_err(|e| failed(format!("relay: {e}")))?;
        let handler_config = HandlerConfig {
            viewport: None,
            ..Default::default()
        };
        let (browser, mut handler) = Browser::connect_with_config(relay.url(), handler_config)
            .await
            .map_err(|e| failed(e.to_string()))?;

        let lost = Arc::new(AtomicBool::new(false));
        let connection_lost = lost.clone();
        let task = tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                match event {
                    Ok(()) => {}
                    // The stream itself never ends on a closed connection.
                    Err(e @ chromiumoxide::error::CdpError::Ws(_)) => {
                        warn!(error = %e, "Browser connection lost");
                        break;
                    }
                    Err(e) => warn!(error = %e, "Browser handler error"),
                }
            }
            connection_lost.store(true, Ordering::Release);
        });
        let mut launched = Self {
            browser,
            process,
            _relay: relay,
            lost,
            handler: task.abort_handle(),
            _profile: profile,
            _egress: egress,
            desktop_identity: None,
            chrome_major: String::new(),
            desktop_stealth: String::new(),
            mobile_stealth: String::new(),
        };

        let browser_ua = launched.browser.user_agent().await.unwrap_or_default();
        launched.desktop_identity = config
            .user_agent
            .is_none()
            .then(|| BrowserIdentity::desktop(&browser_ua));
        launched.chrome_major = chrome_major(&browser_ua).unwrap_or_else(|| "140".to_string());
        launched.desktop_stealth = stealth_script(Some(&BrowserIdentity::desktop(&browser_ua)));
        launched.mobile_stealth =
            stealth_script(Some(&BrowserIdentity::mobile(&launched.chrome_major)));
        Ok((launched, task))
    }

    /// Whether the browser answers a trivial command in time.
    async fn responds(&self) -> bool {
        let answer = tokio::time::timeout(PROBE_TIMEOUT, self.browser.version()).await;
        matches!(answer, Ok(Ok(_)))
    }

    /// Whether the connection to the browser is gone.
    fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire) || self.handler.is_finished()
    }

    /// Give the browser up if it answers nothing at all. One that answers
    /// is left alone, whatever failed: it has other renders.
    async fn give_up_unless_responding(&self) {
        if !self.responds().await && !self.is_lost() {
            warn!("The browser does not answer any more; replacing it");
            self.lost.store(true, Ordering::Release);
            self.handler.abort();
        }
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        self.handler.abort();
    }
}

/// Longest a browser may take to answer a trivial command.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the browser is sent a trivial command: one that hangs answers
/// nothing, and some closed connections are only noticed when written to.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// A browser lost sooner than this counts as a failed launch.
const STABLE_AFTER: Duration = Duration::from_secs(60);

/// Longest wait between two launches.
const MAX_RELAUNCH_DELAY: Duration = Duration::from_secs(30);

/// Longest a tab may take to close before the browser is checked.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long after its `timeout` a render is given up from outside. It ends by
/// itself at its `timeout`, but not while the browser is opening its tab.
const ANSWER_GRACE: Duration = Duration::from_millis(250);

/// Longest a render waits for a browser that is being replaced.
const RESTART_WAIT: Duration = Duration::from_secs(45);

/// How long to wait before the next launch, after `failures` in a row.
fn relaunch_delay(failures: u32) -> Duration {
    match failures {
        0 => Duration::ZERO,
        n => Duration::from_secs(1 << (n - 1).min(10)).min(MAX_RELAUNCH_DELAY),
    }
}

/// Replace the browser of `slot` each time it is lost (`handler` ends). It
/// is the only place that does, so there is never more than one launch.
async fn keep_running(config: CdpConfig, slot: Arc<BrowserSlot>, mut handler: JoinHandle<()>) {
    let mut failures = 0;
    let mut started = Instant::now();
    loop {
        loop {
            tokio::select! {
                _ = &mut handler => break,
                () = tokio::time::sleep(HEARTBEAT_INTERVAL) => {
                    let browser = slot.borrow().clone();
                    if let Some(browser) = browser {
                        // Asked twice: one slow answer is no failure.
                        if !browser.responds().await {
                            browser.give_up_unless_responding().await;
                        }
                    }
                }
            }
        }
        slot.send_replace(None);
        if started.elapsed() >= STABLE_AFTER {
            failures = 0;
        }
        loop {
            tokio::time::sleep(relaunch_delay(failures)).await;
            failures = failures.saturating_add(1);
            match Launched::start(&config).await {
                Ok((browser, task)) => {
                    info!("Browser restarted");
                    handler = task;
                    started = Instant::now();
                    slot.send_replace(Some(Arc::new(browser)));
                    break;
                }
                Err(e) => warn!(error = %e, failures, "Could not restart the browser"),
            }
        }
    }
}

/// A profile directory, removed with its browser.
struct ProfileDir(std::path::PathBuf);

impl Drop for ProfileDir {
    fn drop(&mut self) {
        // Best effort: the browser process may still be exiting.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A fresh, unique profile directory for one browser launch.
///
/// chromiumoxide defaults every browser to the same
/// `$TMPDIR/chromiumoxide-runner` profile, so a second browser on the host
/// (the API and a worker, two workers, parallel tests) fails to start on
/// Chrome's profile lock — and cookies/storage would persist across
/// restarts. Each renderer gets its own directory instead.
fn unique_user_data_dir() -> std::path::PathBuf {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    std::env::temp_dir().join(format!(
        "scrapix-chrome-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        nanos
    ))
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(supervisor) = self.supervisor.lock().take() {
            supervisor.abort();
        }
    }
}

impl CdpRenderer {
    /// Create a new CDP renderer with the given configuration
    pub async fn new(config: CdpConfig, robots_cache: Option<Arc<RobotsCache>>) -> Result<Self> {
        let (browser, handler) = Launched::start(&config).await?;
        let browser = Arc::new(watch::Sender::new(Some(Arc::new(browser))));
        let supervisor = tokio::spawn(keep_running(config.clone(), browser.clone(), handler));
        Ok(Self {
            inner: Arc::new(Inner {
                semaphore: Arc::new(Semaphore::new(config.max_concurrent_pages)),
                config,
                robots_cache,
                console_logs: Arc::new(Mutex::new(Vec::new())),
                js_errors: Arc::new(Mutex::new(Vec::new())),
                browser,
                supervisor: Mutex::new(Some(supervisor)),
            }),
        })
    }

    /// Whether the browser runs now. A lost one is replaced on its own.
    pub fn is_available(&self) -> bool {
        let browser = self.inner.browser.borrow();
        browser.as_ref().is_some_and(|b| !b.is_lost())
    }

    /// Create with default configuration
    pub async fn with_defaults(robots_cache: Option<Arc<RobotsCache>>) -> Result<Self> {
        Self::new(CdpConfig::default(), robots_cache).await
    }

    /// Build browser configuration from our config
    fn build_browser_config(
        config: &CdpConfig,
        user_data_dir: &std::path::Path,
        egress: Option<&EgressProxy>,
    ) -> Result<BrowserConfig> {
        // Our own launch flags instead of chromiumoxide's defaults (which
        // include `--enable-automation`), see `cdp_stealth::LAUNCH_ARGS`.
        let mut builder = BrowserConfig::builder()
            .user_data_dir(user_data_dir)
            .disable_default_args();

        // (Previously ignored: `CHROME_PATH` never reached the launcher.)
        if let Some(ref path) = config.executable_path {
            builder = builder.chrome_executable(path);
        }

        // `with_head()` means *headful*: only use it when headless is off.
        // (This was inverted, which launched a visible browser — or failed
        // to launch at all on display-less servers — when `headless` was
        // requested.)
        if config.headless {
            builder = builder.new_headless_mode();
        } else {
            builder = builder.with_head();
        }

        // No chromiumoxide viewport emulation: it would emulate 800x600
        // *with touch* on every page (a desktop browser reporting touch
        // points is a bot tell). Each page gets desktop metrics of the
        // configured size, or mobile emulation, instead (`render_on_page`).
        builder = builder.viewport(None);

        for (name, value) in Self::launch_flags(config, egress) {
            builder = match value {
                Some(value) => builder.arg((name.as_str(), value.as_str())),
                None => builder.arg(name),
            };
        }
        builder
            .build()
            .map_err(|e| ScrapixError::Crawl(format!("Failed to build browser config: {}", e)))
    }

    /// The browser's command line flags, by name.
    fn launch_flags(
        config: &CdpConfig,
        egress: Option<&EgressProxy>,
    ) -> BTreeMap<String, Option<String>> {
        let mut flags = BTreeMap::new();
        for flag in LAUNCH_ARGS {
            add_flag(&mut flags, flag);
        }
        if config.disable_gpu {
            // Chrome offers no WebGL then. `--enable-unsafe-swiftshader`
            // would, by running the shaders of untrusted pages in a process
            // every render shares.
            add_flag(&mut flags, "--disable-gpu");
        }
        if config.no_sandbox {
            add_flag(&mut flags, "--no-sandbox");
            add_flag(&mut flags, "--disable-setuid-sandbox");
        }
        let (width, height) = (config.viewport_width, config.viewport_height);
        add_flag(&mut flags, &format!("--window-size={width},{height}"));
        if let Some(ref user_agent) = config.user_agent {
            add_flag(&mut flags, &format!("--user-agent={user_agent}"));
        }
        for arg in &config.extra_args {
            add_flag(&mut flags, arg);
        }

        // Everything goes through the operator's proxy, else the egress
        // proxy. Last: no other flag replaces these.
        if let Some(proxy) = config
            .proxy
            .clone()
            .or_else(|| egress.map(EgressProxy::url))
        {
            add_flag(&mut flags, &format!("--proxy-server={proxy}"));
            // WebRTC's UDP goes around a proxy otherwise. The flag's name
            // depends on the browser build.
            for flag in [
                "--webrtc-ip-handling-policy=disable_non_proxied_udp",
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
            ] {
                add_flag(&mut flags, flag);
            }
        }
        if egress.is_some() {
            add_flag(&mut flags, &format!("--proxy-bypass-list={BYPASS_NOTHING}"));
        }
        flags
    }

    /// Render a page and return the result
    #[instrument(skip(self), fields(url = %url))]
    pub async fn render(&self, url: &str) -> Result<RenderResult> {
        self.render_page(url, &PageOptions::default()).await
    }

    /// Render a page after the SSRF check and (unless `req.respect_robots`
    /// is `Some(false)`) the robots.txt check, applying the per-page options
    /// (user agent, headers, screenshot, ...) to the page only.
    ///
    /// Dropping the returned future stops the render. Its tab and context
    /// are still closed, and its browser slot is freed only after that; the
    /// caller never waits for it.
    #[instrument(skip(self, req), fields(url = %url))]
    pub async fn render_page(&self, url: &str, req: &PageOptions) -> Result<RenderResult> {
        let inner = &self.inner;
        let robots = if req.respect_robots == Some(false) {
            None
        } else {
            inner.robots_cache.as_deref()
        };
        let mut deadline = req.timeout.map(|t| tokio::time::Instant::now() + t);
        let check = check_render_target(url, inner.config.allow_private_ips, robots);
        match deadline {
            Some(deadline) if !req.timeout_after_slot => tokio::time::timeout_at(deadline, check)
                .await
                .map_err(|_| render_timed_out(req))?,
            _ => check.await,
        }?;

        // Acquire semaphore
        let acquire = inner.semaphore.clone().acquire_owned();
        let permit = match deadline {
            Some(deadline) if !req.timeout_after_slot => tokio::time::timeout_at(deadline, acquire)
                .await
                .map_err(|_| render_timed_out(req))?,
            _ => acquire.await,
        };
        let permit = permit.map_err(|_| CdpError::PoolExhausted)?;
        if req.timeout_after_slot {
            deadline = req.timeout.map(|t| tokio::time::Instant::now() + t);
        }

        // The tab lives in a task of its own, so that a caller dropping
        // this future cannot skip its cleanup. `result` going away is what
        // tells the task to stop.
        let (answer, result) = oneshot::channel();
        let render =
            inner
                .clone()
                .render_in_tab(url.to_string(), req.clone(), deadline, permit, answer);
        tokio::spawn(render.in_current_span());
        let result = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline + ANSWER_GRACE, result)
                .await
                .map_err(|_| render_timed_out(req))?,
            None => result.await,
        };
        result.unwrap_or_else(|_| Err(ScrapixError::Crawl("Render task failed".to_string())))
    }

    /// Render a page and take a full-page screenshot of it (one page load:
    /// the screenshot shows exactly the document whose HTML is returned).
    pub async fn render_with_screenshot(&self, url: &str) -> Result<RenderResult> {
        self.render_page(
            url,
            &PageOptions {
                screenshot: Some(ScreenshotOptions { full_page: true }),
                ..Default::default()
            },
        )
        .await
    }

    /// Execute JavaScript on a page and return the result
    pub async fn execute_script(&self, url: &str, script: &str) -> Result<serde_json::Value> {
        // Same path as any render: SSRF-checked navigation, request guard,
        // and the action timeouts.
        let mut result = self
            .render_page(
                url,
                &PageOptions {
                    actions: vec![Action::ExecuteJavascript {
                        script: script.to_string(),
                    }],
                    ..Default::default()
                },
            )
            .await?;
        match result.javascript_returns.pop() {
            Some(value) => Ok(serde_json::from_str(value.get())?),
            None => Ok(serde_json::Value::Null),
        }
    }

    /// Fetch a CrawlUrl and return a RawPage
    #[instrument(skip(self), fields(url = %url.url))]
    pub async fn fetch(&self, url: &CrawlUrl) -> Result<RawPage> {
        self.fetch_with_options(url, &FetchOptions::default()).await
    }

    /// Fetch a CrawlUrl with per-job options: `user_agent` and
    /// `extra_headers` are applied to this page via CDP, and
    /// `respect_robots == Some(false)` skips robots.txt (the SSRF check
    /// always runs).
    ///
    /// A per-job `proxy` cannot be honored by the shared browser, so it is
    /// refused ([`BROWSER_PROXY_UNSUPPORTED`]) rather than silently ignored.
    ///
    /// The headers go to the page's own host and to `header_domains` only.
    pub async fn fetch_with_options(
        &self,
        url: &CrawlUrl,
        options: &FetchOptions,
    ) -> Result<RawPage> {
        if options.proxy.is_some() {
            return Err(ScrapixError::Config(BROWSER_PROXY_UNSUPPORTED.to_string()));
        }
        let req = PageOptions {
            user_agent: options.user_agent.clone(),
            extra_headers: options.extra_headers.clone(),
            header_domains: options.header_domains.clone(),
            respect_robots: options.respect_robots,
            ..Default::default()
        };
        let result = self.render_page(&url.url, &req).await?;
        Ok(Self::raw_page(url, result))
    }

    /// Convert a render into the crawler's `RawPage`.
    pub fn raw_page(url: &CrawlUrl, result: RenderResult) -> RawPage {
        RawPage {
            url: url.url.clone(),
            final_url: scrapix_core::crawl_scope::keep_https(&url.url, &result.final_url),
            status: result.status,
            headers: result.headers,
            html: result.html,
            content_type: result.content_type,
            js_rendered: true,
            fetched_at: Utc::now(),
            fetch_duration_ms: result.render_duration.as_millis() as u64,
        }
    }

    /// Close the browser and wait for its process to exit (dropping the
    /// renderer only kills it in the background). A browser that does not
    /// close within 2s is killed, and so are the renders still running (or
    /// closing their tab) after 2s.
    pub async fn close(self) {
        let inner = &self.inner;
        // First: the browser must not be replaced.
        let supervisor = inner.supervisor.lock().take();
        if let Some(supervisor) = supervisor {
            supervisor.abort();
            let _ = supervisor.await;
        }
        let slots = u32::try_from(inner.config.max_concurrent_pages).unwrap_or(u32::MAX);
        let _ =
            tokio::time::timeout(Duration::from_secs(2), inner.semaphore.acquire_many(slots)).await;
        let Some(launched) = inner.browser.send_replace(None) else {
            return;
        };
        let mut launched = match Arc::try_unwrap(launched) {
            Ok(launched) => launched,
            Err(launched) => {
                // A render is stuck: ask the browser to exit under it.
                let _ = launched.browser.execute(CloseBrowserParams {}).await;
                return;
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), launched.browser.close()).await;
        let process = &mut launched.process;
        if tokio::time::timeout(Duration::from_secs(2), process.wait())
            .await
            .is_err()
        {
            let _ = process.kill().await;
            let _ = process.wait().await;
        }
    }

    /// Get the current configuration
    pub fn config(&self) -> &CdpConfig {
        &self.inner.config
    }
}

/// Add a `--name` or `--name=value` flag to `flags`, without its dashes:
/// chromiumoxide writes them itself, and Chrome ignores a flag that has them
/// twice. The last value of a flag counts, but lists of features add up.
fn add_flag(flags: &mut BTreeMap<String, Option<String>>, flag: &str) {
    let flag = flag.trim_start_matches('-');
    let (name, value) = match flag.split_once('=') {
        Some((name, value)) => (name, Some(value.to_string())),
        None => (flag, None),
    };
    let value = match (flags.get(name), value) {
        (Some(Some(earlier)), Some(value)) if name.ends_with("-features") => {
            Some(format!("{earlier},{value}"))
        }
        (_, value) => value,
    };
    flags.insert(name.to_string(), value);
}

/// The error of a render that ran past its `timeout`.
fn render_timed_out(req: &PageOptions) -> ScrapixError {
    ScrapixError::Timeout(format!(
        "rendering took longer than {} ms",
        req.timeout.unwrap_or_default().as_millis()
    ))
}

/// A render's browser context, and the tab in it, to be closed.
struct OpenTab {
    browser: Arc<Launched>,
    context: BrowserContextId,
    page: Option<Page>,
}

impl OpenTab {
    async fn close(self) {
        let Self {
            browser,
            context,
            page,
        } = self;
        // Disposing the context closes every tab in it, popups included,
        // without running their `beforeunload` handlers.
        let close = async {
            if let Err(e) = browser.browser.dispose_browser_context(context).await {
                warn!(error = %e, "Could not dispose of a render's browser context");
                if let Some(page) = page {
                    let _ = page.close().await;
                }
            }
        };
        if tokio::time::timeout(CLOSE_TIMEOUT, close).await.is_err() {
            warn!("Closing a render's tab takes too long");
            browser.give_up_unless_responding().await;
        }
    }
}

impl Inner {
    /// Open a tab, render `url` in it, send the result to `answer` and close
    /// the tab, whatever happens in between: an error, `deadline`, or the
    /// caller going away. `permit` is held until the tab and its context are
    /// gone, so the tabs open at any time never exceed the renderer's slots.
    async fn render_in_tab(
        self: Arc<Self>,
        url: String,
        req: PageOptions,
        deadline: Option<tokio::time::Instant>,
        permit: OwnedSemaphorePermit,
        mut answer: oneshot::Sender<Result<RenderResult>>,
    ) {
        let (result, tab) = self.with_tab(&url, &req, deadline, &mut answer).await;
        let _ = answer.send(result);
        if let Some(tab) = tab {
            tab.close().await;
        }
        // In this order: `CdpRenderer::close` takes every permit, then
        // expects to be the last one holding the browser.
        drop(self);
        drop(permit);
    }

    /// The browser that runs now, or the next one when it was lost: at most
    /// [`RESTART_WAIT`], and not past `deadline`.
    async fn running_browser(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Arc<Launched>> {
        let mut browser = self.browser.subscribe();
        let limit = tokio::time::Instant::now() + RESTART_WAIT;
        let limit = deadline.map_or(limit, |deadline| deadline.min(limit));
        let running = browser.wait_for(|b| b.as_ref().is_some_and(|b| !b.is_lost()));
        let browser = match tokio::time::timeout_at(limit, running).await {
            Ok(Ok(browser)) => browser.clone(),
            _ => None,
        };
        browser.ok_or_else(|| CdpError::Restarting.into())
    }

    async fn with_tab(
        &self,
        url: &str,
        req: &PageOptions,
        deadline: Option<tokio::time::Instant>,
        answer: &mut oneshot::Sender<Result<RenderResult>>,
    ) -> (Result<RenderResult>, Option<OpenTab>) {
        let browser = tokio::select! {
            browser = self.running_browser(deadline) => browser,
            () = answer.closed() => Err(ScrapixError::Crawl("render cancelled".to_string())),
        };
        let browser = match browser {
            Ok(browser) => browser,
            Err(e) => return (Err(e), None),
        };
        let (result, tab) = self.with_tab_of(&browser, url, req, deadline, answer).await;
        let result = match result {
            // Whatever the render ran into, it is not the page's fault.
            Err(e) if browser.is_lost() && !matches!(e, ScrapixError::Refused(_)) => {
                debug!(url, error = %e, "Render lost with its browser");
                Err(CdpError::ConnectionLost.into())
            }
            result => result,
        };
        (result, tab)
    }

    /// Render in a new tab, returned to be closed.
    async fn with_tab_of(
        &self,
        browser: &Arc<Launched>,
        url: &str,
        req: &PageOptions,
        deadline: Option<tokio::time::Instant>,
        answer: &mut oneshot::Sender<Result<RenderResult>>,
    ) -> (Result<RenderResult>, Option<OpenTab>) {
        let start = Instant::now();

        // Every render gets a browser context of its own (cookies, storage,
        // cache), so nothing it sets or receives is visible to another one:
        // the browser is shared by every project. The same goes for the egress
        // proxy: no page can use up another one's connections, and none of
        // them outlives its render.
        let mut new_context = CreateBrowserContextParams::default();
        let lookups = Lookups::of(url);
        let egress = match self.config.proxy {
            Some(_) => None,
            None => {
                match EgressProxy::start(self.config.allow_private_ips, lookups.clone()).await {
                    Ok(egress) => Some(egress),
                    Err(e) => {
                        let e = CdpError::LaunchFailed(format!("egress proxy: {e}"));
                        return (Err(e.into()), None);
                    }
                }
            }
        };
        if let Some(egress) = &egress {
            new_context.proxy_server = Some(egress.url());
            new_context.proxy_bypass_list = Some(BYPASS_NOTHING.to_string());
        }
        // Not cut short at `deadline`: a context or a tab the browser makes
        // late must still be closed.
        let context = match browser.browser.create_browser_context(new_context).await {
            Ok(context) => context,
            Err(e) => {
                browser.give_up_unless_responding().await;
                let e = ScrapixError::Connection(format!("Failed to create browser context: {e}"));
                return (Err(e), None);
            }
        };
        let mut new_tab = CreateTargetParams::new("about:blank");
        new_tab.browser_context_id = Some(context.clone());

        let (result, page) = match browser.browser.new_page(new_tab).await {
            Ok(page) => {
                let render = self.render_on_page(browser, &page, url, req, lookups, start);
                let render = async {
                    match deadline {
                        Some(deadline) => tokio::time::timeout_at(deadline, render)
                            .await
                            .unwrap_or_else(|_| Err(render_timed_out(req))),
                        None => render.await,
                    }
                };
                let result = tokio::select! {
                    result = render => result,
                    () = answer.closed() => {
                        debug!(url, "Render dropped by its caller; closing its tab");
                        Err(ScrapixError::Crawl("render cancelled".to_string()))
                    }
                };
                (result, Some(page))
            }
            Err(e) => {
                browser.give_up_unless_responding().await;
                let e = ScrapixError::Connection(format!("Failed to create page: {e}"));
                (Err(e), None)
            }
        };

        // The page is read: its connections end here, however long the
        // browser takes to close it.
        drop(egress);
        let tab = OpenTab {
            browser: browser.clone(),
            context,
            page,
        };
        (result, Some(tab))
    }

    /// Set the tab up, load `url` in it, run the actions and capture the
    /// document it ends on.
    async fn render_on_page(
        &self,
        browser: &Launched,
        page: &Page,
        url: &str,
        req: &PageOptions,
        lookups: Lookups,
        start: Instant,
    ) -> Result<RenderResult> {
        let main_frame = page
            .mainframe()
            .await
            .map_err(|e| CdpError::NavigationFailed(e.to_string()))?
            .ok_or_else(|| CdpError::NavigationFailed("the tab has no main frame".to_string()))?;

        // Page setup. Each step sets a separate piece of page state (init
        // scripts, blocked URLs, request interception, user agent, device
        // metrics, cookies), none reads what another wrote,
        // and all of them are awaited before the navigation, so they are
        // sent together instead of one round trip after the other. Steps
        // whose order matters stay serial inside their own future (the
        // stealth script before `inject_script`, metrics before touch).
        let blocked = self.blocked_resources(req);
        let guard_requests = req.guard_requests;
        let headers = SiteHeaders::new(url, &req.extra_headers, &req.header_domains);
        let has_headers = headers.is_some();
        let interception = async {
            if !guard_requests && !has_headers && !blocked.any() {
                return Ok(None);
            }
            let guard_mode = guard_requests.then_some(self.config.allow_private_ips);
            match install_request_interception(
                page,
                &main_frame,
                guard_mode,
                lookups,
                blocked,
                headers,
            )
            .await
            {
                Ok(interception) => Ok(Some(interception)),
                // The guard is a security check: fail closed. A page asked
                // for without its headers is another page.
                Err(e) if guard_requests || has_headers => {
                    Err(ScrapixError::from(CdpError::NavigationFailed(e)))
                }
                // Blocking alone is an optimization: render without it.
                Err(e) => {
                    warn!(error = %e, "Could not block subresources on the page");
                    Ok(None)
                }
            }
        };
        // Per-job user agent and device, set on this page only (the
        // browser is shared by every job on the worker).
        let identity = async {
            if let Some(ua) = req.user_agent.as_deref() {
                page.set_user_agent(ua.to_string())
                    .await
                    .map_err(|e| CdpError::NavigationFailed(format!("set user agent: {e}")))?;
            } else if req.mobile {
                BrowserIdentity::mobile(&browser.chrome_major)
                    .apply(page)
                    .await
                    .map_err(CdpError::NavigationFailed)?;
            } else if let Some(identity) = &browser.desktop_identity {
                identity
                    .apply(page)
                    .await
                    .map_err(CdpError::NavigationFailed)?;
            }
            Ok::<(), ScrapixError>(())
        };
        let device = async {
            if req.mobile {
                emulate_mobile(page)
                    .await
                    .map_err(CdpError::NavigationFailed)?;
            } else {
                emulate_desktop(
                    page,
                    self.config.viewport_width,
                    self.config.viewport_height,
                )
                .await
                .map_err(CdpError::NavigationFailed)?;
            }
            Ok::<(), ScrapixError>(())
        };
        let cookies = async {
            if !req.cookies.is_empty() {
                let cookies = req
                    .cookies
                    .iter()
                    .map(|c| browser_cookie(c, url))
                    .collect::<Vec<_>>();
                page.execute(SetCookiesParams::new(cookies))
                    .await
                    .map_err(|e| CdpError::NavigationFailed(format!("set cookies: {e}")))?;
            }
            Ok::<(), ScrapixError>(())
        };
        let responses = DocumentResponses::watch(page, main_frame.clone());
        let (scripts, (), responses, interception, identity, device, cookies) = tokio::join!(
            self.setup_page(browser, page, req.mobile),
            block_link_local_urls(page),
            responses,
            interception,
            identity,
            device,
            cookies,
        );
        scripts?;
        let responses = responses.map_err(CdpError::NavigationFailed)?;
        // Kept until the page is captured: a request paused by an
        // interception nobody answers is never sent.
        let interception = interception?;
        identity?;
        device?;
        cookies?;

        // Navigate to URL
        let load_deadline = tokio::time::Instant::now() + self.config.timeout;
        let refused = async {
            match interception.as_ref() {
                Some(interception) => interception.document_refused().await,
                None => std::future::pending().await,
            }
        };
        let navigation = tokio::select! {
            biased;
            // A page sent to a refused target while it loads never finishes
            // that navigation.
            host = refused => {
                return Err(ScrapixError::Refused(format!(
                    "redirected to a refused target: {host}"
                )))
            }
            navigation = navigate(page, url, load_deadline) => navigation,
        };
        if let Err(e) = navigation {
            // Chrome fails the navigation of an error response without a
            // body. It is still the site's answer: an empty page.
            let answer = responses.last().and_then(|r| {
                let status = r.status.filter(|status| *status >= 400)?;
                Some((r, status))
            });
            let Some((response, status)) = answer else {
                return Err(navigation_error(&e));
            };
            check_render_final_url(&response.url, url, self.config.allow_private_ips).await?;
            return Ok(RenderResult {
                html: String::new(),
                status,
                content_type: response.content_type(),
                final_url: response.url,
                headers: response.headers,
                screenshot: None,
                javascript_returns: Vec::new(),
                console_logs: Vec::new(),
                js_errors: Vec::new(),
                render_duration: start.elapsed(),
            });
        }

        // Wait for page load based on configuration.
        self.wait_for_page(page, load_deadline).await?;

        // Extra wait if configured
        if let Some(extra_wait) = self.config.extra_wait {
            tokio::time::sleep(extra_wait).await;
        }

        // Page actions; before the first and after each one the page must be
        // on a public target (a script or a click may have navigated).
        let javascript_returns = if req.actions.is_empty() {
            Vec::new()
        } else {
            let allow_private_ips = self.config.allow_private_ips;
            let current = page
                .url()
                .await
                .map_err(|e| CdpError::NavigationFailed(e.to_string()))?
                .unwrap_or_else(|| url.to_string());
            check_render_final_url(&current, url, allow_private_ips).await?;
            let budget = req.actions_budget.unwrap_or(ACTIONS_BUDGET);
            execute_actions(page, &req.actions, budget, || async move {
                let current = page
                    .url()
                    .await
                    .map_err(|e| e.to_string())?
                    .unwrap_or_default();
                check_render_final_url(&current, url, allow_private_ips)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|f| ScrapixError::Action {
                index: f.index,
                action: f.action.to_string(),
                message: f.message,
            })?
        };

        let scale = if req.mobile { MOBILE_SCALE } else { 1.0 };
        // Read the page once, then check the URL that was read: nothing the
        // page does during the check can change what is returned.
        let snapshot = capture_snapshot(
            page,
            req.screenshot,
            scale,
            &self.config,
            &req.browser_projection,
        )
        .await?;
        let final_url = snapshot.url;
        check_render_final_url(&final_url, url, self.config.allow_private_ips).await?;
        if final_url.starts_with("chrome-error:") {
            return Err(CdpError::NavigationFailed(
                "the page navigated to a URL that could not be loaded".to_string(),
            )
            .into());
        }

        // Status, headers and content type of that document's response. A
        // page without one is an error, never a 200.
        let response = responses.for_document(&snapshot.loader_id).await;
        let Some((response, status)) = response.and_then(|r| r.status.map(|status| (r, status)))
        else {
            return Err(CdpError::NavigationFailed(
                "the browser reported no HTTP response for the page".to_string(),
            )
            .into());
        };
        let content_type = response
            .content_type()
            .or(snapshot.content_type)
            .or_else(|| Some("text/html".to_string()));
        let headers = response.headers;

        // Collect console logs and errors
        let console_logs = std::mem::take(&mut *self.console_logs.lock());
        let js_errors = std::mem::take(&mut *self.js_errors.lock());

        let render_duration = start.elapsed();

        debug!(
            duration_ms = render_duration.as_millis(),
            final_url = %final_url,
            status = status,
            "Page rendered"
        );

        Ok(RenderResult {
            html: snapshot.html,
            final_url,
            status,
            headers,
            content_type,
            screenshot: snapshot.screenshot,
            javascript_returns,
            console_logs,
            js_errors,
            render_duration,
        })
    }

    /// The subresource types this render does not download: the renderer's
    /// `block_*` settings, unless the render needs pixels (a screenshot),
    /// depends on the page's layout (actions: a click lands on an element's
    /// box, a scroll on the page's height) or asks for everything
    /// (`PageOptions::load_all_resources`).
    fn blocked_resources(&self, req: &PageOptions) -> BlockedResources {
        if req.screenshot.is_some() || !req.actions.is_empty() || req.load_all_resources {
            return BlockedResources::default();
        }
        BlockedResources {
            images: self.config.block_images,
            stylesheets: self.config.block_stylesheets,
            fonts: self.config.block_fonts,
            media: self.config.block_media,
        }
    }

    /// Setup page with configured options
    async fn setup_page(&self, browser: &Launched, page: &Page, mobile: bool) -> Result<()> {
        // Fingerprint patches, before any page script (every page).
        let stealth = if mobile {
            &browser.mobile_stealth
        } else {
            &browser.desktop_stealth
        };
        page.evaluate_on_new_document(stealth.as_str())
            .await
            .map_err(|e| CdpError::JsExecutionFailed(format!("stealth script: {e}")))?;

        // Inject script if configured
        if let Some(ref script) = self.config.inject_script {
            page.evaluate_on_new_document(script.clone())
                .await
                .map_err(|e| CdpError::JsExecutionFailed(e.to_string()))?;
        }

        Ok(())
    }

    /// Wait for page to load based on configuration
    async fn wait_for_page(&self, page: &Page, deadline: tokio::time::Instant) -> Result<()> {
        let (label, settle) = match self.config.wait_until {
            WaitUntil::Load => ("Page load timeout", false),
            // DOMContentLoaded is typically faster
            WaitUntil::DomContentLoaded => ("DOMContentLoaded timeout", false),
            // Wait for navigation then additional time for network
            WaitUntil::NetworkIdle | WaitUntil::NetworkAlmostIdle => ("Navigation timeout", true),
        };
        tokio::time::timeout_at(deadline, page.wait_for_navigation_response())
            .await
            .map_err(|_| CdpError::Timeout(label.to_string()))?
            .map_err(|e| navigation_error(&e))?;
        if settle {
            // Additional wait for network to settle
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        Ok(())
    }
}

/// Trait implementation for the core Fetcher trait
#[async_trait]
impl scrapix_core::traits::Fetcher for CdpRenderer {
    async fn fetch(&self, url: &CrawlUrl) -> Result<RawPage> {
        CdpRenderer::fetch(self, url).await
    }

    async fn is_allowed(&self, url: &str) -> Result<bool> {
        if let Some(ref cache) = self.inner.robots_cache {
            cache.is_allowed(url).await
        } else {
            Ok(true)
        }
    }

    async fn get_crawl_delay(&self, domain: &str) -> Result<Option<u64>> {
        if let Some(ref cache) = self.inner.robots_cache {
            cache.get_crawl_delay(domain).await
        } else {
            Ok(None)
        }
    }
}

/// Builder for CdpRenderer
pub struct CdpRendererBuilder {
    config: CdpConfig,
    robots_cache: Option<Arc<RobotsCache>>,
}

impl CdpRendererBuilder {
    pub fn new() -> Self {
        Self {
            config: CdpConfig::default(),
            robots_cache: None,
        }
    }

    pub fn executable_path(mut self, path: impl Into<String>) -> Self {
        self.config.executable_path = Some(path.into());
        self
    }

    pub fn headless(mut self, headless: bool) -> Self {
        self.config.headless = headless;
        self
    }

    pub fn no_sandbox(mut self, no_sandbox: bool) -> Self {
        self.config.no_sandbox = no_sandbox;
        self
    }

    pub fn viewport(mut self, width: u32, height: u32) -> Self {
        self.config.viewport_width = width;
        self.config.viewport_height = height;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.timeout = timeout;
        self
    }

    pub fn wait_until(mut self, wait: WaitUntil) -> Self {
        self.config.wait_until = wait;
        self
    }

    pub fn extra_wait(mut self, duration: Duration) -> Self {
        self.config.extra_wait = Some(duration);
        self
    }

    pub fn max_concurrent_pages(mut self, max: usize) -> Self {
        self.config.max_concurrent_pages = max;
        self
    }

    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.config.user_agent = Some(user_agent.into());
        self
    }

    pub fn block_images(mut self, block: bool) -> Self {
        self.config.block_images = block;
        self
    }

    pub fn block_stylesheets(mut self, block: bool) -> Self {
        self.config.block_stylesheets = block;
        self
    }

    pub fn block_fonts(mut self, block: bool) -> Self {
        self.config.block_fonts = block;
        self
    }

    pub fn block_media(mut self, block: bool) -> Self {
        self.config.block_media = block;
        self
    }

    pub fn inject_script(mut self, script: impl Into<String>) -> Self {
        self.config.inject_script = Some(script.into());
        self
    }

    pub fn proxy(mut self, proxy: impl Into<String>) -> Self {
        self.config.proxy = Some(proxy.into());
        self
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.config.extra_args.push(arg.into());
        self
    }

    /// Allow rendering hosts that resolve to private addresses (tests only).
    pub fn allow_private_ips(mut self, allow: bool) -> Self {
        self.config.allow_private_ips = allow;
        self
    }

    /// Largest rendered HTML returned (see [`CdpConfig::max_html_bytes`]).
    pub fn max_html_bytes(mut self, max: usize) -> Self {
        self.config.max_html_bytes = max;
        self
    }

    pub fn robots_cache(mut self, cache: Arc<RobotsCache>) -> Self {
        self.robots_cache = Some(cache);
        self
    }

    pub async fn build(self) -> Result<CdpRenderer> {
        CdpRenderer::new(self.config, self.robots_cache).await
    }
}

impl Default for CdpRendererBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_are_guarded_by_default() {
        assert!(PageOptions::default().guard_requests);
    }

    /// A renderer on `SCRAPIX_TEST_CHROME` (see `tests/cdp_browser.rs`),
    /// `None` when it is not set.
    async fn test_renderer(slots: usize) -> Option<CdpRenderer> {
        let chrome = std::env::var("SCRAPIX_TEST_CHROME")
            .ok()
            .filter(|s| !s.is_empty())?;
        let mut builder = CdpRendererBuilder::new()
            .allow_private_ips(true)
            .max_concurrent_pages(slots);
        if chrome != "1" {
            builder = builder.executable_path(chrome);
        }
        Some(builder.build().await.expect("launch test browser"))
    }

    /// The browser `renderer` runs now.
    fn running(renderer: &CdpRenderer) -> Arc<Launched> {
        let browser = renderer.inner.browser.borrow().clone();
        browser.expect("a running browser")
    }

    /// Stop the egress proxy of the browser itself.
    fn drop_browser_proxy(renderer: &CdpRenderer) {
        renderer.inner.browser.send_modify(|browser| {
            let browser = browser.as_mut().and_then(Arc::get_mut);
            browser.expect("no render runs")._egress = None;
        });
    }

    /// Tabs and browser contexts open in the browser.
    async fn open_tabs_and_contexts(renderer: &CdpRenderer) -> (usize, usize) {
        use chromiumoxide::cdp::browser_protocol::target::{
            GetBrowserContextsParams, GetTargetsParams,
        };
        let launched = running(renderer);
        let browser = &launched.browser;
        let targets = browser.execute(GetTargetsParams::default()).await.unwrap();
        let contexts = browser
            .execute(GetBrowserContextsParams::default())
            .await
            .unwrap();
        (
            targets
                .result
                .target_infos
                .iter()
                .filter(|t| t.r#type == "page")
                .count(),
            contexts.result.browser_context_ids.len(),
        )
    }

    /// Dropping a render (a client that disconnects, an aborted job) closes
    /// its tab and its context, and the slot is free only once they are
    /// gone: with one slot there is never a second tab.
    #[tokio::test]
    async fn a_dropped_render_closes_its_tab_before_freeing_its_slot() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let Some(renderer) = test_renderer(1).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        let renderer = Arc::new(renderer);
        let server = MockServer::start().await;
        let base = server.uri().replace("127.0.0.1", "localhost");
        Mock::given(path("/slow"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "<html><body>slow<script src='/slow.js'></script></body></html>",
                "text/html",
            ))
            .mount(&server)
            .await;
        Mock::given(path("/slow.js"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(20)))
            .mount(&server)
            .await;
        Mock::given(path("/fast"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("<html><body>fast</body></html>", "text/html"),
            )
            .mount(&server)
            .await;

        let before = open_tabs_and_contexts(&renderer).await;
        for _ in 0..3 {
            let task = tokio::spawn({
                let renderer = renderer.clone();
                let url = format!("{base}/slow");
                async move { renderer.render(&url).await }
            });
            // Until the tab is open and loading.
            let started = Instant::now();
            while open_tabs_and_contexts(&renderer).await.0 <= before.0 {
                assert!(started.elapsed() < Duration::from_secs(10), "no tab opened");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(renderer.inner.semaphore.available_permits(), 0);

            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());

            // The slot comes back, and by then the tab is gone.
            let slot =
                tokio::time::timeout(Duration::from_secs(10), renderer.inner.semaphore.acquire())
                    .await
                    .expect("the slot is freed")
                    .unwrap();
            assert_eq!(open_tabs_and_contexts(&renderer).await, before);
            drop(slot);
            let result = renderer.render(&format!("{base}/fast")).await.unwrap();
            assert!(result.html.contains("fast"));
        }
        Arc::try_unwrap(renderer).ok().unwrap().close().await;
    }

    /// The ways a page can send a request to `URL`, by name.
    const REQUEST_KINDS: &[(&str, &str)] = &[
        ("img", "new Image().src = URL"),
        ("fetch", "fetch(URL).catch(() => 0)"),
        ("beacon", "navigator.sendBeacon(URL)"),
        ("ws", "new WebSocket(URL.replace('http', 'ws'))"),
        (
            "iframe",
            "document.body.appendChild(document.createElement('iframe')).src = URL",
        ),
        (
            "prefetch",
            "document.head.appendChild(Object.assign(document.createElement('link'), \
             { rel: 'prefetch', href: URL }))",
        ),
        ("worker", "new Worker('/fetch.js?' + URL)"),
        ("shared-worker", "new SharedWorker('/fetch.js?' + URL)"),
        // Its script only: a service worker never runs under automation.
        (
            "service-worker",
            "navigator.serviceWorker.register(URL).catch(() => 0)",
        ),
        (
            "cross-site-frame",
            "document.body.appendChild(document.createElement('iframe')).src = \
             location.origin.replace('localhost', 'other.localhost') + '/frame?' + URL",
        ),
    ];

    /// A page that asks for `{base}/{way}` in every way of [`REQUEST_KINDS`].
    fn page_asking_for(base: &str) -> String {
        let scripts: String = REQUEST_KINDS
            .iter()
            .map(|(way, code)| {
                let code = code.replace("URL", &format!("'{base}/{way}'"));
                format!("<script>{code}</script>")
            })
            .collect();
        format!("<!doctype html><html><head></head><body><p>own page</p>{scripts}</body></html>")
    }

    /// Paths under `prefix` the server was asked for.
    async fn asked_for(server: &wiremock::MockServer, prefix: &str) -> Vec<String> {
        let requests = server.received_requests().await.unwrap_or_default();
        requests
            .iter()
            .map(|r| r.url.path().to_string())
            .filter(|p| p.starts_with(prefix))
            .collect()
    }

    /// No render reaches a non-public address, whichever way its page asks:
    /// neither with the requests the page's guard sees nor with those only
    /// the egress proxy does. All of them go through the render's own proxy:
    /// they still reach what they may once the browser's own one is gone.
    #[tokio::test]
    async fn default_renders_reach_no_internal_address() {
        use wiremock::matchers::{path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let Some(renderer) = test_renderer(2).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        for browser_proxy in [true, false] {
            if !browser_proxy {
                drop_browser_proxy(&renderer);
            }
            let server = MockServer::start().await;
            // Every "internal" path, addressed by raw loopback IP (never public).
            let internal = server.uri();
            let port = server.address().port();
            let base = format!("http://localhost:{port}");
            let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let udp_port = udp.local_addr().unwrap().port();
            Mock::given(path_regex("^/(internal|public)/"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("access-control-allow-origin", "*")
                        .set_body_raw("top-secret", "text/html"),
                )
                .mount(&server)
                .await;
            let fetch = "fetch(location.search.slice(1)).catch(() => 0)";
            for (route, body, mime) in [
                ("/fetch.js", fetch.to_string(), "application/javascript"),
                ("/frame", format!("<script>{fetch}</script>"), "text/html"),
                (
                    "/internal-page",
                    page_asking_for(&format!("{internal}/internal")).replace(
                        "</body>",
                        &format!(
                            "<form id='f' method='post' target='_blank' \
                         action='{internal}/internal/form'></form><script>\
                         const rtc = new RTCPeerConnection(\
                         {{ iceServers: [{{ urls: 'stun:127.0.0.1:{udp_port}' }}] }});\
                         rtc.createDataChannel('c');\
                         rtc.createOffer().then(o => rtc.setLocalDescription(o));\
                         document.getElementById('f').submit();</script></body>"
                        ),
                    ),
                    "text/html",
                ),
                (
                    "/public-page",
                    page_asking_for(&format!("{base}/public")),
                    "text/html",
                ),
                (
                    "/form",
                    format!(
                        "<html><body><form id='f' method='post' action='{internal}/internal/form'>\
                     </form><script>document.getElementById('f').submit()</script></body></html>"
                    ),
                    "text/html",
                ),
            ] {
                Mock::given(path(route))
                    .respond_with(ResponseTemplate::new(200).set_body_raw(body, mime))
                    .mount(&server)
                    .await;
            }
            let waiting = PageOptions {
                actions: vec![Action::Wait {
                    ms: Some(1000),
                    selector: None,
                }],
                ..Default::default()
            };

            // Every way works, so one that reaches nothing below is refused.
            let started = Instant::now();
            loop {
                renderer
                    .render_page(&format!("{base}/public-page"), &waiting)
                    .await
                    .unwrap();
                let reached = asked_for(&server, "/public/").await;
                let missing: Vec<&str> = REQUEST_KINDS
                    .iter()
                    .map(|(way, _)| *way)
                    .filter(|way| !reached.contains(&format!("/public/{way}")))
                    .collect();
                if missing.is_empty() {
                    break;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "not sent (browser's proxy: {browser_proxy}): {missing:?}"
                );
            }

            let url = format!("{base}/internal-page");
            let crawled = renderer
                .fetch_with_options(&CrawlUrl::seed(&url), &FetchOptions::default())
                .await
                .unwrap();
            assert!(crawled.html.contains("own page"));
            let rendered = renderer.render(&url).await.unwrap();
            assert!(rendered.html.contains("own page"));
            renderer.render_page(&url, &waiting).await.unwrap();
            // A page that sends itself there is refused, not returned.
            let form = format!("{base}/form");
            for result in [
                renderer
                    .fetch_with_options(&CrawlUrl::seed(&form), &FetchOptions::default())
                    .await
                    .map(|p| p.html),
                renderer.render(&form).await.map(|p| p.html),
            ] {
                assert!(
                    matches!(result, Err(ScrapixError::Refused(_))),
                    "{result:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            let reached = asked_for(&server, "/internal/").await;
            assert!(reached.is_empty(), "{reached:?}");
            let mut packet = [0; 64];
            assert!(udp.try_recv(&mut packet).is_err(), "a UDP packet was sent");
        }
        renderer.close().await;
    }

    /// A tab outside any render's context has no request guard, and still
    /// goes through the browser's own egress proxy. Without a proxy to talk
    /// to it reaches nothing: Chrome does not connect by itself instead.
    #[tokio::test]
    async fn a_tab_outside_a_render_reaches_no_internal_address() {
        use wiremock::MockServer;

        let Some(renderer) = test_renderer(1).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        let server = MockServer::start().await;
        let page = running(&renderer)
            .browser
            .new_page("about:blank")
            .await
            .unwrap();
        let _ = page.goto(format!("{}/internal/page", server.uri())).await;
        assert!(asked_for(&server, "/").await.is_empty());
        let public = server.uri().replace("127.0.0.1", "localhost");
        let _ = page.goto(format!("{public}/public/page")).await;
        assert!(!asked_for(&server, "/public/page").await.is_empty());

        drop_browser_proxy(&renderer);
        let _ = page.goto(format!("{public}/public/unproxied")).await;
        assert!(asked_for(&server, "/public/unproxied").await.is_empty());
        renderer.close().await;
    }

    /// [`CAPTURE_DOCUMENT`] in the page's main world, as the Lightpanda
    /// renderer runs it: a page's `toJSON` has no part in it.
    #[tokio::test]
    async fn capture_expression_survives_to_json_in_the_main_world() {
        let Some(renderer) = test_renderer(1).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        let page = running(&renderer)
            .browser
            .new_page("about:blank")
            .await
            .unwrap();
        page.evaluate(
            "Array.prototype.toJSON = String.prototype.toJSON = () => 'broken';\
             document.body.innerHTML = '<p>one\\ntwo</p>'",
        )
        .await
        .unwrap();
        let value: serde_json::Value = page
            .evaluate(capture_script(1000))
            .await
            .unwrap()
            .into_value()
            .unwrap();
        assert_eq!(
            parse_captured_document(&value, 1000).unwrap(),
            Captured::Document(
                "about:blank".to_string(),
                "<html><head></head><body><p>one\ntwo</p></body></html>".to_string(),
                Some("text/html".to_string())
            )
        );
        renderer.close().await;
    }

    #[test]
    fn a_value_that_is_no_capture_is_an_error() {
        let parse = |value: serde_json::Value| parse_captured_document(&value, 3);
        assert!(parse(serde_json::Value::Null).is_err());
        assert!(parse("".into()).is_err());
        assert!(parse("https://example.com/\ntext/html".into()).is_err());
        assert_eq!(
            parse("https://example.com/\n\n".into()).unwrap(),
            Captured::Document("https://example.com/".to_string(), String::new(), None)
        );
        // The limit is in bytes; the page counts UTF-16 units.
        assert_eq!(parse(4.into()).unwrap(), Captured::TooLarge(4));
        assert_eq!(parse("u\n\néé".into()).unwrap(), Captured::TooLarge(4));
    }

    #[test]
    fn screenshots_are_bounded_in_size_and_area() {
        // The usual pages are cut at the maximum height only.
        assert_eq!(screenshot_size(1920.0, 1e6, 1.0), (1920.0, 16_384.0));
        assert_eq!(screenshot_size(412.0, 1e6, MOBILE_SCALE), (412.0, 16_384.0));
        assert_eq!(screenshot_size(1279.5, 99.5, 1.0), (1280.0, 100.0));
        for scale in [1.0, MOBILE_SCALE] {
            let (width, height) = screenshot_size(1e5, 1e5, scale);
            assert_eq!(width, MAX_SCREENSHOT_WIDTH);
            assert!(width * height * scale * scale <= MAX_SCREENSHOT_PIXELS);
            assert!(height > 1000.0, "{height}");
        }
    }

    #[test]
    fn navigation_errors_that_may_pass_are_told_apart() {
        use chromiumoxide::error::CdpError as Chrome;
        let error = |text: &str| navigation_error(&Chrome::ChromeMessage(text.to_string()));
        for text in [
            "net::ERR_CONNECTION_RESET",
            "net::ERR_CONNECTION_TIMED_OUT",
            "net::ERR_NETWORK_CHANGED",
            "net::ERR_NAME_NOT_RESOLVED",
            "net::ERR_SOCKS_CONNECTION_FAILED",
        ] {
            let error = error(text);
            assert!(matches!(error, ScrapixError::Connection(_)), "{error:?}");
        }
        for text in [
            "net::ERR_CERT_DATE_INVALID",
            "net::ERR_INVALID_URL",
            "net::ERR_ABORTED",
            "Cannot navigate to invalid URL",
        ] {
            let error = error(text);
            assert!(matches!(error, ScrapixError::Crawl(_)), "{error:?}");
        }
        let timeout = navigation_error(&Chrome::Timeout);
        assert!(matches!(timeout, ScrapixError::Timeout(_)), "{timeout:?}");
        let lost = ScrapixError::from(CdpError::ConnectionLost);
        assert!(matches!(lost, ScrapixError::Connection(_)), "{lost:?}");
    }

    #[test]
    fn relaunches_are_spaced_out() {
        assert_eq!(relaunch_delay(0), Duration::ZERO);
        assert_eq!(relaunch_delay(1), Duration::from_secs(1));
        assert_eq!(relaunch_delay(3), Duration::from_secs(4));
        assert_eq!(relaunch_delay(u32::MAX), MAX_RELAUNCH_DELAY);
    }

    /// The names of the flags, as chromiumoxide takes them, and their values.
    #[test]
    fn launch_flags_are_named_without_their_dashes() {
        let config = CdpConfig {
            no_sandbox: true,
            proxy: Some("http://proxy.test:3128".to_string()),
            user_agent: Some("Bot/1.0 (a=b)".to_string()),
            extra_args: vec![
                "--window-size=800,600".to_string(),
                "--disable-features=A,B".to_string(),
                "disable-features=C".to_string(),
                "--proxy-server=direct://".to_string(),
            ],
            ..Default::default()
        };
        let flags = CdpRenderer::launch_flags(&config, None);
        assert!(flags.keys().all(|name| !name.starts_with('-')), "{flags:?}");
        let value = |name: &str| flags.get(name).cloned();
        assert_eq!(value("no-sandbox"), Some(None));
        assert_eq!(value("disable-gpu"), Some(None));
        // Off unless the operator asks for it.
        assert_eq!(value("enable-unsafe-swiftshader"), None);
        for (name, expected) in [
            ("window-size", "800,600"),
            ("user-agent", "Bot/1.0 (a=b)"),
            ("disable-features", "A,B,C"),
            ("proxy-server", "http://proxy.test:3128"),
        ] {
            assert_eq!(value(name), Some(Some(expected.to_string())), "{name}");
        }
        let flags = CdpRenderer::launch_flags(&CdpConfig::default(), None);
        assert!(!flags.contains_key("no-sandbox"));
    }

    /// The process ID of the browser itself.
    async fn browser_pid(renderer: &CdpRenderer) -> String {
        use chromiumoxide::cdp::browser_protocol::system_info::GetProcessInfoParams;
        let launched = running(renderer);
        let info = launched
            .browser
            .execute(GetProcessInfoParams::default())
            .await
            .unwrap();
        let processes = &info.result.process_info;
        let browser = processes.iter().find(|p| p.r#type == "browser").unwrap();
        browser.id.to_string()
    }

    fn signal(signal: &str, pid: &str) {
        let sent = std::process::Command::new("kill")
            .args([signal, pid])
            .status()
            .unwrap();
        assert!(sent.success());
    }

    /// Wait until `done`, 20 s at most.
    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(20), "{what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Serve a page that loads at `/fast` and one that does not at `/slow`.
    async fn fast_and_slow() -> (wiremock::MockServer, String) {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let slow = "<html><body>slow<script src='/slow.js'></script></body></html>";
        for (route, body, delay) in [
            ("/fast", "<html><body>fast</body></html>", 0),
            ("/slow", slow, 0),
            ("/slow.js", "", 25),
        ] {
            let response = ResponseTemplate::new(200)
                .set_body_raw(body, "text/html")
                .set_delay(Duration::from_secs(delay));
            Mock::given(path(route))
                .respond_with(response)
                .mount(&server)
                .await;
        }
        let base = server.uri().replace("127.0.0.1", "localhost");
        (server, base)
    }

    /// The flags Chrome was really started with.
    #[tokio::test]
    async fn launch_flags_reach_the_browser() {
        let Some(renderer) = test_renderer(1).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        let pid = browser_pid(&renderer).await;
        let command = std::process::Command::new("ps")
            .args(["-ww", "-o", "args=", "-p", &pid])
            .output()
            .unwrap();
        let command = String::from_utf8_lossy(&command.stdout).to_string();
        assert!(!command.contains(" ----"), "{command}");
        for flag in [
            " --disable-gpu",
            " --disable-background-networking",
            " --window-size=1920,1080",
            " --proxy-server=socks5://127.0.0.1:",
            " --proxy-bypass-list=<-loopback>",
            " --webrtc-ip-handling-policy=disable_non_proxied_udp",
        ] {
            assert!(command.contains(flag), "no{flag}: {command}");
        }
        renderer.close().await;
    }

    /// A browser that dies is replaced once, however many renders need it,
    /// and `is_available` says when there is none.
    #[tokio::test]
    async fn a_dead_browser_is_replaced() {
        let Some(renderer) = test_renderer(4).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        let renderer = Arc::new(renderer);
        let (_server, base) = fast_and_slow().await;
        assert!(renderer.is_available());
        let first = running(&renderer);
        let old_profile = first._profile.0.clone();

        let slow = format!("{base}/slow");
        let lost = tokio::spawn({
            let renderer = renderer.clone();
            async move { renderer.render(&slow).await.map(|p| p.html) }
        });
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let killed = Instant::now();
        signal("-KILL", &browser_pid(&renderer).await);

        // The render in flight fails at once, as one worth another try.
        let error = lost.await.unwrap().unwrap_err();
        assert!(matches!(error, ScrapixError::Connection(_)), "{error:?}");
        assert!(killed.elapsed() < Duration::from_secs(5));
        assert!(first.is_lost());
        drop(first);

        // The next ones wait for the new browser, and share it.
        let mut launches = renderer.inner.browser.subscribe();
        let fast = format!("{base}/fast");
        let renders = futures::future::join_all((0..4).map(|_| renderer.render(&fast))).await;
        for render in renders {
            assert!(render.unwrap().html.contains("fast"));
        }
        assert!(renderer.is_available());
        launches.mark_unchanged();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!launches.has_changed().unwrap(), "launched again");
        assert!(!old_profile.exists(), "the old profile is left behind");
        Arc::try_unwrap(renderer).ok().unwrap().close().await;
    }

    /// While no browser can be started there is none, a render says so
    /// within its own time, and launches go on.
    #[tokio::test]
    async fn a_browser_that_cannot_restart_is_unavailable() {
        let Some(renderer) = test_renderer(1).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        let (_server, base) = fast_and_slow().await;
        let supervisor = renderer.inner.supervisor.lock().take().unwrap();
        supervisor.abort();
        let _ = supervisor.await;
        // The same renderer, whose browser is gone from its disk.
        let broken = CdpConfig {
            executable_path: Some("/nonexistent/chrome".to_string()),
            ..renderer.inner.config.clone()
        };
        let ended = tokio::spawn(async {});
        *renderer.inner.supervisor.lock() = Some(tokio::spawn(keep_running(
            broken,
            renderer.inner.browser.clone(),
            ended,
        )));
        until("still available", || !renderer.is_available()).await;
        let options = PageOptions {
            timeout: Some(Duration::from_millis(500)),
            ..Default::default()
        };
        let error = renderer
            .render_page(&format!("{base}/fast"), &options)
            .await
            .unwrap_err();
        assert!(matches!(error, ScrapixError::Connection(_)), "{error:?}");
        assert!(!renderer.is_available());
        renderer.close().await;
    }

    /// A browser that answers nothing is given up; one that failed a render
    /// and answers keeps its other renders.
    #[tokio::test]
    async fn only_a_browser_that_does_not_answer_is_given_up() {
        let Some(renderer) = test_renderer(1).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        let browser = running(&renderer);
        browser.give_up_unless_responding().await;
        assert!(!browser.is_lost());
        let pid = browser_pid(&renderer).await;
        signal("-STOP", &pid);
        browser.give_up_unless_responding().await;
        assert!(browser.is_lost());
        drop(browser);
        until("not replaced", || renderer.is_available()).await;
        assert_ne!(browser_pid(&renderer).await, pid);
        renderer.close().await;
    }

    /// A render ends at its own limit though the browser does not answer.
    /// What the browser opens for it later is closed before its slot is free.
    #[tokio::test]
    async fn a_render_does_not_wait_for_a_browser_that_does_not_answer() {
        let Some(renderer) = test_renderer(1).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        let (_server, base) = fast_and_slow().await;
        let before = open_tabs_and_contexts(&renderer).await;
        let pid = browser_pid(&renderer).await;
        signal("-STOP", &pid);
        let options = PageOptions {
            timeout: Some(Duration::from_secs(1)),
            ..Default::default()
        };
        let started = Instant::now();
        let error = renderer
            .render_page(&format!("{base}/fast"), &options)
            .await;
        let took = started.elapsed();
        assert_eq!(renderer.inner.semaphore.available_permits(), 0);
        signal("-CONT", &pid);
        assert!(matches!(error, Err(ScrapixError::Timeout(_))), "{error:?}");
        assert!(took < Duration::from_secs(3), "{took:?}");

        let slot = renderer.inner.semaphore.acquire().await.unwrap();
        assert_eq!(open_tabs_and_contexts(&renderer).await, before);
        drop(slot);
        let result = renderer.render(&format!("{base}/fast")).await.unwrap();
        assert!(result.html.contains("fast"));
        renderer.close().await;
    }

    /// A browser that hangs is replaced though no render needs a new tab:
    /// the renders in flight fail without waiting for their own limits.
    #[tokio::test]
    async fn a_browser_that_hangs_is_replaced_without_a_render() {
        let Some(renderer) = test_renderer(1).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        let browser = running(&renderer);
        signal("-STOP", &browser_pid(&renderer).await);
        let limit = HEARTBEAT_INTERVAL + 2 * PROBE_TIMEOUT + Duration::from_secs(5);
        let started = Instant::now();
        while !browser.is_lost() {
            assert!(started.elapsed() < limit, "still waiting for it");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        drop(browser);
        until("not replaced", || renderer.is_available()).await;
        renderer.close().await;
    }

    #[test]
    fn document_status_accepts_only_http_codes() {
        assert_eq!(document_status(Some(200)), Some(200));
        assert_eq!(document_status(Some(404)), Some(404));
        assert_eq!(document_status(Some(503)), Some(503));
        assert_eq!(document_status(Some(0)), None);
        assert_eq!(document_status(Some(-1)), None);
        assert_eq!(document_status(Some(70_000)), None);
        assert_eq!(document_status(None), None);
    }

    #[test]
    fn response_headers_are_lowercased() {
        let h = response_headers(&serde_json::json!({
            "Content-Type": "text/html; charset=utf-8",
            "Retry-After": "30",
            "X-Num": 5
        }));
        assert_eq!(h.get("content-type").unwrap(), "text/html; charset=utf-8");
        assert_eq!(h.get("retry-after").unwrap(), "30");
        assert_eq!(h.get("x-num").unwrap(), "5");
        assert!(response_headers(&serde_json::Value::Null).is_empty());
    }

    #[tokio::test]
    async fn render_target_refuses_raw_ips_and_private_hosts() {
        let raw = check_render_target("http://169.254.169.254/latest", false, None).await;
        assert!(matches!(raw, Err(ScrapixError::Refused(_))), "{raw:?}");
        // Raw IPs stay refused even with the private-IP opt-out.
        let raw = check_render_target("http://127.0.0.1/", true, None).await;
        assert!(matches!(raw, Err(ScrapixError::Refused(_))), "{raw:?}");
        // localhost resolves to loopback.
        let local = check_render_target("http://localhost/", false, None).await;
        assert!(matches!(local, Err(ScrapixError::Refused(_))), "{local:?}");
        // Opt-out lets a hostname resolving to loopback through.
        assert!(check_render_target("http://localhost/", true, None)
            .await
            .is_ok());
        // Link-local and metadata literals are refused in every mode.
        for url in [
            "http://169.254.170.2/v2/credentials/x",
            "http://[fe80::1]/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://2852039166/latest/meta-data/",
        ] {
            for allow in [false, true] {
                let r = check_render_target(url, allow, None).await;
                assert!(matches!(r, Err(ScrapixError::Refused(_))), "{url}: {r:?}");
            }
        }
    }

    /// `*` wildcard matching as Chromium applies `Network.setBlockedURLs`.
    fn wildcard_match(pattern: &str, text: &str) -> bool {
        match pattern.split_once('*') {
            None => pattern == text,
            Some((head, rest)) => {
                text.starts_with(head)
                    && (0..=text.len() - head.len())
                        .any(|i| wildcard_match(rest, &text[head.len() + i..]))
            }
        }
    }

    #[test]
    fn link_local_patterns_cover_metadata_endpoints() {
        let blocked = |url: &str| {
            LINK_LOCAL_URL_PATTERNS
                .iter()
                .any(|p| wildcard_match(p, url))
        };
        for url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.170.2/v2/credentials/abc",
            "https://169.254.1.1:8443/",
            "http://user:pw@169.254.169.254/",
            "ws://169.254.169.254/",
            "http://[fe80::1]/",
            "http://[febf::1]:8080/",
            "http://[::ffff:a9fe:a9fe]/",
            "http://[fd00:ec2::254]/latest/meta-data/",
        ] {
            assert!(blocked(url), "{url} must be blocked");
        }
        for url in [
            "https://example.com/",
            "https://example.com/?ip=169.254.169.254",
            "http://8.8.8.8/",
            "http://[fd00:ec2::253]/",
            "http://[2606:4700::1111]/",
        ] {
            assert!(!blocked(url), "{url} must not be blocked");
        }
    }

    /// Final review fix 4: the page the browser ended on (after HTTP or JS
    /// redirects) gets the same SSRF check as the requested URL.
    #[tokio::test]
    async fn redirect_final_url_is_checked_like_the_target() {
        let seed = "https://example.com/start";
        for final_url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:8080/admin",
            "http://localhost:6379/",
        ] {
            let r = check_render_final_url(final_url, seed, false).await;
            assert!(
                matches!(r, Err(ScrapixError::Refused(_))),
                "{final_url}: {r:?}"
            );
        }
        // Raw IPs stay refused with the opt-out; hostnames then pass.
        let r = check_render_final_url("http://127.0.0.1/", seed, true).await;
        assert!(matches!(r, Err(ScrapixError::Refused(_))), "{r:?}");
        assert!(check_render_final_url("http://localhost/", seed, true)
            .await
            .is_ok());
        // No redirect (already checked) and non-network pages pass.
        for final_url in [seed, "about:blank", "chrome-error://chromewebdata/"] {
            assert!(
                check_render_final_url(final_url, seed, false).await.is_ok(),
                "{final_url}"
            );
        }
    }

    #[test]
    fn each_browser_gets_its_own_profile_dir() {
        let a = unique_user_data_dir();
        let b = unique_user_data_dir();
        assert_ne!(a, b);
        assert!(a.starts_with(std::env::temp_dir()));
    }

    #[test]
    fn test_config_defaults() {
        let config = CdpConfig::default();
        assert!(config.headless);
        assert!(config.disable_gpu);
        assert!(!config.no_sandbox);
        assert_eq!(config.viewport_width, 1920);
        assert_eq!(config.viewport_height, 1080);
        assert_eq!(config.max_concurrent_pages, 5);
    }

    #[test]
    fn test_builder() {
        let builder = CdpRendererBuilder::new()
            .headless(false)
            .no_sandbox(true)
            .viewport(1280, 720)
            .timeout(Duration::from_secs(60))
            .user_agent("TestBot/1.0");

        assert!(!builder.config.headless);
        assert!(builder.config.no_sandbox);
        assert_eq!(builder.config.viewport_width, 1280);
        assert_eq!(builder.config.viewport_height, 720);
        assert_eq!(builder.config.timeout, Duration::from_secs(60));
        assert_eq!(builder.config.user_agent, Some("TestBot/1.0".to_string()));
    }
}
