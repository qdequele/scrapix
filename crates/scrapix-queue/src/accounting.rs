//! Exact work-accounting model for a crawl job.
//!
//! The job lifecycle used to declare a job complete after 10 seconds of
//! pipeline silence — a heuristic that both completed jobs too early (a slow
//! straggler URL after a burst of fast ones) and too late (any lull longer
//! than 10s reset the clock). This module replaces that heuristic with an
//! exact model: it folds every relevant [`CrawlEvent`] into running counters
//! and reports [`is_balanced`] once all the work derivable from the job's
//! seeds and discovered links (including sitemap-seeded links) has a
//! terminal outcome recorded for it, and the frontier queue for the job is
//! empty.
//!
//! This struct is pure and does no I/O: it only observes events handed to it
//! by `apply`. Wiring it to a job's event stream, running it continuously,
//! and gating completion on it (with a grace period — see below) is done by
//! the caller (Task 14).
//!
//! [`is_balanced`]: JobAccounting::is_balanced
//!
//! ## Frontier snapshot is job-global, not per-instance (R-17)
//!
//! `FrontierProgress` carries an `instance_id`, but the counters it reports
//! (`received`/`admitted`/`dispatched`/`queued`) are read from the frontier's
//! shared store and are **global to the job**, not local to the publishing
//! instance — any instance holding the job's dispatch lease publishes the
//! same job-wide counters, just tagged with its own `instance_id`. Summing
//! these across instances (as an earlier version of this module did) double-
//! counts every counter after a lease handover between instances, and the
//! job then never balances. `JobAccounting` therefore keeps exactly **one**
//! frontier snapshot per job: a new `FrontierProgress` replaces it when the
//! new `received` is strictly greater than the stored one, or when `received`
//! is equal and the event's `timestamp` is `>=` the stored one (`dispatched`
//! can legitimately drop between two equal-`received` snapshots, e.g. across
//! a requeue, so `received` alone cannot always order two snapshots).
//! `instance_id` is kept on the stored snapshot for observability but plays
//! no part in `is_balanced`.
//!
//! ## Grace period
//!
//! Between a frontier worker popping a URL (which bumps `dispatched`) and a
//! `PageRetried`/requeue undoing that pop, a `FrontierProgress` snapshot can
//! transiently show `queued` too low and `dispatched` too high relative to
//! what has actually been dispatched and durably queued. `is_balanced` does
//! not smooth over this by itself — a snapshot caught mid-transition can, in
//! principle, still satisfy the inequalities below if the crawl-side
//! outcomes happen to match it, but in general callers MUST NOT treat a
//! single balanced observation as completion. The caller (Task 14) must
//! require `is_balanced()` to hold continuously across a short grace period
//! (e.g. re-checked every second for N seconds) before declaring the job
//! done, so a transient snapshot that briefly looks balanced does not cause
//! premature completion.
//!
//! ## Sitemap discovery is asynchronous work too (R-18)
//!
//! Sitemap discovery is spawned in the background after a page fetch and can
//! finish well after the page's own crawl/content outcomes have landed — and
//! after the job would otherwise look balanced. `PageCrawled.sitemap_pending`
//! marks the one message per `(job, domain)` that spawned a first-time
//! discovery; its `url_message_id` is recorded in `pending_sitemaps`, and
//! each `SitemapPublished`'s `url_message_id` is recorded in
//! `settled_sitemaps` (the crawler is required to publish `SitemapPublished`
//! on every path — success, empty, disabled, or error — so every pending id
//! is guaranteed to eventually settle). `is_balanced` requires
//! `pending_sitemaps` to be a subset of `settled_sitemaps`: every *specific*
//! pending id must have its own matching settlement.
//!
//! An earlier version of this compared **counts**
//! (`sitemaps_settled >= sitemaps_expected`) instead of identities. That is
//! unsound: an unrelated/surplus settlement (any `SitemapPublished` not
//! matching a currently-pending id) inflates the settled count without
//! resolving anyone's actual pending discovery, so the count check can pass
//! while a real pending id is still outstanding — the job then balances
//! early. Tracking the ids themselves and requiring the subset relation
//! closes this: a settled id with no pending entry is simply ignored
//! (harmless), and a pending id is never satisfied by any settlement other
//! than its own.
//!
//! A discovery starts with its page's event, and normally runs once. Only a
//! page redelivered after that (its worker was killed) runs it again: see
//! `sitemap_runs`.
//!
//! ## Empty `url_message_id` and rolling deploys
//!
//! An old worker that hasn't been upgraded yet publishes outcome events with
//! an empty `url_message_id`. Those are never deduped (there is nothing to
//! dedup against), so **every** delivery of such an event counts, including
//! a redelivery of the same underlying outcome. During a rolling deploy this
//! can inflate `crawl_outcomes`/`content_outcomes` beyond the true number of
//! distinct pages, which can make `is_balanced` return true earlier than the
//! job's real work is done (a premature-balance risk), on top of the usual
//! at-least-once redelivery semantics. This is accepted as a bounded,
//! deploy-window-only risk rather than solved here: it goes away once every
//! worker in the fleet is upgraded to set `url_message_id`.
//!
//! ## Memory
//!
//! `seen_crawl` and `seen_content` grow with the number of distinct
//! `url_message_id`s observed for the job (one entry per crawled/retried
//! page, one per content outcome) — unbounded for the lifetime of a single
//! `JobAccounting` instance, which is why they are `#[serde(skip)]`: the
//! persisted (Task 14) representation only keeps the aggregate counters for
//! them, and the caller is expected to drop the whole `JobAccounting`
//! (seen-sets included) once a job completes, rather than keep accumulating
//! across jobs.
//!
//! `pending_sitemaps` and `settled_sitemaps` are different: `is_balanced`
//! needs their actual *contents* (the subset check above), not just a count,
//! so a count alone would not let a restarted caller resume correctly from a
//! persisted (Task 14, jsonb) snapshot. Rather than keep them `#[serde(skip)]`
//! and separately persist counts (which would have to be kept in exact sync
//! with the sets by hand, for no real memory saving), the simplest correct
//! choice is to make both sets part of the persisted struct directly. This
//! is safe to do because — unlike `seen_crawl`/`seen_content`, which have one
//! entry per *page* — these two have at most one entry per distinct
//! sitemap-discovery-triggering `(job, domain)` pair, i.e. one per domain the
//! job crawls, which is small relative to the page count for any real job.
//!
//! ## What a Replace cleanup may delete
//!
//! `gone_urls`, `unreached_urls` and `refused_urls` say which pages gave no
//! document and why, for [`JobAccounting::stale_pages`]. They are persisted,
//! so a restarted caller still knows them, and bounded ([`UrlList`]). A list
//! that is incomplete (it overflowed, or the snapshot was written before the
//! lists existed, which the counters show) makes the cleanup keep every
//! document it is not sure about. So do a page that failed for a reason that
//! may pass and a sitemap that was not read whole: the pages they lead to are
//! missing from this run only.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use scrapix_core::StalePages;

