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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::browser::CloseParams as CloseBrowserParams;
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
use chromiumoxide::Page;
use chrono::Utc;
use futures::StreamExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, instrument, warn, Instrument};

use scrapix_core::{CrawlUrl, RawPage, Result, ScrapixError};

use chromiumoxide::cdp::browser_protocol::network::{Headers, SetExtraHttpHeadersParams};

use scrapix_core::browser::Action;

use scrapix_core::browser::RequestCookie;

use crate::cdp_actions::{
    eval_isolated, execute_actions, install_request_interception, BlockedResources, ACTIONS_BUDGET,
};
use crate::cdp_egress::{EgressProxy, Lookups};
use crate::cdp_stealth::{
    chrome_major, emulate_desktop, emulate_mobile, stealth_script, BrowserIdentity, LAUNCH_ARGS,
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
    /// Extra request headers for this page (`Network.setExtraHTTPHeaders`;
    /// applies to every request the page makes, subresources included).
    pub extra_headers: Vec<(String, String)>,
    /// `Some(false)` skips the robots.txt check (the SSRF check always runs).
    pub respect_robots: Option<bool>,
    /// Capture a PNG screenshot after the page loaded (and after
    /// `actions`).
    pub screenshot: Option<ScreenshotOptions>,
    /// Page actions run after load, before content/screenshot capture
    /// (validate them with `scrapix_core::browser::validate_actions`).
    /// Their total run time is bounded by [`ACTIONS_BUDGET`].
    pub actions: Vec<Action>,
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
            respect_robots: None,
            screenshot: None,
            actions: Vec::new(),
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

/// The current document's URL, MIME type and HTML, one per line (the first
/// two cannot hold a line break).
///
/// One evaluation runs inside one document, so the URL is always that of
/// the document the HTML comes from: a page that navigates while it is
/// being read cannot pair its own URL with another page's content.
///
/// The value is a plain string, so nothing the page defines (`toJSON`) takes
/// part in serializing it. The DOM's own accessors are called directly: an
/// element named `documentElement` hides the property of that name.
pub(crate) const CAPTURE_DOCUMENT: &str = r"(() => {
    const get = (type, node, name) => {
        const own = Object.getOwnPropertyDescriptor(type.prototype, name);
        return own && own.get ? own.get.call(node) : node[name];
    };
    const doctype = get(Document, document, 'doctype');
    const root = get(Document, document, 'documentElement');
    const html = (doctype ? new XMLSerializer().serializeToString(doctype) : '') +
        (root ? get(Element, root, 'outerHTML') : '');
    return location.href + '\n' + (get(Document, document, 'contentType') || '') + '\n' +
        (typeof html.toWellFormed === 'function' ? html.toWellFormed() : html);
})()";

