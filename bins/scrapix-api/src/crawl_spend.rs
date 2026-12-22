//! What a crawl costs while it runs (hosted only).
//!
//! **Usage reports.** A crawl reports the pages it crawled every
//! [`USAGE_REPORT_EVERY`] and the rest when it ends, so the Lab sees the
//! spend of a long crawl as it happens. Each page is in exactly one report:
//! a job's [`UsageLedger`] is persisted inside its `jobs.accounting`
//! snapshot, next to the counters it was cut from, *before* the report is
//! recorded in the outbox. A report has a deterministic event id, so one
//! recorded again after a restart is the same event.
//!
//! **Spend check.** Every [`SPEND_CHECK_EVERY`] the projects with a running
//! crawl are asked about again, and the crawls of one that may no longer
//! spend are stopped. A used-up balance stops them only once it has lasted
//! [`BALANCE_GRACE`], since the team may have auto top-up on. No answer from
//! the Lab stops nothing.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use scrapix_core::FeaturesConfig;
use scrapix_queue::{CrawlEvent, JobAccounting, JobAction};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::billing::BillingError;
use crate::lab_client::{log_lab_error, SpendReason};
use crate::{
    job_kind, lab_events, survive_panic, usage_units, AppState, JobStatus, TerminalContext,
};

/// How often a running crawl reports its pages. A shorter crawl reports once,
/// when it ends.
pub(crate) const USAGE_REPORT_EVERY: Duration = Duration::from_secs(60);
/// How often the projects of running crawls are checked.
pub(crate) const SPEND_CHECK_EVERY: Duration = Duration::from_secs(30);
/// How long a balance must stay used up, at every check, before the crawls
/// are stopped. The Lab counts a report at once but tops the balance up only
/// after its next debit sweep (every 10 s) and a call to Stripe.
pub(crate) const BALANCE_GRACE: Duration = Duration::from_secs(90);
/// Projects asked about at once.
const SPEND_CHECKS_AT_ONCE: usize = 8;
/// The ledger's key in the persisted accounting snapshot.
const LEDGER_KEY: &str = "usage";

/// Crawled pages, by how they were delivered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PageCharge {
    pub pages_http: u64,
    pub pages_browser: u64,
    pub pages_ai: u64,
    pub pages_ocr: u64,
}

impl PageCharge {
    pub(crate) fn pages(&self) -> u64 {
        self.pages_http + self.pages_browser
    }

    fn since(&self, reported: &Self) -> Self {
        Self {
            pages_http: self.pages_http.saturating_sub(reported.pages_http),
            pages_browser: self.pages_browser.saturating_sub(reported.pages_browser),
            pages_ai: self.pages_ai.saturating_sub(reported.pages_ai),
            pages_ocr: self.pages_ocr.saturating_sub(reported.pages_ocr),
        }
    }

    fn add(&mut self, other: &Self) {
        self.pages_http += other.pages_http;
        self.pages_browser += other.pages_browser;
        self.pages_ai += other.pages_ai;
        self.pages_ocr += other.pages_ocr;
    }
}

impl From<&JobAccounting> for PageCharge {
    fn from(acc: &JobAccounting) -> Self {
        Self {
            pages_http: acc.pages_crawled_ok.saturating_sub(acc.pages_browser),
            pages_browser: acc.pages_browser,
            pages_ai: acc.pages_ai,
            pages_ocr: acc.pages_ocr,
        }
    }
}

/// What the previous spend checks were told, for the refusals that must be
/// confirmed.
#[derive(Debug, Default)]
pub(crate) struct SpendRefusals {
    /// Projects last found unknown or inactive.
    missing: HashSet<String>,
    /// Projects whose balance was used up at every check since then.
    no_balance: HashMap<String, Instant>,
}

/// One usage report of a crawl.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UsageReport {
    /// What its event id is made of: `usage:<n>`, or `final` for the only
    /// report of a crawl.
    name: String,
    pages: PageCharge,
}

/// The usage a crawl already reported.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct UsageLedger {
    /// Reports made so far.
    reports: u64,
    /// The sum of those reports.
    reported: PageCharge,
    /// Reports not known to be in the outbox yet.
    pending: Vec<UsageReport>,
    /// When the last report was made (or the job first seen).
    #[serde(skip)]
    last_report: Option<Instant>,
    /// The job is terminal and its reports are owed to its terminal write.
    #[serde(skip)]
    settled: bool,
}

