//! Real-browser tests for the CDP renderer, against local fixture pages.
//!
//! Needs Chrome/Chromium: set `SCRAPIX_TEST_CHROME` to the executable path
//! (or to `1` to auto-detect), and build with the `browser-cdp` feature:
//!
//! ```bash
//! SCRAPIX_TEST_CHROME="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
//!   cargo test -p scrapix-crawler --features browser-cdp --test cdp_browser
//! ```
//!
//! Without it every test prints a skip note and passes (the same gating as
//! the `SCRAPIX_TEST_REDIS_URL` tests), so CI without a browser stays green.
//! Fixtures are served by wiremock on 127.0.0.1 and addressed as
//! `localhost` (raw-IP hosts are always refused), with the renderer's
//! `allow_private_ips` opt-out.

#![cfg(feature = "browser-cdp")]

use std::time::{Duration, Instant};

use scrapix_core::browser::Action;
use scrapix_core::{CrawlUrl, ScrapixError};
use scrapix_crawler::{
    CdpRenderer, CdpRendererBuilder, FetchOptions, PageOptions, ScreenshotOptions, ACTIONS_BUDGET,
    ACTION_TIMEOUT,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// A renderer on the test browser, or `None` (skip) when
/// `SCRAPIX_TEST_CHROME` is not set.
async fn renderer() -> Option<CdpRenderer> {
    renderer_with(|builder| builder).await
}

/// [`renderer`], with the builder adjusted by `configure`.
async fn renderer_with(
    configure: impl FnOnce(CdpRendererBuilder) -> CdpRendererBuilder,
) -> Option<CdpRenderer> {
    let chrome = std::env::var("SCRAPIX_TEST_CHROME")
        .ok()
        .filter(|s| !s.is_empty());
    let Some(chrome) = chrome else {
        eprintln!("SCRAPIX_TEST_CHROME not set; skipping browser test");
        return None;
    };
    let mut builder = CdpRendererBuilder::new()
        .headless(true)
        .allow_private_ips(true)
        .viewport(1280, 800)
        .timeout(Duration::from_secs(20));
    if chrome != "1" {
        builder = builder.executable_path(chrome);
    }
    Some(
        configure(builder)
            .build()
            .await
            .expect("launch test browser"),
    )
}

/// What the scripts of a render returned.
fn returned(result: &scrapix_crawler::RenderResult) -> Vec<serde_json::Value> {
    let returns = result.javascript_returns.iter();
    returns
        .map(|value| serde_json::from_str(value.get()).unwrap())
        .collect()
}

/// Serve `html` at `route` and return the page URL (on `localhost`).
async fn serve(server: &MockServer, route: &str, html: &str) -> String {
    Mock::given(method("GET"))
        .and(path(route))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(html.to_string(), "text/html; charset=utf-8"),
        )
        .mount(server)
        .await;
    format!("{}{route}", server.uri().replace("127.0.0.1", "localhost"))
}

/// Width and height from a PNG's IHDR chunk (panics if not a PNG).
fn png_size(png: &[u8]) -> (u32, u32) {
    assert!(png.len() > 24, "PNG too short");
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
    let w = u32::from_be_bytes(png[16..20].try_into().unwrap());
    let h = u32::from_be_bytes(png[20..24].try_into().unwrap());
    (w, h)
}

const TALL_PAGE: &str = r#"<!doctype html><html><head><title>Tall</title>
<style>body{margin:0} .block{height:1000px;background:linear-gradient(red,blue)}</style>
</head><body><div class="block"></div><div class="block"></div><div class="block"></div>
<p id="end">end</p></body></html>"#;

