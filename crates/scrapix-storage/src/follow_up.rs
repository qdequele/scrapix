//! What is left to do once Meilisearch accepted documents (HTTP 202):
//!
//! - its task may still fail: the jobs whose documents it carried are told;
//! - a page split into sections may have fewer than at the previous crawl:
//!   the documents of those it no longer has are deleted.
//!
//! All of it is best effort and in memory. A page is handed back to be
//! recorded as accepted (see [`AcceptedPages`](crate::AcceptedPages)) only
//! once none of its old sections is left, so when a restart, a full queue or
//! an error loses its cleanup, the next crawl fetches the page in full and
//! finds them again.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use meilisearch_sdk::client::Client;
use meilisearch_sdk::documents::{DocumentDeletionQuery, DocumentsQuery};
use meilisearch_sdk::indexes::Index;
use meilisearch_sdk::tasks::{Task, TasksSearchQuery};
use parking_lot::Mutex;
use scrapix_core::crawl_scope::{CRAWL_JOB_ID_FIELD, CRAWL_SCOPE_FIELD};
use serde_json::Value;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::accepted_pages::AcceptedPage;
use crate::meilisearch::{filter_literal, is_permanent, PARENT_DOCUMENT_ID_FIELD};

/// How long a task is followed.
const TASK_FOLLOWED_FOR: Duration = Duration::from_secs(15 * 60);
/// How long a page is: longer than most backlogs of a slow index.
const PAGE_FOLLOWED_FOR: Duration = Duration::from_secs(2 * 3600);

/// Accepted tasks followed per index; past it the oldest is forgotten.
const MAX_TASKS: usize = 1000;
const TASKS_PER_REQUEST: usize = 100;
/// Between two reads of the tasks: shorter than the grace period a job waits
/// before it completes, while some are recent.
const TASKS_EVERY: Duration = Duration::from_secs(2);
const OLD_TASKS_EVERY: Duration = Duration::from_secs(30);
const RECENT: Duration = Duration::from_secs(60);

/// Document ids remembered per index for the pages to clean up; past it new
/// pages are left to the next crawl.
const MAX_PAGE_IDS: usize = 100_000;
const PAGES_EVERY: Duration = Duration::from_secs(5);
const FIRST_PAGE_CHECK: Duration = Duration::from_secs(2);
const MAX_PAGE_WAIT: Duration = Duration::from_secs(60);
/// After a failed request, and before looking whether a deletion is done.
const RETRY_AFTER: Duration = Duration::from_secs(10);
const PAGES_PER_REQUEST: usize = 100;
const DOCUMENTS_PER_REQUEST: usize = 5000;
/// Groups of pages looked for in vain before the others wait for the next
/// run.
const MAX_VAIN_GROUPS: usize = 5;

/// Refusals already told, by job and error code.
const MAX_REPORTED: usize = 10_000;

const UID_FIELD: &str = "uid";
const CRAWLED_AT_FIELD: &str = "crawled_at";

/// A page split into sections whose documents Meilisearch just accepted.
#[derive(Debug, Clone)]
pub struct IndexedPageDocuments {
    /// The `parent_document_id` of its sections.
    pub page_id: String,
    pub document_ids: Vec<String>,
    pub job_id: String,
    pub crawl_scope: String,
    /// When the page was fetched, the `crawled_at` of its documents.
    pub fetched_at: DateTime<Utc>,
    /// Given back once the page has no old section left, see
    /// [`FollowedUp::clean`].
    pub records: Vec<(String, AcceptedPage)>,
}

/// What an index holds of a page.
#[derive(Debug, PartialEq, Eq)]
enum Held {
    /// Not all of its new documents yet, or no longer.
    Waiting,
    /// The new documents, and those of these earlier jobs, all fetched
    /// before.
    Indexed { earlier_jobs: BTreeSet<String> },
}

impl IndexedPageDocuments {
    /// How many ids it holds.
    fn weight(&self) -> usize {
        let recorded = self.records.iter().map(|(_, r)| r.document_ids.len());
        self.document_ids.len() + recorded.sum::<usize>()
    }