impl UsageLedger {
    /// Report what `total` adds to the previous reports, if anything.
    fn report(&mut self, total: PageCharge, last: bool) -> bool {
        let pages = total.since(&self.reported);
        if pages == PageCharge::default() {
            return false;
        }
        self.reports += 1;
        self.reported.add(&pages);
        self.pending.push(UsageReport {
            name: if last && self.reports == 1 {
                "final".to_string()
            } else {
                format!("usage:{}", self.reports)
            },
            pages,
        });
        true
    }
}

/// `acc` as persisted, with the job's ledger when it made a report.
fn snapshot(acc: &JobAccounting, ledger: Option<&UsageLedger>) -> Option<serde_json::Value> {
    let mut value = serde_json::to_value(acc).ok()?;
    if let Some(ledger) = ledger.filter(|l| l.reports > 0) {
        value[LEDGER_KEY] = serde_json::to_value(ledger).ok()?;
    }
    Some(value)
}

fn persisted_ledger(accounting: &serde_json::Value) -> Option<UsageLedger> {
    serde_json::from_value(accounting.get(LEDGER_KEY)?.clone()).ok()
}

impl AppState {
    /// Serialized accounting of the given jobs (those that still have one),
    /// with their usage ledgers, for the job-store flush.
    ///
    /// Lock order: `usage`, then `jobs` or `accounting`.
    pub(crate) fn accounting_snapshots(
        &self,
        job_ids: &[String],
    ) -> Vec<(String, serde_json::Value)> {
        let usage = self.crawl.usage.lock();
        let accs = self.crawl.accounting.read();
        job_ids
            .iter()
            .filter_map(|id| Some((id.clone(), snapshot(accs.get(id)?, usage.get(id))?)))
            .collect()
    }

    /// Make a report for each running or paused crawl that is due one. Run by
    /// the flush right before it takes the snapshots, so that a report is
    /// always persisted with counters that include its pages.
    pub(crate) fn report_running_usage(&self, now: Instant) {
        if self.lab.is_none() || !self.accounting_persisted() {
            return;
        }
        let mut reported = Vec::new();
        {
            // Held while the status is read: a job that turns terminal after
            // that settles its ledger after this report.
            let mut usage = self.crawl.usage.lock();
            let live: Vec<(String, bool)> = self
                .crawl
                .jobs
                .read()
                .iter()
                .filter(|(_, j)| {
                    matches!(j.status, JobStatus::Running | JobStatus::Paused)
                        && job_kind::JobKind::of(j).is_pipeline()
                        && j.project_id
                            .as_deref()
                            .is_some_and(|p| uuid::Uuid::parse_str(p).is_ok())
                })
                .map(|(id, j)| (id.clone(), matches!(j.status, JobStatus::Running)))
                .collect();
            let accs = self.crawl.accounting.read();
            for (id, running) in live {
                let Some(acc) = accs.get(&id) else { continue };
                // About to be finalized, which reports the rest.
                if running && acc.is_balanced() {
                    continue;
                }
                let ledger = usage.entry(id.clone()).or_default();
                let since = *ledger.last_report.get_or_insert(now);
                if ledger.settled
                    || !ledger.pending.is_empty()
                    || now.saturating_duration_since(since) < USAGE_REPORT_EVERY
                {
                    continue;
                }
                if ledger.report(PageCharge::from(acc), false) {
                    ledger.last_report = Some(now);
                    reported.push(id);
                }
            }
        }
        self.crawl.dirty_jobs.write().extend(reported);
    }

    /// Record in the outbox the reports that `accounting`, just persisted,
    /// says are pending. A failed record is retried by the next flush.
    pub(crate) async fn record_running_usage(&self, accounting: &[(String, serde_json::Value)]) {
        let Some(lab) = self.lab.as_ref() else { return };
        let mut events = Vec::new();
        let mut recorded: Vec<(&str, Vec<UsageReport>)> = Vec::new();
        for (job_id, value) in accounting {
            let Some(ledger) = persisted_ledger(value).filter(|l| !l.pending.is_empty()) else {
                continue;
            };
            let Some(project) = self.get_job(job_id).and_then(|j| j.project_id) else {
                continue;
            };
            events.extend(self.usage_events(job_id, &project, &ledger.pending));
            recorded.push((job_id, ledger.pending));
        }
        if events.is_empty() {
            return;
        }
        // Failures are logged by `Lab::record`.
        if lab.record(&events).await.is_ok() {
            let mut usage = self.crawl.usage.lock();
            for (job_id, reports) in recorded {
                if let Some(ledger) = usage.get_mut(job_id) {
                    ledger.pending.retain(|r| !reports.contains(r));
                }
            }
        } else {
            let ids = recorded.iter().map(|(id, _)| id.to_string());
            self.crawl.dirty_jobs.write().extend(ids);
        }
    }

