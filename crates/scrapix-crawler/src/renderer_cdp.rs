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
use chromiumoxide::cdp::browser_protocol::network::{
    CookieParam, SetBlockedUrLsParams, SetBlockedUrLsReturns, SetCookiesParams,
};
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams, Viewport as ClipRect,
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
use tokio::sync::Semaphore;
use tracing::{debug, instrument, warn};

use scrapix_core::{CrawlUrl, RawPage, Result, ScrapixError};

use chromiumoxide::cdp::browser_protocol::network::{Headers, SetExtraHttpHeadersParams};
use chromiumoxide::ArcHttpRequest;

use scrapix_core::browser::Action;

use scrapix_core::browser::RequestCookie;

use crate::cdp_actions::{
    execute_actions, install_request_interception, BlockedResources, ACTIONS_BUDGET,
};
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

/// Per-page options for one render. Everything here is applied to the
/// single page opened for the render — the browser itself is shared (by
/// every job on a worker, or every `/scrape` request on the API), so no
/// per-request setting may be applied browser-wide.
#[derive(Debug, Clone, Default)]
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
    /// addresses (see `install_request_guard`). Recommended whenever the
    /// page runs caller-supplied actions or scripts.
    pub guard_requests: bool,
    /// Emulate a phone: mobile viewport and device metrics, touch, and an
    /// Android Chrome user agent (unless `user_agent` is set).
    pub mobile: bool,
    /// Cookies set for this page before navigating (validate them with
    /// `RequestCookie::validate_for`). Host-only cookies are scoped to the
    /// target URL.
    pub cookies: Vec<RequestCookie>,
    /// Render in a fresh browser context (own cookie jar, storage and
    /// cache), disposed afterwards, so nothing this render sets or receives
    /// is visible to any other render on the shared browser.
    pub isolate: bool,
    /// Bound the whole render, from waiting for a browser slot (unless
    /// `timeout_after_slot`) to capturing the page (actions and screenshot
    /// included). On expiry the render fails with
    /// [`ScrapixError::Timeout`]; the page and its context are still closed. `None` leaves only the renderer's own timeouts.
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

/// Whether a request is the page's own document, not one of its
/// subresources.
pub(crate) fn is_main_document(request: &chromiumoxide::handler::http::HttpRequest) -> bool {
    request.is_navigation_request || request.resource_type.as_deref() == Some("Document")
}