    /// Judge `docs`, all that the index holds of the page for its scope. A
    /// job with one document fetched later, or at an unknown time, is not an
    /// earlier one.
    fn held(&self, docs: &[&Value]) -> Held {
        let ours: HashSet<&str> = docs
            .iter()
            .filter(|doc| text(doc, CRAWL_JOB_ID_FIELD) == Some(&self.job_id))
            .filter_map(|doc| text(doc, UID_FIELD))
            .collect();
        if !self
            .document_ids
            .iter()
            .all(|id| ours.contains(id.as_str()))
        {
            return Held::Waiting;
        }
        let mut earlier = BTreeSet::new();
        let mut kept = HashSet::new();
        for doc in docs {
            let Some(job) = text(doc, CRAWL_JOB_ID_FIELD).filter(|job| *job != self.job_id) else {
                continue;
            };
            let older = text(doc, CRAWLED_AT_FIELD)
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .is_some_and(|at| at < self.fetched_at);
            if older {
                earlier.insert(job.to_string());
            } else {
                kept.insert(job);
            }
        }
        earlier.retain(|job| !kept.contains(job.as_str()));
        Held::Indexed {
            earlier_jobs: earlier,
        }
    }
}

fn text<'a>(doc: &'a Value, field: &str) -> Option<&'a str> {
    doc.get(field).and_then(Value::as_str)
}

/// Something wrong with a job's documents, for its warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobProblem {
    pub job_id: String,
    pub message: String,
}

/// What [`FollowUp::run`] found.
#[derive(Debug, Default)]
pub struct FollowedUp {
    pub problems: Vec<JobProblem>,
    /// The [`records`](IndexedPageDocuments::records) of the pages with no
    /// old section left.
    pub clean: Vec<(String, AcceptedPage)>,
}

struct AcceptedTask {
    uid: u32,
    jobs: Vec<Arc<str>>,
    at: Instant,
}

struct FollowedPage {
    page: Arc<IndexedPageDocuments>,
    since: Instant,
    due: Instant,
    wait: Duration,
    /// The last look was refused: the index cannot filter on the page.
    unfilterable: bool,
}

struct State {
    tasks: VecDeque<AcceptedTask>,
    tasks_due: Instant,
    /// The key may not read tasks: they are not followed.
    tasks_unreadable: bool,
    /// By page id: only the last accepted version of a page counts.
    pages: HashMap<String, FollowedPage>,
    page_ids: usize,
    pages_due: Instant,
    problems: Vec<JobProblem>,
    reported: HashSet<(Arc<str>, String)>,
}

impl State {
    fn forget(&mut self, page_id: &str) -> Option<FollowedPage> {
        let page = self.pages.remove(page_id)?;
        self.page_ids -= page.page.weight();
        Some(page)
    }

    /// The followed page, unless another version replaced `page`.
    fn current(&mut self, page: &Arc<IndexedPageDocuments>) -> Option<&mut FollowedPage> {
        self.pages
            .get_mut(&page.page_id)
            .filter(|p| Arc::ptr_eq(&p.page, page))
    }

    /// Look at `page` again later.
    fn postpone(&mut self, page: &Arc<IndexedPageDocuments>, unfilterable: bool) {
        if let Some(followed) = self.current(page) {
            followed.due = Instant::now() + followed.wait;
            // Not less than after a deletion.
            followed.wait = (followed.wait * 2).min(MAX_PAGE_WAIT.max(followed.wait));
            followed.unfilterable = unfilterable;
        }
    }
}

/// The accepted documents of one storage still to follow.
pub struct FollowUp {
    state: Mutex<State>,
}

impl Default for FollowUp {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            state: Mutex::new(State {
                tasks: VecDeque::new(),
                tasks_due: now,
                tasks_unreadable: false,
                pages: HashMap::new(),
                page_ids: 0,
                pages_due: now,
                problems: Vec::new(),
                reported: HashSet::new(),
            }),
        }
    }
}

/// A request that failed: `Some` = for good.
type Refused = Option<String>;

impl FollowUp {
    /// Documents of the page `page_id` are about to be sent for `job_id`: an
    /// earlier version from another job no longer tells what to delete.
    pub fn page_started(&self, page_id: &str, job_id: &str) {
        let mut state = self.state.lock();
        if state
            .pages
            .get(page_id)
            .is_some_and(|p| p.page.job_id != job_id)
        {
            state.forget(page_id);
        }
    }