#[tokio::test]
async fn screenshot_full_page_and_viewport() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve(&server, "/tall", TALL_PAGE).await;

    let full = r
        .render_page(
            &url,
            &PageOptions {
                screenshot: Some(ScreenshotOptions { full_page: true }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(full.html.contains("id=\"end\""));
    let (w, h) = png_size(full.screenshot.as_deref().expect("screenshot"));
    assert_eq!(w, 1280, "full-page width is the viewport width");
    assert!(h >= 3000, "full page covers the whole document, got {h}");

    let viewport = r
        .render_page(
            &url,
            &PageOptions {
                screenshot: Some(ScreenshotOptions { full_page: false }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let (w, h) = png_size(viewport.screenshot.as_deref().expect("screenshot"));
    assert_eq!((w, h), (1280, 800), "viewport-only capture");

    // No screenshot unless asked.
    let plain = r.render(&url).await.unwrap();
    assert!(plain.screenshot.is_none());
    r.close().await;
}

// ============================================================================
// Page actions (SCR-75)
// ============================================================================

const ACTIONS_PAGE: &str = r#"<!doctype html><html><head><title>Actions</title></head><body>
<button id="more" onclick="document.getElementById('out').insertAdjacentHTML('beforeend','<p class=loaded>clicked</p>')">More</button>
<div id="out"></div>
<input id="q" onkeydown="if (event.key === 'Enter') document.getElementById('entered').textContent = 'entered:' + this.value">
<p id="entered"></p>
<p id="scrolled">0</p>
<div style="height:5000px"></div>
<script>
setTimeout(() => document.body.insertAdjacentHTML('beforeend', '<div id="late">late</div>'), 700);
window.addEventListener('scroll', () => { document.getElementById('scrolled').textContent = 'y=' + Math.round(window.scrollY); });
</script>
</body></html>"#;

fn actions(json: serde_json::Value) -> Vec<Action> {
    let actions: Vec<Action> = serde_json::from_value(json).unwrap();
    scrapix_core::browser::validate_actions(&actions).unwrap();
    actions
}

fn with_actions(actions: Vec<Action>) -> PageOptions {
    PageOptions {
        actions,
        guard_requests: true,
        ..Default::default()
    }
}

/// Every action type against a fixture page, in one sequence.
#[tokio::test]
async fn every_action_type_runs_in_order() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve(&server, "/actions", ACTIONS_PAGE).await;

    let opts = with_actions(actions(serde_json::json!([
        {"type": "wait", "selector": "#late"},
        {"type": "click", "selector": "#more"},
        {"type": "write", "selector": "#q", "text": "héllo wörld"},
        {"type": "press", "key": "Enter"},
        {"type": "scroll", "direction": "down", "amount": 2},
        {"type": "wait", "ms": 100},
        {"type": "execute_javascript", "script": "document.querySelectorAll('.loaded').length"},
        {"type": "execute_javascript", "script": "return { title: document.title, q: document.getElementById('q').value }"},
        {"type": "execute_javascript", "script": "await new Promise(r => setTimeout(r, 20)); window.scrollY > 0"},
        {"type": "execute_javascript", "script": "undefined"},
        {"type": "scroll", "direction": "up", "amount": 10},
        {"type": "execute_javascript", "script": "window.scrollY"}
    ])));
    let result = r.render_page(&url, &opts).await.unwrap();

    assert_eq!(
        returned(&result),
        vec![
            serde_json::json!(1),
            serde_json::json!({"title": "Actions", "q": "héllo wörld"}),
            serde_json::json!(true),
            serde_json::Value::Null,
            serde_json::json!(0),
        ]
    );
    // Content is captured after the actions.
    assert!(result.html.contains("class=\"loaded\""), "click effect");
    assert!(result.html.contains("entered:héllo wörld"), "write + press");
    assert!(result.html.contains("id=\"late\""), "wait for selector");
    assert!(result.html.contains(">y="), "scroll event fired");
    r.close().await;
}

fn action_error(e: ScrapixError) -> (usize, String, String) {
    match e {
        ScrapixError::Action {
            index,
            action,
            message,
        } => (index, action, message),
        other => panic!("expected an action error, got {other:?}"),
    }
}

/// A failing step names its index and type; a missing selector fails at
/// the per-action timeout rather than hanging the request.
#[tokio::test]
async fn failing_actions_report_index_and_type() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve(&server, "/actions", ACTIONS_PAGE).await;

    // Script exception.
    let err = r
        .render_page(
            &url,
            &with_actions(actions(serde_json::json!([
                {"type": "wait", "ms": 10},
                {"type": "execute_javascript", "script": "throw new Error('boom')"}
            ]))),
        )
        .await
        .unwrap_err();
    let (index, action, message) = action_error(err);
    assert_eq!((index, action.as_str()), (1, "execute_javascript"));
    assert!(message.contains("boom"), "{message}");

    // Invalid selector fails fast.
    let started = Instant::now();
    let err = r
        .render_page(
            &url,
            &with_actions(actions(
                serde_json::json!([{"type": "click", "selector": "[[nope"}]),
            )),
        )
        .await
        .unwrap_err();
    let (index, action, message) = action_error(err);
    assert_eq!((index, action.as_str()), (0, "click"));
    assert!(message.contains("invalid CSS selector"), "{message}");
    assert!(started.elapsed() < Duration::from_secs(5));

    // Missing element: bounded by the per-action timeout.
    let started = Instant::now();
    let err = r
        .render_page(
            &url,
            &with_actions(actions(serde_json::json!([
                {"type": "scroll"},
                {"type": "write", "selector": "#missing", "text": "x"}
            ]))),
        )
        .await
        .unwrap_err();
    let elapsed = started.elapsed();
    let (index, action, message) = action_error(err);
    assert_eq!((index, action.as_str()), (1, "write"));
    assert!(
        message.contains("no element matches `#missing`"),
        "{message}"
    );
    assert!(
        elapsed < ACTION_TIMEOUT + Duration::from_secs(8),
        "bounded by the action timeout, took {elapsed:?}"
    );

    // Overall budget: the second wait no longer fits.
    let mut opts = with_actions(actions(serde_json::json!([
        {"type": "wait", "ms": 700},
        {"type": "wait", "ms": 700}
    ])));
    opts.actions_budget = Some(Duration::from_secs(1));
    let (index, action, message) = action_error(r.render_page(&url, &opts).await.unwrap_err());
    assert_eq!((index, action.as_str()), (1, "wait"));
    assert!(message.contains("budget"), "{message}");

    // Unknown key.
    let (index, action, message) = action_error(
        r.render_page(
            &url,
            &with_actions(actions(
                serde_json::json!([{"type": "press", "key": "NoSuchKey"}]),
            )),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!((index, action.as_str()), (0, "press"));
    assert!(message.contains("unknown key"), "{message}");
    r.close().await;
}

/// Requests the page makes after load — a script's `fetch`, a click on a
/// link — to a non-public address are blocked by the request guard: the
/// internal endpoint never sees a request.
#[tokio::test]
async fn request_guard_blocks_internal_targets_from_actions() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    // The "internal" endpoint, addressed by raw loopback IP (never public).
    Mock::given(path("/secret"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("access-control-allow-origin", "*")
                .set_body_string("top-secret"),
        )
        .expect(0)
        .mount(&server)
        .await;
    let internal = format!("{}/secret", server.uri());
    let page =
        format!(r#"<!doctype html><html><body><a id="go" href="{internal}">go</a></body></html>"#);
    let url = serve(&server, "/page", &page).await;

    let script = format!(
        "await fetch({internal:?}).then(r => r.text()).catch(e => 'blocked: ' + e.message)"
    );
    let result = r
        .render_page(
            &url,
            &with_actions(vec![
                Action::ExecuteJavascript { script },
                Action::Click {
                    selector: "#go".into(),
                },
            ]),
        )
        .await
        .unwrap();
    let fetched = returned(&result)[0].as_str().unwrap().to_string();
    assert!(fetched.starts_with("blocked"), "{fetched}");
    assert!(
        !result.html.contains("top-secret"),
        "internal page not returned"
    );
    // Dropping the server verifies `.expect(0)`.
    drop(server);
    r.close().await;
}

/// `execute_script` goes through the same checked path.
#[tokio::test]
async fn execute_script_returns_value() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve(&server, "/actions", ACTIONS_PAGE).await;
    let v = r.execute_script(&url, "document.title").await.unwrap();
    assert_eq!(v, serde_json::json!("Actions"));
    r.close().await;
}

// ============================================================================
// Stealth, mobile emulation, cookies (SCR-76)
// ============================================================================

/// Echoes the request's `Cookie`, `User-Agent` and `Sec-CH-UA-Mobile`
/// headers into the page, plus a page script's view of the fingerprint.
struct EchoPage;

impl Respond for EchoPage {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let h = |name: &str| {
            req.headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        };
        let body = format!(
            r#"<!doctype html><html><head><title>Echo</title>
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>.desktop{{display:block}} .mobile{{display:none}}
@media (max-width: 600px) {{ .desktop{{display:none}} .mobile{{display:block}} }}</style>
<script>
  // Runs before load, like a bot-detection script would.
  const gl = document.createElement('canvas').getContext('webgl');
  const dbg = gl && gl.getExtension('WEBGL_debug_renderer_info');
  window.__fp = {{
    webdriver: navigator.webdriver,
    webdriverType: typeof navigator.webdriver,
    plugins: navigator.plugins.length,
    languages: navigator.languages,
    chrome: typeof window.chrome,
    chromeRuntime: !!(window.chrome && window.chrome.runtime),
    userAgent: navigator.userAgent,
    platform: navigator.platform,
    brands: navigator.userAgentData ? navigator.userAgentData.brands.map(b => b.brand) : null,
    uaMobile: navigator.userAgentData ? navigator.userAgentData.mobile : null,
    webglVendor: dbg ? gl.getParameter(dbg.UNMASKED_VENDOR_WEBGL) : null,
    webglRenderer: dbg ? gl.getParameter(dbg.UNMASKED_RENDERER_WEBGL) : null,
    getParameterSource: gl ? Function.prototype.toString.call(gl.getParameter) : null,
    maxTouchPoints: navigator.maxTouchPoints,
    innerWidth: window.innerWidth,
    narrow: matchMedia('(max-width: 600px)').matches,
  }};
</script></head><body>
<div class="desktop">DESKTOP LAYOUT</div><div class="mobile">MOBILE LAYOUT</div>
<pre id="cookie">{cookie}</pre><pre id="ua">{ua}</pre><pre id="chmobile">{chm}</pre>
<pre id="xtest">{xtest}</pre>
</body></html>"#,
            xtest = h("x-test"),
            cookie = h("cookie"),
            ua = h("user-agent"),
            chm = h("sec-ch-ua-mobile"),
        );
        ResponseTemplate::new(200).set_body_raw(body, "text/html; charset=utf-8")
    }
}

async fn serve_echo(server: &MockServer) -> String {
    Mock::given(path("/echo"))
        .respond_with(EchoPage)
        .mount(server)
        .await;
    format!("{}/echo", server.uri().replace("127.0.0.1", "localhost"))
}

/// Text of `<pre id="{id}">` in rendered HTML.
fn pre(html: &str, id: &str) -> String {
    let open = format!("<pre id=\"{id}\">");
    let start = html.find(&open).unwrap_or_else(|| panic!("no #{id}")) + open.len();
    let end = start + html[start..].find("</pre>").unwrap();
    html[start..end]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Render `url` with `opts` and return the page script's fingerprint.
async fn fingerprint(
    r: &CdpRenderer,
    url: &str,
    mut opts: PageOptions,
) -> (serde_json::Value, String) {
    opts.actions.push(Action::ExecuteJavascript {
        script: "window.__fp".into(),
    });
    let result = r.render_page(url, &opts).await.unwrap();
    (returned(&result).swap_remove(0), result.html)
}

/// The page's own (pre-load) script sees a regular desktop Chrome:
/// `navigator.webdriver` is undefined, no "HeadlessChrome" anywhere, and
/// plausible plugins, languages and `window.chrome`.
#[tokio::test]
async fn stealth_fingerprint_looks_like_desktop_chrome() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve_echo(&server).await;

    let (fp, html) = fingerprint(&r, &url, PageOptions::default()).await;
    eprintln!("desktop fingerprint: {fp:#}");
    assert_eq!(fp["webdriverType"], "undefined", "{fp}");
    assert!(fp["webdriver"].is_null());
    assert!(fp["plugins"].as_u64().unwrap() > 0, "{fp}");
    assert_eq!(fp["languages"], serde_json::json!(["en-US", "en"]));
    assert_eq!(fp["chrome"], "object");
    assert_eq!(fp["chromeRuntime"], true);
    let ua = fp["userAgent"].as_str().unwrap();
    assert!(!ua.contains("Headless"), "{ua}");
    assert!(ua.contains("Chrome/"), "{ua}");
    let brands = fp["brands"].to_string();
    assert!(!brands.contains("Headless"), "{brands}");
    assert!(brands.contains("Google Chrome"), "{brands}");
    assert_eq!(fp["maxTouchPoints"], 0, "desktop has no touch");
    assert_eq!(fp["uaMobile"], false);
    // No shader of a page runs in the browser: there is no WebGL.
    assert!(fp["getParameterSource"].is_null(), "{fp}");
    // The request header matches navigator.userAgent.
    let header_ua = pre(&html, "ua");
    assert!(!header_ua.contains("Headless"), "{header_ua}");
    assert_eq!(header_ua, ua);
    assert!(html.contains("DESKTOP LAYOUT"));
    r.close().await;
}

/// `mobile: true` renders the phone layout of a responsive page, with a
/// mobile user agent, client hints and touch.
#[tokio::test]
async fn mobile_emulation_renders_mobile_layout() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve_echo(&server).await;

    let opts = PageOptions {
        mobile: true,
        screenshot: Some(ScreenshotOptions { full_page: false }),
        ..Default::default()
    };
    let (fp, _) = fingerprint(&r, &url, opts.clone()).await;
    eprintln!("mobile fingerprint: {fp:#}");
    assert_eq!(fp["narrow"], true, "mobile media query matches: {fp}");
    assert_eq!(fp["innerWidth"], 412);
    assert!(fp["maxTouchPoints"].as_u64().unwrap() > 0);
    assert_eq!(fp["uaMobile"], true);
    assert!(fp["userAgent"].as_str().unwrap().contains("Android"));

    let result = r.render_page(&url, &opts).await.unwrap();
    let text = pre(&result.html, "ua");
    assert!(text.contains("Mobile Safari"), "UA header: {text}");
    assert_eq!(pre(&result.html, "chmobile"), "?1", "Sec-CH-UA-Mobile");
    let (w, _) = png_size(result.screenshot.as_deref().unwrap());
    assert!(w < 1280, "phone-width screenshot (device pixels), got {w}");

    // The same page without `mobile` is the desktop layout.
    let (fp, _) = fingerprint(&r, &url, PageOptions::default()).await;
    assert_eq!(fp["narrow"], false);
    assert_eq!(fp["innerWidth"], 1280);
    r.close().await;
}

/// Supplied cookies reach the server on the browser path; renders
/// never see each other's cookies (supplied or set by the page).
#[tokio::test]
async fn cookies_are_sent_and_isolated() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve_echo(&server).await;

    let cookie = |name: &str, value: &str| scrapix_core::browser::RequestCookie {
        name: name.into(),
        value: value.into(),
        domain: None,
        path: None,
        secure: None,
        http_only: Some(true),
    };
    let first = PageOptions {
        cookies: vec![cookie("sid", "abc123"), cookie("theme", "dark")],
        actions: vec![Action::ExecuteJavascript {
            script: "document.cookie = 'set_by_page=1; path=/'; document.cookie".into(),
        }],
        ..Default::default()
    };
    let result = r.render_page(&url, &first).await.unwrap();
    let sent = pre(&result.html, "cookie");
    assert!(sent.contains("sid=abc123"), "cookie header: {sent}");
    assert!(sent.contains("theme=dark"), "cookie header: {sent}");
    // HttpOnly cookies are not visible to the page's script.
    assert_eq!(returned(&result)[0], "set_by_page=1");

    // A later render starts from an empty jar.
    let result = r.render(&url).await.unwrap();
    assert_eq!(pre(&result.html, "cookie"), "", "no cookie leaks");
    r.close().await;
}

/// `extra_headers` reach the server on the browser path.
#[tokio::test]
async fn extra_headers_are_sent() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve_echo(&server).await;
    let opts = PageOptions {
        extra_headers: vec![("X-Test".into(), "lab-recheck".into())],
        ..Default::default()
    };
    let result = r.render_page(&url, &opts).await.unwrap();
    assert_eq!(pre(&result.html, "xtest"), "lab-recheck");
    r.close().await;
}

/// `timeout` bounds the render: a slow page fails with `Timeout` instead of
/// waiting for it, and the renderer stays usable.
#[tokio::test]
async fn timeout_bounds_the_render() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("<html><body>late</body></html>", "text/html")
                .set_delay(Duration::from_secs(60)),
        )
        .mount(&server)
        .await;
    let url = format!("{}/slow", server.uri().replace("127.0.0.1", "localhost"));
    let opts = PageOptions {
        timeout: Some(Duration::from_secs(3)),
        ..Default::default()
    };
    let started = Instant::now();
    let err = r.render_page(&url, &opts).await.unwrap_err();
    assert!(matches!(err, ScrapixError::Timeout(_)), "{err:?}");
    // Well before the renderer's own timeout (20 s).
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );

    let fast = serve(&server, "/fast", "<html><body>ok</body></html>").await;
    let result = r.render(&fast).await.unwrap();
    assert!(result.html.contains("ok"));
    r.close().await;
}

