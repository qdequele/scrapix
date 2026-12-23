//! Lifecycle of the jobs the API runs itself (batch scrape, extract), as
//! opposed to crawl jobs driven by the Kafka pipeline.
//!
//! These jobs reuse the crawl job machinery end to end: a `JobState` in the
//! in-memory map and the `jobs` table (`/job/{id}/status`, `/jobs`), their
//! progress as `CrawlEvent`s applied with `process_event` and broadcast
//! (counters, SSE/WebSocket, ClickHouse page events, webhooks), and
//! `DELETE /job/{id}` / pause / resume through the usual status
//! transitions. What differs:
//!
//! - no pipeline: nothing is published to Kafka, the job has no work
//!   accounting, and the completion loop ignores it (see
//!   [`JobKind::is_pipeline`]) — the runner task finalizes it;
//! - billing is per URL, charged by `perform_scrape` as each page is
//!   scraped (plus AI calls for extract), never by `bill_job`;
//! - results are stored by the engine (`results::store_page`).
//!
//! A runner checks the job's status before each URL: it stops on a
//! terminal status (cancel) and waits while the job is paused. A job that
//! was running when the API stopped cannot be resumed (its scrape options
//! are only persisted redacted), so startup recovery marks it failed; the
//! results it stored stay readable.

use std::sync::Arc;
use std::time::Duration;

use scrapix_core::{config::WebhookConfig, JobState, JobStatus};
use scrapix_queue::CrawlEvent;
use serde_json::Value;
use tracing::{info, warn};

use crate::job_kind::{JobKind, JOB_TYPE_KEY};
use crate::{billing, is_terminal, webhooks, AccountContext, ApiError, AppState};

/// Error message of a job interrupted by an API restart.
pub(crate) const INTERRUPTED_MESSAGE: &str =
    "Interrupted: the API restarted while this job was running (results stored so far are kept)";

/// An owned copy of the caller's account context, for a background runner.
pub(crate) fn clone_account_ctx(ctx: &Option<AccountContext>) -> Option<AccountContext> {
    ctx.as_ref().map(|c| AccountContext {
        project_id: c.project_id.clone(),
        api_key_id: c.api_key_id.clone(),
        tier: c.tier.clone(),
        user_role: c.user_role.clone(),
        limits: c.limits.clone(),
    })
}

/// Validate and normalize the webhook subscriptions of a job of any kind.
pub(crate) fn validate_webhooks(hooks: &mut [WebhookConfig]) -> Result<(), ApiError> {
    let max = webhooks::MAX_WEBHOOKS_PER_JOB;
    if hooks.len() > max {
        return Err(ApiError::new(
            format!(
                "webhooks: a job can have at most {max} webhooks, got {}",
                hooks.len()
            ),
            "validation_error",
        ));
    }
    for hook in hooks.iter_mut() {
        // Clamp (never reject) an out-of-range timeout: a hook author asking
        // for a 10-minute timeout is a config mistake, not something worth a
        // 400, but an unbounded one is a risk for the shared slots.
        hook.timeout_ms = webhooks::clamp_timeout_ms(hook.timeout_ms);
        webhooks::validate_webhook_config(hook)
            .map_err(|msg| ApiError::new(format!("webhooks: {msg}"), "validation_error"))?;
    }
    Ok(())
}

/// What a job asks of the plan (the Lab's `limits`).
#[derive(Debug, Clone)]
pub(crate) struct PlanCheck {
    pub max_depth: Option<u32>,
    pub js_rendering: bool,
}

impl PlanCheck {
    /// Resuming a job: only the concurrent-job limit, the rest was checked
    /// when it was created.
    pub(crate) const RESUME: Self = Self {
        max_depth: None,
        js_rendering: false,
    };
}

static LIMITS_MISSING_WARNED: std::sync::Once = std::sync::Once::new();