use crate::topics::CrawlEvent;

/// Latest job-global frontier snapshot (R-17: `FrontierProgress` counters are
/// global to the job, not local to the publishing instance, so only one
/// snapshot is ever kept per job).
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FrontierSnapshot {
    /// Instance that published this snapshot. Kept for observability only —
    /// not used by `is_balanced`.
    pub instance_id: String,
    pub received: u64,
    pub admitted: u64,
    pub dispatched: u64,
    pub queued: u64,
    /// Event timestamp, used to break ties when two snapshots report the
    /// same `received` (see the module-level staleness rule).
    pub timestamp: i64,
}

/// Position of an event in the events topic (`partition`, `offset`).
/// Events are keyed by `job_id`, so all of a job's events share a partition.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventPosition {
    pub partition: i32,
    pub offset: i64,
}

/// Most URLs, and bytes of URLs, kept in one [`UrlList`].
const MAX_LISTED_URLS: usize = 1_000;
const MAX_LISTED_BYTES: usize = 128 * 1024;

/// Above one refused page in this many, a crawl does not tell which pages
/// no longer exist (see [`JobAccounting::stale_pages`]).
const REFUSED_PAGES_TOLERATED_IN: u64 = 10;

/// A bounded set of URLs that knows whether some were left out.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UrlList {
    urls: BTreeSet<String>,
    bytes: usize,
    overflowed: bool,
}

impl UrlList {
    fn insert(&mut self, url: &str) {
        if self.urls.contains(url) {
            return;
        }
        if self.urls.len() >= MAX_LISTED_URLS || self.bytes + url.len() > MAX_LISTED_BYTES {
            self.overflowed = true;
            return;
        }
        self.bytes += url.len();
        self.urls.insert(url.to_string());
    }
}

/// Whether a failed page no longer exists, as opposed to one that could not
/// be read this time. A bot protection's refusal says nothing about the
/// page, whatever its status.
fn is_gone(status: Option<u16>, error: &str) -> bool {
    matches!(status, Some(404 | 410)) && !error.contains("bot protection")
}

/// Whether a failed page would fail the same way at every crawl (a login
/// page, a file too large), as opposed to a failure that may pass: an
/// overloaded server, a timeout, a bot protection. Unknown means may pass.
fn is_refused_for_good(status: Option<u16>, error: &str) -> bool {
    if error.contains("bot protection") {
        return false;
    }
    match status {
        Some(408 | 425 | 429) => false,
        Some(status) => (400..500).contains(&status),
        None => error.contains("too large") || error.starts_with("Refused: "),
    }
}

/// Exact, pure work-accounting state for a single crawl job.
///
/// `#[serde(default)]` so a persisted snapshot (the `jobs.accounting` jsonb
/// column, `{}` for rows written before it existed) always deserializes.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct JobAccounting {
    /// Number of seed URLs the job was started with.
    pub seeds_published: u64,
    /// Sum of `PageCrawled.links_published`, `PageSkipped.links_published`,
    /// `SitemapPublished.count` and `PageRetried` (1 each, since a retry
    /// re-publishes a frontier message).
    pub links_published: u64,
    /// Latest job-global `FrontierProgress` snapshot (R-17).
    pub frontier: FrontierSnapshot,
    /// Crawler terminal outcomes per dispatched message (deduped by
    /// `url_message_id`).
    pub crawl_outcomes: u64,
    pub pages_crawled_ok: u64,
    /// Pages that answered 304 Not Modified to an incremental crawl
    /// (`PageSkipped.not_modified`): unchanged and already indexed.
    pub pages_not_modified: u64,
    pub pages_failed: u64,
    /// Of `pages_failed`, the pages that no longer exist (404, 410).
    pub pages_gone: u64,
    /// Of `pages_failed`, the pages that could not be read this time.
    pub pages_unreached: u64,
    /// Of `pages_unreached`, the pages that would fail at every crawl. The
    /// others may only be out of reach for now.
    pub pages_refused: u64,
    /// A sitemap could not be read whole (`SitemapPublished.incomplete`).
    pub sitemap_incomplete: bool,
    /// Another crawl of the same start URLs into the same index ran at the
    /// same time (set by the caller, not by `apply`): what this run did not
    /// index may be the other's.
    pub overlapped: bool,
    pub gone_urls: UrlList,
    pub unreached_urls: UrlList,
    pub pages_browser: u64,
    pub bytes_downloaded: u64,
    /// Content outcomes per crawled page (deduped by `url_message_id`).
    pub content_outcomes: u64,
    pub documents_indexed: u64,
    /// Pages the content worker had nothing to index for.
    pub documents_skipped: u64,
    /// Pages that were read but whose document was refused.
    pub documents_failed: u64,
    pub refused_urls: UrlList,
    pub pages_ai: u64,
    /// OCR'd pages across indexed documents (`DocumentIndexed.ocr_pages`),
    /// billed at the OCR page rate.
    pub pages_ocr: u64,
    /// LLM calls of the indexed documents (`DocumentIndexed.ai_usage`).
    pub ai_usage: scrapix_core::AiUsage,
    /// `url_message_id`s of `PageCrawled` messages that spawned a
    /// first-time sitemap discovery for their `(job, domain)`
    /// (`PageCrawled.sitemap_pending`, R-18). `is_balanced` requires this
    /// to be a subset of `settled_sitemaps` — see the module-level R-18
    /// docs for why identity, not just count, is tracked. Persisted (not
    /// `#[serde(skip)]`): see the module-level "Memory" docs.
    pub pending_sitemaps: HashSet<String>,
    /// `url_message_id`s of observed `SitemapPublished` events. See
    /// `pending_sitemaps`, and `sitemap_runs` for how `count` is added.
    pub settled_sitemaps: HashSet<String>,
    /// `timestamp`s of the `SitemapPublished` events counted per
    /// `url_message_id`. A page redelivered to another worker runs its
    /// discovery again and the frontier receives the entries twice, so each
    /// run counts; a redelivery of the event itself has the same timestamp.
    pub sitemap_runs: HashMap<String, BTreeSet<i64>>,
    /// High-water mark of the events-topic position of the last event folded
    /// in (maintained by the caller, not by `apply`). Persisted with the
    /// snapshot so that, after a restart, events redelivered from before the
    /// snapshot (at or below this position) are not applied twice — the
    /// per-page seen-sets are not persisted (see "Memory" above).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_hwm: Option<EventPosition>,

    #[serde(skip)]
    seen_crawl: HashSet<String>,
    #[serde(skip)]
    seen_content: HashSet<String>,
}

