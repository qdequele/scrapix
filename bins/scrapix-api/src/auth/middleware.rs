use axum::{
    extract::{Request, State},
    http::{header::RETRY_AFTER, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use axum_extra::extract::CookieJar;
use serde::Serialize;
use std::sync::Arc;
use tracing::debug;

use super::{AuthState, AuthenticatedAccount, StreamRoute};
use crate::lab_client::{CredentialKind, Identity, LabError};

/// Header naming the project a Lab service call acts for (hosted only,
/// together with `Authorization: Bearer <LAB_SERVICE_TOKEN>`).
pub(crate) const SERVICE_PROJECT_HEADER: &str = "X-Scrapix-Project-Id";

/// Header naming the project a console session acts in. A session has no
/// project of its own: the engine hands this header to the Lab as the
/// introspection's `project_id` hint (next to `X-Account-Id`'s
/// `account_id`), and the Lab answers it back when it is a live project of
/// the session's team.
pub(crate) const PROJECT_HEADER: &str = "X-Project-Id";

/// Longest credential ever sent to the Lab; an empty or longer one is rejected
/// locally with the credential's usual 401.
const MAX_CREDENTIAL_LEN: usize = 4096;

#[derive(Debug, Serialize)]
pub(crate) struct AuthError {
    error: String,
    code: String,
    #[serde(skip)]
    status: StatusCode,
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let mut resp = (self.status, Json(&self)).into_response();
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            resp.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("5"));
        }
        resp
    }
}