/// Enforce the Lab's plan limits: concurrent jobs, crawl depth and JS
/// rendering. A Lab that sent no `limits` enforces nothing (warned once).
pub(crate) fn enforce_limits(
    ctx: &AccountContext,
    active_jobs: i64,
    check: PlanCheck,
) -> Result<(), ApiError> {
    let Some(limits) = ctx.limits.as_ref() else {
        LIMITS_MISSING_WARNED.call_once(|| {
            warn!("The Lab sent no plan limits (contract v1?): concurrent jobs, max_depth and JS rendering are not enforced")
        });
        return Ok(());
    };
    // Each refusal names the plan (`ctx.tier`) and the limit, and says the
    // limits come from the Lab: they are enforced since contract v2, so a
    // request that used to pass can now be refused.
    let plan = &ctx.tier;
    if active_jobs >= limits.concurrent_jobs {
        return Err(ApiError::new(
            format!(
                "Maximum concurrent jobs reached for the {plan} plan ({}/{}). Plan limits come \
                 from the Lab; wait for a running job to finish (or cancel one) or upgrade your plan.",
                active_jobs, limits.concurrent_jobs
            ),
            "quota_exceeded",
        ));
    }
    if let Some(depth) = check.max_depth {
        if depth > limits.max_depth {
            return Err(ApiError::new(
                format!(
                    "max_depth {depth} exceeds the {plan} plan's max_depth limit of {}. Plan \
                     limits come from the Lab; lower max_depth (or remove it to use the plan \
                     limit) or upgrade your plan.",
                    limits.max_depth
                ),
                "quota_exceeded",
            ));
        }
    }
    if check.js_rendering && !limits.js_rendering {
        return Err(ApiError::new(
            format!(
                "JS rendering (browser crawler, render_js, screenshots, actions) is not included \
                 in the {plan} plan. Plan limits come from the Lab; disable it or upgrade your plan."
            ),
            "quota_exceeded",
        ));
    }
    Ok(())
}

/// Give a crawl that names no `max_depth` the plan's limit. The frontier
/// reads `None` as unbounded, so without this the default crawl body would
/// escape every plan's depth limit. An explicit depth is left to
/// `enforce_limits`; with no `limits` (contract v1 Lab, standalone) the
/// depth stays `None`.
pub(crate) fn cap_unspecified_depth(max_depth: &mut Option<u32>, ctx: Option<&AccountContext>) {
    if max_depth.is_none() {
        *max_depth = ctx
            .and_then(|c| c.limits.as_ref())
            .map(|limits| limits.max_depth);
    }
}

/// Balance pre-check and plan limits, as for `/crawl` (hosted only).
pub(crate) async fn preflight(
    state: &AppState,
    account_ctx: Option<&AccountContext>,
    check: PlanCheck,
) -> Result<(), ApiError> {
    let (Some(lab), Some(ctx)) = (&state.lab_api, account_ctx) else {
        return Ok(());
    };
    billing::check_credits(lab, &ctx.project_id).await?;
    let active_count = state.active_job_count(&ctx.project_id).await;
    enforce_limits(ctx, active_count, check)
}

/// Create, persist and start an engine-run job. `config` is the (already
/// redacted) job description shown as the job's `config`; the job kind is
/// added to it. `webhooks` are the real subscriptions (kept in memory only).
pub(crate) async fn start_job(
    state: &Arc<AppState>,
    account_ctx: &Option<AccountContext>,
    kind: JobKind,
    start_urls: Vec<String>,
    mut config: Value,
    webhooks: Vec<WebhookConfig>,
) -> JobState {
    let job_id = uuid::Uuid::new_v4().to_string();
    if let Some(obj) = config.as_object_mut() {
        obj.insert(JOB_TYPE_KEY.to_string(), Value::from(kind.as_str()));
    }
    let mut job = match account_ctx {
        Some(ctx) => {
            let mut j = JobState::with_project(&job_id, "", &ctx.project_id);
            j.api_key_id = ctx.api_key_id.clone();
            j
        }
        None => JobState::new(&job_id, ""),
    };
    job.max_pages = Some(start_urls.len() as u64);
    job.start_urls = start_urls;
    job.config = Some(config);
    job.webhooks = webhooks.into_iter().map(Arc::new).collect();
    job.start();
    state.insert_job(job.clone());

    // Persist before any result is stored (job_results references jobs).
    let durable = match state.job_store {
        Some(ref s) => s.insert_job(&job).await.is_ok(),
        None => false,
    };
    if !durable {
        state.results.use_memory(&job_id);
    }

    let event = CrawlEvent::JobStarted {
        job_id: job_id.clone(),
        index_uid: String::new(),
        account_id: job.project_id.clone(),
        start_urls: job.start_urls.clone(),
        timestamp: chrono::Utc::now().timestamp_millis(),
    };
    state.process_event(&job_id, &event);
    state.broadcast_event(&job_id, event);
    info!(job_id = %job_id, kind = kind.as_str(), urls = job.start_urls.len(), durable, "Engine job started");
    job
}

/// What a runner should do before its next URL.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    Go,
    Stop,
}

/// Wait while the job is paused; `Stop` once it is terminal (cancelled) or
/// gone.
pub(crate) async fn gate(state: &AppState, job_id: &str) -> Gate {
    loop {
        match state.get_job(job_id).map(|j| j.status) {
            Some(JobStatus::Paused) => tokio::time::sleep(Duration::from_millis(250)).await,
            Some(JobStatus::Running) | Some(JobStatus::Pending) => return Gate::Go,
            _ => return Gate::Stop,
        }
    }
}