    /// The documents of `page` are all accepted: delete those of its old
    /// sections once the new ones are in the index.
    pub fn page_accepted(&self, mut page: IndexedPageDocuments) {
        let mut state = self.state.lock();
        if let Some(previous) = state.forget(&page.page_id) {
            // Two addresses of one job can lead to the same page.
            if previous.page.job_id == page.job_id {
                page.fetched_at = page.fetched_at.min(previous.page.fetched_at);
                let known: HashSet<String> = page.document_ids.iter().cloned().collect();
                let others = previous.page.document_ids.iter();
                page.document_ids
                    .extend(others.filter(|id| !known.contains(*id)).cloned());
                for (key, record) in &previous.page.records {
                    if page.records.iter().all(|(k, _)| k != key) {
                        page.records.push((key.clone(), record.clone()));
                    }
                }
            }
        }
        let weight = page.weight();
        if state.page_ids + weight > MAX_PAGE_IDS {
            debug!(page = %page.page_id, "Too many pages to clean up: left to the next crawl");
            return;
        }
        let now = Instant::now();
        state.page_ids += weight;
        state.pages.insert(
            page.page_id.clone(),
            FollowedPage {
                page: Arc::new(page),
                since: now,
                due: now + FIRST_PAGE_CHECK,
                wait: PAGES_EVERY,
                unfilterable: false,
            },
        );
    }

    pub(crate) fn task_accepted(&self, uid: u32, jobs: Vec<Arc<str>>) {
        let mut state = self.state.lock();
        if jobs.is_empty() || state.tasks_unreadable {
            return;
        }
        if state.tasks.len() >= MAX_TASKS {
            state.tasks.pop_front();
        }
        let now = Instant::now();
        state.tasks.push_back(AcceptedTask { uid, jobs, at: now });
        state.tasks_due = state.tasks_due.min(now + TASKS_EVERY);
    }