/// A page that loads a stylesheet and a font is still reported as
/// `text/html` with its own status: a subresource's response once stood in
/// for the document's, and browser crawls skipped every page as
/// "unsupported content type text/css".
#[tokio::test]
async fn subresources_do_not_replace_the_document_response() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/style.css"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "@font-face { font-family: F; src: url(/font.woff2) format('woff2'); } body { font-family: F; }",
            "text/css; charset=utf-8",
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/font.woff2"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![0u8; 64], "font/woff2"))
        .mount(&server)
        .await;
    let url = serve(
        &server,
        "/styled",
        r#"<html><head><link rel="stylesheet" href="/style.css"></head>
        <body><h1>Styled page</h1><p>Text in a web font.</p></body></html>"#,
    )
    .await;

    for _ in 0..3 {
        let result = r.render_page(&url, &PageOptions::default()).await.unwrap();
        let ct = result.content_type.clone().unwrap_or_default();
        assert!(ct.starts_with("text/html"), "content type: {ct}");
        assert_eq!(result.status, 200);
        assert!(result.html.contains("Styled page"));
    }
    r.close().await;
}

/// Mount a page at `/{tag}` that loads its own image, stylesheet (which
/// loads a web font), audio clip and script, and return its URL. Each tag
/// has its own subresource URLs, so the browser's caches cannot hide a
/// request from the server.
async fn serve_page_with_subresources(server: &MockServer, tag: &str) -> String {
    let asset = |route: String, body: Vec<u8>, mime: &'static str| async move {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, mime))
            .mount(server)
            .await;
    };
    asset(format!("/{tag}/pixel.png"), vec![0u8; 64], "image/png").await;
    asset(format!("/{tag}/bg.png"), vec![0u8; 64], "image/png").await;
    asset(format!("/{tag}/font.woff2"), vec![0u8; 64], "font/woff2").await;
    asset(format!("/{tag}/clip.wav"), vec![0u8; 64], "audio/wav").await;
    asset(
        format!("/{tag}/style.css"),
        format!(
            "@font-face {{ font-family: F; src: url(/{tag}/font.woff2) format('woff2'); }} \
             body {{ font-family: F; background: url(/{tag}/bg.png); }}"
        )
        .into_bytes(),
        "text/css; charset=utf-8",
    )
    .await;
    asset(
        format!("/{tag}/app.js"),
        b"document.getElementById('out').textContent = 'script ran';".to_vec(),
        "application/javascript",
    )
    .await;
    serve(
        server,
        &format!("/{tag}"),
        &format!(
            r#"<html><head><link rel="stylesheet" href="/{tag}/style.css"></head>
            <body><h1>Page with subresources</h1><p id="out">waiting</p>
            <img src="/{tag}/pixel.png"><audio src="/{tag}/clip.wav" preload="auto"></audio>
            <script src="/{tag}/app.js"></script></body></html>"#
        ),
    )
    .await
}

