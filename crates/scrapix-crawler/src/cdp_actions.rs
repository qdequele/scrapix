//! Page actions (`/scrape` `actions`) and the per-page request guard for
//! the CDP renderer.
//!
//! Actions run on the loaded page, in order, before content and screenshot
//! are captured. Each action has its own timeout and the whole sequence has
//! a shared budget, so a bad selector fails fast with an error naming the
//! action instead of hanging the request.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams as FetchEnableParams, EventRequestPaused,
    FailRequestParams, RequestPattern,
};
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, InsertTextParams,
};
use chromiumoxide::cdp::browser_protocol::network::{ErrorReason, ResourceType};
use chromiumoxide::cdp::browser_protocol::page::{CreateIsolatedWorldParams, FrameId};
use chromiumoxide::cdp::js_protocol::runtime::{EvaluateParams, EvaluateParamsBuilder};
use chromiumoxide::keys;
use chromiumoxide::Page;
use futures::StreamExt;
use parking_lot::Mutex;
use tokio::sync::{watch, OnceCell};
use tokio::task::JoinSet;
use tracing::debug;

use scrapix_core::browser::Action;

use crate::cdp_egress::Lookups;
use crate::renderer_cdp::AbortOnDrop;
use crate::safe_dns::{is_link_local_or_metadata, is_public_ip};

/// Timeout for one action (a `wait` with `ms` gets `ms` plus a margin).
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(10);

/// Budget for all actions of one render.
pub const ACTIONS_BUDGET: Duration = Duration::from_secs(30);

/// How often `wait`/`click`/`write` poll for their selector.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Longest a click/press/script waits for a navigation it triggered to
/// finish loading.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// JSON-encode a string for splicing into a JS expression.
fn js_str(s: &str) -> String {
    serde_json::to_string(s).expect("strings always serialize")
}

/// Evaluate `expression` in the page's main world and return its value
/// (JSON round-tripped; a promise is awaited; `undefined` becomes `null`,
/// non-JSON numbers such as `NaN` become their string form). A thrown
/// exception is an `Err` with the exception's message.
async fn eval(page: &Page, expression: String) -> Result<serde_json::Value, String> {
    let params = EvaluateParams::builder()
        .expression(expression)
        .await_promise(true)
        .user_gesture(true);
    run_evaluation(page, params).await
}

/// [`eval`] in REPL mode (top-level `await` allowed, the completion value is
/// returned — but a promise *value* is not awaited).
async fn eval_repl(page: &Page, expression: String) -> Result<serde_json::Value, String> {
    let params = EvaluateParams::builder()
        .expression(expression)
        .await_promise(true)
        .user_gesture(true)
        .repl_mode(true);
    run_evaluation(page, params).await
}

/// Evaluate `expression` in an isolated world of `frame`: it sees the same
/// DOM as the page's scripts, but none of what they define or replace.
/// Fails if the frame navigates meanwhile.
pub(crate) async fn eval_isolated(
    page: &Page,
    frame: FrameId,
    expression: &str,
) -> Result<serde_json::Value, String> {
    // The same name gives the same world for as long as the document lives.
    let mut world = CreateIsolatedWorldParams::new(frame);
    world.world_name = Some("capture".to_string());
    let world = page.execute(world).await.map_err(|e| e.to_string())?;
    let params = EvaluateParams::builder()
        .expression(expression)
        .context_id(world.result.execution_context_id);
    run_evaluation(page, params).await
}

async fn run_evaluation(
    page: &Page,
    params: EvaluateParamsBuilder,
) -> Result<serde_json::Value, String> {
    let params = params
        .return_by_value(true)
        .build()
        .map_err(|e| format!("invalid evaluation: {e}"))?;
    let resp = page.execute(params).await.map_err(|e| e.to_string())?;
    let returns = resp.result;
    if let Some(ex) = returns.exception_details {
        let message = ex
            .exception
            .as_ref()
            .and_then(|o| o.description.clone())
            .unwrap_or(ex.text);
        // First line only: descriptions carry the stack trace.
        return Err(message.lines().next().unwrap_or_default().to_string());
    }
    let object = returns.result;
    if let Some(value) = object.value {
        return Ok(value);
    }
    if let Some(unserializable) = object.unserializable_value {
        return Ok(serde_json::Value::String(unserializable.inner().clone()));
    }
    Ok(serde_json::Value::Null)
}