impl JobAccounting {
    /// Whether an event at `pos` is at or below the recorded high-water mark
    /// of the same partition, i.e. already folded into this state.
    pub fn already_applied(&self, pos: EventPosition) -> bool {
        self.event_hwm
            .is_some_and(|h| h.partition == pos.partition && pos.offset <= h.offset)
    }

    /// Fold one pipeline event into the accounting state.
    ///
    /// Dedup is by `url_message_id`: an empty id (old workers) is counted
    /// without dedup — see the module-level "Empty `url_message_id`" docs
    /// for the premature-balance risk this carries during a rolling deploy.
    /// Crawl outcomes and content outcomes are deduped in separate sets, and
    /// `SitemapPublished` is deduped by its own id, since it does not
    /// represent a crawl or content terminal outcome.
    pub fn apply(&mut self, event: &CrawlEvent) {
        match event {
            CrawlEvent::PageCrawled {
                url_message_id,
                links_published,
                content_length,
                js_rendered,
                sitemap_pending,
                ..
            } => {
                if Self::first_time(&mut self.seen_crawl, url_message_id) {
                    self.crawl_outcomes += 1;
                    self.pages_crawled_ok += 1;
                    self.links_published += links_published;
                    self.bytes_downloaded += content_length;
                    if *js_rendered {
                        self.pages_browser += 1;
                    }
                    // An empty id can't be tracked by identity; it also
                    // can't happen in practice (sitemap_pending is only
                    // ever set alongside a real `parent.message_id`), but
                    // guard it anyway rather than let `""` poison the
                    // subset check.
                    if *sitemap_pending && !url_message_id.is_empty() {
                        self.pending_sitemaps.insert(url_message_id.clone());
                    }
                }
            }
            CrawlEvent::PageFailed {
                url_message_id,
                url,
                status,
                error,
                ..
            } => {
                if Self::first_time(&mut self.seen_crawl, url_message_id) {
                    self.crawl_outcomes += 1;
                    self.pages_failed += 1;
                    if is_gone(*status, error) {
                        self.pages_gone += 1;
                        self.gone_urls.insert(url);
                    } else {
                        self.pages_unreached += 1;
                        if is_refused_for_good(*status, error) {
                            self.pages_refused += 1;
                        }
                        self.unreached_urls.insert(url);
                    }
                }
            }
            CrawlEvent::PageSkipped {
                url_message_id,
                links_published,
                not_modified,
                sitemap_pending,
                ..
            } => {
                if Self::first_time(&mut self.seen_crawl, url_message_id) {
                    self.crawl_outcomes += 1;
                    self.links_published += links_published;
                    if *not_modified {
                        self.pages_not_modified += 1;
                    }
                    if *sitemap_pending && !url_message_id.is_empty() {
                        self.pending_sitemaps.insert(url_message_id.clone());
                    }
                }
            }
            CrawlEvent::PageRetried { url_message_id, .. } => {
                if Self::first_time(&mut self.seen_crawl, url_message_id) {
                    self.crawl_outcomes += 1;
                    self.links_published += 1;
                }
            }
            CrawlEvent::DocumentIndexed {
                url_message_id,
                ai_enriched,
                ocr_pages,
                ai_usage,
                ..
            } => {
                if Self::first_time(&mut self.seen_content, url_message_id) {
                    self.content_outcomes += 1;
                    self.documents_indexed += 1;
                    if *ai_enriched {
                        self.pages_ai += 1;
                    }
                    self.pages_ocr += *ocr_pages as u64;
                    self.ai_usage.add(ai_usage);
                }
            }
            CrawlEvent::DocumentSkipped { url_message_id, .. } => {
                if Self::first_time(&mut self.seen_content, url_message_id) {
                    self.content_outcomes += 1;
                    self.documents_skipped += 1;
                }
            }
            CrawlEvent::DocumentFailed {
                url_message_id,
                url,
                ..
            } => {
                if Self::first_time(&mut self.seen_content, url_message_id) {
                    self.content_outcomes += 1;
                    self.documents_failed += 1;
                    self.refused_urls.insert(url);
                }
            }
            CrawlEvent::SitemapPublished {
                count,
                url_message_id,
                timestamp,
                incomplete,
                ..
            } => {
                self.sitemap_incomplete |= *incomplete;
                // An empty id is never recorded, matching how an empty-id
                // `pending_sitemaps` entry is never created either.
                let first = Self::first_time(&mut self.settled_sitemaps, url_message_id);
                let new_run = match self.sitemap_runs.get_mut(url_message_id) {
                    Some(runs) => runs.insert(*timestamp),
                    None => {
                        if first && !url_message_id.is_empty() {
                            self.sitemap_runs
                                .insert(url_message_id.clone(), BTreeSet::from([*timestamp]));
                        }
                        // Settled before the runs were kept: counted already.
                        first
                    }
                };
                if new_run {
                    self.links_published += *count as u64;
                }
            }
            CrawlEvent::FrontierProgress {
                instance_id,
                received,
                admitted,
                dispatched,
                queued,
                timestamp,
                ..
            } => {
                // R-17: these counters are job-global (read from the shared
                // frontier store), not local to `instance_id` — keep only
                // the single latest snapshot for the whole job. `received`
                // is cumulative, so a strictly greater value is always
                // newer; on a tie, `dispatched` can have dropped (e.g. a
                // requeue), so break the tie on the event timestamp instead.
                let replace = *received > self.frontier.received
                    || (*received == self.frontier.received
                        && *timestamp >= self.frontier.timestamp);
                if replace {
                    self.frontier = FrontierSnapshot {
                        instance_id: instance_id.clone(),
                        received: *received,
                        admitted: *admitted,
                        dispatched: *dispatched,
                        queued: *queued,
                        timestamp: *timestamp,
                    };
                }
            }
            _ => {}
        }
    }