/// How many requests the server received for `route`.
async fn requests_for(server: &MockServer, route: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == route)
        .count()
}

/// With `block_images` / `block_fonts` / `block_media`, a render that
/// returns no pixels does not request those subresources (the document,
/// stylesheets and scripts still load), with or without the request guard;
/// a screenshot render, or one asking for every resource, loads them all.
#[tokio::test]
async fn blocked_resources_are_not_requested_unless_the_render_needs_pixels() {
    let Some(r) = renderer_with(|b| b.block_images(true).block_fonts(true).block_media(true)).await
    else {
        return;
    };
    let server = MockServer::start().await;

    // Resource blocking alone, then with the request guard (the default).
    for (tag, opts) in [
        (
            "plain",
            PageOptions {
                guard_requests: false,
                ..Default::default()
            },
        ),
        ("guarded", PageOptions::default()),
    ] {
        let url = serve_page_with_subresources(&server, tag).await;
        let result = r.render_page(&url, &opts).await.unwrap();
        assert_eq!(result.status, 200, "{tag}");
        assert!(result.html.contains("Page with subresources"), "{tag}");
        assert!(
            result.html.contains("script ran"),
            "{tag}: scripts must run"
        );
        // Let any request still on its way reach the server.
        tokio::time::sleep(Duration::from_millis(300)).await;
        for blocked in ["pixel.png", "bg.png", "font.woff2", "clip.wav"] {
            assert_eq!(
                requests_for(&server, &format!("/{tag}/{blocked}")).await,
                0,
                "{tag}: {blocked} must not be requested"
            );
        }
        for loaded in ["style.css", "app.js"] {
            assert!(
                requests_for(&server, &format!("/{tag}/{loaded}")).await >= 1,
                "{tag}: {loaded} must still load"
            );
        }
    }

    // Renders that need everything.
    for (tag, opts) in [
        (
            "shot",
            PageOptions {
                screenshot: Some(ScreenshotOptions { full_page: false }),
                ..Default::default()
            },
        ),
        (
            "shot-guarded",
            PageOptions {
                screenshot: Some(ScreenshotOptions { full_page: true }),
                guard_requests: true,
                ..Default::default()
            },
        ),
        (
            "all",
            PageOptions {
                load_all_resources: true,
                ..Default::default()
            },
        ),
    ] {
        let url = serve_page_with_subresources(&server, tag).await;
        let result = r.render_page(&url, &opts).await.unwrap();
        assert!(result.html.contains("script ran"), "{tag}");
        if opts.screenshot.is_some() {
            assert!(result.screenshot.is_some(), "{tag}");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        for loaded in ["pixel.png", "bg.png", "font.woff2", "style.css", "app.js"] {
            assert!(
                requests_for(&server, &format!("/{tag}/{loaded}")).await >= 1,
                "{tag}: {loaded} must be requested"
            );
        }
    }
    r.close().await;
}

/// Blocking stylesheets is its own switch, and a renderer without any
/// `block_*` setting (the default) loads everything.
#[tokio::test]
async fn stylesheets_are_blocked_only_when_asked() {
    let Some(r) = renderer_with(|b| b.block_stylesheets(true)).await else {
        return;
    };
    let server = MockServer::start().await;
    let url = serve_page_with_subresources(&server, "nocss").await;
    let result = r.render_page(&url, &PageOptions::default()).await.unwrap();
    assert!(result.html.contains("script ran"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(requests_for(&server, "/nocss/style.css").await, 0);
    // The font is only referenced by the stylesheet.
    assert_eq!(requests_for(&server, "/nocss/font.woff2").await, 0);
    assert!(requests_for(&server, "/nocss/pixel.png").await >= 1);
    r.close().await;

    let Some(r) = renderer().await else { return };
    let url = serve_page_with_subresources(&server, "default").await;
    let result = r.render_page(&url, &PageOptions::default()).await.unwrap();
    assert!(result.html.contains("script ran"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    for loaded in ["pixel.png", "font.woff2", "style.css"] {
        assert!(
            requests_for(&server, &format!("/default/{loaded}")).await >= 1,
            "{loaded} must be requested"
        );
    }
    r.close().await;
}

/// Mount an "internal" endpoint (addressed by raw loopback IP, never
/// public) and a page on `localhost` showing one internal and one public
/// image; returns the page URL and the internal base URL. The internal
/// routes expect no request at all (verified when the server is dropped).
async fn serve_guarded_page(server: &MockServer) -> (String, String) {
    Mock::given(path("/secret"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("access-control-allow-origin", "*")
                .set_body_string("top-secret"),
        )
        .expect(0)
        .mount(server)
        .await;
    Mock::given(path("/secret.png"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![0u8; 64], "image/png"))
        .expect(0)
        .mount(server)
        .await;
    Mock::given(path("/public.png"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![0u8; 64], "image/png"))
        .mount(server)
        .await;
    let internal = server.uri();
    let page = format!(
        r#"<!doctype html><html><body><p>guarded</p>
        <img src="{internal}/secret.png"><img src="/public.png"></body></html>"#
    );
    (serve(server, "/guarded-page", &page).await, internal)
}

/// The request guard keeps failing internal targets when resource blocking
/// shares its interception. Without pixels neither image is requested (the
/// internal one would be refused by the guard anyway); with a screenshot
/// and actions everything loads again, and the guard alone still keeps the
/// internal image and an internal `fetch` from being sent.
#[tokio::test]
async fn request_guard_still_applies_with_resource_blocking() {
    let Some(r) = renderer_with(|b| b.block_images(true)).await else {
        return;
    };

    let server = MockServer::start().await;
    let (url, _) = serve_guarded_page(&server).await;
    let opts = PageOptions {
        guard_requests: true,
        ..Default::default()
    };
    let result = r.render_page(&url, &opts).await.unwrap();
    assert!(result.html.contains("guarded"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(requests_for(&server, "/public.png").await, 0);
    drop(server);

    let server = MockServer::start().await;
    let (url, internal) = serve_guarded_page(&server).await;
    let script = format!(
        "await fetch('{internal}/secret').then(r => r.text()).catch(e => 'blocked: ' + e.message)"
    );
    let mut opts = with_actions(vec![Action::ExecuteJavascript { script }]);
    opts.screenshot = Some(ScreenshotOptions { full_page: false });
    let result = r.render_page(&url, &opts).await.unwrap();
    let fetched = returned(&result)[0].as_str().unwrap().to_string();
    assert!(fetched.starts_with("blocked"), "{fetched}");
    assert!(result.screenshot.is_some());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(requests_for(&server, "/public.png").await >= 1);
    drop(server);
    r.close().await;
}

/// A render that runs page actions loads everything: clicks and scrolls
/// depend on the page's layout.
#[tokio::test]
async fn renders_with_actions_load_every_resource() {
    let Some(r) = renderer_with(|b| b.block_images(true).block_fonts(true).block_media(true)).await
    else {
        return;
    };
    let server = MockServer::start().await;
    let url = serve_page_with_subresources(&server, "acted").await;
    let opts = with_actions(actions(serde_json::json!([{"type": "wait", "ms": 100}])));
    let result = r.render_page(&url, &opts).await.unwrap();
    assert!(result.html.contains("script ran"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    for loaded in ["pixel.png", "font.woff2", "style.css"] {
        assert!(
            requests_for(&server, &format!("/acted/{loaded}")).await >= 1,
            "{loaded} must be requested"
        );
    }
    r.close().await;
}

/// `timeout_after_slot` starts the render's timeout once it holds its
/// browser slot: a render queued behind another keeps its whole budget.
#[tokio::test]
async fn timeout_can_start_after_the_browser_slot() {
    let Some(r) = renderer_with(|b| b.max_concurrent_pages(1)).await else {
        return;
    };
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(8))
                .set_body_raw("<html><body>slow page</body></html>", "text/html"),
        )
        .mount(&server)
        .await;
    let fast = serve(&server, "/fast", "<html><body>fast page</body></html>").await;
    let slow = fast.replace("/fast", "/slow");

    // Both wait for the slot longer than their timeout.
    let strict = PageOptions {
        timeout: Some(Duration::from_secs(4)),
        ..Default::default()
    };
    let queued = PageOptions {
        timeout_after_slot: true,
        ..strict.clone()
    };
    let behind = async {
        while requests_for(&server, "/slow").await == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::join!(r.render_page(&fast, &queued), r.render_page(&fast, &strict))
    };
    let (holder, (queued, strict)) = tokio::join!(r.render(&slow), behind);
    assert!(holder.is_ok(), "{holder:?}");
    assert!(queued.is_ok(), "{queued:?}");
    assert!(
        matches!(strict, Err(ScrapixError::Timeout(_))),
        "{strict:?}"
    );
    r.close().await;
}

/// A page holding every connection it may have does not slow down the
/// render beside it, and its connections end with its render.
#[tokio::test]
async fn a_page_with_many_connections_does_not_hold_up_another_render() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use tokio::io::AsyncReadExt;

    let Some(r) = renderer_with(|b| b.max_concurrent_pages(2)).await else {
        return;
    };
    // Accepts connections and never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    let open = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = open.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = silent.accept().await {
            let counter = counter.clone();
            counter.fetch_add(1, SeqCst);
            tokio::spawn(async move {
                // Until the other side is gone.
                let mut received = [0; 1024];
                while matches!(stream.read(&mut received).await, Ok(n) if n > 0) {}
                counter.fetch_sub(1, SeqCst);
            });
        }
    });
    let server = MockServer::start().await;
    let greedy = serve(
        &server,
        "/greedy",
        &format!(
            "<html><body>greedy<script>for (let i = 0; i < 200; i++)\
             new WebSocket('ws://h' + i + '.localhost:{port}/')</script></body></html>"
        ),
    )
    .await;
    let plain = serve(&server, "/plain", "<html><body>plain</body></html>").await;

    // Longer than the rest of the test, which drops the render.
    let hold = with_actions(actions(
        serde_json::json!([{"type": "wait", "ms": ACTIONS_BUDGET.as_millis() as u64 - 1000}]),
    ));
    {
        let mut greedy = std::pin::pin!(r.render_page(&greedy, &hold));
        let beside = async {
            // Until the page opens no more of them.
            let mut before = 0;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let now = open.load(SeqCst);
                if now >= 32 && now == before {
                    break;
                }
                before = now;
            }
            r.render(&plain).await
        };
        tokio::select! {
            biased;
            ended = &mut greedy => panic!("the plain render waited for the other one: {ended:?}"),
            plain = beside => assert!(plain.unwrap().html.contains("plain")),
        }
        assert!(open.load(SeqCst) >= 32, "the page let its connections go");
    }
    let dropped = Instant::now();
    while open.load(SeqCst) > 0 {
        assert!(
            dropped.elapsed() < Duration::from_secs(10),
            "{} connections outlive their render",
            open.load(SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    r.close().await;
}

/// Cookies, storage and cache of one crawl render are gone in the next,
/// which may belong to another project.
#[tokio::test]
async fn crawl_renders_share_no_state() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    Mock::given(path("/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("set-cookie", "sid=secret; Path=/; Max-Age=3600")
                .set_body_raw(
                    "<html><body><script>localStorage.setItem('k', 'secret')</script></body></html>",
                    "text/html",
                ),
        )
        .mount(&server)
        .await;
    Mock::given(path("/cached.js"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "max-age=3600")
                .set_body_raw("", "application/javascript"),
        )
        .mount(&server)
        .await;
    let echo = serve_echo(&server).await;
    let base = echo.trim_end_matches("/echo").to_string();
    let storage = serve(
        &server,
        "/storage",
        "<html><body><pre id=\"k\"></pre><script src=\"/cached.js\"></script><script>\
         document.getElementById('k').textContent = localStorage.getItem('k') || ''\
         </script></body></html>",
    )
    .await;

    let fetch = |url: String| {
        let r = &r;
        async move {
            r.fetch_with_options(&CrawlUrl::seed(&url), &FetchOptions::default())
                .await
                .unwrap()
        }
    };
    fetch(format!("{base}/login")).await;
    assert_eq!(pre(&fetch(echo).await.html, "cookie"), "");
    assert_eq!(pre(&fetch(storage.clone()).await.html, "k"), "");
    fetch(storage).await;
    assert_eq!(requests_for(&server, "/cached.js").await, 2);
    r.close().await;
}

/// The status and headers are the main document's own, with and without
/// subresources, an empty body, or an iframe that answers otherwise.
#[tokio::test]
async fn error_statuses_are_reported() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    serve(&server, "/ok-frame", "<html><body>frame</body></html>").await;
    Mock::given(path("/style.css"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("body{}", "text/css"))
        .mount(&server)
        .await;
    let base = server.uri().replace("127.0.0.1", "localhost");
    let bodies = [
        "<html><body>plain</body></html>",
        r#"<html><head><link rel="stylesheet" href="/style.css"></head>
        <body>loaded<iframe src="/ok-frame"></iframe></body></html>"#,
        "",
    ];
    for status in [404, 403, 429, 503] {
        for (i, body) in bodies.iter().enumerate() {
            let route = format!("/{status}/{i}");
            Mock::given(path(route.as_str()))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("retry-after", "7")
                        .set_body_raw(*body, "text/html; charset=utf-8"),
                )
                .mount(&server)
                .await;
            let url = format!("{base}{route}");
            let result = r.render(&url).await.unwrap();
            assert_eq!(result.status, status, "{route}");
            assert_eq!(result.headers["retry-after"], "7", "{route}");
            assert_eq!(result.final_url, url);
            assert!(
                result.content_type.unwrap().starts_with("text/html"),
                "{route}"
            );
        }
    }

    // The answer at the end of a redirect.
    Mock::given(path("/moved"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/404/0"))
        .mount(&server)
        .await;
    let result = r.render(&format!("{base}/moved")).await.unwrap();
    assert_eq!(result.status, 404);
    assert_eq!(result.final_url, format!("{base}/404/0"));
    r.close().await;
}

/// A page that navigates while it is read: the URL, the HTML and the
/// status returned always belong to the same document. (The URL used to be
/// read and checked first, the screenshot taken, and the HTML read last.)
#[tokio::test]
async fn url_html_and_status_come_from_one_document() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let base = server.uri().replace("127.0.0.1", "localhost");
    Mock::given(path("/b"))
        .respond_with(
            ResponseTemplate::new(203)
                .set_body_raw("<html><body>document-b</body></html>", "text/html"),
        )
        .mount(&server)
        .await;
    let options = PageOptions {
        screenshot: Some(ScreenshotOptions { full_page: true }),
        ..Default::default()
    };
    // The navigation falls at every point of the render in turn.
    for delay in (0..1500).step_by(100) {
        let url = serve(
            &server,
            &format!("/a{delay}"),
            &format!(
                "<html><body><div style='height:3000px'>document-a</div><script>\
                 setTimeout(() => location.replace('/b'), {delay})</script></body></html>"
            ),
        )
        .await;
        let result = r.render_page(&url, &options).await.unwrap();
        let (name, status) = if result.final_url == url {
            ("document-a", 200)
        } else {
            assert_eq!(result.final_url, format!("{base}/b"));
            ("document-b", 203)
        };
        assert!(
            result.html.contains(name),
            "{delay} ms: {} with {}",
            result.final_url,
            result.html
        );
        assert_eq!(result.status, status, "{delay} ms");
    }
    r.close().await;
}

/// A page that rewrites its URL, then leaves for an internal address, is
/// never returned with the internal page's content.
#[tokio::test]
async fn a_late_navigation_to_an_internal_address_returns_no_internal_content() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    Mock::given(path("/internal"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("top-secret", "text/html"))
        .expect(0)
        .mount(&server)
        .await;
    for delay in [0, 100, 300, 500, 520, 560, 700] {
        let url = serve(
            &server,
            &format!("/late-{delay}"),
            &format!(
                "<html><body>own page<script>history.replaceState(null, '', '/x');\
                 setTimeout(() => {{ location = '{}/internal' }}, {delay})</script></body></html>",
                server.uri()
            ),
        )
        .await;
        match r.render(&url).await {
            Ok(result) => {
                assert!(result.html.contains("own page"), "{}", result.html);
                assert!(!result.html.contains("top-secret"));
            }
            Err(e) => assert!(matches!(e, ScrapixError::Refused(_)), "{e:?}"),
        }
    }
    drop(server);
    r.close().await;
}

/// Old libraries define `toJSON` on arrays and strings, and a page can
/// replace the DOM's own accessors: what is returned is still the document.
#[tokio::test]
async fn capture_ignores_what_the_page_redefines() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let old_library = serve(
        &server,
        "/old-library",
        "<!doctype html><html><head><script>\
         Array.prototype.toJSON = function () { return '[array]'; };\
         String.prototype.toJSON = function () { return '[string]'; };\
         Object.prototype.toJSON = function () { return '[object]'; };\
         </script></head><body><p>real content</p></body></html>",
    )
    .await;
    let hostile = serve(
        &server,
        "/hostile",
        "<!doctype html><html><body><p>real content</p>\
         <form name='documentElement'></form><form name='doctype'></form>\
         <form name='contentType'></form><script>\
         const fake = { get() { return 'faked'; }, configurable: true };\
         Object.defineProperty(Element.prototype, 'outerHTML', fake);\
         Object.defineProperty(Document.prototype, 'documentElement', fake);\
         Object.defineProperty(document, 'readyState', fake);\
         XMLSerializer.prototype.serializeToString = () => 'faked';\
         JSON.stringify = () => 'faked';\
         String.prototype.concat = () => 'faked';\
         </script></body></html>",
    )
    .await;
    // Half of a surrogate pair is legal in a page, not in JSON.
    let surrogate = serve(
        &server,
        "/surrogate",
        "<!doctype html><html><body><p>real content</p><p id='s'></p><script>\
         document.getElementById('s').textContent = 'cut \\ud83d here';\
         </script></body></html>",
    )
    .await;
    for url in [old_library, hostile, surrogate] {
        let result = r
            .render(&url)
            .await
            .unwrap_or_else(|e| panic!("{url}: {e}"));
        assert_eq!((result.status, &result.final_url), (200, &url));
        assert!(result.html.starts_with("<!DOCTYPE html><html>"), "{url}");
        assert!(
            result.html.contains("<p>real content</p>"),
            "{url}: {}",
            result.html
        );
    }
    r.close().await;
}

/// A server whose every page but `/slow` is `first`, and whose `/slow`
/// sends its last element `body_time` after its first (never, if `None`).
async fn slow_body_server(first: String, body_time: Option<Duration>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let first = first.clone();
            tokio::spawn(async move {
                let mut request = vec![0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let slow = request[..read].starts_with(b"GET /slow ");
                let (status, body) = if slow {
                    ("203 Slow", "<html><body><p>slow start</p>")
                } else {
                    ("200 OK", first.as_str())
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: text/html\r\nconnection: close\r\n\r\n"
                );
                let _ = stream.write_all((head + body).as_bytes()).await;
                if slow {
                    match body_time {
                        Some(time) => tokio::time::sleep(time).await,
                        None => std::future::pending().await,
                    }
                    let _ = stream
                        .write_all(b"<p id='last'>slow end</p></body></html>")
                        .await;
                }
            });
        }
    });
    format!("http://localhost:{port}")
}

/// A page that leaves while it is captured is returned as the document it
/// went to only once that document has fully arrived.
#[tokio::test]
async fn a_document_reached_during_capture_is_returned_whole() {
    let Some(r) = renderer().await else { return };
    let options = PageOptions {
        screenshot: Some(ScreenshotOptions { full_page: true }),
        ..Default::default()
    };
    let mut reached = 0;
    for delay in (0..240).step_by(20) {
        let base = slow_body_server(
            format!(
                "<html><body><div style='height:3000px'>first</div><script>\
                 addEventListener('load', () => setTimeout(() => location.replace('/slow'), {delay}))\
                 </script></body></html>"
            ),
            Some(Duration::from_millis(1500)),
        )
        .await;
        let started = Instant::now();
        let result = r
            .render_page(&format!("{base}/first"), &options)
            .await
            .unwrap_or_else(|e| panic!("{delay} ms: {e}"));
        let took = started.elapsed();
        assert!(took < Duration::from_secs(12), "{delay} ms: took {took:?}");
        if result.final_url.ends_with("/slow") {
            reached += 1;
            assert_eq!(result.status, 203, "{delay} ms");
            assert!(result.html.contains("slow end"), "{delay} ms: truncated");
        } else {
            assert_eq!(result.status, 200, "{delay} ms");
            assert!(result.html.contains("first"), "{delay} ms");
        }
    }
    assert!(reached > 0, "no render met the navigation");
    r.close().await;
}

/// A document that never arrives in full is an error, not a short page.
#[tokio::test]
async fn a_document_that_never_finishes_is_an_error() {
    let Some(r) = renderer_with(|b| b.timeout(Duration::from_secs(3))).await else {
        return;
    };
    let base = slow_body_server("<html><body>first</body></html>".to_string(), None).await;
    let started = Instant::now();
    let result = r
        .render_page(
            &format!("{base}/first"),
            &with_actions(actions(serde_json::json!([
                {"type": "execute_javascript", "script": "location.replace('/slow')"}
            ]))),
        )
        .await;
    assert!(result.is_err(), "{:?}", result.map(|r| r.html));
    assert!(started.elapsed() < Duration::from_secs(15));
    r.close().await;
}

/// `document.write` after the page loaded, never closed: the document stays
/// "loading" although all of it is there.
#[tokio::test]
async fn a_document_left_open_by_a_script_is_returned() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve(
        &server,
        "/written",
        "<html><body>first<script>addEventListener('load', () => \
         document.write('<p>written later</p>'))</script></body></html>",
    )
    .await;
    let result = r.render(&url).await.unwrap();
    assert!(result.html.contains("written later"), "{}", result.html);
    r.close().await;
}

/// The values of header `name` the server got on requests for `route`.
async fn header_seen(server: &MockServer, route: &str, name: &str) -> Vec<Option<String>> {
    let requests = server.received_requests().await.unwrap_or_default();
    requests
        .iter()
        .filter(|r| r.url.path() == route)
        .map(|r| {
            r.headers
                .get(name)
                .map(|v| v.to_str().unwrap_or_default().to_string())
        })
        .collect()
}

/// A job's headers are credentials as often as not: they go to the site
/// being rendered (redirects within it included) and to the job's own
/// domains, never to the other hosts its pages load from or lead to.
#[tokio::test]
async fn extra_headers_stay_on_the_rendered_site() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let own = server.uri().replace("127.0.0.1", "localhost");
    let other = server.uri().replace("127.0.0.1", "other.localhost");
    for (route, mime) in [
        ("/own.js", "application/javascript"),
        ("/other.js", "application/javascript"),
        ("/other-data", "text/plain"),
        ("/landing", "text/html"),
    ] {
        Mock::given(path(route))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("access-control-allow-origin", "*")
                    .set_body_raw("/* x */", mime),
            )
            .mount(&server)
            .await;
    }
    let url = serve(
        &server,
        "/page",
        &format!(
            "<html><body><p>private docs</p><script src='{own}/own.js'></script>\
             <script src='{other}/other.js'></script>\
             <script>fetch('{other}/other-data').then(r => r.text())\
             .then(() => document.body.append('done'))</script></body></html>"
        ),
    )
    .await;
    for (route, to) in [
        ("/hop", "/page".to_string()),
        ("/away", format!("{other}/landing")),
    ] {
        Mock::given(path(route))
            .respond_with(ResponseTemplate::new(302).insert_header("location", to))
            .mount(&server)
            .await;
    }
    let options = FetchOptions {
        extra_headers: vec![
            ("Authorization".into(), "Bearer t".into()),
            ("X-Api-Key".into(), "k".into()),
        ],
        ..Default::default()
    };
    let hop = url.replace("/page", "/hop");
    r.fetch_with_options(&CrawlUrl::seed(&hop), &options)
        .await
        .unwrap();
    let _ = r
        .fetch_with_options(&CrawlUrl::seed(format!("{own}/away")), &options)
        .await;
    for (name, value) in [("authorization", "Bearer t"), ("x-api-key", "k")] {
        for route in ["/hop", "/page", "/own.js", "/away"] {
            let seen = header_seen(&server, route, name).await;
            assert!(!seen.is_empty(), "{route} was not requested");
            assert!(
                seen.iter().all(|v| v.as_deref() == Some(value)),
                "{route} {name}: {seen:?}"
            );
        }
        for route in ["/other.js", "/other-data", "/landing"] {
            let seen = header_seen(&server, route, name).await;
            assert!(!seen.is_empty(), "{route} was not requested");
            assert!(seen.iter().all(Option::is_none), "{route} {name}: {seen:?}");
        }
    }
    r.close().await;
}