/// Whether the job was stopped (cancelled, or terminal for another reason).
pub(crate) fn is_stopped(state: &AppState, job_id: &str) -> bool {
    state.get_job(job_id).is_none_or(|j| is_terminal(&j.status))
}

/// Report one processed page: a `PageCrawled` / `PageFailed` event.
pub(crate) fn page_event(
    state: &AppState,
    job_id: &str,
    account_id: Option<String>,
    url: &str,
    status: Option<u16>,
    duration_ms: u64,
    error: Option<&str>,
) {
    let timestamp = chrono::Utc::now().timestamp_millis();
    let event = match error {
        None => CrawlEvent::PageCrawled {
            job_id: job_id.to_string(),
            account_id,
            url: url.to_string(),
            status: status.unwrap_or(200),
            content_length: 0,
            duration_ms,
            timestamp,
            links_published: 0,
            url_message_id: String::new(),
            js_rendered: false,
            sitemap_pending: false,
        },
        Some(error) => CrawlEvent::PageFailed {
            job_id: job_id.to_string(),
            account_id,
            url: url.to_string(),
            error: error.to_string(),
            retry_count: 0,
            timestamp,
            status,
            url_message_id: String::new(),
        },
    };
    state.process_event(job_id, &event);
    state.broadcast_event(job_id, event);
}

/// Complete the job (unless it was cancelled meanwhile).
pub(crate) fn complete_job(
    state: &AppState,
    job_id: &str,
    succeeded: u64,
    failed: u64,
    started: std::time::Instant,
) {
    let account_id = state.get_job(job_id).and_then(|j| j.project_id);
    let event = CrawlEvent::JobCompleted {
        job_id: job_id.to_string(),
        account_id,
        pages_crawled: succeeded,
        documents_indexed: succeeded,
        errors: failed,
        bytes_downloaded: 0,
        duration_secs: started.elapsed().as_secs(),
        timestamp: chrono::Utc::now().timestamp_millis(),
    };
    if state.process_event(job_id, &event).applied {
        state.broadcast_event(job_id, event);
        info!(job_id = %job_id, succeeded, failed, "Engine job completed");
    }
}

/// Fail the job (unless it was cancelled meanwhile).
pub(crate) fn fail_job(state: &AppState, job_id: &str, error: &str) {
    let account_id = state.get_job(job_id).and_then(|j| j.project_id);
    let event = CrawlEvent::JobFailed {
        job_id: job_id.to_string(),
        account_id,
        error: error.to_string(),
        timestamp: chrono::Utc::now().timestamp_millis(),
    };
    if state.process_event(job_id, &event).applied {
        state.broadcast_event(job_id, event);
        warn!(job_id = %job_id, error = %error, "Engine job failed");
    }
}

/// Startup recovery: engine-run jobs recovered as active can't be resumed
/// (their runner died with the previous process). Mark them failed, in
/// the store too, and return the list with their new state.
pub(crate) async fn fail_interrupted(
    store: &dyn crate::job_store::JobStore,
    jobs: Vec<JobState>,
) -> Vec<JobState> {
    let mut out = Vec::with_capacity(jobs.len());
    for mut job in jobs {
        if !JobKind::of(&job).is_pipeline() && !is_terminal(&job.status) {
            job.fail(INTERRUPTED_MESSAGE);
            if store.update_job_full(&job).await.is_ok() {
                info!(job_id = %job.job_id, "Marked interrupted engine job as failed");
            }
        }
        out.push(job);
    }
    out
}

#[cfg(test)]
mod limit_tests {
    use super::*;
    use scrapix_auth::Limits;

    fn ctx(limits: Option<Limits>) -> AccountContext {
        AccountContext {
            project_id: "7f1c2a8e-0000-4000-8000-000000000001".into(),
            api_key_id: None,
            tier: "free".into(),
            user_role: None,
            limits,
        }
    }

    fn free() -> Limits {
        Limits {
            concurrent_jobs: 1,
            rate_limit_rpm: 60,
            max_depth: 3,
            js_rendering: false,
        }
    }