/// Poll until an element matches `selector` or `deadline` passes.
async fn wait_for_selector(page: &Page, selector: &str, deadline: Instant) -> Result<(), String> {
    let probe = format!(
        "(() => {{ try {{ return document.querySelector({}) !== null; }} catch (e) {{ return 'invalid'; }} }})()",
        js_str(selector)
    );
    loop {
        match eval(page, probe.clone()).await {
            Ok(serde_json::Value::Bool(true)) => return Ok(()),
            Ok(serde_json::Value::String(s)) if s == "invalid" => {
                return Err(format!("invalid CSS selector `{selector}`"));
            }
            // Not there yet, or the context is being replaced by a navigation.
            _ => {}
        }
        if Instant::now() + POLL_INTERVAL > deadline {
            return Err(format!("no element matches `{selector}`"));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// After an action that may have navigated: wait (bounded) for the current
/// document to finish loading.
async fn settle(page: &Page, deadline: Instant) {
    tokio::time::sleep(Duration::from_millis(100)).await;
    let until = deadline.min(Instant::now() + SETTLE_TIMEOUT);
    while Instant::now() < until {
        if let Ok(serde_json::Value::String(state)) =
            eval(page, "document.readyState".to_string()).await
        {
            if state == "complete" {
                return;
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Press (key down + key up) a named key on the focused element.
async fn press_key(page: &Page, key: &str) -> Result<(), String> {
    let def = keys::get_key_definition(key).ok_or_else(|| format!("unknown key `{key}`"))?;
    let mut cmd = DispatchKeyEventParams::builder()
        .key(def.key)
        .code(def.code)
        .windows_virtual_key_code(def.key_code)
        .native_virtual_key_code(def.key_code);
    let down = if let Some(text) = def.text {
        cmd = cmd.text(text);
        DispatchKeyEventType::KeyDown
    } else if def.key.len() == 1 {
        cmd = cmd.text(def.key);
        DispatchKeyEventType::KeyDown
    } else {
        DispatchKeyEventType::RawKeyDown
    };
    for kind in [down, DispatchKeyEventType::KeyUp] {
        let params = cmd
            .clone()
            .r#type(kind)
            .build()
            .map_err(|e| format!("key event: {e}"))?;
        page.execute(params).await.map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Run one action; `Ok(Some(value))` for a script's return value.
async fn run_action(
    page: &Page,
    action: &Action,
    deadline: Instant,
) -> Result<Option<serde_json::Value>, String> {
    match action {
        Action::Wait { ms: Some(ms), .. } => {
            tokio::time::sleep(Duration::from_millis(*ms)).await;
            Ok(None)
        }
        Action::Wait {
            selector: Some(selector),
            ..
        } => wait_for_selector(page, selector, deadline)
            .await
            .map(|_| None),
        Action::Wait { .. } => Err("exactly one of `ms` or `selector` must be set".to_string()),
        Action::Click { selector } => {
            wait_for_selector(page, selector, deadline).await?;
            // A real (trusted) mouse click at the element's center; elements
            // without a clickable box (hidden, zero-size) fall back to a DOM
            // `click()`.
            let clicked = match page.find_element(selector.as_str()).await {
                Ok(el) => el.click().await.is_ok(),
                Err(_) => false,
            };
            if !clicked {
                eval(
                    page,
                    format!(
                        "(() => {{ const el = document.querySelector({}); if (!el) throw new Error('element disappeared'); el.click(); }})()",
                        js_str(selector)
                    ),
                )
                .await?;
            }
            settle(page, deadline).await;
            Ok(None)
        }
        Action::Scroll { direction, amount } => {
            let sign = match direction {
                scrapix_core::browser::ScrollDirection::Up => -1.0,
                scrapix_core::browser::ScrollDirection::Down => 1.0,
            };
            eval(
                page,
                format!("window.scrollBy(0, {} * window.innerHeight)", sign * amount),
            )
            .await?;
            // Let scroll handlers (lazy loading, infinite scroll) react.
            tokio::time::sleep(Duration::from_millis(250)).await;
            Ok(None)
        }
        Action::Write { selector, text } => {
            wait_for_selector(page, selector, deadline).await?;
            eval(
                page,
                format!(
                    "(() => {{ const el = document.querySelector({}); if (!el) throw new Error('element disappeared'); el.focus(); }})()",
                    js_str(selector)
                ),
            )
            .await?;
            // Keystrokes for characters with a key definition (so key
            // handlers fire), `Input.insertText` for the rest (non-ASCII).
            for c in text.chars() {
                let key = if c == '\n' {
                    "Enter".to_string()
                } else {
                    c.to_string()
                };
                if keys::get_key_definition(&key).is_some() {
                    press_key(page, &key).await?;
                } else {
                    page.execute(InsertTextParams::new(key))
                        .await
                        .map_err(|e| e.to_string())?;
                }
            }
            Ok(None)
        }
        Action::Press { key } => {
            press_key(page, key).await?;
            settle(page, deadline).await;
            Ok(None)
        }
        Action::ExecuteJavascript { script } => {
            // Evaluate as an expression (its value, awaited if a promise, is
            // returned). A syntax error means nothing ran, so: a script with
            // a top-level `return` is re-run as an async function body, one
            // with a top-level `await` in REPL mode (completion value).
            let value = match eval(page, script.clone()).await {
                Err(e) if e.contains("Illegal return statement") => {
                    eval(page, format!("(async () => {{\n{script}\n}})()")).await?
                }
                Err(e) if e.contains("await is only valid") => {
                    eval_repl(page, script.clone()).await?
                }
                other => other?,
            };
            settle(page, deadline).await;
            Ok(Some(value))
        }
    }
}

/// A failed action: its index in the request and its type.
#[derive(Debug, Clone)]
pub struct ActionFailure {
    pub index: usize,
    pub action: &'static str,
    pub message: String,
}

/// Run `actions` in order on `page` within `budget`, calling `after_each`
/// (e.g. the SSRF check of the page's current URL) after every action.
/// Returns the values of the `execute_javascript` actions, in order.
pub async fn execute_actions<F, Fut>(
    page: &Page,
    actions: &[Action],
    budget: Duration,
    mut after_each: F,
) -> Result<Vec<serde_json::Value>, ActionFailure>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let started = Instant::now();
    let budget_end = started + budget;
    let mut javascript_returns = Vec::new();
    for (index, action) in actions.iter().enumerate() {
        let fail = |message: String| ActionFailure {
            index,
            action: action.type_name(),
            message,
        };
        let now = Instant::now();
        if now >= budget_end {
            return Err(fail(format!(
                "the {}s budget for all actions was exhausted before this action ran",
                budget.as_secs_f64()
            )));
        }
        if let Action::Wait { ms: Some(ms), .. } = action {
            let remaining = budget_end.saturating_duration_since(now);
            if Duration::from_millis(*ms) > remaining {
                return Err(fail(format!(
                    "waiting {ms}ms exceeds the remaining {}ms of the {}s actions budget",
                    remaining.as_millis(),
                    budget.as_secs_f64()
                )));
            }
        }
        let own = match action {
            Action::Wait { ms: Some(ms), .. } => {
                Duration::from_millis(*ms) + Duration::from_millis(500)
            }
            _ => ACTION_TIMEOUT,
        };
        let limited_by_budget = now + own > budget_end;
        let deadline = if limited_by_budget {
            budget_end
        } else {
            now + own
        };
        // Selector waits stop at `deadline` with their own error; the outer
        // timeout (slightly later, unless that would overrun the budget)
        // catches a hung CDP call.
        let margin = if limited_by_budget {
            Duration::ZERO
        } else {
            Duration::from_millis(500)
        };
        let outcome = tokio::time::timeout(
            deadline.saturating_duration_since(now) + margin,
            run_action(page, action, deadline),
        )
        .await;
        let result = match outcome {
            Ok(result) => result,
            Err(_) => Err("did not complete".to_string()),
        };
        match result {
            Ok(Some(value)) => javascript_returns.push(value),
            Ok(None) => {}
            Err(message) => {
                let limit = deadline.saturating_duration_since(now);
                let suffix = if limited_by_budget {
                    format!(
                        " (within the remaining {:.1}s of the {}s actions budget)",
                        limit.as_secs_f64(),
                        budget.as_secs_f64()
                    )
                } else if message.starts_with("no element") || message == "did not complete" {
                    format!(" within {:.1}s", limit.as_secs_f64())
                } else {
                    String::new()
                };
                return Err(fail(format!("{message}{suffix}")));
            }
        }
        after_each().await.map_err(fail)?;
    }
    Ok(javascript_returns)
}

/// What the request guard found for each host of a render. A host is looked
/// up once, however many requests wait for it.
type Verdicts = Mutex<HashMap<String, Arc<OnceCell<bool>>>>;

/// Whether the browser may request `url`: non-network schemes pass; IP
/// literals must be public (always, even with `allow_private_ips`, like
/// raw-IP seeds); hostnames must resolve only to public addresses unless
/// `allow_private_ips`, and never to a link-local or metadata address.
async fn request_allowed(
    url: &str,
    allow_private_ips: bool,
    lookups: &Lookups,
    verdicts: &Verdicts,
) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https" | "ws" | "wss") {
        return true;
    }
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) => return is_public_ip(ip.into()),
        Some(url::Host::Ipv6(ip)) => return is_public_ip(ip.into()),
        Some(url::Host::Domain(_)) => {}
        None => return false,
    }
    let host = parsed.host_str().unwrap_or_default().to_string();
    let port = parsed.port_or_known_default().unwrap_or(443);
    // The opt-out changes the verdict, so it is part of the key.
    let key = format!("{host}:{port}:{allow_private_ips}");
    let verdict = verdicts.lock().entry(key).or_default().clone();
    let look_up = || async {
        match lookups.resolve(&host, port).await {
            Ok(addrs) if allow_private_ips => {
                !addrs.iter().any(|a| is_link_local_or_metadata(a.ip()))
            }
            Ok(addrs) => !addrs.is_empty() && addrs.iter().all(|a| is_public_ip(a.ip())),
            // With the opt-out a DNS failure is left to the browser.
            Err(_) => allow_private_ips,
        }
    };
    *verdict.get_or_init(look_up).await
}

/// Subresource types a render does not download (they are failed with
/// `BlockedByClient` before they are sent). Only for renders that need no
/// pixels: a screenshot must load everything.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BlockedResources {
    pub images: bool,
    pub stylesheets: bool,
    pub fonts: bool,
    pub media: bool,
}

impl BlockedResources {
    /// Whether any type is blocked.
    pub(crate) fn any(&self) -> bool {
        self.images || self.stylesheets || self.fonts || self.media
    }

    /// The blocked CDP resource types.
    fn types(&self) -> Vec<ResourceType> {
        [
            (self.images, ResourceType::Image),
            (self.stylesheets, ResourceType::Stylesheet),
            (self.fonts, ResourceType::Font),
            (self.media, ResourceType::Media),
        ]
        .into_iter()
        .filter_map(|(blocked, ty)| blocked.then_some(ty))
        .collect()
    }

    /// Whether a request of this type is blocked. The page's own document
    /// (and scripts, XHR/fetch, ...) never is.
    pub(crate) fn blocks(&self, resource_type: &ResourceType) -> bool {
        match resource_type {
            ResourceType::Image => self.images,
            ResourceType::Stylesheet => self.stylesheets,
            ResourceType::Font => self.fonts,
            ResourceType::Media => self.media,
            _ => false,
        }
    }
}

/// A running interception. Dropping it stops answering paused requests, which
/// are then never sent, and gives up on the lookups they wait for: keep it
/// until the page is captured.
pub(crate) struct Interception {
    refused_document: watch::Receiver<Option<String>>,
    _task: AbortOnDrop,
}

impl Interception {
    /// Resolves, with the host, once the request guard has refused a
    /// navigation of the page itself.
    pub(crate) async fn document_refused(&self) -> String {
        let mut refused = self.refused_document.clone();
        let host = match refused.wait_for(Option::is_some).await {
            Ok(host) => host.clone(),
            Err(_) => None,
        };
        match host {
            Some(host) => host,
            None => std::future::pending().await,
        }
    }
}

/// Intercept the requests `page` makes (`Fetch.enable`) and answer each
/// paused one, until the returned [`Interception`] is dropped. One
/// interception serves both purposes:
///
/// - **Request guard** (`guard = Some(allow_private_ips)`): every request
///   is paused and the ones to non-public addresses are failed —
///   navigations triggered by clicks or scripts, redirects, subresources,
///   `fetch`/XHR — so the page can never *request* an internal URL, not
///   just never *end* on one. A refused navigation of the page itself is
///   aborted, which leaves it on the document it had instead of on an
///   error page. `Fetch` does not see every request (cross-site iframes'
///   and shared workers' own, WebSockets, speculative ones): those are
///   refused by the browser's egress proxy (`cdp_egress`).
/// - **Resource blocking** (`blocked`): requests of the blocked types are
///   failed without being sent. Without the guard only those types are
///   paused at all, so every other request costs no CDP round trip.
///
/// A request failed for its type is never sent, so blocking cannot let
/// anything past the guard; every request that is continued went through
/// the guard's check exactly as without blocking.
///
/// Call it only with a guard or at least one blocked type: `Fetch.enable`
/// without a pattern pauses every request.
pub(crate) async fn install_request_interception(
    page: &Page,
    main_frame: &FrameId,
    guard: Option<bool>,
    lookups: Lookups,
    blocked: BlockedResources,
) -> Result<Interception, String> {
    let patterns: Vec<RequestPattern> = if guard.is_some() {
        vec![RequestPattern::builder().url_pattern("*").build()]
    } else {
        blocked
            .types()
            .into_iter()
            .map(|ty| {
                RequestPattern::builder()
                    .url_pattern("*")
                    .resource_type(ty)
                    .build()
            })
            .collect()
    };
    let mut paused = page
        .event_listener::<EventRequestPaused>()
        .await
        .map_err(|e| format!("request guard listener: {e}"))?;
    let guard_page = page.clone();
    let main_frame = main_frame.clone();
    let (refused, refused_document) = watch::channel(None);
    let task: AbortOnDrop = tokio::spawn(async move {
        let verdicts = Arc::new(Mutex::new(HashMap::new()));
        let mut answers = JoinSet::new();
        loop {
            let event = tokio::select! {
                event = paused.next() => match event {
                    Some(event) => event,
                    None => break,
                },
                Some(_) = answers.join_next() => continue,
            };
            let page = guard_page.clone();
            let lookups = lookups.clone();
            let verdicts = verdicts.clone();
            // The page's own navigations (not its iframes').
            let refused = (event.resource_type == ResourceType::Document
                && event.frame_id == main_frame)
                .then(|| refused.clone());
            answers.spawn(async move {
                let url = event.request.url.clone();
                let allowed = if blocked.blocks(&event.resource_type) {
                    debug!(url = %url, resource_type = ?event.resource_type, "Browser subresource not needed for this render blocked");
                    false
                } else {
                    match guard {
                        Some(allow_private_ips) => {
                            let allowed =
                                request_allowed(&url, allow_private_ips, &lookups, &verdicts)
                                    .await;
                            if !allowed {
                                debug!(url = %url, "Browser request to a non-public address blocked");
                            }
                            allowed
                        }
                        None => true,
                    }
                };
                if allowed {
                    let _ = page
                        .execute(ContinueRequestParams::new(event.request_id.clone()))
                        .await;
                } else {
                    let mut reason = ErrorReason::BlockedByClient;
                    if let Some(refused) = refused {
                        reason = ErrorReason::Aborted;
                        let host = url::Url::parse(&url)
                            .ok()
                            .and_then(|u| u.host_str().map(str::to_string))
                            .unwrap_or_default();
                        refused.send_replace(Some(host));
                    }
                    let _ = page
                        .execute(FailRequestParams::new(event.request_id.clone(), reason))
                        .await;
                }
            });
        }
    })
    .into();
    let enable = FetchEnableParams::builder().patterns(patterns).build();
    page.execute(enable)
        .await
        .map_err(|e| format!("request guard: {e}"))?;
    Ok(Interception {
        refused_document,
        _task: task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn request_guard_rules() {
        let (v, l) = (Verdicts::default(), Lookups::new());
        // Non-network schemes pass.
        assert!(request_allowed("data:text/plain,hi", false, &l, &v).await);
        assert!(request_allowed("blob:https://example.com/uuid", false, &l, &v).await);
        // Non-public IP literals never pass, even with the opt-out.
        for url in [
            "http://127.0.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.170.2/v2/credentials/x",
            "http://[fe80::1]/",
            "http://[fd00:ec2::254]/",
            "http://[::1]:8080/",
            "http://10.0.0.1/",
        ] {
            assert!(!request_allowed(url, false, &l, &v).await, "{url}");
            assert!(!request_allowed(url, true, &l, &v).await, "{url}");
        }
        // Public IP literals pass.
        assert!(request_allowed("http://8.8.8.8/", false, &l, &v).await);
        // Hostnames resolving to loopback: refused unless opted out.
        assert!(!request_allowed("http://localhost:1234/", false, &l, &v).await);
        assert!(request_allowed("http://localhost:1234/", true, &l, &v).await);
        assert!(!request_allowed("not a url", false, &l, &v).await);
    }

    /// The guard's lookups wait for a place, and the requests of a page to
    /// one host take one place together.
    #[tokio::test]
    async fn the_guard_looks_a_host_up_once_within_the_limits() {
        let verdicts = Verdicts::default();
        let mut lookups = Lookups::new();
        lookups.process = Arc::new(tokio::sync::Semaphore::new(0));
        let places = lookups.render.available_permits();
        let requests = futures::future::join_all(
            (0..places).map(|_| request_allowed("http://localhost/", true, &lookups, &verdicts)),
        );
        tokio::pin!(requests);
        let early = tokio::time::timeout(Duration::from_millis(200), &mut requests).await;
        assert!(early.is_err(), "looked up without a place");
        assert_eq!(lookups.render.available_permits(), places - 1);
        lookups.process.add_permits(1);
        let answers = tokio::time::timeout(Duration::from_secs(5), requests).await;
        assert!(answers.unwrap().into_iter().all(|allowed| allowed));
    }

    #[test]
    fn blocked_resources_never_cover_documents_or_scripts() {
        let none = BlockedResources::default();
        assert!(!none.any());
        assert!(none.types().is_empty());
        let crawl = BlockedResources {
            images: true,
            fonts: true,
            media: true,
            stylesheets: false,
        };
        assert!(crawl.any());
        assert_eq!(
            crawl.types(),
            vec![ResourceType::Image, ResourceType::Font, ResourceType::Media]
        );
        for ty in [ResourceType::Image, ResourceType::Font, ResourceType::Media] {
            assert!(crawl.blocks(&ty), "{ty:?}");
            assert!(!none.blocks(&ty), "{ty:?}");
        }
        for ty in [
            ResourceType::Document,
            ResourceType::Script,
            ResourceType::Xhr,
            ResourceType::Fetch,
            ResourceType::Stylesheet,
            ResourceType::Other,
        ] {
            assert!(!crawl.blocks(&ty), "{ty:?}");
        }
        let all = BlockedResources {
            stylesheets: true,
            ..crawl
        };
        assert!(all.blocks(&ResourceType::Stylesheet));
    }
}