/// The document's MIME type as the page sees it (`document.contentType`),
/// for when CDP gave no main-document response.
pub(crate) async fn document_content_type(page: &Page) -> Option<String> {
    page.evaluate("document.contentType")
        .await
        .ok()?
        .into_value::<String>()
        .ok()
        .filter(|ct| !ct.is_empty())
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
    let lookup = tokio::net::lookup_host((host, port)).await;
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
    let addrs: Vec<std::net::SocketAddr> = lookup
        .map_err(|e| ScrapixError::Connection(format!("DNS lookup failed for {host}: {e}")))?
        .collect();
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
/// of pages rendered without the request guard (crawl renders): the guard
/// (`PageOptions::guard_requests`) is the full check, and hostnames that
/// resolve to these ranges are left to it, to the navigation checks and to
/// the network layer.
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
/// fetch/XHR, an iframe, a JS navigation that was redirected again). Full
/// coverage is the opt-in request guard (`PageOptions::guard_requests`,
/// CDP `Fetch` interception of every request; `/scrape` enables it); it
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
    browser: Browser,
    config: CdpConfig,
    semaphore: Arc<Semaphore>,
    robots_cache: Option<Arc<RobotsCache>>,
    console_logs: Arc<Mutex<Vec<String>>>,
    js_errors: Arc<Mutex<Vec<String>>>,
    /// This browser's own profile directory, removed when the renderer
    /// is closed or dropped.
    user_data_dir: std::path::PathBuf,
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

impl Drop for CdpRenderer {
    fn drop(&mut self) {
        // Best effort: the browser process may still be exiting.
        let _ = std::fs::remove_dir_all(&self.user_data_dir);
    }
}

impl CdpRenderer {
    /// Create a new CDP renderer with the given configuration
    pub async fn new(config: CdpConfig, robots_cache: Option<Arc<RobotsCache>>) -> Result<Self> {
        let user_data_dir = unique_user_data_dir();
        let browser_config = Self::build_browser_config(&config, &user_data_dir)?;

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
            browser,
            config,
            semaphore,
            robots_cache,
            console_logs: Arc::new(Mutex::new(Vec::new())),
            js_errors: Arc::new(Mutex::new(Vec::new())),
            user_data_dir,
            desktop_identity,
            chrome_major,
            desktop_stealth,
            mobile_stealth,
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

        // Set proxy via argument
        if let Some(ref proxy) = config.proxy {
            builder = builder.arg(format!("--proxy-server={}", proxy));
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
    #[instrument(skip(self, req), fields(url = %url))]
    pub async fn render_page(&self, url: &str, req: &PageOptions) -> Result<RenderResult> {
        let robots = if req.respect_robots == Some(false) {
            None
        } else {
            self.robots_cache.as_deref()
        };
        check_render_target(url, self.config.allow_private_ips, robots).await?;

        let mut deadline = req.timeout.map(|t| tokio::time::Instant::now() + t);
        let timed_out = || {
            ScrapixError::Timeout(format!(
                "rendering took longer than {} ms",
                req.timeout.unwrap_or_default().as_millis()
            ))
        };

        // Acquire semaphore
        let acquire = self.semaphore.acquire();
        let permit = match deadline {
            Some(deadline) if !req.timeout_after_slot => tokio::time::timeout_at(deadline, acquire)
                .await
                .map_err(|_| timed_out())?,
            _ => acquire.await,
        };
        let _permit = permit.map_err(|_| CdpError::PoolExhausted)?;
        if req.timeout_after_slot {
            deadline = req.timeout.map(|t| tokio::time::Instant::now() + t);
        }

        let start = Instant::now();

        // A fresh browser context per isolated render.
        let context = if req.isolate {
            Some(
                self.browser
                    .create_browser_context(CreateBrowserContextParams::default())
                    .await
                    .map_err(|e| {
                        CdpError::LaunchFailed(format!("Failed to create browser context: {e}"))
                    })?,
            )
        } else {
            None
        };
        let mut new_tab = CreateTargetParams::new("about:blank");
        new_tab.browser_context_id = context.clone();

        // Create new page
        let page = match self.browser.new_page(new_tab).await {
            Ok(page) => page,
            Err(e) => {
                if let Some(context) = context {
                    let _ = self.browser.dispose_browser_context(context).await;
                }
                return Err(CdpError::LaunchFailed(format!("Failed to create page: {}", e)).into());
            }
        };

        // Always close the page (and stop its request guard, and dispose its
        // context), including on error paths.
        let mut guard = None;
        let render = self.render_on_page(&page, url, req, start, &mut guard);
        let result = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, render)
                .await
                .unwrap_or_else(|_| Err(timed_out())),
            None => render.await,
        };
        let _ = page.close().await;
        if let Some(guard) = guard {
            guard.abort();
        }
        if let Some(context) = context {
            let _ = self.browser.dispose_browser_context(context).await;
        }
        result
    }

    async fn render_on_page(
        &self,
        page: &Page,
        url: &str,
        req: &PageOptions,
        start: Instant,
        guard: &mut Option<tokio::task::JoinHandle<()>>,
    ) -> Result<RenderResult> {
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
            match install_request_interception(page, guard_mode, blocked).await {
                Ok(task) => Ok(Some(task)),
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
        let (scripts, (), interception, identity, device, cookies, extra_headers) = tokio::join!(
            self.setup_page(page, req.mobile),
            block_link_local_urls(page),
            interception,
            identity,
            device,
            cookies,
            extra_headers,
        );
        // The interception task is handed to the caller before any error is
        // returned, so it is always aborted with the page.
        let interception = interception.map(|task| *guard = task);
        scripts?;
        interception?;
        identity?;
        device?;
        cookies?;
        extra_headers?;

        // Navigate to URL
        page.goto(url)
            .await
            .map_err(|e| CdpError::NavigationFailed(e.to_string()))?;

        // Wait for page load based on configuration; yields the main-frame
        // document request (with its HTTP response, when CDP reported one).
        let navigation = self.wait_for_page(page).await?;

        // Extra wait if configured
        if let Some(extra_wait) = self.config.extra_wait {
            tokio::time::sleep(extra_wait).await;
        }

        // Get final URL
        let final_url = page
            .url()
            .await
            .map_err(|e| CdpError::NavigationFailed(e.to_string()))?
            .unwrap_or_else(|| url.to_string());
        // A redirect must not land the browser on an internal target.
        check_render_final_url(&final_url, url, self.config.allow_private_ips).await?;

        // Page actions; after each one the page must still be on a public
        // target (a click or script may have navigated).
        let (javascript_returns, final_url) = if req.actions.is_empty() {
            (Vec::new(), final_url)
        } else {
            let allow_private_ips = self.config.allow_private_ips;
            let budget = req.actions_budget.unwrap_or(ACTIONS_BUDGET);
            let returns = execute_actions(page, &req.actions, budget, || async move {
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
            })?;
            let final_url = page
                .url()
                .await
                .map_err(|e| CdpError::NavigationFailed(e.to_string()))?
                .unwrap_or(final_url);
            (returns, final_url)
        };

        let screenshot = match req.screenshot {
            Some(opts) => Some(capture_screenshot(page, opts).await?),
            None => None,
        };

        // Get HTML content
        let html = page
            .content()
            .await
            .map_err(|e| CdpError::NavigationFailed(format!("Failed to get content: {}", e)))?;

        // Status, headers and content type of the main document response.
        // The request chromiumoxide reports for the navigation can be one of
        // the page's subresources (a stylesheet, a font): taking its
        // `text/css` made the content worker skip every page of a browser
        // crawl as "unsupported content type". Only the document counts.
        let response = navigation
            .as_deref()
            .filter(|r| is_main_document(r))
            .and_then(|r| r.response.as_ref());
        let status = match document_status(response.map(|r| r.status)) {
            Some(status) => status,
            None => {
                debug!(url, "No main-document HTTP status from CDP; assuming 200");
                200
            }
        };
        let headers = response
            .map(|r| response_headers(r.headers.inner()))
            .unwrap_or_default();
        let content_type = headers
            .get("content-type")
            .cloned()
            .or_else(|| {
                response
                    .map(|r| r.mime_type.clone())
                    .filter(|m| !m.is_empty())
            })
            .or(document_content_type(page).await)
            .or_else(|| Some("text/html".to_string()));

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
            html,
            final_url,
            status,
            headers,
            content_type,
            screenshot,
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
    async fn wait_for_page(&self, page: &Page) -> Result<ArcHttpRequest> {
        let timeout = self.config.timeout;

        let (label, settle) = match self.config.wait_until {
            WaitUntil::Load => ("Page load timeout", false),
            // DOMContentLoaded is typically faster
            WaitUntil::DomContentLoaded => ("DOMContentLoaded timeout", false),
            // Wait for navigation then additional time for network
            WaitUntil::NetworkIdle | WaitUntil::NetworkAlmostIdle => ("Navigation timeout", true),
        };
        let navigation = tokio::time::timeout(timeout, page.wait_for_navigation_response())
            .await
            .map_err(|_| CdpError::Timeout(label.to_string()))?
            .map_err(|e| CdpError::NavigationFailed(e.to_string()))?;
        if settle {
            // Additional wait for network to settle
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        Ok(navigation)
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
                    guard_requests: !self.config.allow_private_ips,
                    ..Default::default()
                },
            )
            .await?;
        Ok(result.javascript_returns.pop().unwrap_or_default())
    }

    /// Set cookies for a domain
    pub async fn set_cookies(&self, cookies: Vec<CookieParam>) -> Result<()> {
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| CdpError::PoolExhausted)?;

        let page = self
            .browser
            .new_page("about:blank")
            .await
            .map_err(|e| CdpError::LaunchFailed(format!("Failed to create page: {}", e)))?;

        for cookie in cookies {
            page.set_cookie(cookie)
                .await
                .map_err(|e| CdpError::NavigationFailed(format!("Failed to set cookie: {}", e)))?;
        }

        let _ = page.close().await;
        Ok(())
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
    /// close within 2s is killed.
    pub async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.browser.close()).await;
        if tokio::time::timeout(Duration::from_secs(2), self.browser.wait())
            .await
            .is_err()
        {
            let _ = self.browser.kill().await;
            let _ = self.browser.wait().await;
        }
    }

    /// Get the current configuration
    pub fn config(&self) -> &CdpConfig {
        &self.config
    }
}

/// Trait implementation for the core Fetcher trait
#[async_trait]
impl scrapix_core::traits::Fetcher for CdpRenderer {
    async fn fetch(&self, url: &CrawlUrl) -> Result<RawPage> {
        CdpRenderer::fetch(self, url).await
    }

    async fn is_allowed(&self, url: &str) -> Result<bool> {
        if let Some(ref cache) = self.robots_cache {
            cache.is_allowed(url).await
        } else {
            Ok(true)
        }
    }

    async fn get_crawl_delay(&self, domain: &str) -> Result<Option<u64>> {
        if let Some(ref cache) = self.robots_cache {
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