/// Parse the value of [`CAPTURE_DOCUMENT`]: `(url, html, content type)`.
pub(crate) fn parse_captured_document(
    value: &str,
) -> std::result::Result<(String, String, Option<String>), String> {
    let mut lines = value.splitn(3, '\n');
    let (Some(url), Some(content_type), Some(html)) = (lines.next(), lines.next(), lines.next())
    else {
        return Err("unreadable page content".to_string());
    };
    Ok((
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
/// `load_timeout`. The document must be the same before and after, else it
/// is captured again.
async fn capture_snapshot(
    page: &Page,
    screenshot: Option<ScreenshotOptions>,
    load_timeout: Duration,
) -> Result<Snapshot> {
    let failed = |e: String| CdpError::NavigationFailed(format!("Failed to get content: {e}"));
    let deadline = tokio::time::Instant::now() + load_timeout;
    let mut last_error = "the page kept navigating".to_string();
    for _ in 0..SNAPSHOT_ATTEMPTS {
        let frame = wait_until_loaded(page, deadline).await?;
        let screenshot = match screenshot {
            Some(opts) => {
                // Chrome may never answer when the page is replaced under
                // the capture.
                let shot = tokio::select! {
                    shot = capture_screenshot(page, opts) => shot,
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
        let captured = eval_isolated(page, frame.id, CAPTURE_DOCUMENT).await;
        if current_frame(page).await.map_err(failed)?.loader_id != frame.loader_id {
            continue;
        }
        let captured = captured.and_then(|value| {
            parse_captured_document(value.as_str().ok_or("the page returned no content")?)
        });
        match captured {
            Ok((url, html, content_type)) => {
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
/// mobile emulation — is not disturbed by the capture.
async fn capture_screenshot(page: &Page, opts: ScreenshotOptions) -> Result<Vec<u8>> {
    let _ = page.bring_to_front().await;
    let mut params = CaptureScreenshotParams::builder().format(CaptureScreenshotFormat::Png);
    if opts.full_page {
        let metrics = page
            .layout_metrics()
            .await
            .map_err(|e| CdpError::ScreenshotFailed(format!("layout metrics: {e}")))?;
        let width = metrics.css_content_size.width.ceil();
        let height = metrics
            .css_content_size
            .height
            .ceil()
            .min(MAX_SCREENSHOT_HEIGHT);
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

    #[error("Pool exhausted")]
    PoolExhausted,
}

impl From<CdpError> for ScrapixError {
    fn from(err: CdpError) -> Self {
        ScrapixError::Crawl(err.to_string())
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

    /// Page load timeout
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

    /// Values of the `execute_javascript` actions, in order
    pub javascript_returns: Vec<serde_json::Value>,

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
    browser: Browser,
    config: CdpConfig,
    semaphore: Arc<Semaphore>,
    robots_cache: Option<Arc<RobotsCache>>,
    console_logs: Arc<Mutex<Vec<String>>>,
    js_errors: Arc<Mutex<Vec<String>>>,
    /// This browser's own profile directory, removed when the renderer
    /// is closed or dropped.
    user_data_dir: std::path::PathBuf,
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

/// A fresh, unique profile directory for one browser launch.
///
/// chromiumoxide defaults every browser to the same
/// `$TMPDIR/chromiumoxide-runner` profile, so a second browser on the host
/// (the API and a worker, two workers, parallel tests) fails to start on
/// Chrome's profile lock — and cookies/storage would persist across
/// restarts. Each renderer gets its own directory instead.
fn unique_user_data_dir() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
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
        // Best effort: the browser process may still be exiting.
        let _ = std::fs::remove_dir_all(&self.user_data_dir);
    }
}

impl CdpRenderer {
    /// Create a new CDP renderer with the given configuration
    pub async fn new(config: CdpConfig, robots_cache: Option<Arc<RobotsCache>>) -> Result<Self> {
        let user_data_dir = unique_user_data_dir();
        // An operator's proxy decides for itself what it connects to.
        let egress = match config.proxy {
            Some(_) => None,
            None => Some(
                EgressProxy::start(config.allow_private_ips, Lookups::new())
                    .await
                    .map_err(|e| CdpError::LaunchFailed(format!("egress proxy: {e}")))?,
            ),
        };
        let browser_config = Self::build_browser_config(&config, &user_data_dir, egress.as_ref())?;

        let (browser, mut handler) = Browser::launch(browser_config)
            .await
            .map_err(|e| CdpError::LaunchFailed(e.to_string()))?;

        // Spawn handler task
        tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if let Err(e) = event {
                    warn!(error = %e, "Browser handler error");
                }
            }
        });

        let semaphore = Arc::new(Semaphore::new(config.max_concurrent_pages));

        let browser_ua = browser.user_agent().await.unwrap_or_default();
        let desktop_identity = config
            .user_agent
            .is_none()
            .then(|| BrowserIdentity::desktop(&browser_ua));
        let chrome_major = chrome_major(&browser_ua).unwrap_or_else(|| "140".to_string());
        let desktop_stealth = stealth_script(Some(&BrowserIdentity::desktop(&browser_ua)));
        let mobile_stealth = stealth_script(Some(&BrowserIdentity::mobile(&chrome_major)));

        Ok(Self {
            inner: Arc::new(Inner {
                browser,
                config,
                semaphore,
                robots_cache,
                console_logs: Arc::new(Mutex::new(Vec::new())),
                js_errors: Arc::new(Mutex::new(Vec::new())),
                user_data_dir,
                _egress: egress,
                desktop_identity,
                chrome_major,
                desktop_stealth,
                mobile_stealth,
            }),
        })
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
            .disable_default_args()
            .args(LAUNCH_ARGS.iter().copied());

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

        if config.disable_gpu {
            // Keep WebGL available through the software rasterizer: a
            // browser without WebGL at all is itself a bot tell (its
            // SwiftShader vendor strings are masked by the stealth script).
            builder = builder
                .arg("--disable-gpu")
                .arg("--enable-unsafe-swiftshader");
        }

        if config.no_sandbox {
            builder = builder.arg("--no-sandbox");
            builder = builder.arg("--disable-setuid-sandbox");
        }

        // No chromiumoxide viewport emulation: it would emulate 800x600
        // *with touch* on every page (a desktop browser reporting touch
        // points is a bot tell). Each page gets desktop metrics of the
        // configured size, or mobile emulation, instead (`render_on_page`).
        builder = builder.arg(format!(
            "--window-size={},{}",
            config.viewport_width, config.viewport_height
        ));
        builder = builder.viewport(None);

        // Set user agent via argument
        if let Some(ref user_agent) = config.user_agent {
            builder = builder.arg(format!("--user-agent={}", user_agent));
        }

        // Everything goes through the operator's proxy, else the egress
        // proxy. chromiumoxide adds the `--` itself: a name that already
        // has it is a flag Chrome ignores.
        if let Some(proxy) = config
            .proxy
            .clone()
            .or_else(|| egress.map(EgressProxy::url))
        {
            builder = builder.arg(("proxy-server", proxy.as_str()));
        }
        if egress.is_some() {
            builder = builder.arg(("proxy-bypass-list", BYPASS_NOTHING));
        }
        if config.proxy.is_some() || egress.is_some() {
            // WebRTC's UDP goes around a proxy otherwise. The flag's name
            // depends on the browser build.
            for flag in [
                "webrtc-ip-handling-policy",
                "force-webrtc-ip-handling-policy",
            ] {
                builder = builder.arg((flag, "disable_non_proxied_udp"));
            }
        }

        // Add extra arguments
        for arg in &config.extra_args {
            builder = builder.arg(arg.as_str());
        }

        // Memory and performance optimizations
        builder = builder
            .arg("--disable-dev-shm-usage")
            .arg("--disable-extensions")
            .arg("--disable-background-networking")
            .arg("--disable-sync")
            .arg("--disable-translate")
            .arg("--metrics-recording-only")
            .arg("--mute-audio")
            .arg("--no-first-run");

        builder
            .build()
            .map_err(|e| ScrapixError::Crawl(format!("Failed to build browser config: {}", e)))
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
    /// are still closed, and its browser slot is freed only after that.
    #[instrument(skip(self, req), fields(url = %url))]
    pub async fn render_page(&self, url: &str, req: &PageOptions) -> Result<RenderResult> {
        let inner = &self.inner;
        let robots = if req.respect_robots == Some(false) {
            None
        } else {
            inner.robots_cache.as_deref()
        };
        check_render_target(url, inner.config.allow_private_ips, robots).await?;

        let mut deadline = req.timeout.map(|t| tokio::time::Instant::now() + t);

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
        // this future cannot skip its cleanup. `_caller` going away is what
        // tells the task to stop.
        let (_caller, caller_gone) = oneshot::channel::<()>();
        let render = inner.clone().render_in_tab(
            url.to_string(),
            req.clone(),
            deadline,
            permit,
            caller_gone,
        );
        tokio::spawn(render.in_current_span())
            .await
            .unwrap_or_else(|e| Err(ScrapixError::Crawl(format!("Render task failed: {e}"))))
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
        Ok(result.javascript_returns.pop().unwrap_or_default())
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
    /// Note: `Network.setExtraHTTPHeaders` applies to every request the page
    /// makes, including subresources on other hosts.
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
    pub async fn close(mut self) {
        let slots = u32::try_from(self.inner.config.max_concurrent_pages).unwrap_or(u32::MAX);
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.inner.semaphore.acquire_many(slots),
        )
        .await;
        let Some(inner) = Arc::get_mut(&mut self.inner) else {
            // A render is stuck: ask the browser to exit under it.
            let _ = self.inner.browser.execute(CloseBrowserParams {}).await;
            return;
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), inner.browser.close()).await;
        if tokio::time::timeout(Duration::from_secs(2), inner.browser.wait())
            .await
            .is_err()
        {
            let _ = inner.browser.kill().await;
            let _ = inner.browser.wait().await;
        }
    }

    /// Get the current configuration
    pub fn config(&self) -> &CdpConfig {
        &self.inner.config
    }
}

/// The error of a render that ran past its `timeout`.
fn render_timed_out(req: &PageOptions) -> ScrapixError {
    ScrapixError::Timeout(format!(
        "rendering took longer than {} ms",
        req.timeout.unwrap_or_default().as_millis()
    ))
}

impl Inner {
    /// Open a tab, render `url` in it and close it, whatever happens in
    /// between: an error, `deadline`, or the caller going away. `permit` is
    /// held until the tab and its context are gone, so the tabs open at any
    /// time never exceed the renderer's slots.
    async fn render_in_tab(
        self: Arc<Self>,
        url: String,
        req: PageOptions,
        deadline: Option<tokio::time::Instant>,
        permit: OwnedSemaphorePermit,
        caller_gone: oneshot::Receiver<()>,
    ) -> Result<RenderResult> {
        let result = self.with_tab(&url, &req, deadline, caller_gone).await;
        // In this order: `CdpRenderer::close` takes every permit, then
        // expects to be the last one holding the browser.
        drop(self);
        drop(permit);
        result
    }

    async fn with_tab(
        &self,
        url: &str,
        req: &PageOptions,
        deadline: Option<tokio::time::Instant>,
        caller_gone: oneshot::Receiver<()>,
    ) -> Result<RenderResult> {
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
            None => Some(
                EgressProxy::start(self.config.allow_private_ips, lookups.clone())
                    .await
                    .map_err(|e| CdpError::LaunchFailed(format!("egress proxy: {e}")))?,
            ),
        };
        if let Some(egress) = &egress {
            new_context.proxy_server = Some(egress.url());
            new_context.proxy_bypass_list = Some(BYPASS_NOTHING.to_string());
        }
        let context = self
            .browser
            .create_browser_context(new_context)
            .await
            .map_err(|e| {
                CdpError::LaunchFailed(format!("Failed to create browser context: {e}"))
            })?;
        let mut new_tab = CreateTargetParams::new("about:blank");
        new_tab.browser_context_id = Some(context.clone());

        let (result, page) = match self.browser.new_page(new_tab).await {
            Ok(page) => {
                let render = self.render_on_page(&page, url, req, lookups, start);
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
                    _ = caller_gone => {
                        debug!(url, "Render dropped by its caller; closing its tab");
                        Err(ScrapixError::Crawl("render cancelled".to_string()))
                    }
                };
                (result, Some(page))
            }
            Err(e) => (
                Err(CdpError::LaunchFailed(format!("Failed to create page: {e}")).into()),
                None,
            ),
        };

        // The page is read: its connections end here, however long the
        // browser takes to close it.
        drop(egress);
        // Disposing the context closes every tab in it, popups included,
        // without running their `beforeunload` handlers.
        if let Err(e) = self.browser.dispose_browser_context(context).await {
            warn!(error = %e, "Could not dispose of a render's browser context");
            if let Some(page) = page {
                let _ = page.close().await;
            }
        }
        result
    }

    /// Set the tab up, load `url` in it, run the actions and capture the
    /// document it ends on.
    async fn render_on_page(
        &self,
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
        // metrics, cookies, extra headers), none reads what another wrote,
        // and all of them are awaited before the navigation, so they are
        // sent together instead of one round trip after the other. Steps
        // whose order matters stay serial inside their own future (the
        // stealth script before `inject_script`, metrics before touch).
        let blocked = self.blocked_resources(req);
        let guard_requests = req.guard_requests;
        let interception = async {
            if !guard_requests && !blocked.any() {
                return Ok(None);
            }
            let guard_mode = guard_requests.then_some(self.config.allow_private_ips);
            match install_request_interception(page, &main_frame, guard_mode, lookups, blocked)
                .await
            {
                Ok(interception) => Ok(Some(interception)),
                // The guard is a security check: fail closed.
                Err(e) if guard_requests => Err(ScrapixError::from(CdpError::NavigationFailed(e))),
                // Blocking alone is an optimization: render without it.
                Err(e) => {
                    warn!(error = %e, "Could not block subresources on the page");
                    Ok(None)
                }
            }
        };
        // Per-job user agent, device and headers, set on this page only (the
        // browser is shared by every job on the worker).
        let identity = async {
            if let Some(ua) = req.user_agent.as_deref() {
                page.set_user_agent(ua.to_string())
                    .await
                    .map_err(|e| CdpError::NavigationFailed(format!("set user agent: {e}")))?;
            } else if req.mobile {
                BrowserIdentity::mobile(&self.chrome_major)
                    .apply(page)
                    .await
                    .map_err(CdpError::NavigationFailed)?;
            } else if let Some(identity) = &self.desktop_identity {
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
        let extra_headers = async {
            if !req.extra_headers.is_empty() {
                let headers: serde_json::Map<String, serde_json::Value> = req
                    .extra_headers
                    .iter()
                    .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                    .collect();
                page.execute(SetExtraHttpHeadersParams::new(Headers::new(
                    serde_json::Value::Object(headers),
                )))
                .await
                .map_err(|e| CdpError::NavigationFailed(format!("set extra headers: {e}")))?;
            }
            Ok::<(), ScrapixError>(())
        };
        let responses = DocumentResponses::watch(page, main_frame.clone());
        let (scripts, (), responses, interception, identity, device, cookies, extra_headers) = tokio::join!(
            self.setup_page(page, req.mobile),
            block_link_local_urls(page),
            responses,
            interception,
            identity,
            device,
            cookies,
            extra_headers,
        );
        scripts?;
        let responses = responses.map_err(CdpError::NavigationFailed)?;
        // Kept until the page is captured: a request paused by an
        // interception nobody answers is never sent.
        let interception = interception?;
        identity?;
        device?;
        cookies?;
        extra_headers?;

        // Navigate to URL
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
            navigation = page.goto(url) => navigation,
        };
        if let Err(e) = navigation {
            // Chrome fails the navigation of an error response without a
            // body. It is still the site's answer: an empty page.
            let answer = responses.last().and_then(|r| {
                let status = r.status.filter(|status| *status >= 400)?;
                Some((r, status))
            });
            let Some((response, status)) = answer else {
                return Err(CdpError::NavigationFailed(e.to_string()).into());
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
        self.wait_for_page(page).await?;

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

        // Read the page once, then check the URL that was read: nothing the
        // page does during the check can change what is returned.
        let snapshot = capture_snapshot(page, req.screenshot, self.config.timeout).await?;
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
    async fn setup_page(&self, page: &Page, mobile: bool) -> Result<()> {
        // Fingerprint patches, before any page script (every page).
        let stealth = if mobile {
            &self.mobile_stealth
        } else {
            &self.desktop_stealth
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
    async fn wait_for_page(&self, page: &Page) -> Result<()> {
        let timeout = self.config.timeout;

        let (label, settle) = match self.config.wait_until {
            WaitUntil::Load => ("Page load timeout", false),
            // DOMContentLoaded is typically faster
            WaitUntil::DomContentLoaded => ("DOMContentLoaded timeout", false),
            // Wait for navigation then additional time for network
            WaitUntil::NetworkIdle | WaitUntil::NetworkAlmostIdle => ("Navigation timeout", true),
        };
        tokio::time::timeout(timeout, page.wait_for_navigation_response())
            .await
            .map_err(|_| CdpError::Timeout(label.to_string()))?
            .map_err(|e| CdpError::NavigationFailed(e.to_string()))?;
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

    /// Tabs and browser contexts open in the browser.
    async fn open_tabs_and_contexts(renderer: &CdpRenderer) -> (usize, usize) {
        use chromiumoxide::cdp::browser_protocol::target::{
            GetBrowserContextsParams, GetTargetsParams,
        };
        let browser = &renderer.inner.browser;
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

        let Some(mut renderer) = test_renderer(2).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        for browser_proxy in [true, false] {
            if !browser_proxy {
                Arc::get_mut(&mut renderer.inner).unwrap()._egress = None;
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

        let Some(mut renderer) = test_renderer(1).await else {
            eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
            return;
        };
        let server = MockServer::start().await;
        let page = renderer
            .inner
            .browser
            .new_page("about:blank")
            .await
            .unwrap();
        let _ = page.goto(format!("{}/internal/page", server.uri())).await;
        assert!(asked_for(&server, "/").await.is_empty());
        let public = server.uri().replace("127.0.0.1", "localhost");
        let _ = page.goto(format!("{public}/public/page")).await;
        assert!(!asked_for(&server, "/public/page").await.is_empty());

        Arc::get_mut(&mut renderer.inner).unwrap()._egress = None;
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
        let page = renderer
            .inner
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
        let value: String = page
            .evaluate(CAPTURE_DOCUMENT)
            .await
            .unwrap()
            .into_value()
            .unwrap();
        assert_eq!(
            parse_captured_document(&value).unwrap(),
            (
                "about:blank".to_string(),
                "<html><head></head><body><p>one\ntwo</p></body></html>".to_string(),
                Some("text/html".to_string())
            )
        );
        renderer.close().await;
    }

    #[test]
    fn a_value_that_is_no_capture_is_an_error() {
        assert!(parse_captured_document("").is_err());
        assert!(parse_captured_document("https://example.com/\ntext/html").is_err());
        assert_eq!(
            parse_captured_document("https://example.com/\n\n").unwrap(),
            ("https://example.com/".to_string(), String::new(), None)
        );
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