    /// Report a problem of `job_id`, once per `code`.
    pub(crate) fn report(&self, job_id: &Arc<str>, code: &str, message: String) {
        let mut state = self.state.lock();
        if state.reported.len() >= MAX_REPORTED {
            state.reported.clear();
        }
        if state.reported.insert((job_id.clone(), code.to_string())) {
            state.problems.push(JobProblem {
                job_id: job_id.to_string(),
                message,
            });
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        let state = self.state.lock();
        state.tasks.is_empty() && state.pages.is_empty() && state.problems.is_empty()
    }

    /// Whether [`run`](Self::run) has something to do now.
    pub(crate) fn is_due(&self) -> bool {
        let state = self.state.lock();
        let now = Instant::now();
        !state.problems.is_empty()
            || (!state.tasks.is_empty() && state.tasks_due <= now)
            || (!state.pages.is_empty() && state.pages_due <= now)
    }

    /// Do what is due, and return what was found. One call at a time per
    /// storage.
    pub(crate) async fn run(
        &self,
        client: &Client,
        index_uid: &str,
        timeout: Duration,
    ) -> FollowedUp {
        self.read_tasks(client, index_uid, timeout).await;
        let clean = self.clean_pages(&client.index(index_uid), timeout).await;
        FollowedUp {
            problems: std::mem::take(&mut self.state.lock().problems),
            clean,
        }
    }

    async fn read_tasks(&self, client: &Client, index_uid: &str, timeout: Duration) {
        let uids: Vec<u32> = {
            let mut state = self.state.lock();
            state.tasks.retain(|t| t.at.elapsed() < TASK_FOLLOWED_FOR);
            if state.tasks_due > Instant::now() {
                return;
            }
            let recent = state.tasks.back().is_some_and(|t| t.at.elapsed() < RECENT);
            let every = if recent { TASKS_EVERY } else { OLD_TASKS_EVERY };
            state.tasks_due = Instant::now() + every;
            // The tasks of an index end in order: the oldest are enough.
            let oldest = state.tasks.iter().take(TASKS_PER_REQUEST);
            oldest.map(|t| t.uid).collect()
        };
        if uids.is_empty() {
            return;
        }
        let mut query = TasksSearchQuery::new(client);
        query
            .with_uids(&uids)
            // Not the canceled ones, which the SDK cannot read.
            .with_statuses(["enqueued", "processing", "succeeded", "failed"])
            .with_limit(TASKS_PER_REQUEST as u32);
        let tasks = match bounded(timeout, client.get_tasks_with(&query)).await {
            Ok(page) => page.results,
            Err(Some(error)) => {
                debug!(index = %index_uid, error = %error, "Cannot read the indexing tasks: their failures are not reported");
                let mut state = self.state.lock();
                state.tasks_unreadable = true;
                state.tasks.clear();
                return;
            }
            Err(None) => return,
        };
        let mut open = HashSet::new();
        let mut failed = HashMap::new();
        for task in tasks {
            match task {
                Task::Enqueued { .. } | Task::Processing { .. } => {
                    open.insert(task.get_uid());
                }
                Task::Failed { content } => {
                    failed.insert(content.task.uid, content.error);
                }
                Task::Succeeded { .. } => {}
            }
        }
        let mut refused = Vec::new();
        self.state.lock().tasks.retain(|task| {
            if !uids.contains(&task.uid) || open.contains(&task.uid) {
                return true;
            }
            if let Some(error) = failed.get(&task.uid) {
                refused.extend(task.jobs.iter().map(|job| (job.clone(), error.clone())));
            }
            false
        });
        for (job, error) in refused {
            let why: String = error.error_message.chars().take(500).collect();
            self.report(
                &job,
                &error.error_code.to_string(),
                format!(
                    "Meilisearch accepted documents of this crawl, then failed to index \
                     them into `{index_uid}`: {why}"
                ),
            );
        }
    }

    /// The pages to look at now, one job's at a time, those due for the
    /// longest first: each gets its turn, even behind many that never reach
    /// the index.
    fn due_pages(
        &self,
        index_uid: &str,
        clean: &mut Vec<(String, AcceptedPage)>,
    ) -> Vec<PageGroup> {
        let mut state = self.state.lock();
        let now = Instant::now();
        if state.pages_due > now {
            return Vec::new();
        }
        state.pages_due = now + PAGES_EVERY;
        let mut due: Vec<(Instant, Instant, Arc<IndexedPageDocuments>)> = state
            .pages
            .values()
            .filter(|p| p.due <= now)
            .map(|p| (p.due, p.since, p.page.clone()))
            .collect();
        due.sort_by_key(|(due, since, _)| (*due, *since));
        let mut given_up = 0;
        let mut groups: Vec<PageGroup> = Vec::new();
        let mut open: HashMap<(String, String), usize> = HashMap::new();
        for (_, since, page) in due {
            if now.duration_since(since) >= PAGE_FOLLOWED_FOR {
                if let Some(followed) = state.forget(&page.page_id) {
                    // The next crawl could not look for them either.
                    if followed.unfilterable {
                        clean.extend(page.records.iter().cloned());
                    } else {
                        given_up += 1;
                    }
                }
                continue;
            }
            let key = (page.job_id.clone(), page.crawl_scope.clone());
            match open.get(&key) {
                Some(at) if groups[*at].len() < PAGES_PER_REQUEST => groups[*at].push(page),
                _ => {
                    open.insert(key, groups.len());
                    groups.push(vec![page]);
                }
            }
        }
        if given_up > 0 {
            warn!(
                index = %index_uid,
                pages = given_up,
                "Re-indexed pages are still not in the index: their old sections are left to the next crawl"
            );
        }
        groups
    }

    /// Returns the records of the pages with no old section left.
    async fn clean_pages(&self, index: &Index, timeout: Duration) -> Vec<(String, AcceptedPage)> {
        let mut clean = Vec::new();
        let mut groups = VecDeque::from(self.due_pages(&index.uid, &mut clean));
        let mut in_vain = 0;
        while in_vain < MAX_VAIN_GROUPS {
            let Some(mut group) = groups.pop_front() else {
                break;
            };
            let docs = match list_documents(index, timeout, &group).await {
                Ok(Some(docs)) => docs,
                // Cut short: nothing can be told from it.
                Ok(None) => {
                    if group.len() > 1 {
                        let rest = group.split_off(group.len() / 2);
                        groups.push_front(rest);
                        groups.push_front(group);
                    } else {
                        self.postpone(&group, false);
                    }
                    continue;
                }
                Err(refused) => {
                    self.refused(index, &group, refused);
                    break;
                }
            };
            let mut by_page: HashMap<&str, Vec<&Value>> = HashMap::new();
            for doc in &docs {
                if let Some(page_id) = text(doc, PARENT_DOCUMENT_ID_FIELD) {
                    by_page.entry(page_id).or_default().push(doc);
                }
            }
            let mut waiting = 0;
            let mut delete: Vec<(Arc<IndexedPageDocuments>, BTreeSet<String>)> = Vec::new();
            {
                let mut state = self.state.lock();
                for page in &group {
                    if state.current(page).is_none() {
                        continue;
                    }
                    let docs = by_page.get(page.page_id.as_str());
                    match page.held(docs.map_or(&[][..], Vec::as_slice)) {
                        Held::Waiting => {
                            waiting += 1;
                            state.postpone(page, false);
                        }
                        Held::Indexed { earlier_jobs } if earlier_jobs.is_empty() => {
                            state.forget(&page.page_id);
                            clean.extend(page.records.iter().cloned());
                        }
                        Held::Indexed { earlier_jobs } => {
                            delete.push((page.clone(), earlier_jobs));
                        }
                    }
                }
            }
            if !delete.is_empty() {
                if let Err(refused) = delete_sections(index, timeout, &delete).await {
                    let pages: PageGroup = delete.into_iter().map(|(page, _)| page).collect();
                    let for_good = refused.is_some();
                    self.refused(index, &pages, refused);
                    if !for_good {
                        break;
                    }
                    // Other pages may have nothing to delete.
                    in_vain += 1;
                    continue;
                }
                // Looked at again: its task has to succeed.
                let mut state = self.state.lock();
                for (page, _) in &delete {
                    if let Some(followed) = state.current(page) {
                        followed.wait = followed.wait.max(RETRY_AFTER);
                        followed.due = Instant::now() + followed.wait;
                        followed.wait *= 2;
                    }
                }
            }
            if waiting == group.len() {
                in_vain += 1;
            }
        }
        clean
    }

    fn postpone(&self, pages: &[Arc<IndexedPageDocuments>], unfilterable: bool) {
        let mut state = self.state.lock();
        for page in pages {
            state.postpone(page, unfilterable);
        }
    }

    /// A request about `pages` failed. Even for good, it may be because the
    /// index or its settings are still to come.
    fn refused(&self, index: &Index, pages: &[Arc<IndexedPageDocuments>], refused: Refused) {
        let why = refused.unwrap_or_default();
        debug!(index = %index.uid, error = %why, "Cannot look for the old sections of re-indexed pages");
        self.postpone(pages, why.contains("not filterable"));
        self.state.lock().pages_due = Instant::now() + RETRY_AFTER;
    }
}

/// Pages of one job, so of one scope.
type PageGroup = Vec<Arc<IndexedPageDocuments>>;

fn literals<'a>(values: impl IntoIterator<Item = &'a str>) -> String {
    let values: Vec<String> = values.into_iter().map(filter_literal).collect();
    values.join(", ")
}