    /// Returns true and records `id` the first time it is seen; an empty id
    /// is never considered seen (old workers that don't set `url_message_id`
    /// are counted without dedup).
    fn first_time(seen: &mut HashSet<String>, id: &str) -> bool {
        if id.is_empty() {
            return true;
        }
        seen.insert(id.to_string())
    }

    /// Whether the job reached pages: crawled successfully, or found
    /// unchanged (304) by an incremental crawl. A balanced job without any
    /// fails with "No page could be crawled".
    pub fn has_pages(&self) -> bool {
        self.pages_crawled_ok > 0 || self.pages_not_modified > 0
    }

    /// Which documents of earlier runs a Replace cleanup may delete, as far
    /// as this run tells (see [`StalePages`]).
    ///
    /// The pages the run did not find are only taken as gone when it read
    /// every page that could be read, and every sitemap: a page out of reach
    /// for now may be the only one that links to them. Pages refused at every
    /// crawl are tolerated, up to one in [`REFUSED_PAGES_TOLERATED_IN`].
    pub fn stale_pages(&self) -> StalePages {
        let mut stale = StalePages::default();
        for url in &self.gone_urls.urls {
            stale.add_gone(url);
        }
        for url in &self.unreached_urls.urls {
            stale.keep_unreached(url);
        }
        for url in &self.refused_urls.urls {
            stale.keep_refused(url);
        }
        let complete = self.pages_failed == self.pages_gone + self.pages_unreached
            && self.content_outcomes
                == self.documents_indexed + self.documents_skipped + self.documents_failed
            && !self.unreached_urls.overflowed
            && !self.refused_urls.overflowed;
        let pages = self.pages_crawled_ok + self.pages_not_modified + self.pages_failed;
        if !complete
            || self.sitemap_incomplete
            || self.pages_unreached > self.pages_refused
            || self.pages_refused * REFUSED_PAGES_TOLERATED_IN > pages
        {
            stale.keep_unfound();
        }
        stale
    }