    /// Owe a terminal crawl's reports to its terminal write: those still
    /// pending and, when it is charged, the rest of `charge`. Its accounting
    /// is kept for the flush, which persists it before recording them. Must
    /// be called before `forget_job_tracking` and `write_terminal`; only the
    /// first call for a job does anything.
    pub(crate) fn settle_usage(
        &self,
        job_id: &str,
        project_id: Option<&String>,
        charge: Option<PageCharge>,
    ) {
        let (Some(_), Some(project_id)) = (self.lab.as_ref(), project_id) else {
            return;
        };
        let pending = {
            let mut usage = self.crawl.usage.lock();
            if charge.is_none() && !usage.contains_key(job_id) {
                return;
            }
            let ledger = usage.entry(job_id.to_string()).or_default();
            if std::mem::replace(&mut ledger.settled, true) {
                return;
            }
            if let Some(total) = charge {
                ledger.report(total, true);
            }
            if ledger.pending.is_empty() {
                return;
            }
            if self.accounting_persisted() {
                let value = self
                    .crawl
                    .accounting
                    .read()
                    .get(job_id)
                    .and_then(|acc| snapshot(acc, Some(ledger)));
                if let Some(value) = value {
                    self.crawl
                        .terminal_accounting
                        .lock()
                        .insert(job_id.to_string(), value);
                }
            }
            ledger.pending.clone()
        };
        for event in self.usage_events(job_id, project_id, &pending) {
            self.owe_lab_event(job_id, event);
        }
    }

    /// Restore the ledger of a job recovered at startup. Reports that were
    /// pending are recorded again by the first flush.
    pub(crate) fn restore_usage(&self, job_id: &str, accounting: &serde_json::Value) {
        let Some(ledger) = persisted_ledger(accounting) else {
            return;
        };
        if !ledger.pending.is_empty() {
            self.crawl.dirty_jobs.write().insert(job_id.to_string());
        }
        self.crawl.usage.lock().insert(job_id.to_string(), ledger);
    }

    fn usage_events(
        &self,
        job_id: &str,
        project_id: &str,
        reports: &[UsageReport],
    ) -> Vec<lab_events::LabEvent> {
        // The job's enabled features (persisted config): they set the
        // per-page feature surcharge, reported as `feature_pages`.
        let features = self
            .crawl
            .jobs
            .read()
            .get(job_id)
            .and_then(|j| j.config.as_ref())
            .and_then(|cfg| {
                serde_json::from_value::<FeaturesConfig>(cfg.get("features")?.clone()).ok()
            })
            .unwrap_or_default();
        let per_page = usage_units::page_feature_count(&features);
        reports
            .iter()
            .map(|report| {
                let p = &report.pages;
                let mut description = format!(
                    "Job {job_id} ({} http + {} browser pages, {} AI-enriched",
                    p.pages_http, p.pages_browser, p.pages_ai
                );
                if p.pages_ocr > 0 {
                    description.push_str(&format!(", {} OCR pages", p.pages_ocr));
                }
                description.push(')');
                let units = serde_json::json!({
                    "pages_http": p.pages_http,
                    "pages_browser": p.pages_browser,
                    "pages_ai": p.pages_ai,
                    "pages_ocr": p.pages_ocr,
                    "feature_pages": p.pages().saturating_mul(per_page),
                });
                lab_events::LabEvent::crawl_usage(
                    job_id,
                    project_id,
                    &report.name,
                    units,
                    description,
                )
            })
            .collect()
    }

    /// The projects with a running crawl that still has work.
    fn crawling_projects(&self) -> HashSet<String> {
        self.unfinished_crawls().into_iter().map(|c| c.1).collect()
    }