/// The sections the index holds of `pages` for their scope, read at once, or
/// `None` when there are too many.
async fn list_documents(
    index: &Index,
    timeout: Duration,
    pages: &[Arc<IndexedPageDocuments>],
) -> Result<Option<Vec<Value>>, Refused> {
    let Some(first) = pages.first() else {
        return Ok(Some(Vec::new()));
    };
    let filter = format!(
        "{CRAWL_SCOPE_FIELD} = {} AND {PARENT_DOCUMENT_ID_FIELD} IN [{}]",
        filter_literal(&first.crawl_scope),
        literals(pages.iter().map(|p| p.page_id.as_str()))
    );
    let mut query = DocumentsQuery::new(index);
    query
        .with_filter(&filter)
        .with_fields([
            UID_FIELD,
            PARENT_DOCUMENT_ID_FIELD,
            CRAWL_JOB_ID_FIELD,
            CRAWLED_AT_FIELD,
        ])
        .with_limit(DOCUMENTS_PER_REQUEST);
    let page = bounded(timeout, index.get_documents_with::<Value>(&query)).await?;
    Ok((page.results.len() < DOCUMENTS_PER_REQUEST).then_some(page.results))
}

/// Delete the sections of each page written by the given jobs. By filter and
/// not by id: Meilisearch reads it when the deletion runs, so a section that
/// a newer crawl wrote in the meantime stays.
async fn delete_sections(
    index: &Index,
    timeout: Duration,
    pages: &[(Arc<IndexedPageDocuments>, BTreeSet<String>)],
) -> Result<(), Refused> {
    let Some((first, _)) = pages.first() else {
        return Ok(());
    };
    let sections: Vec<String> = pages
        .iter()
        .map(|(page, jobs)| {
            format!(
                "({PARENT_DOCUMENT_ID_FIELD} = {} AND {CRAWL_JOB_ID_FIELD} IN [{}])",
                filter_literal(&page.page_id),
                literals(jobs.iter().map(String::as_str))
            )
        })
        .collect();
    let filter = format!(
        "{CRAWL_SCOPE_FIELD} = {} AND ({})",
        filter_literal(&first.crawl_scope),
        sections.join(" OR ")
    );
    let mut query = DocumentDeletionQuery::new(index);
    query.with_filter(&filter);
    bounded(timeout, index.delete_documents_with(&query)).await?;
    info!(
        index = %index.uid,
        job_id = %first.job_id,
        pages = pages.len(),
        "Deleting the old sections of re-indexed pages"
    );
    Ok(())
}