/// A page wider than any screen is cropped, whatever its height.
#[tokio::test]
async fn screenshots_are_capped_in_both_directions() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let shot = PageOptions {
        screenshot: Some(ScreenshotOptions { full_page: true }),
        ..Default::default()
    };
    let wide = serve(
        &server,
        "/wide",
        "<html><body style='margin:0'><div style='width:20000px;height:100px'>wide</div></body></html>",
    )
    .await;
    let (w, _) = png_size(
        &r.render_page(&wide, &shot)
            .await
            .unwrap()
            .screenshot
            .expect("screenshot"),
    );
    assert!(w <= 4096, "width {w}");
    r.close().await;
}

/// A page that grows without limit is refused, not returned.
#[tokio::test]
async fn an_oversized_document_is_refused() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve(
        &server,
        "/big",
        "<html><body><script>document.body.textContent = 'x'.repeat(30e6)</script></body></html>",
    )
    .await;
    let error = r.render(&url).await.map(|p| p.html.len()).unwrap_err();
    assert!(
        matches!(&error, ScrapixError::Crawl(m) if m.contains("too large")),
        "{error:?}"
    );
    r.close().await;
}

/// Failures that may pass are told apart from the page's own: a crawl
/// retries the first kind.
#[tokio::test]
async fn a_dropped_connection_and_a_timeout_are_transient() {
    let Some(r) = renderer_with(|b| b.timeout(Duration::from_secs(2))).await else {
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dropping = tokio::spawn(async move { while listener.accept().await.is_ok() {} });
    let error = r
        .render(&format!("http://localhost:{port}/"))
        .await
        .unwrap_err();
    assert!(matches!(error, ScrapixError::Connection(_)), "{error:?}");
    dropping.abort();

    let body = "<html><body><script src='/late.js'></script></body></html>";
    let server = MockServer::start().await;
    let url = serve(&server, "/slow", body).await;
    Mock::given(path("/late.js"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
        .mount(&server)
        .await;
    let started = Instant::now();
    let error = r.render(&url).await.unwrap_err();
    assert!(matches!(error, ScrapixError::Timeout(_)), "{error:?}");
    // At the renderer's own limit.
    let took = started.elapsed();
    assert!(took < Duration::from_secs(10), "{took:?}");
    r.close().await;
}

/// A renderer given more than 30 s lets a page load for longer, whether the
/// document or one of its subresources is what takes long.
#[tokio::test]
async fn a_page_may_take_longer_than_thirty_seconds() {
    let Some(r) = renderer_with(|b| b.timeout(Duration::from_secs(45))).await else {
        return;
    };
    let server = MockServer::start().await;
    let slow = || ResponseTemplate::new(200).set_delay(Duration::from_secs(33));
    let late = "<html><body>late document</body></html>";
    Mock::given(path("/late"))
        .respond_with(slow().set_body_raw(late, "text/html"))
        .mount(&server)
        .await;
    let script = "document.body.append('from the late script')";
    Mock::given(path("/late.js"))
        .respond_with(slow().set_body_raw(script, "text/javascript"))
        .mount(&server)
        .await;
    let body = "<html><body><script async src='/late.js'></script></body></html>";
    let page = serve(&server, "/page", body).await;
    let document = page.replace("/page", "/late");
    let (page, document) = tokio::join!(r.render(&page), r.render(&document));
    assert!(page.unwrap().html.contains("from the late script</"));
    let document = document.unwrap();
    assert!(document.html.contains("late document"));
    assert_eq!(document.status, 200);
    assert!(document.final_url.ends_with("/late"));
    r.close().await;
}

/// Extra headers come on top of what the browser sends by itself: cookies,
/// user agent and client hints stay.
#[tokio::test]
async fn extra_headers_keep_the_browsers_own() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve_echo(&server).await;
    let options = PageOptions {
        extra_headers: vec![("X-Test".into(), "added".into())],
        cookies: serde_json::from_value(serde_json::json!([{ "name": "s", "value": "abc" }]))
            .unwrap(),
        mobile: true,
        ..Default::default()
    };
    let html = r.render_page(&url, &options).await.unwrap().html;
    assert_eq!(pre(&html, "xtest"), "added");
    assert!(pre(&html, "cookie").contains("s=abc"), "{html}");
    assert!(pre(&html, "ua").contains("Android"), "{html}");
    r.close().await;
}

/// The job's own domains get its headers too.
#[tokio::test]
async fn extra_headers_go_to_the_jobs_domains() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let other = server.uri().replace("127.0.0.1", "other.localhost");
    serve(&server, "/lib.js", "/* x */").await;
    let page = format!("<html><body>x<script src='{other}/lib.js'></script></body></html>");
    let url = serve(&server, "/page", &page).await;
    for (domains, expected) in [
        (vec![], None),
        (vec!["other.localhost".to_string()], Some("k".to_string())),
    ] {
        let before = header_seen(&server, "/lib.js", "x-api-key").await.len();
        let options = FetchOptions {
            extra_headers: vec![("X-Api-Key".into(), "k".into())],
            header_domains: domains,
            ..Default::default()
        };
        r.fetch_with_options(&CrawlUrl::seed(&url), &options)
            .await
            .unwrap();
        let seen = header_seen(&server, "/lib.js", "x-api-key")
            .await
            .split_off(before);
        assert_eq!(seen, [expected]);
    }
    r.close().await;
}

/// Popups and WebSockets a script action opens are under the same rules as
/// the page.
#[tokio::test]
async fn scripts_reach_no_internal_address_by_popup_or_websocket() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let internal = server.uri();
    let sockets = internal.replace("http", "ws");
    let url = serve(&server, "/page", "<html><body>x</body></html>").await;
    let script = format!(
        "await new Promise(done => {{
           window.open('{internal}/popup');
           const socket = new WebSocket('{sockets}/socket');
           socket.onopen = () => done('open');
           socket.onerror = () => done('refused');
         }})"
    );
    let options = with_actions(actions(serde_json::json!([
        { "type": "execute_javascript", "script": script },
        { "type": "wait", "ms": 1000 }
    ])));
    let result = r.render_page(&url, &options).await.unwrap();
    assert_eq!(returned(&result), ["refused"]);
    let requests = server.received_requests().await.unwrap();
    let paths: Vec<_> = requests.iter().map(|r| r.url.path()).collect();
    assert!(
        !paths.contains(&"/popup") && !paths.contains(&"/socket"),
        "{paths:?}"
    );
    r.close().await;
}

