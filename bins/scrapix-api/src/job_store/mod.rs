//! Durable job state (`jobs`) and engine-job results (`job_results`).
//!
//! Write-through cache: the in-memory maps in `AppState` stay the primary
//! read path; a store gives durability across restarts. The database is the
//! engine's own in both modes, with engine-owned migrations (SQLite by
//! default, or a dedicated Postgres); hosted mode also keeps its lab-event
//! outbox there.

#[cfg(test)]
mod conformance;
pub mod postgres;
pub mod sqlite;

use serde_json::value::RawValue;
use std::time::Duration;

use scrapix_core::{JobState, JobStatus};
use tracing::warn;

pub use postgres::PgJobStore;
pub use sqlite::SqliteJobStore;

#[derive(Debug)]
pub enum StoreError {
    /// The table/column the write needs does not exist (e.g. the engine's
    /// own migrations did not apply). Not retryable.
    SchemaMissing(String),
    Other(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SchemaMissing(m) => write!(f, "schema missing: {m}"),
            Self::Other(m) => f.write_str(m),
        }
    }
}

/// `text` without NUL characters. Postgres refuses them, and an error or a
/// warning can carry text of another server (a Meilisearch, an AI provider).
pub(crate) fn without_nul(text: &str) -> String {
    text.replace('\0', "")
}

/// The warnings of `job` as they are stored.
pub(crate) fn stored_warnings(job: &JobState) -> serde_json::Value {
    job.warnings.iter().map(|w| without_nul(w)).collect()
}

pub(crate) fn status_to_str(status: &JobStatus) -> &'static str {
    match status {
        JobStatus::Pending => "pending",
        JobStatus::Running => "running",
        JobStatus::Completed => "completed",
        JobStatus::Failed => "failed",
        JobStatus::Cancelled => "cancelled",
        JobStatus::Paused => "paused",
    }
}

pub(crate) fn str_to_status(s: &str) -> JobStatus {
    match s {
        "running" => JobStatus::Running,
        "completed" => JobStatus::Completed,
        "failed" => JobStatus::Failed,
        "cancelled" => JobStatus::Cancelled,
        "paused" => JobStatus::Paused,
        _ => JobStatus::Pending,
    }
}

/// Waits between the attempts of a [`read_at_startup`].
pub(crate) const STARTUP_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// Read what startup cannot do without, retrying after each of `delays`
/// while the store fails.
pub(crate) async fn read_at_startup<T, F>(
    what: &str,
    delays: &[Duration],
    read: impl Fn() -> F,
) -> Result<T, StoreError>
where
    F: std::future::Future<Output = Result<T, StoreError>>,
{
    for delay in delays {
        match read().await {
            Err(StoreError::Other(e)) => {
                warn!(error = %e, retry_in = ?delay, "Failed to read {what} from the job store");
                tokio::time::sleep(*delay).await;
            }
            done => return done,
        }
    }
    read().await
}

/// Persistence for crawl/engine job state and engine-job results.
///
/// Methods returning `Result` hand the error back so the caller can retry
/// or degrade; most of them also log the failure before returning it.
/// Exceptions, left to the caller to log if it cares: `active_job_ids`
/// and the four `job_results` methods (`store_result_page`,
/// `store_result_summary`, `load_result_summary`, `result_pages`). `get_job`
/// returns `Option`, not `Result`, and never logs either way.
#[async_trait::async_trait]
pub trait JobStore: Send + Sync {
    /// `"postgres"` or `"sqlite"` (for logs).
    fn backend(&self) -> &'static str;
    /// The lab-event outbox in the same database (used in hosted mode).
    fn lab_outbox(&self) -> std::sync::Arc<dyn crate::lab_events::LabOutbox>;
    /// Insert a new job row; an existing row with the same id is kept.
    async fn insert_job(&self, job: &JobState) -> Result<(), StoreError>;
    /// Full update of a job's mutable fields (lifecycle events: complete,
    /// fail, cancel).
    async fn update_job_full(&self, job: &JobState) -> Result<(), StoreError>;
    /// Batch-update the counters and warnings of dirty jobs. Rows already terminal are
    /// left alone (terminal rows are only written by `update_job_full`).
    async fn flush_job_counters(&self, snapshots: &[JobState]) -> Result<(), StoreError>;
    /// Persist per-job work-accounting snapshots.
    async fn flush_job_accounting(
        &self,
        entries: &[(String, serde_json::Value)],
    ) -> Result<(), StoreError>;
    /// Active (pending/running/paused) jobs, for startup recovery.
    async fn load_active_jobs(&self) -> Result<Vec<JobState>, StoreError>;
    /// Persisted accounting of running/paused jobs, for startup recovery.
    async fn load_active_job_accounting(
        &self,
    ) -> Result<Vec<(String, serde_json::Value)>, StoreError>;
    /// Crawls that ended (completed, failed or cancelled) since `since`,
    /// most recent first, at most `limit`.
    async fn recently_finished_crawls(
        &self,
        since: chrono::DateTime<chrono::Utc>,
        limit: i64,
    ) -> Result<Vec<(String, JobStatus)>, StoreError>;
    /// One job, scoped to `project_id` when given.
    async fn get_job(&self, job_id: &str, project_id: Option<&str>) -> Option<JobState>;
    /// Jobs newest first, scoped to `project_id` and to `status` (a
    /// `status_to_str` value) when given.
    async fn list_jobs(
        &self,
        project_id: Option<&str>,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Vec<JobState>;
    /// Delete a finished (completed, failed or cancelled) job and its
    /// results, scoped to `project_id` when given. `Ok(false)`: no such
    /// finished job.
    async fn delete_job(&self, job_id: &str, project_id: Option<&str>) -> Result<bool, StoreError>;
    /// Ids of a project's pending/running jobs (concurrent-job quota;
    /// see `AppState::active_job_count`).
    async fn active_job_ids(&self, project_id: &str) -> Result<Vec<String>, StoreError>;
    /// Store result `seq` of an engine-run job (an existing `seq` is kept).
    async fn store_result_page(
        &self,
        job_id: &str,
        seq: u64,
        url: &str,
        success: bool,
        payload: &RawValue,
    ) -> Result<(), StoreError>;
    /// Store (replace) the summary of an extract job.
    async fn store_result_summary(
        &self,
        job_id: &str,
        payload: &serde_json::Value,
    ) -> Result<(), StoreError>;
    /// The summary of an extract job, if stored.
    async fn load_result_summary(
        &self,
        job_id: &str,
    ) -> Result<Option<serde_json::Value>, StoreError>;
    /// Pages with seq > `after`, ascending, at most `limit`; plus the total
    /// page count. They stay text: what a script of a page returned can take a
    /// hundred times more once parsed, and a read has up to 100 pages.
    async fn result_pages(
        &self,
        job_id: &str,
        after: u64,
        limit: usize,
    ) -> Result<(Vec<(u64, Box<RawValue>)>, u64), StoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn a_startup_read_is_retried_then_given_up() {
        for (failures, read) in [(0, Ok(1)), (2, Ok(3)), (99, Err(5))] {
            let calls = AtomicU32::new(0);
            let answer = read_at_startup("x", &[Duration::ZERO; 4], || async {
                let n = calls.fetch_add(1, Ordering::Relaxed) + 1;
                if n > failures {
                    Ok(n)
                } else {
                    Err(StoreError::Other("reset".into()))
                }
            })
            .await;
            match read {
                Ok(n) => assert_eq!(answer.unwrap(), n),
                Err(n) => {
                    assert!(answer.is_err());
                    assert_eq!(calls.load(Ordering::Relaxed), n);
                }
            }
        }
    }
}