    /// All work derived from the job is accounted for.
    ///
    /// This alone is not sufficient to declare the job complete: see the
    /// module-level "Grace period" docs. A single balanced observation can
    /// be a transient artifact of a pop/requeue race in the frontier; the
    /// caller must require this to hold continuously for a grace period.
    pub fn is_balanced(&self) -> bool {
        self.seeds_published + self.links_published <= self.frontier.received
            && self.frontier.queued == 0
            && self.crawl_outcomes >= self.frontier.dispatched
            && self.content_outcomes >= self.pages_crawled_ok
            && self.pending_sitemaps.is_subset(&self.settled_sitemaps)
            && self.frontier.received > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(instance: &str, received: u64, dispatched: u64, queued: u64) -> CrawlEvent {
        CrawlEvent::FrontierProgress {
            job_id: "j".into(),
            instance_id: instance.into(),
            received,
            admitted: received,
            dispatched,
            rejected: 0,
            dropped: 0,
            queued,
            timestamp: received as i64,
        }
    }

    fn progress_at(
        instance: &str,
        received: u64,
        dispatched: u64,
        queued: u64,
        timestamp: i64,
    ) -> CrawlEvent {
        CrawlEvent::FrontierProgress {
            job_id: "j".into(),
            instance_id: instance.into(),
            received,
            admitted: received,
            dispatched,
            rejected: 0,
            dropped: 0,
            queued,
            timestamp,
        }
    }

    fn crawled(id: &str, links: u64) -> CrawlEvent {
        crawled_with(id, links, false)
    }

    fn crawled_with(id: &str, links: u64, sitemap_pending: bool) -> CrawlEvent {
        CrawlEvent::PageCrawled {
            job_id: "j".into(),
            account_id: None,
            url: "https://example.com".into(),
            status: 200,
            content_length: 0,
            duration_ms: 0,
            timestamp: 0,
            links_published: links,
            url_message_id: id.into(),
            js_rendered: false,
            sitemap_pending,
        }
    }

    fn indexed(id: &str) -> CrawlEvent {
        CrawlEvent::DocumentIndexed {
            job_id: "j".into(),
            account_id: None,
            url: "https://example.com".into(),
            document_id: "doc1".into(),
            timestamp: 0,
            url_message_id: id.into(),
            ai_enriched: false,
            ocr_pages: 0,
            ai_usage: scrapix_core::AiUsage::default(),
            documents: 1,
        }
    }

    fn indexed_with_ai(id: &str, cost_micro_usd: u64) -> CrawlEvent {
        let mut event = indexed(id);
        if let CrawlEvent::DocumentIndexed {
            ai_enriched,
            ai_usage,
            ..
        } = &mut event
        {
            *ai_enriched = true;
            *ai_usage = scrapix_core::AiUsage {
                calls: 2,
                prompt_tokens: 100,
                completion_tokens: 20,
                cost_micro_usd,
            };
        }
        event
    }

    fn page_failed(id: &str, url: &str, status: Option<u16>, error: &str) -> CrawlEvent {
        CrawlEvent::PageFailed {
            job_id: "j".into(),
            account_id: None,
            url: url.into(),
            error: error.into(),
            retry_count: 0,
            timestamp: 0,
            status,
            url_message_id: id.into(),
        }
    }

    fn document_failed(id: &str, url: &str) -> CrawlEvent {
        CrawlEvent::DocumentFailed {
            job_id: "j".into(),
            url: url.into(),
            url_message_id: id.into(),
            error: "refused".into(),
            timestamp: 0,
        }
    }

    /// `n` pages crawled and indexed.
    fn after_pages(n: u64) -> JobAccounting {
        let mut a = JobAccounting::default();
        for i in 0..n {
            a.apply(&crawled(&format!("ok{i}"), 0));
            a.apply(&indexed(&format!("ok{i}")));
        }
        a
    }

    #[test]
    fn a_run_that_reached_every_page_finds_every_other_document_stale() {
        let mut a = after_pages(3);
        a.apply(&page_failed(
            "f1",
            "https://e.test/old",
            Some(404),
            "HTTP 404",
        ));
        a.apply(&page_failed(
            "f2",
            "https://e.test/older",
            Some(410),
            "HTTP 410",
        ));
        assert!(a.stale_pages().is_everything());
    }

    #[test]
    fn a_page_that_failed_for_now_keeps_every_page_not_found() {
        for (status, error) in [
            (Some(408), "HTTP 408"),
            (Some(429), "HTTP 429"),
            (Some(500), "HTTP 500"),
            (Some(503), "HTTP 503"),
            (Some(520), "HTTP 520"),
            (Some(403), "HTTP 403: blocked by DataDome bot protection."),
            (Some(404), "HTTP 404: blocked by Akamai bot protection."),
            (None, "Timeout"),
        ] {
            let mut a = after_pages(1_000);
            a.apply(&page_failed("f1", "https://e.test/list", status, error));
            a.apply(&page_failed(
                "f2",
                "https://e.test/old",
                Some(404),
                "HTTP 404",
            ));
            let stale = a.stale_pages();
            assert!(!stale.is_stale("https://e.test/list"), "{error}");
            // Only the page out of reach may have linked to it.
            assert!(!stale.is_stale("https://e.test/products/1"), "{error}");
            assert!(stale.is_stale("https://e.test/old"), "{error}");
        }
    }

    #[test]
    fn a_page_refused_at_every_crawl_keeps_its_own_documents_only() {
        for (status, error) in [
            (Some(401), "HTTP 401"),
            (Some(403), "HTTP 403"),
            (
                None,
                "Crawl error: Response body too large: exceeded 9 bytes",
            ),
            (None, "page too large to publish: 9 bytes once encoded"),
            (None, "Refused: private address"),
        ] {
            let mut a = after_pages(20);
            a.apply(&page_failed("f1", "https://e.test/admin", status, error));
            a.apply(&crawled("c1", 0));
            a.apply(&document_failed("c1", "https://e.test/refused"));
            let stale = a.stale_pages();
            assert!(!stale.is_stale("https://e.test/admin"), "{error}");
            assert!(!stale.is_stale("https://e.test/refused"));
            assert!(stale.is_stale("https://e.test/unfound"), "{error}");
        }
    }

    #[test]
    fn too_many_refused_pages_keep_the_pages_not_found() {
        let refused = |id: &str, url: &str| page_failed(id, url, Some(403), "HTTP 403");
        let mut a = after_pages(9);
        a.apply(&refused("f1", "https://e.test/a"));
        assert!(
            a.stale_pages().is_stale("https://e.test/unfound"),
            "1 in 10"
        );
        a.apply(&refused("f2", "https://e.test/b"));
        a.apply(&page_failed(
            "f3",
            "https://e.test/old",
            Some(404),
            "HTTP 404",
        ));
        let stale = a.stale_pages();
        assert!(!stale.is_stale("https://e.test/unfound"), "2 in 12");
        assert!(stale.is_stale("https://e.test/old"));
    }

    /// The pages of a sitemap that was not read whole are only missing from
    /// this run. An event without the field (an older worker) says nothing.
    #[test]
    fn an_incomplete_sitemap_keeps_the_pages_not_found() {
        let event = |json: &str| serde_json::from_str::<CrawlEvent>(json).unwrap();
        let mut a = after_pages(20);
        a.apply(&page_failed(
            "f1",
            "https://e.test/old",
            Some(404),
            "HTTP 404",
        ));
        a.apply(&event(
            r#"{"type":"sitemap_published","job_id":"j","count":0,"url_message_id":"m1"}"#,
        ));
        assert!(a.stale_pages().is_stale("https://e.test/unfound"));
        a.apply(&event(
            r#"{"type":"sitemap_published","job_id":"j","count":0,"url_message_id":"m2","incomplete":true}"#,
        ));
        // A complete one afterwards does not make up for it.
        a.apply(&sitemap_published("m3", 0));
        let restored: JobAccounting =
            serde_json::from_value(serde_json::to_value(&a).unwrap()).unwrap();
        for a in [a, restored] {
            assert!(!a.stale_pages().is_stale("https://e.test/unfound"));
            assert!(a.stale_pages().is_stale("https://e.test/old"));
        }
    }

    /// The lists survive a restart, stay bounded, and an incomplete one
    /// keeps the documents it cannot name.
    #[test]
    fn the_failed_pages_are_persisted_and_bounded() {
        let mut a = after_pages(20_000);
        a.apply(&page_failed(
            "f",
            "https://e.test/private",
            Some(403),
            "HTTP 403",
        ));
        let restored: JobAccounting =
            serde_json::from_value(serde_json::to_value(&a).unwrap()).unwrap();
        assert_eq!(restored.stale_pages(), a.stale_pages());
        assert!(!restored.stale_pages().is_stale("https://e.test/private"));
        assert!(!restored.stale_pages().keeps_unfound());

        for i in 0..1_500 {
            a.apply(&page_failed(
                &format!("f{i}"),
                &format!("https://e.test/private/{i}"),
                Some(403),
                "HTTP 403",
            ));
        }
        assert_eq!(a.unreached_urls.urls.len(), MAX_LISTED_URLS);
        assert!(a.stale_pages().is_nothing());

        let mut long = UrlList::default();
        for i in 0..200 {
            long.insert(&format!("https://e.test/{i}/{}", "x".repeat(1_000)));
        }
        assert!(long.overflowed && long.bytes <= MAX_LISTED_BYTES);
    }

    /// A snapshot written before the lists existed has failures it cannot
    /// name.
    #[test]
    fn a_snapshot_without_the_failed_pages_keeps_everything() {
        for old in [
            serde_json::json!({"pages_crawled_ok": 50, "pages_failed": 1,
                               "content_outcomes": 50, "documents_indexed": 50}),
            serde_json::json!({"pages_crawled_ok": 50, "content_outcomes": 50,
                               "documents_indexed": 49}),
            // Written before the refused pages were told apart.
            serde_json::json!({"pages_crawled_ok": 50, "pages_failed": 1,
                               "pages_unreached": 1, "content_outcomes": 50,
                               "documents_indexed": 50}),
        ] {
            let a: JobAccounting = serde_json::from_value(old).unwrap();
            assert!(a.stale_pages().is_nothing());
        }
    }

    /// A page's AI usage is added once, even when its event is redelivered.
    #[test]
    fn ai_usage_sums_per_page_and_dedupes_redeliveries() {
        let mut a = JobAccounting::default();
        a.apply(&indexed_with_ai("m1", 300));
        a.apply(&indexed_with_ai("m1", 300));
        a.apply(&indexed_with_ai("m2", 200));
        a.apply(&indexed("m3"));
        assert_eq!(a.pages_ai, 2);
        assert_eq!(
            a.ai_usage,
            scrapix_core::AiUsage {
                calls: 4,
                prompt_tokens: 200,
                completion_tokens: 40,
                cost_micro_usd: 500,
            }
        );
        // Persisted with the snapshot, and absent in old snapshots.
        let back: JobAccounting =
            serde_json::from_value(serde_json::to_value(&a).unwrap()).unwrap();
        assert_eq!(back.ai_usage, a.ai_usage);
        let old: JobAccounting = serde_json::from_str("{}").unwrap();
        assert!(old.ai_usage.is_empty());
    }

    fn failed(id: &str) -> CrawlEvent {
        CrawlEvent::PageFailed {
            job_id: "j".into(),
            account_id: None,
            url: "https://example.com".into(),
            error: "not found".into(),
            retry_count: 0,
            timestamp: 0,
            status: Some(404),
            url_message_id: id.into(),
        }
    }

    fn skipped(id: &str) -> CrawlEvent {
        CrawlEvent::PageSkipped {
            job_id: "j".into(),
            url: "https://example.com".into(),
            reason: "duplicate".into(),
            timestamp: 0,
            url_message_id: id.into(),
            links_published: 0,
            not_modified: false,
            sitemap_pending: false,
        }
    }

    fn retried(id: &str) -> CrawlEvent {
        CrawlEvent::PageRetried {
            job_id: "j".into(),
            url: "https://example.com".into(),
            url_message_id: id.into(),
            retry_count: 1,
            error: "timeout".into(),
            timestamp: 0,
        }
    }

    fn sitemap_published(id: &str, count: usize) -> CrawlEvent {
        CrawlEvent::SitemapPublished {
            job_id: "j".into(),
            count,
            url_message_id: id.into(),
            timestamp: 0,
            incomplete: false,
        }
    }

    #[test]
    fn single_page_site_balances_after_content_outcome() {
        let mut a = JobAccounting {
            seeds_published: 1,
            ..Default::default()
        };
        a.apply(&progress("f1", 1, 1, 0));
        a.apply(&crawled("m1", 0));
        assert!(!a.is_balanced(), "content worker has not reported yet");
        a.apply(&indexed("m1"));
        assert!(a.is_balanced());
    }

    #[test]
    fn discovered_links_in_flight_keep_job_open() {
        let mut a = JobAccounting {
            seeds_published: 1,
            ..Default::default()
        };
        a.apply(&progress("f1", 1, 1, 0));
        a.apply(&crawled("m1", 2));
        a.apply(&indexed("m1"));
        assert!(!a.is_balanced(), "2 links not yet received by the frontier");
        a.apply(&progress("f1", 3, 3, 0));
        a.apply(&failed("m2"));
        a.apply(&failed("m3"));
        assert!(a.is_balanced());
    }

    #[test]
    fn all_seeds_404_balances() {
        let mut a = JobAccounting {
            seeds_published: 2,
            ..Default::default()
        };
        a.apply(&progress("f1", 2, 2, 0));
        a.apply(&failed("m1"));
        a.apply(&failed("m2"));
        assert!(a.is_balanced());
    }

    #[test]
    fn duplicate_outcome_events_do_not_overcount() {
        let mut a = JobAccounting {
            seeds_published: 2,
            ..Default::default()
        };
        a.apply(&progress("f1", 2, 2, 0));
        a.apply(&failed("m1"));
        a.apply(&failed("m1")); // redelivered
        assert!(!a.is_balanced());
    }

    #[test]
    fn stale_progress_is_ignored() {
        let mut a = JobAccounting::default();
        a.apply(&progress_at("f1", 5, 5, 0, 10));
        a.apply(&progress_at("f1", 3, 3, 2, 20));
        assert_eq!(a.frontier.received, 5);
    }

    /// Extra test (not in the brief): a transient pop/requeue snapshot must
    /// not be reported as balanced just because crawl-side outcomes happen
    /// to match the "actual" dispatched count. Here the frontier reports
    /// `dispatched` inflated by `k` beyond what was truly dispatched (a
    /// pop that hasn't been undone by its requeue yet) with `queued == 0`,
    /// while only the true count of outcomes has arrived — `is_balanced`
    /// must be false because `crawl_outcomes < dispatched`.
    #[test]
    fn transient_pop_requeue_snapshot_is_not_balanced() {
        let mut a = JobAccounting {
            seeds_published: 2,
            ..Default::default()
        };
        // Frontier popped both seeds (dispatched=2) but one pop's requeue
        // hasn't landed yet, so this snapshot over-reports dispatched by
        // k=1 relative to what has truly been handed off, while queued
        // already reads 0.
        let k = 1;
        a.apply(&progress("f1", 2, 2 + k, 0));
        // Only the actual (non-transient) outcomes have arrived so far.
        a.apply(&failed("m1"));
        a.apply(&failed("m2"));
        assert!(
            !a.is_balanced(),
            "dispatched is inflated by the in-flight requeue; outcomes haven't caught up"
        );
    }

    /// R-17: two frontier instances (e.g. across a dispatch-lease handover)
    /// reporting the *same* job-global counters must not be double-counted.
    /// A then B with identical numbers, plus a later B, must land on exactly
    /// the same accounting as if only one instance had ever reported.
    #[test]
    fn frontier_counters_are_job_global_not_summed_per_instance() {
        let mut multi = JobAccounting {
            seeds_published: 2,
            ..Default::default()
        };
        multi.apply(&progress_at("instance-a", 2, 2, 0, 10));
        multi.apply(&progress_at("instance-b", 2, 2, 0, 20));
        multi.apply(&progress_at("instance-b", 2, 2, 0, 30));
        multi.apply(&failed("m1"));
        multi.apply(&failed("m2"));

        let mut single = JobAccounting {
            seeds_published: 2,
            ..Default::default()
        };
        single.apply(&progress_at("instance-a", 2, 2, 0, 10));
        single.apply(&failed("m1"));
        single.apply(&failed("m2"));

        // `instance_id` legitimately differs (it's whichever instance
        // published last); every counter that `is_balanced` actually reads
        // must match exactly, matching the single-instance result.
        assert_eq!(multi.frontier.received, single.frontier.received);
        assert_eq!(multi.frontier.dispatched, single.frontier.dispatched);
        assert_eq!(multi.frontier.queued, single.frontier.queued);
        assert_eq!(multi.is_balanced(), single.is_balanced());
        assert!(multi.is_balanced());
    }

    /// A snapshot with the same `received` but a lower `dispatched` (e.g.
    /// after a requeue undid a pop) must still be accepted when its
    /// timestamp is `>=` the stored one — `received` alone cannot order two
    /// equal-`received` snapshots.
    #[test]
    fn equal_received_lower_dispatched_snapshot_is_accepted_when_not_older() {
        let mut a = JobAccounting::default();
        a.apply(&progress_at("f1", 2, 2, 0, 10));
        a.apply(&progress_at("f1", 2, 1, 1, 20));
        assert_eq!(a.frontier.dispatched, 1);
        assert_eq!(a.frontier.queued, 1);
    }

    /// `PageRetried` is a crawl outcome for the message it retries (it's
    /// terminal for that dispatch attempt) and also re-publishes a frontier
    /// message, so it adds exactly one to `links_published`.
    #[test]
    fn page_retried_counts_as_outcome_and_adds_one_link() {
        let mut a = JobAccounting::default();
        a.apply(&retried("m1"));
        assert_eq!(a.crawl_outcomes, 1);
        assert_eq!(a.links_published, 1);
        // Deduped like every other crawl outcome.
        a.apply(&retried("m1"));
        assert_eq!(a.crawl_outcomes, 1);
        assert_eq!(a.links_published, 1);
    }

    /// `PageSkipped` is a terminal crawl outcome, deduped by id, that does
    /// not itself publish any links.
    #[test]
    fn page_skipped_counts_as_outcome_without_links() {
        let mut a = JobAccounting::default();
        a.apply(&skipped("m1"));
        assert_eq!(a.crawl_outcomes, 1);
        assert_eq!(a.links_published, 0);
        a.apply(&skipped("m1")); // redelivered
        assert_eq!(a.crawl_outcomes, 1);
        assert!(!a.has_pages());
    }

    /// A 304 `PageSkipped` carries the stored links it re-published and
    /// counts as a page reached, so an all-unchanged recrawl balances on
    /// those links and does not fail with "No page could be crawled".
    #[test]
    fn not_modified_skip_counts_links_and_pages() {
        let mut a = JobAccounting {
            seeds_published: 1,
            ..Default::default()
        };
        a.apply(&progress("f1", 1, 1, 0));
        a.apply(&CrawlEvent::PageSkipped {
            job_id: "j".into(),
            url: "https://example.com".into(),
            reason: "304 Not Modified".into(),
            timestamp: 0,
            url_message_id: "m1".into(),
            links_published: 2,
            not_modified: true,
            sitemap_pending: true,
        });
        assert_eq!(a.links_published, 2);
        assert_eq!(a.pages_not_modified, 1);
        assert!(a.has_pages());
        // The two re-published links have not reached the frontier yet.
        assert!(!a.is_balanced());
        a.apply(&progress("f1", 3, 3, 0));
        a.apply(&skipped("m2"));
        a.apply(&skipped("m3"));
        // Still waiting for the sitemap discovery the 304 page started.
        assert!(!a.is_balanced());
        a.apply(&sitemap_published("m1", 0));
        assert!(a.is_balanced());
    }

    /// `SitemapPublished` is deduped by its own `url_message_id`, separate
    /// from crawl/content outcome dedup.
    #[test]
    fn sitemap_published_is_deduped_by_its_own_id() {
        let mut a = JobAccounting::default();
        a.apply(&sitemap_published("m1", 3));
        assert_eq!(a.links_published, 3);
        assert!(a.settled_sitemaps.contains("m1"));
        a.apply(&sitemap_published("m1", 3)); // redelivered
        assert_eq!(a.links_published, 3);
        assert_eq!(a.settled_sitemaps.len(), 1);
    }

    /// A discovery that ran twice sent its entries twice: each run counts, or
    /// the surplus received would hide links still on their way.
    #[test]
    fn a_discovery_run_again_counts_its_entries_again() {
        let run = |timestamp| CrawlEvent::SitemapPublished {
            job_id: "j".into(),
            count: 100,
            url_message_id: "m1".into(),
            timestamp,
            incomplete: false,
        };
        let mut a = JobAccounting {
            seeds_published: 1,
            ..Default::default()
        };
        for event in [
            crawled_with("m1", 0, true),
            indexed("m1"),
            run(5),
            run(9),
            run(9),
            // 80 links the frontier has not received yet.
            crawled("m2", 80),
            indexed("m2"),
        ] {
            a.apply(&event);
        }
        for i in 0..100 {
            a.apply(&failed(&format!("s{i}")));
        }
        a.apply(&progress("f1", 201, 102, 0));
        assert!(!a.is_balanced());
        a.apply(&progress("f1", 281, 102, 0));
        assert!(a.is_balanced());

        // A snapshot that knows the id only: the run was counted.
        let mut old = JobAccounting::default();
        old.settled_sitemaps.insert("m1".into());
        old.apply(&run(5));
        assert_eq!(old.links_published, 0);
    }

    /// Events with an empty `url_message_id` (old workers, pre-upgrade) are
    /// never deduped: every delivery counts.
    #[test]
    fn empty_url_message_id_is_never_deduped() {
        let mut a = JobAccounting::default();
        a.apply(&failed(""));
        a.apply(&failed("")); // "redelivered" old-worker event: still counts
        assert_eq!(a.crawl_outcomes, 2);
    }

    /// R-18: a page whose fetch spawned a first-time sitemap discovery must
    /// keep the job open until the matching `SitemapPublished` lands, even
    /// with zero sitemap-seeded links (the discovery found nothing / was
    /// disabled / errored — the crawler always still publishes the event).
    #[test]
    fn sitemap_pending_page_waits_for_sitemap_published_with_zero_links() {
        let mut a = JobAccounting {
            seeds_published: 1,
            ..Default::default()
        };
        a.apply(&progress("f1", 1, 1, 0));
        a.apply(&crawled_with("m1", 0, true));
        a.apply(&indexed("m1"));
        assert!(
            !a.is_balanced(),
            "sitemap discovery for m1's domain hasn't settled yet"
        );
        a.apply(&sitemap_published("m1", 0));
        assert!(a.is_balanced());
    }

    /// R-18: when sitemap discovery does find links, the job stays open
    /// until the frontier has received them too, in addition to the
    /// `SitemapPublished` settling.
    #[test]
    fn sitemap_pending_page_waits_for_discovered_links_to_be_received() {
        let mut a = JobAccounting {
            seeds_published: 1,
            ..Default::default()
        };
        a.apply(&progress("f1", 1, 1, 0));
        a.apply(&crawled_with("m1", 0, true));
        a.apply(&indexed("m1"));
        a.apply(&sitemap_published("m1", 3));
        assert!(
            !a.is_balanced(),
            "3 sitemap-seeded links not yet received by the frontier"
        );
        a.apply(&progress("f1", 4, 4, 0));
        a.apply(&failed("s1"));
        a.apply(&failed("s2"));
        a.apply(&failed("s3"));
        assert!(a.is_balanced());
    }

    /// Fix round 2 (R-18 follow-up): a settlement for an id that isn't
    /// (yet, or ever) pending must never mask a *different* message's still-
    /// pending discovery. A count-based check (`settled >= expected`) would
    /// wrongly see this as balanced once both counts reach 1; the identity-
    /// based subset check must not.
    #[test]
    fn surplus_settlement_does_not_mask_a_different_pending_discovery() {
        let mut a = JobAccounting {
            seeds_published: 1,
            ..Default::default()
        };
        a.apply(&progress("f1", 1, 1, 0));
        // A settlement for an id that has no matching pending entry at all
        // (unrelated to this job's real pending discoveries) — a surplus
        // settlement.
        a.apply(&sitemap_published("a", 0));
        // "b" is genuinely pending and has not settled yet.
        a.apply(&crawled_with("b", 0, true));
        a.apply(&indexed("b"));
        assert!(
            !a.is_balanced(),
            "b's discovery is still pending; a's unrelated settlement must not count for it"
        );
        a.apply(&sitemap_published("b", 0));
        assert!(a.is_balanced());
    }
    /// Persistence (Task 14): `{}` (rows written before the column existed)
    /// deserializes to the default, and a JSON round trip keeps every
    /// persisted counter/set (the per-page seen-sets are skipped).
    #[test]
    fn persisted_snapshot_round_trips_and_empty_object_is_default() {
        let empty: JobAccounting = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, JobAccounting::default());

        let mut a = JobAccounting {
            seeds_published: 1,
            ..Default::default()
        };
        a.apply(&progress("f1", 1, 1, 0));
        a.apply(&crawled_with("m1", 0, true));
        a.apply(&indexed("m1"));
        let back: JobAccounting =
            serde_json::from_value(serde_json::to_value(&a).unwrap()).unwrap();
        assert_eq!(back.seeds_published, 1);
        assert_eq!(back.crawl_outcomes, 1);
        assert_eq!(back.content_outcomes, 1);
        assert!(back.pending_sitemaps.contains("m1"));
        assert_eq!(back.is_balanced(), a.is_balanced());
    }
    /// R-19: the caller-maintained event high-water mark is persisted and
    /// orders positions within one partition only.
    #[test]
    fn event_hwm_round_trips_and_orders_within_its_partition() {
        let mut a = JobAccounting::default();
        let p = |partition, offset| EventPosition { partition, offset };
        assert!(!a.already_applied(p(0, 0)));
        a.event_hwm = Some(p(2, 10));
        assert!(a.already_applied(p(2, 10)));
        assert!(a.already_applied(p(2, 3)));
        assert!(!a.already_applied(p(2, 11)));
        assert!(
            !a.already_applied(p(1, 3)),
            "other partition: not comparable"
        );
        let back: JobAccounting =
            serde_json::from_value(serde_json::to_value(&a).unwrap()).unwrap();
        assert_eq!(back.event_hwm, Some(p(2, 10)));
        let json = serde_json::to_value(JobAccounting::default()).unwrap();
        assert!(json.get("event_hwm").is_none());
    }
}