/// What a page or a script makes the browser say is limited: a script that
/// returns too much fails, alone or with the ones before it, and anything
/// else that large is dropped. The browser and its other renders go on.
#[tokio::test]
async fn oversized_script_values_are_refused() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let url = serve(&server, "/page", "<html><body>x</body></html>").await;
    let run = |scripts: &[&str]| {
        let scripts: Vec<_> = scripts
            .iter()
            .map(|s| serde_json::json!({ "type": "execute_javascript", "script": s }))
            .collect();
        with_actions(actions(scripts.into()))
    };
    for (scripts, failed) in [
        (vec!["'x'.repeat(5e7)"], 0),
        (vec!["return ['x'.repeat(6e6)]", "'x'.repeat(6e6)"], 1),
        // Within 10 MB of JSON, a gigabyte once parsed.
        (vec!["Array.from({length: 1.2e6}, () => ({a: 0}))"], 0),
        (
            vec!["1", "let a = []; for (let i = 0; i < 200; i++) a = [a]; a"],
            1,
        ),
    ] {
        let error = r.render_page(&url, &run(&scripts)).await.unwrap_err();
        assert!(
            matches!(&error, ScrapixError::Action { index, message, .. }
                if *index == failed && message.contains("at most 10 MB")),
            "{error:?}"
        );
    }
    // Text that is not ASCII takes more room on the way than in the answer.
    let options = run(&[
        "console.log('x'.repeat(5e7)); 'logged'",
        "'\u{65e5}'.repeat(3e6)",
    ]);
    let result = r.render_page(&url, &options).await.unwrap();
    let returned = returned(&result);
    assert_eq!(returned[0], "logged");
    assert_eq!(returned[1].as_str().map(str::len), Some(9_000_000));
    r.close().await;
}

