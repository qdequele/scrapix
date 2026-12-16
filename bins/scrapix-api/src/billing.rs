//! The hosted engine's balance pre-check (platform contract v2 §8). Prices
//! live in the Lab (`saas/config/pricing.yml`): the engine reports units
//! and only refuses to start billable work when the Lab says the project
//! may not spend (`can_spend`: the team's balance used up, or the project
//! over its monthly budget). The public error code stays
//! `insufficient_credits` (frozen in the public contract); the message says
//! which, from the Lab's optional `reason`.

use crate::lab_client::SpendReason;
use crate::ApiError;

#[derive(Debug)]
pub(crate) enum BillingError {
    /// The team's balance is used up (`can_spend: false`, `reason` balance
    /// or none).
    InsufficientCredits,
    /// The project reached its monthly budget (`can_spend: false`, `reason`
    /// budget). Same code as [`Self::InsufficientCredits`].
    OverBudget,
    /// An unknown project, a deleted one or an inactive team.
    ProjectNotFound,
}

impl BillingError {
    fn code(&self) -> &'static str {
        match self {
            BillingError::InsufficientCredits | BillingError::OverBudget => "insufficient_credits",
            BillingError::ProjectNotFound => "not_found",
        }
    }
}

impl std::fmt::Display for BillingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BillingError::InsufficientCredits => f.write_str(
                "Insufficient balance: the team's balance is used up, top up to continue",
            ),
            BillingError::OverBudget => f.write_str(
                "Over budget: this project is over its monthly budget, raise it in the Lab \
                 or wait for next month",
            ),
            BillingError::ProjectNotFound => f.write_str("Project not found or inactive"),
        }
    }
}

impl From<BillingError> for ApiError {
    fn from(e: BillingError) -> Self {
        ApiError::new(e.to_string(), e.code())
    }
}

/// Refuse billable work for `project_id` unless the Lab says it may spend
/// (`active && can_spend`); returns the team's balance in micro-USD
/// (informative). A snapshot that says it may not is refreshed once first,
/// so a top-up made since counts. While the Lab is unreachable the last
/// snapshot is served for the stale window (`Timing::stale_grace`, 300 s);
/// past it the check is a 503 with `Retry-After: 5` (spec §8.1), which is
/// what `LabClient::refresh_balance` already does (`Err(LabError::Unavailable)`
/// once no snapshot is usable): this function only maps that error.
pub(crate) async fn check_credits(
    lab: &crate::lab_client::LabClient,
    project_id: &str,
) -> Result<i64, ApiError> {
    let answer = match lab.available_balance(project_id).await {
        Ok(Some(a)) if a.cached && !a.can_spend => lab.refresh_balance(project_id).await,
        other => other,
    };
    match answer {
        Ok(Some(a)) if a.can_spend => Ok(a.balance_micro_usd),
        Ok(Some(a)) if a.reason == Some(SpendReason::Budget) => {
            Err(BillingError::OverBudget.into())
        }
        Ok(Some(_)) => Err(BillingError::InsufficientCredits.into()),
        Ok(None) => Err(BillingError::ProjectNotFound.into()),
        Err(e) => {
            crate::lab_client::log_lab_error(&e, "balance check");
            Err(ApiError::new(
                "Billing service unavailable, retry shortly",
                "service_unavailable",
            )
            .with_retry_after(5))
        }
    }
}

#[cfg(test)]
mod lab_balance_tests {
    use super::check_credits;
    use crate::lab_client::{
        testing::{FakeLab, INSTANCE_ID, SECRET},
        LabClient,
    };
    use serde_json::json;

    const ACCT: &str = "11111111-1111-1111-1111-111111111111";

    fn account(balance: i64) -> serde_json::Value {
        FakeLab::project(ACCT, "free", balance)
    }

    #[tokio::test]
    async fn a_zero_or_negative_balance_is_402() {
        let lab = FakeLab::start().await;
        let c = LabClient::new(&lab.url, INSTANCE_ID, SECRET);
        lab.set_project(ACCT, account(0));
        assert_eq!(
            check_credits(&c, ACCT).await.unwrap_err().code,
            "insufficient_credits"
        );
        lab.set_project(ACCT, account(-3));
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        // The refusal refreshes once, so the new negative balance is seen.
        assert_eq!(
            check_credits(&c, ACCT).await.unwrap_err().code,
            "insufficient_credits"
        );
    }