/// These requests do not count in the outage tracking of the storage, which
/// only the answer to a document batch ends.
async fn bounded<T>(
    timeout: Duration,
    call: impl std::future::Future<Output = Result<T, meilisearch_sdk::errors::Error>>,
) -> Result<T, Refused> {
    match tokio::time::timeout(timeout, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) if is_permanent(&e) => Err(Some(e.to_string())),
        Ok(Err(_)) | Err(_) => Err(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    fn page(job: &str, ids: &[&str]) -> IndexedPageDocuments {
        let document_ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        IndexedPageDocuments {
            page_id: "p".into(),
            document_ids: document_ids.clone(),
            job_id: job.into(),
            crawl_scope: "s".into(),
            fetched_at: at(1_000),
            records: vec![(
                format!("key-{}", ids[0]),
                AcceptedPage {
                    page_message_id: "m".into(),
                    document_ids,
                },
            )],
        }
    }

    fn doc(id: &str, job: &str, secs: i64) -> Value {
        serde_json::json!({
            "uid": id, "parent_document_id": "p", "_crawl_job_id": job,
            "crawled_at": at(secs).to_rfc3339()})
    }

    #[test]
    fn only_jobs_that_fetched_the_page_before_are_earlier() {
        let new = page("new", &["a", "b"]);
        let (a, b) = (doc("a", "new", 1_000), doc("b", "new", 1_000));
        let earlier = |docs: &[&Value]| match new.held(&[&[&a, &b], docs].concat()) {
            Held::Indexed { earlier_jobs } => earlier_jobs.into_iter().collect::<Vec<_>>(),
            Held::Waiting => panic!("indexed"),
        };
        let old = doc("c", "old", 900);
        assert_eq!(earlier(&[&old]), ["old"]);
        assert!(earlier(&[&doc("c", "new", 900)]).is_empty());
        assert!(earlier(&[&doc("c", "later", 1_100)]).is_empty());
        assert!(earlier(&[&doc("c", "same-time", 1_000)]).is_empty());
        assert!(
            earlier(&[&old, &doc("d", "old", 1_100)]).is_empty(),
            "it also fetched the page later"
        );
        for field in ["_crawl_job_id", "crawled_at"] {
            let mut unknown = old.clone();
            unknown[field] = Value::Null;
            assert!(earlier(&[&unknown]).is_empty(), "without {field}");
        }
        // Not indexed yet, or taken over by another job.
        assert_eq!(new.held(&[&a, &old]), Held::Waiting);
        assert_eq!(new.held(&[&a, &doc("b", "old", 900), &old]), Held::Waiting);
    }

    #[test]
    fn the_last_accepted_version_of_a_page_counts() {
        let follow_up = FollowUp::default();
        let followed = |f: &FollowUp| {
            let state = f.state.lock();
            let page = state.pages.get("p").map(|p| p.page.clone());
            assert_eq!(state.page_ids, page.as_ref().map_or(0, |p| p.weight()));
            page
        };
        follow_up.page_accepted(page("one", &["a", "b"]));
        follow_up.page_started("p", "one");
        follow_up.page_accepted(page("one", &["c", "a"]));
        let both = followed(&follow_up).unwrap();
        assert_eq!(both.document_ids, ["c", "a", "b"]);
        assert_eq!(both.records.len(), 2);
        follow_up.page_accepted(page("two", &["d"]));
        assert_eq!(followed(&follow_up).unwrap().document_ids, ["d"]);
        follow_up.page_started("p", "three");
        assert!(followed(&follow_up).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_never_seen_in_the_index_is_not_recorded() {
        for unfilterable in [false, true] {
            let follow_up = FollowUp::default();
            follow_up.page_accepted(page("one", &["a"]));
            tokio::time::advance(PAGE_FOLLOWED_FOR).await;
            if let Some(p) = follow_up.state.lock().pages.get_mut("p") {
                p.unfilterable = unfilterable;
            }
            let mut clean = Vec::new();
            assert!(follow_up.due_pages("i", &mut clean).is_empty());
            assert!(follow_up.is_empty());
            // What cannot be looked for is not worth another fetch.
            assert_eq!(clean.len(), usize::from(unfilterable));
        }
    }
}