/// Values keep their type and shape, whatever the page redefined.
#[tokio::test]
async fn script_values_keep_their_shape() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    let plain = serve(&server, "/plain", "<html><body>x</body></html>").await;
    let hostile = serve(
        &server,
        "/hostile",
        "<html><body>x<script>
         JSON.stringify = () => 'fake'; JSON.parse = () => 'fake';
         Object.prototype.toJSON = () => 'fake'; Array.prototype.toJSON = () => 'fake';
         String.prototype.toString = () => 'fake'; Array.prototype.join = () => 'fake';
         </script></body></html>",
    )
    .await;
    let scripts = [
        ("1.5", serde_json::json!(1.5)),
        ("'a\"b\\n'", serde_json::json!("a\"b\n")),
        ("null", serde_json::json!(null)),
        ("undefined", serde_json::json!(null)),
        ("NaN", serde_json::json!("NaN")),
        ("10n", serde_json::json!("10n")),
        ("[1, [], {}, true]", serde_json::json!([1, [], {}, true])),
        (
            "({b: {c: null}, a: 'x'})",
            serde_json::json!({"b": {"c": null}, "a": "x"}),
        ),
        (
            "(async () => ({done: 1}))()",
            serde_json::json!({"done": 1}),
        ),
        ("return [document.title]", serde_json::json!([""])),
        ("document.body", serde_json::json!({})),
    ];
    let (scripts, expected): (Vec<_>, Vec<_>) = scripts.into_iter().unzip();
    let all: Vec<_> = scripts
        .iter()
        .map(|s| serde_json::json!({ "type": "execute_javascript", "script": s }))
        .collect();
    let options = with_actions(actions(all.into()));
    let result = r.render_page(&plain, &options).await.unwrap();
    assert_eq!(returned(&result), expected);
    let result = r.render_page(&hostile, &options).await.unwrap();
    assert_eq!(returned(&result), expected);
    r.close().await;
}