    #[test]
    fn concurrent_jobs_max_depth_and_js_rendering_come_from_the_labs_limits() {
        let ok = PlanCheck {
            max_depth: Some(3),
            js_rendering: false,
        };
        assert!(enforce_limits(&ctx(Some(free())), 0, ok.clone()).is_ok());
        let e = enforce_limits(&ctx(Some(free())), 1, ok.clone()).unwrap_err();
        assert_eq!(e.code, "quota_exceeded");
        assert!(e.error.contains("for the free plan (1/1)"), "{}", e.error);
        let e = enforce_limits(
            &ctx(Some(free())),
            0,
            PlanCheck {
                max_depth: Some(4),
                js_rendering: false,
            },
        )
        .unwrap_err();
        assert_eq!(e.code, "quota_exceeded");
        assert!(
            e.error
                .contains("max_depth 4 exceeds the free plan's max_depth limit of 3"),
            "{}",
            e.error
        );
        let e = enforce_limits(
            &ctx(Some(free())),
            0,
            PlanCheck {
                max_depth: None,
                js_rendering: true,
            },
        )
        .unwrap_err();
        assert_eq!(e.code, "quota_exceeded");
        assert!(e.error.contains("JS rendering"), "{}", e.error);
        assert!(
            e.error.contains("not included in the free plan"),
            "{}",
            e.error
        );
        let pro = Limits {
            concurrent_jobs: 10,
            rate_limit_rpm: 1200,
            max_depth: 10,
            js_rendering: true,
        };
        assert!(enforce_limits(
            &ctx(Some(pro)),
            9,
            PlanCheck {
                max_depth: Some(10),
                js_rendering: true
            }
        )
        .is_ok());
    }

    fn ctx_on(tier: &str, limits: Limits) -> AccountContext {
        AccountContext {
            tier: tier.into(),
            ..ctx(Some(limits))
        }
    }

    /// Each refusal names the plan, the limit, and why it can fail now
    /// (the limits come from the Lab).
    #[test]
    fn refusals_name_the_plan_and_the_limit() {
        let pro = Limits {
            concurrent_jobs: 10,
            rate_limit_rpm: 1200,
            max_depth: 10,
            js_rendering: true,
        };
        let e = enforce_limits(
            &ctx_on("pro", pro),
            0,
            PlanCheck {
                max_depth: Some(15),
                js_rendering: false,
            },
        )
        .unwrap_err();
        assert_eq!(e.code, "quota_exceeded");
        assert_eq!(
            e.error,
            "max_depth 15 exceeds the pro plan's max_depth limit of 10. Plan limits come from \
             the Lab; lower max_depth (or remove it to use the plan limit) or upgrade your plan."
        );

        let e = enforce_limits(
            &ctx_on("free", free()),
            0,
            PlanCheck {
                max_depth: None,
                js_rendering: true,
            },
        )
        .unwrap_err();
        assert_eq!(e.code, "quota_exceeded");
        assert_eq!(
            e.error,
            "JS rendering (browser crawler, render_js, screenshots, actions) is not included in \
             the free plan. Plan limits come from the Lab; disable it or upgrade your plan."
        );

        let starter = Limits {
            concurrent_jobs: 3,
            rate_limit_rpm: 300,
            max_depth: 5,
            js_rendering: true,
        };
        let e = enforce_limits(
            &ctx_on("starter", starter),
            3,
            PlanCheck {
                max_depth: None,
                js_rendering: false,
            },
        )
        .unwrap_err();
        assert_eq!(e.code, "quota_exceeded");
        assert!(
            e.error
                .starts_with("Maximum concurrent jobs reached for the starter plan (3/3). Plan limits come from the Lab;"),
            "{}",
            e.error
        );
        assert!(e.error.contains("upgrade your plan"), "{}", e.error);
        use axum::response::IntoResponse;
        assert_eq!(e.into_response().status(), 429);
    }

    #[test]
    fn a_crawl_with_no_max_depth_is_capped_at_the_plans_limit() {
        let free_ctx = ctx(Some(free()));
        let mut depth = None;
        cap_unspecified_depth(&mut depth, Some(&free_ctx));
        assert_eq!(depth, Some(3), "unbounded becomes the plan's max_depth");

        let mut depth = Some(2);
        cap_unspecified_depth(&mut depth, Some(&free_ctx));
        assert_eq!(depth, Some(2), "an explicit depth is kept");

        // An explicit depth over the limit is still refused.
        let e = enforce_limits(
            &free_ctx,
            0,
            PlanCheck {
                max_depth: Some(4),
                js_rendering: false,
            },
        )
        .unwrap_err();
        assert_eq!(e.code, "quota_exceeded");

        // No limits (contract v1 Lab) or no account (standalone): unbounded.
        let mut depth = None;
        cap_unspecified_depth(&mut depth, Some(&ctx(None)));
        assert_eq!(depth, None);
        cap_unspecified_depth(&mut depth, None);
        assert_eq!(depth, None);
    }

    #[test]
    fn missing_limits_skips_enforcement_with_one_warning() {
        // A Lab that predates `limits` (contract v1): nothing to enforce.
        assert!(enforce_limits(
            &ctx(None),
            100,
            PlanCheck {
                max_depth: Some(99),
                js_rendering: true
            }
        )
        .is_ok());
    }
}