    /// Running crawls that are not about to be finalized, with their project.
    fn unfinished_crawls(&self) -> Vec<(String, String)> {
        let running: Vec<(String, String)> = self
            .crawl
            .jobs
            .read()
            .iter()
            .filter(|(_, j)| {
                matches!(j.status, JobStatus::Running) && job_kind::JobKind::of(j).is_pipeline()
            })
            .filter_map(|(id, j)| Some((id.clone(), j.project_id.clone()?)))
            .collect();
        let accs = self.crawl.accounting.read();
        running
            .into_iter()
            .filter(|(id, _)| !accs.get(id).is_some_and(JobAccounting::is_balanced))
            .collect()
    }

    /// One spend check at `now`. An exhausted budget stops the project's
    /// crawls at once. An unknown or inactive project has to be answered
    /// twice in a row, since a Lab being deployed may answer a 404 once, and
    /// a used-up balance at every check for [`BALANCE_GRACE`].
    pub(crate) async fn check_running_spend(&self, refusals: &mut SpendRefusals, now: Instant) {
        let Some(lab) = self.lab_api.as_ref() else {
            return;
        };
        let projects = self.crawling_projects();
        refusals.missing.retain(|p| projects.contains(p));
        refusals.no_balance.retain(|p, _| projects.contains(p));
        let mut answers = futures::stream::iter(projects)
            .map(|p| async move {
                let answer = lab.current_balance(&p).await;
                (p, answer)
            })
            .buffer_unordered(SPEND_CHECKS_AT_ONCE);
        while let Some((project, answer)) = answers.next().await {
            let answer = match answer {
                Ok(answer) => answer,
                Err(e) => {
                    log_lab_error(&e, "running crawl balance check");
                    // A Lab that is down tops nothing up: count from its
                    // next answer.
                    refusals.no_balance.remove(&project);
                    continue;
                }
            };
            let refusal = match answer.filter(|a| a.reason != Some(SpendReason::Inactive)) {
                None => {
                    refusals.no_balance.remove(&project);
                    if refusals.missing.insert(project.clone()) {
                        continue;
                    }
                    BillingError::ProjectNotFound
                }
                Some(a) => {
                    refusals.missing.remove(&project);
                    if a.can_spend {
                        refusals.no_balance.remove(&project);
                        continue;
                    }
                    if a.reason == Some(SpendReason::Budget) {
                        BillingError::OverBudget
                    } else {
                        let since = *refusals.no_balance.entry(project.clone()).or_insert(now);
                        if now.saturating_duration_since(since) < BALANCE_GRACE {
                            continue;
                        }
                        BillingError::InsufficientCredits
                    }
                }
            };
            self.stop_crawls_of(&project, &refusal);
        }
    }

    /// Fail the running crawls of a project that may not spend. The pages
    /// they crawled are charged, as for a cancelled or stalled crawl.
    fn stop_crawls_of(&self, project_id: &str, refusal: &BillingError) {
        for (job_id, project) in self.unfinished_crawls() {
            if project != project_id {
                continue;
            }
            let charge = self
                .crawl
                .accounting
                .read()
                .get(&job_id)
                .map(PageCharge::from);
            let event = CrawlEvent::JobFailed {
                job_id: job_id.clone(),
                account_id: Some(project),
                error: format!("Crawl stopped. {refusal}"),
                timestamp: chrono::Utc::now().timestamp_millis(),
            };
            let context = TerminalContext {
                failed_charge: charge,
                failure: Some(match refusal {
                    BillingError::InsufficientCredits => lab_events::JobFailure::NoBalance,
                    BillingError::OverBudget => lab_events::JobFailure::OverBudget,
                    BillingError::ProjectNotFound => lab_events::JobFailure::ProjectInactive,
                }),
                ..Default::default()
            };
            // Nothing applies to a job that ended meanwhile.
            if self
                .process_event_charging(&job_id, &event, None, context)
                .applied
            {
                info!(job_id = %job_id, project_id = %project_id, reason = %refusal, "Crawl stopped: its project may not spend");
                self.broadcast_event(&job_id, event);
                self.publish_control(&job_id, JobAction::Finish);
            }
        }
    }
}

/// Check the spend of running crawls until shutdown (hosted only). A task of
/// its own: waiting for the Lab holds up nothing else.
pub(crate) fn spawn_spend_checks(
    state: std::sync::Arc<AppState>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SPEND_CHECK_EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut refusals = SpendRefusals::default();
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = shutdown.changed() => return,
            }
            let now = Instant::now();
            tokio::select! {
                _ = survive_panic("running crawl spend check", state.check_running_spend(&mut refusals, now)) => {}
                _ = shutdown.changed() => return,
            }
        }
    })
}