/// Frames with long names and `data:` URLs, and requests with large bodies:
/// the page loads, and each request goes out whole.
#[tokio::test]
async fn long_events_do_not_disturb_a_page() {
    let Some(r) = renderer().await else { return };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .respond_with(|request: &Request| {
            ResponseTemplate::new(200).set_body_string(request.body.len().to_string())
        })
        .mount(&server)
        .await;
    let page = format!(
        "<html><body>x<iframe name='{}' src='data:text/html,{}'></iframe></body></html>",
        "n".repeat(200_000),
        "y".repeat(300_000),
    );
    let url = serve(&server, "/page", &page).await;
    let options = with_actions(actions(serde_json::json!([{
        "type": "execute_javascript",
        "script": "const sent = await Promise.all([1, 2, 3].map(async n => \
            (await fetch('/upload', {method: 'POST', body: 'x'.repeat(n * 2e6)})).text())); sent",
    }])));
    let result = r.render_page(&url, &options).await.unwrap();
    assert_eq!(
        returned(&result),
        [serde_json::json!(["2000000", "4000000", "6000000"])]
    );
    assert_eq!(result.status, 200);
    r.close().await;
}

#[tokio::test]
async fn browser_projection_limits_only_selected_html() {
    let Some(r) = renderer_with(|b| b.max_html_bytes(96)).await else {
        return;
    };
    let server = MockServer::start().await;
    let url = serve(
        &server,
        "/projection",
        r#"<html><body>
        <section><p>A</p></section><p>B</p><script>document.body.append('x'.repeat(1024))</script>
        <div>😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀</div>
        </body></html>"#,
    )
    .await;
    let opts = |selectors: &[&str]| PageOptions {
        browser_projection: selectors.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    for selectors in [&[][..], &["body"], &["div"]] {
        assert!(r
            .render_page(&url, &opts(selectors))
            .await
            .unwrap_err()
            .to_string()
            .contains("too large"));
    }
    let html = r
        .render_page(&url, &opts(&["p", "section", "p"]))
        .await
        .unwrap()
        .html;
    assert_eq!(html, "<section><p>A</p></section><p>B</p>");
    assert_eq!(
        r.render_page(&url, &opts(&[".absent"])).await.unwrap().html,
        ""
    );
    assert!(r
        .render_page(&url, &opts(&["["]))
        .await
        .unwrap_err()
        .to_string()
        .contains("browser_projection"));
}
