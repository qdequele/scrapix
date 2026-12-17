//! Shared authentication types.

/// Plan limits the Lab serves with every identity (platform contract v2 §5).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Limits {
    pub concurrent_jobs: i64,
    pub rate_limit_rpm: i64,
    pub max_depth: u32,
    pub js_rendering: bool,
}

/// Who a hosted request acts as, whatever the credential (API key, OAuth
/// Bearer, session or service call). The engine's tenant is the Lab
/// project: jobs, usage, quotas and the Meilisearch and AI targets are the
/// project's.
#[derive(Debug, Clone)]
pub struct AuthenticatedAccount {
    /// The Lab project the request acts in: the tenant.
    pub project_id: String,
    /// The project's team (Lab account), for information only.
    pub account_id: String,
    pub tier: String,
    pub api_key_id: Option<String>,
    /// Member role for session/OAuth principals (`owner`/`admin`/`member`/`viewer`); None for API keys and service calls.
    pub role: Option<String>,
    /// `None` when the Lab did not send limits (contract v1).
    pub limits: Option<Limits>,
}

/// User information extracted from a validated JWT session.
#[derive(Debug, Clone)]
pub struct AuthenticatedUser {
    pub user_id: uuid::Uuid,
    pub email: String,
    /// If set, the user wants to operate on this specific account (from X-Account-Id header).
    pub selected_account_id: Option<uuid::Uuid>,
}