impl AuthError {
    pub(crate) fn new(error: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            code: code.into(),
            status: StatusCode::UNAUTHORIZED,
        }
    }

    /// A team viewer sent a write or billed call: 403, in the engine's usual
    /// `forbidden` shape.
    pub(crate) fn viewer_write() -> Self {
        Self {
            error: "Insufficient permissions: viewers cannot perform this action".into(),
            code: "forbidden".into(),
            status: StatusCode::FORBIDDEN,
        }
    }

    /// The credential is valid but names no project (a session without a
    /// live `X-Project-Id` of its team): a hosted request has no tenant.
    pub(crate) fn project_required() -> Self {
        Self {
            error: "No project: send X-Project-Id with a project of the selected team".into(),
            code: "project_required".into(),
            status: StatusCode::BAD_REQUEST,
        }
    }

    /// A page of another site tried to open a live stream with the session
    /// cookie the browser added.
    pub(crate) fn origin_refused() -> Self {
        Self {
            error: "This origin cannot open a live stream with a session".into(),
            code: "forbidden".into(),
            status: StatusCode::FORBIDDEN,
        }
    }

    /// The Lab could not answer: fail closed with a retryable 503.
    pub(crate) fn unavailable() -> Self {
        Self {
            error: "Authentication service unavailable".into(),
            code: "auth_service_unavailable".into(),
            status: StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

/// A Lab answer as the middleware sees it: an identity, a 401 with the
/// credential's usual `msg`/`code` when the Lab says inactive, or a 503 for
/// any Lab error (unreachable, token rejected, unexpected 4xx).
fn resolved(
    r: Result<Option<Identity>, LabError>,
    msg: &'static str,
    code: &'static str,
) -> Result<Identity, AuthError> {
    match r {
        Ok(Some(id)) => Ok(id),
        Ok(None) => Err(AuthError::new(msg, code)),
        Err(e) => {
            crate::lab_client::log_lab_error(&e, "authentication");
            Err(AuthError::unavailable())
        }
    }
}

/// The request's tenant from a Lab identity: its project, else a 400
/// `project_required`. The API key id and role are the credential's.
fn tenant(
    id: Identity,
    api_key_id: Option<String>,
    role: Option<String>,
) -> Result<AuthenticatedAccount, AuthError> {
    let project_id = id.project_id.ok_or_else(AuthError::project_required)?;
    Ok(AuthenticatedAccount {
        project_id,
        account_id: id.account_id,
        tier: id.tier,
        api_key_id,
        role,
        limits: id.limits,
    })
}

/// A uuid header's value, `None` when absent or not a uuid.
fn uuid_header(request: &Request, name: &str) -> Option<String> {
    request
        .headers()
        .get(name)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<uuid::Uuid>().ok())
        .map(|u| u.to_string())
}

/// A hint of a session: its header or, on a route a browser cannot set
/// headers on, the query parameter `param`. The header wins.
fn session_hint(
    request: &Request,
    header: &str,
    param: &str,
    stream: Option<StreamRoute>,
) -> Option<String> {
    if stream.is_none() || request.headers().contains_key(header) {
        return uuid_header(request, header);
    }
    url::form_urlencoded::parse(request.uri().query()?.as_bytes())
        .find(|(k, _)| k == param)
        .and_then(|(_, v)| v.parse::<uuid::Uuid>().ok())
        .map(|u| u.to_string())
}

/// Hosted WebSocket routes only, layered in front of
/// [`validate_api_key_or_session`]: browsers can't set headers on an
/// upgrade, so when the request carries neither `Authorization` nor
/// `X-API-Key`, the percent-decoded `?token=` value is presented as an
/// `X-API-Key` (same rule as standalone's `validate_admin_key_ws`: a header,
/// when present, always wins). Logs redact `token` query values.
pub(crate) async fn ws_query_token_as_api_key(mut request: Request, next: Next) -> Response {
    let headers = request.headers();
    if !headers.contains_key("Authorization") && !headers.contains_key("X-API-Key") {
        if let Some(value) = super::admin_key::query_token(request.uri().query())
            .and_then(|t| axum::http::HeaderValue::from_str(&t).ok())
        {
            request.headers_mut().insert("X-API-Key", value);
        }
    }
    next.run(request).await
}

/// Middleware: accept API key (X-API-Key), Bearer token (Authorization: Bearer),
/// session cookie, or a Lab service call. Every credential is resolved by the
/// Lab; a Lab outage is a 503, never a pass. It also enforces the team role
/// ([`admit`]): a viewer only reads, on every route this guards.
pub(crate) async fn validate_api_key_or_session(
    State(auth_state): State<Arc<AuthState>>,
    jar: CookieJar,
    request: Request,
    next: Next,
) -> Result<Response, AuthError> {
    let lab = &auth_state.lab;

    // Try Bearer token (OAuth access token) first
    if let Some(bearer) = request
        .headers()
        .get("Authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
    {
        let bearer = bearer.to_string();

        // Service call from the Lab (Rails): the shared token plus an explicit
        // project. A matching token never falls through to OAuth, and a
        // non-matching one is handled exactly as before.
        if let Some(ref service) = auth_state.service_token {
            if service.matches(&bearer) {
                let project = uuid_header(&request, SERVICE_PROJECT_HEADER).ok_or_else(|| {
                    AuthError::new(
                        "Service call without a valid X-Scrapix-Project-Id",
                        "invalid_service_call",
                    )
                })?;
                let id = resolved(
                    lab.project(&project).await,
                    "Unknown or inactive project",
                    "invalid_service_call",
                )?;
                debug!(project_id = %project, account_id = %id.account_id, tier = %id.tier, "Service call authenticated");
                let account = tenant(id, None, None)?;
                return admit(request, account, next).await;
            }
        }

        if bearer.is_empty() || bearer.len() > MAX_CREDENTIAL_LEN {
            return Err(AuthError::new(
                "Invalid or expired Bearer token",
                "invalid_bearer_token",
            ));
        }
        let id = resolved(
            lab.introspect(CredentialKind::Bearer, &bearer, None, None)
                .await,
            "Invalid or expired Bearer token",
            "invalid_bearer_token",
        )?;
        debug!(project_id = ?id.project_id, account_id = %id.account_id, tier = %id.tier, "Bearer token validated");
        // An API key sent as Bearer is introspected as `api_key` and keeps its
        // id, exactly as through `X-API-Key`; OAuth tokens carry none.
        let (api_key_id, role) = (id.api_key_id.clone(), id.role.clone());
        let account = tenant(id, api_key_id, role)?;
        return admit(request, account, next).await;
    }

    // Try API key
    if let Some(api_key) = request
        .headers()
        .get("X-API-Key")
        .and_then(|h| h.to_str().ok())
    {
        if (!api_key.starts_with("sk_live_") && !api_key.starts_with("sk_test_"))
            || api_key.len() > MAX_CREDENTIAL_LEN
        {
            return Err(AuthError::new("Invalid API key format", "invalid_api_key"));
        }

        debug!(prefix = %api_key.get(..12).unwrap_or("???"), "Validating API key");
        let id = resolved(
            lab.introspect(CredentialKind::ApiKey, api_key, None, None)
                .await,
            "Invalid or inactive API key",
            "invalid_api_key",
        )?;
        debug!(project_id = ?id.project_id, account_id = %id.account_id, tier = %id.tier, "API key validated");
        let api_key_id = id.api_key_id.clone();
        let account = tenant(id, api_key_id, None)?;
        return admit(request, account, next).await;
    }

    // Fall back to session cookie
    let token = jar
        .get("scrapix_session")
        .map(|c| c.value().to_string())
        .ok_or_else(|| AuthError::new("Missing API key or session", "not_authenticated"))?;
    if token.is_empty() || token.len() > MAX_CREDENTIAL_LEN {
        return Err(AuthError::new(
            "Invalid or expired session",
            "invalid_session",
        ));
    }

    let stream = request.extensions().get::<StreamRoute>().copied();
    if stream.is_some_and(|s| !s.may_use_session(request.headers(), &auth_state.origins)) {
        return Err(AuthError::origin_refused());
    }

    // A session's hints: X-Account-Id selects the team, X-Project-Id the
    // project (the tenant), which the Lab answers back when it is a live
    // project of that team. A live stream also takes them as `account_id`
    // and `project_id` in the query.
    let selected = session_hint(&request, "X-Account-Id", "account_id", stream);
    let project = session_hint(&request, PROJECT_HEADER, "project_id", stream);

    let id = resolved(
        lab.introspect(
            CredentialKind::Session,
            &token,
            selected.as_deref(),
            project.as_deref(),
        )
        .await,
        "Invalid or expired session",
        "invalid_session",
    )?;
    debug!(project_id = ?id.project_id, account_id = %id.account_id, tier = %id.tier, "Session validated");
    let role = id.role.clone();
    let account = tenant(id, None, role)?;
    admit(request, account, next).await
}

/// The team role that only reads (the Lab's `role`, for sessions and OAuth
/// connections).
const READ_ONLY_ROLE: &str = "viewer";

/// Whether `method` only reads: every engine route that writes, starts,
/// pauses or cancels work, or is billed, is a `POST` or a `DELETE`.
fn is_read_only(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// Last step for every credential: a viewer is refused any method that is
/// not a read (403 `forbidden`, before the handler runs); anyone else (no
/// role, `member`, `admin`, `owner`, or a role the engine does not know) is
/// let through with the tenant attached to the request.
async fn admit(
    mut request: Request,
    account: AuthenticatedAccount,
    next: Next,
) -> Result<Response, AuthError> {
    if account.role.as_deref() == Some(READ_ONLY_ROLE) && !is_read_only(request.method()) {
        debug!(project_id = %account.project_id, method = %request.method(), "Viewer refused a write");
        return Err(AuthError::viewer_write());
    }
    request.extensions_mut().insert(account);
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lab_client::{
        testing::{FakeLab, INSTANCE_ID, SECRET},
        LabClient,
    };
    use axum::{
        body::Body, http::Request as HttpRequest, middleware, routing::get, Extension, Router,
    };
    use serde_json::json;
    use tower::ServiceExt;

    const SERVICE: &str = "0123456789abcdef0123456789abcdef";
    const ACCT: &str = "11111111-1111-1111-1111-111111111111";

    fn app(state: Arc<AuthState>) -> Router {
        Router::new()
            .route(
                "/p",
                get(|a: Option<Extension<AuthenticatedAccount>>| async move {
                    a.map(|Extension(a)| {
                        format!("{}|{}|{}", a.project_id, a.tier, a.role.unwrap_or_default())
                    })
                    .unwrap_or_default()
                }),
            )
            .route_layer(middleware::from_fn_with_state(
                state,
                validate_api_key_or_session,
            ))
    }

    async fn state() -> (FakeLab, Arc<AuthState>) {
        let lab = FakeLab::start().await;
        let client = Arc::new(LabClient::new(&lab.url, INSTANCE_ID, SECRET));
        (lab, Arc::new(AuthState::new(client, Some(SERVICE.into()))))
    }

    async fn call(app: Router, req: HttpRequest<Body>) -> (u16, String) {
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        (status, String::from_utf8_lossy(&body).to_string())
    }

    #[tokio::test]
    async fn api_key_resolves_through_the_lab() {
        let (lab, s) = state().await;
        lab.set_credential("api_key", "sk_live_abc", FakeLab::identity(ACCT, "pro", 10));
        let r = HttpRequest::get("/p")
            .header("X-API-Key", "sk_live_abc")
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(app(s), r).await, (200, format!("{ACCT}|pro|")));
    }

    /// An API key gives the same principal and key id whether it is sent as
    /// `X-API-Key` or `Authorization: Bearer` (the Lab introspects both as
    /// `api_key`); an OAuth token keeps no key id.
    #[tokio::test]
    async fn api_key_id_is_kept_for_both_headers() {
        const KEY_ID: &str = "22222222-2222-2222-2222-222222222222";
        let (lab, s) = state().await;
        let mut v = FakeLab::identity(ACCT, "pro", 10);
        v["api_key_id"] = json!(KEY_ID);
        lab.set_credential("api_key", "sk_live_abc", v.clone());
        lab.set_credential("bearer", "sk_live_abc", v);
        let mut oauth = FakeLab::identity(ACCT, "pro", 10);
        oauth["principal"] = json!({"type": "oauth", "user_id": null});
        lab.set_credential("bearer", "oauth_token", oauth);
        let app = Router::new()
            .route(
                "/k",
                get(|Extension(a): Extension<AuthenticatedAccount>| async move {
                    format!(
                        "{}|{}|{}",
                        a.project_id,
                        a.tier,
                        a.api_key_id.unwrap_or_default()
                    )
                }),
            )
            .route_layer(middleware::from_fn_with_state(
                s,
                validate_api_key_or_session,
            ));
        let via_header = HttpRequest::get("/k")
            .header("X-API-Key", "sk_live_abc")
            .body(Body::empty())
            .unwrap();
        let via_bearer = HttpRequest::get("/k")
            .header("Authorization", "Bearer sk_live_abc")
            .body(Body::empty())
            .unwrap();
        let expected = (200, format!("{ACCT}|pro|{KEY_ID}"));
        assert_eq!(call(app.clone(), via_header).await, expected);
        assert_eq!(call(app.clone(), via_bearer).await, expected);
        let via_oauth = HttpRequest::get("/k")
            .header("Authorization", "Bearer oauth_token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(app, via_oauth).await, (200, format!("{ACCT}|pro|")));
    }

    #[tokio::test]
    async fn the_labs_plan_limits_reach_the_request() {
        let (lab, s) = state().await;
        lab.set_credential("api_key", "sk_live_abc", FakeLab::identity(ACCT, "pro", 10));
        let app = Router::new()
            .route(
                "/l",
                get(|Extension(a): Extension<AuthenticatedAccount>| async move {
                    format!(
                        "{:?}",
                        a.limits
                            .map(|l| (l.concurrent_jobs, l.max_depth, l.js_rendering))
                    )
                }),
            )
            .route_layer(middleware::from_fn_with_state(
                s,
                validate_api_key_or_session,
            ));
        let r = HttpRequest::get("/l")
            .header("X-API-Key", "sk_live_abc")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            call(app, r).await,
            (200, "Some((10, 10, true))".to_string())
        );
    }

    #[tokio::test]
    async fn api_key_format_is_checked_locally() {
        let (lab, s) = state().await;
        let r = HttpRequest::get("/p")
            .header("X-API-Key", "nope")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app(s), r).await;
        assert_eq!(status, 401);
        assert!(body.contains("invalid_api_key"));
        assert_eq!(lab.calls(), 0);
    }

    #[tokio::test]
    async fn oversized_credential_is_rejected_without_a_lab_call() {
        let (lab, s) = state().await;
        let r = HttpRequest::get("/p")
            .header("X-API-Key", format!("sk_live_{}", "a".repeat(5000)))
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(app(s.clone()), r).await.0, 401);
        let r = HttpRequest::get("/p")
            .header("Authorization", format!("Bearer {}", "b".repeat(5000)))
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(app(s.clone()), r).await.0, 401);
        let r = HttpRequest::get("/p")
            .header("Cookie", format!("scrapix_session={}", "c".repeat(5000)))
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(app(s), r).await.0, 401);
        assert_eq!(lab.calls(), 0);
    }

    #[tokio::test]
    async fn empty_credential_is_rejected_without_a_lab_call() {
        let (lab, s) = state().await;
        let cases = [
            (
                HttpRequest::get("/p").header("Authorization", "Bearer "),
                "invalid_bearer_token",
            ),
            (
                HttpRequest::get("/p").header("Cookie", "scrapix_session="),
                "invalid_session",
            ),
        ];
        for (req, code) in cases {
            let (status, body) = call(app(s.clone()), req.body(Body::empty()).unwrap()).await;
            assert_eq!(status, 401, "{code}");
            assert!(body.contains(code), "{body}");
        }
        assert_eq!(lab.calls(), 0);
    }

    #[tokio::test]
    async fn inactive_credentials_keep_todays_error_codes() {
        let (_lab, s) = state().await;
        let cases = [
            (
                HttpRequest::get("/p").header("X-API-Key", "sk_live_unknown"),
                "invalid_api_key",
            ),
            (
                HttpRequest::get("/p").header("Authorization", "Bearer unknown"),
                "invalid_bearer_token",
            ),
            (
                HttpRequest::get("/p").header("Cookie", "scrapix_session=unknown"),
                "invalid_session",
            ),
        ];
        for (req, code) in cases {
            let (status, body) = call(app(s.clone()), req.body(Body::empty()).unwrap()).await;
            assert_eq!(status, 401, "{code}");
            assert!(body.contains(code), "{body}");
        }
        let (status, body) =
            call(app(s), HttpRequest::get("/p").body(Body::empty()).unwrap()).await;
        assert_eq!(status, 401);
        assert!(body.contains("not_authenticated"));
    }

    #[tokio::test]
    async fn session_passes_the_selected_team_and_project_and_carries_the_role() {
        const PROJECT: &str = "33333333-3333-3333-3333-333333333333";
        let (lab, s) = state().await;
        let mut v = FakeLab::identity(ACCT, "free", 1);
        v["role"] = json!("viewer");
        lab.set_credential("session", "jwt1", v);
        let r = HttpRequest::get("/p")
            .header("Cookie", "scrapix_session=jwt1")
            .header("X-Account-Id", FakeLab::TEAM)
            .header(PROJECT_HEADER, PROJECT)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            call(app(s), r).await,
            (200, format!("{PROJECT}|free|viewer"))
        );
        let sent = lab.introspections();
        assert_eq!(sent[0]["account_id"], json!(FakeLab::TEAM));
        assert_eq!(sent[0]["project_id"], json!(PROJECT));
    }

    /// On a live route the query's `project_id` and `account_id` reach the
    /// Lab as the headers do.
    #[tokio::test]
    async fn a_live_route_passes_the_query_hints_to_the_lab() {
        const PROJECT: &str = "33333333-3333-3333-3333-333333333333";
        let (lab, s) = state().await;
        lab.set_credential("session", "jwt1", FakeLab::identity(ACCT, "free", 1));
        let app = app(s).route_layer(axum::Extension(StreamRoute::WebSocket));
        let r = HttpRequest::get(format!(
            "/p?project_id={PROJECT}&account_id={}",
            FakeLab::TEAM
        ))
        .header("Cookie", "scrapix_session=jwt1")
        .header("Origin", "https://lab.meilisearch.com")
        .body(Body::empty())
        .unwrap();
        assert_eq!(call(app, r).await, (200, format!("{PROJECT}|free|")));
        let sent = lab.introspections();
        assert_eq!(sent[0]["account_id"], json!(FakeLab::TEAM));
        assert_eq!(sent[0]["project_id"], json!(PROJECT));
    }

    /// A session that names no project (or one the Lab does not answer
    /// back) has no tenant: 400 `project_required`, never a pass.
    #[tokio::test]
    async fn a_session_without_a_project_is_400_project_required() {
        let (lab, s) = state().await;
        lab.set_credential("session", "jwt1", FakeLab::identity(ACCT, "free", 1));
        for project in [None, Some("not-a-uuid")] {
            let mut r = HttpRequest::get("/p").header("Cookie", "scrapix_session=jwt1");
            if let Some(p) = project {
                r = r.header(PROJECT_HEADER, p);
            }
            let (status, body) = call(app(s.clone()), r.body(Body::empty()).unwrap()).await;
            assert_eq!(status, 400, "{project:?}");
            assert!(body.contains("project_required"), "{body}");
        }
        // Same for any credential the Lab answers without a project.
        let mut v = FakeLab::identity(ACCT, "pro", 10);
        v["project_id"] = serde_json::Value::Null;
        lab.set_credential("api_key", "sk_live_np", v);
        let r = HttpRequest::get("/p")
            .header("X-API-Key", "sk_live_np")
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(app(s), r).await.0, 400);
    }

    /// Two projects of one session are two cache entries (the hint is part
    /// of the introspection cache key), so neither answer leaks to the other.
    #[tokio::test]
    async fn each_project_of_a_session_is_its_own_introspection() {
        let (lab, s) = state().await;
        lab.set_credential("session", "jwt1", FakeLab::identity(ACCT, "free", 1));
        for p in [
            "33333333-3333-3333-3333-333333333333",
            "44444444-4444-4444-4444-444444444444",
        ] {
            let r = HttpRequest::get("/p")
                .header("Cookie", "scrapix_session=jwt1")
                .header(PROJECT_HEADER, p)
                .body(Body::empty())
                .unwrap();
            assert_eq!(call(app(s.clone()), r).await, (200, format!("{p}|free|")));
        }
        assert_eq!(lab.calls(), 2);
    }

    #[tokio::test]
    async fn lab_down_is_503_with_retry_after() {
        let (lab, s) = state().await;
        lab.set_down(true);
        let resp = app(s)
            .oneshot(
                HttpRequest::get("/p")
                    .header("X-API-Key", "sk_live_x")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 503);
        assert_eq!(resp.headers().get("retry-after").unwrap(), "5");
    }

    #[tokio::test]
    async fn lab_rejections_are_503_never_a_pass() {
        // 401 = the Lab rejects our service token; 400 = any other 4xx.
        for forced in [401, 400] {
            let (lab, s) = state().await;
            lab.set_credential("api_key", "sk_live_abc", FakeLab::identity(ACCT, "pro", 10));
            lab.state
                .status_override
                .store(forced, std::sync::atomic::Ordering::SeqCst);
            let resp = app(s)
                .oneshot(
                    HttpRequest::get("/p")
                        .header("X-API-Key", "sk_live_abc")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), 503, "Lab {forced}");
            assert_eq!(resp.headers().get("retry-after").unwrap(), "5");
            let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            assert!(String::from_utf8_lossy(&body).contains("auth_service_unavailable"));
        }
    }

    #[tokio::test]
    async fn service_token_uses_the_project_lookup() {
        let (lab, s) = state().await;
        lab.set_project(ACCT, FakeLab::project(ACCT, "pro", 5));
        let r = HttpRequest::get("/p")
            .header("Authorization", format!("Bearer {SERVICE}"))
            .header(SERVICE_PROJECT_HEADER, ACCT)
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(app(s.clone()), r).await, (200, format!("{ACCT}|pro|")));
        let r = HttpRequest::get("/p")
            .header("Authorization", format!("Bearer {SERVICE}"))
            .header(SERVICE_PROJECT_HEADER, uuid::Uuid::new_v4().to_string())
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app(s), r).await;
        assert_eq!(status, 401);
        assert!(body.contains("invalid_service_call"));
    }

    #[tokio::test]
    async fn service_token_without_or_with_bad_project_header_is_401() {
        let (_lab, s) = state().await;
        for header in [None, Some("not-a-uuid")] {
            let mut r = HttpRequest::get("/p").header("Authorization", format!("Bearer {SERVICE}"));
            if let Some(h) = header {
                r = r.header(SERVICE_PROJECT_HEADER, h);
            }
            let (status, body) = call(app(s.clone()), r.body(Body::empty()).unwrap()).await;
            assert_eq!(status, 401);
            assert!(body.contains("invalid_service_call"));
        }
    }
}