    #[tokio::test]
    async fn the_message_says_budget_or_balance_and_the_code_stays() {
        use axum::response::IntoResponse;
        let lab = FakeLab::start().await;
        let c = LabClient::new(&lab.url, INSTANCE_ID, SECRET);
        let mut v = account(1_000);
        v["can_spend"] = json!(false);
        v["reason"] = json!("budget");
        lab.set_project(ACCT, v);
        let err = check_credits(&c, ACCT).await.unwrap_err();
        assert_eq!(err.code, "insufficient_credits");
        assert!(err.error.contains("monthly budget"), "{}", err.error);
        assert_eq!(err.into_response().status(), 402);

        let other = "22222222-2222-2222-2222-222222222222";
        for reason in [json!("balance"), serde_json::Value::Null] {
            let mut v = FakeLab::project(other, "free", 0);
            v["reason"] = reason.clone();
            lab.set_project(other, v);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let err = check_credits(&c, other).await.unwrap_err();
            assert_eq!(err.code, "insufficient_credits");
            assert!(
                err.error.contains("balance is used up"),
                "{reason}: {}",
                err.error
            );
            assert!(!err.error.contains("credit"), "{}", err.error);
        }
    }

    #[tokio::test]
    async fn a_top_up_counts_before_a_402_with_one_refresh_per_check() {
        let lab = FakeLab::start().await;
        let c = LabClient::new(&lab.url, INSTANCE_ID, SECRET);
        lab.set_project(ACCT, account(1));
        assert_eq!(check_credits(&c, ACCT).await.unwrap(), 1);
        let calls = lab.calls();
        assert_eq!(check_credits(&c, ACCT).await.unwrap(), 1);
        assert_eq!(lab.calls(), calls, "positive snapshot: no Lab call");
        lab.set_project(ACCT, account(0));
        assert_eq!(
            check_credits(&c, ACCT).await.unwrap(),
            1,
            "snapshot still positive, served cached"
        );
        let c = LabClient::new(&lab.url, INSTANCE_ID, SECRET);
        assert_eq!(
            check_credits(&c, ACCT).await.unwrap_err().code,
            "insufficient_credits"
        );
        lab.set_project(ACCT, account(10));
        let calls = lab.calls();
        assert_eq!(
            check_credits(&c, ACCT).await.unwrap(),
            10,
            "refreshed once before refusing"
        );
        assert_eq!(lab.calls(), calls + 1);
    }

    #[tokio::test]
    async fn billing_unavailable_is_503_with_retry_after() {
        use axum::response::IntoResponse;
        let lab = FakeLab::start().await;
        let c = LabClient::new(&lab.url, INSTANCE_ID, SECRET);
        lab.set_down(true);
        let resp = check_credits(&c, ACCT).await.unwrap_err().into_response();
        assert_eq!(resp.status(), 503);
        assert_eq!(resp.headers().get("retry-after").unwrap(), "5");
    }

    /// Spec 8.1: inside the stale window the last snapshot is served; past
    /// it, with the Lab still unreachable, the pre-check fails closed (503).
    /// This is today's `refresh_credits` behaviour, kept as is.
    #[tokio::test]
    async fn past_the_stale_window_with_the_lab_down_is_503() {
        use crate::lab_client::Timing;
        use std::time::Duration;
        let lab = FakeLab::start().await;
        let c = LabClient::with_timing(
            &lab.url,
            INSTANCE_ID,
            SECRET,
            Timing {
                default_ttl: Duration::from_millis(100),
                stale_grace: Duration::from_millis(100),
                stale_retry: Duration::from_millis(20),
                ..Timing::default()
            },
        );
        lab.set_project(ACCT, account(5));
        assert_eq!(check_credits(&c, ACCT).await.unwrap(), 5);
        lab.set_down(true);
        tokio::time::sleep(Duration::from_millis(120)).await; // past ttl, inside grace
        assert_eq!(
            check_credits(&c, ACCT).await.unwrap(),
            5,
            "stale snapshot served"
        );
        tokio::time::sleep(Duration::from_millis(150)).await; // past ttl + grace
        assert_eq!(
            check_credits(&c, ACCT).await.unwrap_err().code,
            "service_unavailable"
        );
    }

    /// A deleted project (or an inactive team) is `active: false`: no
    /// billable work, whatever its team's balance.
    #[tokio::test]
    async fn an_inactive_project_is_refused() {
        let lab = FakeLab::start().await;
        let c = LabClient::new(&lab.url, INSTANCE_ID, SECRET);
        let mut v = account(1_000);
        v["active"] = json!(false);
        v["can_spend"] = json!(false);
        lab.set_project(ACCT, v);
        assert_eq!(check_credits(&c, ACCT).await.unwrap_err().code, "not_found");
    }

    #[tokio::test]
    async fn unknown_project_is_not_found_and_lab_down_is_503() {
        let lab = FakeLab::start().await;
        let c = LabClient::new(&lab.url, INSTANCE_ID, SECRET);
        assert_eq!(check_credits(&c, ACCT).await.unwrap_err().code, "not_found");
        lab.set_down(true);
        let other = "22222222-2222-2222-2222-222222222222";
        assert_eq!(
            check_credits(&c, other).await.unwrap_err().code,
            "service_unavailable"
        );
    }
}
