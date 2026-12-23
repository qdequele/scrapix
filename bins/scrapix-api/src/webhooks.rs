//! Crawl webhook delivery (SCR-72).
//!
//! Maps `CrawlEvent`s emitted by the pipeline to the `WebhookEvent`s a job's
//! `CrawlConfig.webhooks` can subscribe to, and delivers each matching,
//! enabled subscription as a signed HTTP POST off the event-processing
//! path: `enqueue` never awaits or touches the network, it only pushes onto
//! bounded in-memory queues that a background task drains, spawning a
//! bounded number of concurrent attempts (see "Fairness" below).
//!
//! ## Event mapping
//!
//! | `CrawlEvent`                        | `WebhookEvent`   |
//! |--------------------------------------|------------------|
//! | `JobStarted`                         | `CrawlStarted`   |
//! | `JobCompleted`                       | `CrawlCompleted` |
//! | `JobFailed`                          | `CrawlFailed`    |
//! | `PageCrawled`                        | `PageCrawled`    |
//! | `DocumentIndexed`                    | `PageIndexed`    |
//! | `PageFailed` / `DocumentFailed`       | `PageError`      |
//! | `FrontierProgress`                   | `ProgressUpdate` (throttled, see below) |
//! | everything else                      | *(not delivered)* |
//!
//! `PageRetried`, `DocumentSkipped`, `AiUsage`, `JobWarning`,
//! `UrlsDiscovered`, `RateLimited`, `PageSkipped` and `SitemapPublished`
//! have no webhook equivalent and are silently dropped by `enqueue`.
//!
//! `WebhookEvent::BatchSent` has no corresponding `CrawlEvent` in this
//! engine (there is no "batch flushed to the store" event today). A hook
//! may subscribe to it — the config schema accepts it — but `enqueue` never
//! maps any event to it, so it will simply never fire.
//!
//! `ProgressUpdate` deliveries are throttled to at most one per job every
//! [`PROGRESS_THROTTLE`], regardless of how many `FrontierProgress` events
//! arrive in that window or how many hooks are subscribed. The throttle
//! bookkeeping (`progress_last_sent`) is only written when at least one
//! enabled hook is actually subscribed to `ProgressUpdate` (no point
//! growing a map entry per job that has no such hook), and is dropped for a
//! job the moment it reaches a terminal `CrawlCompleted`/`CrawlFailed`, so
//! the map never accumulates entries for finished jobs.
//!
//! Job cancellation (`DELETE /job/:id`) does not go through the pipeline;
//! `lib.rs`'s `cancel()` instead calls `enqueue` directly with a
//! `CrawlEvent::JobFailed { error: "cancelled", .. }`, which maps to
//! `CrawlFailed` like any other job failure. This was chosen over adding a
//! `crawl.cancelled` `WebhookEvent` variant to avoid a config schema change
//! for a case indistinguishable, from a webhook subscriber's point of view,
//! from any other terminal failure (the `data.error` field says why).
//!
//! ## Delivery
//!
//! Body: `{"event": "<snake_case>", "job_id", "timestamp", "data": <the
//! CrawlEvent as JSON>}`, plus headers `X-Scrapix-Event` (the same
//! snake_case event name) and `X-Scrapix-Delivery` (a fresh UUID per
//! *delivery*, not per attempt — retries of the same delivery reuse one
//! delivery id so a receiver can dedupe retried attempts).
//!
//! Auth (`WebhookConfig.auth`):
//! - `Bearer { token }` sends `Authorization: Bearer <token>`.
//! - `Headers { headers }` sends each header as-is. Header names/values are
//!   validated at job creation (`validate_webhook_config`): must be
//!   syntactically valid HTTP header names/values, and must not try to
//!   override `Content-Type`, `Host`, or any `X-Scrapix-*` header this
//!   module itself sets.
//! - `Hmac { secret, algorithm, header }` sends `header: sha256=<hex hmac-sha256
//!   of the raw JSON body>`. Only `algorithm == "sha256"` is supported;
//!   anything else is rejected at job creation (`validate_crawl_config`), so
//!   by the time a delivery reaches this module it is always sha256.
//!
//! A disabled hook (`enabled: false`) is skipped entirely, as is a hook not
//! subscribed to the mapped event.
//!
//! `timeout_ms` is clamped to `[MIN_TIMEOUT_MS, MAX_TIMEOUT_MS]` (1s..30s)
//! both at job-creation validation (`validate_crawl_config` mutates the
//! config in place) and again at delivery time (belt-and-braces, in case a
//! `JobState.webhooks` entry ever bypasses that path — e.g. a future config
//! source that skips `validate_crawl_config`).
//!
//! Each delivery gets up to 3 attempts (the first, plus 2 retries),
//! separated by the backoff in [`DEFAULT_BACKOFF`] (1s, then 5s). A network
//! error or 5xx response triggers a retry; a 4xx response is terminal
//! (no retry: the receiver is telling us the request itself is wrong).
//! Attempts beyond the 3rd are not made even if a 5xx keeps recurring.
//!
//! ## Fairness
//!
//! At most `max_concurrent_deliveries` attempts run at once, for all
//! projects together, and one project gets at most a [`PROJECT_SHARE`]th of
//! them: an endpoint that never answers holds the slots of its own project
//! only. A job without a project (standalone) counts as a project of its own.
//! One slot in [`RESERVE_SHARE`] goes only to projects with nothing in flight:
//! several stalled projects together still leave the others a way through.
//!
//! Free slots go to the projects in turn, and within a project to its hooks
//! in turn (a hook being one URL of one job). The deliveries of one hook start
//! in the order of their events; as up to a project's share of them run at
//! once, they can still arrive out of order.
//!
//! A slot is held for one attempt. A delivery to retry goes back to its queue
//! for the time of the backoff, and then goes before the later events of its
//! hook.
//!
//! ## Drop-oldest when full
//!
//! At most [`QUEUE_CAPACITY`] deliveries wait, retries included. Past that,
//! one is dropped (see [`Loss`]): a `progress_update` or a `page_*` first,
//! then a `crawl_started`, and a `crawl_completed` or `crawl_failed` only if
//! nothing else waits. It is the oldest one of the project with the most
//! deliveries waiting, so a noisy project loses its own.
//!
//! A warning is logged at most once a minute while the queue stays full.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit, Mac};
use parking_lot::Mutex;
use serde::Serialize;
use sha2::Sha256;
use tokio::sync::Notify;
use tracing::warn;

use scrapix_core::{WebhookAuth, WebhookConfig, WebhookEvent};
use scrapix_queue::CrawlEvent;

/// Deliveries that may wait at once. Past this, one is dropped (see the
/// module docs' "Drop-oldest" section).
const QUEUE_CAPACITY: usize = 10_000;

/// Minimum spacing between two delivered `ProgressUpdate` events for the
/// same job.
const PROGRESS_THROTTLE: Duration = Duration::from_secs(5);

/// Backoff waited before the 2nd and 3rd delivery attempts, respectively.
///
/// The spec lists three backoff values (1s, 5s, 25s) but also says "try
/// each delivery 3 times" (3 attempts total, confirmed by this module's own
/// `retries_on_503_then_gives_up_after_3` test) — 3 attempts have only 2
/// gaps between them, so the third (25s) value has nowhere to go. This
/// implementation uses the first two (1s, 5s) and treats "3 times" as
/// authoritative; if a 3rd retry (4 attempts, using all of 1s/5s/25s) was
/// actually intended, only `DEFAULT_BACKOFF` and the attempt-count constant
/// need to change.
const DEFAULT_BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(5)];

/// Total delivery attempts per queued webhook (see [`DEFAULT_BACKOFF`]).
const MAX_ATTEMPTS: u32 = 3;

/// Default number of deliveries allowed to be in flight (across all jobs
/// and hooks) at once. Configurable per `WebhookDispatcher::new`.
pub const DEFAULT_MAX_CONCURRENT_DELIVERIES: usize = 64;

/// One project uses at most one slot in this many (and at least one).
const PROJECT_SHARE: usize = 4;

/// One slot in this many is only for projects with no delivery in flight, so
/// that several busy projects together (of one team, say) cannot take all.
const RESERVE_SHARE: usize = 8;

/// Webhooks one job may have: each of its events is one delivery per hook.
pub(crate) const MAX_WEBHOOKS_PER_JOB: usize = 50;

/// Longest URL a webhook may have.
const MAX_URL_BYTES: usize = 8 * 1024;

/// Minimum allowed `timeout_ms` (clamped at validation and at delivery).
pub(crate) const MIN_TIMEOUT_MS: u64 = 1_000;
/// Maximum allowed `timeout_ms` (clamped at validation and at delivery).
pub(crate) const MAX_TIMEOUT_MS: u64 = 30_000;

/// Clamp a hook's configured `timeout_ms` into `[MIN_TIMEOUT_MS,
/// MAX_TIMEOUT_MS]` (1s..30s): long enough to be useless as a DoS vector
/// against the shared delivery pool, short enough that a legitimate
/// receiver still has room to respond.
pub(crate) fn clamp_timeout_ms(timeout_ms: u64) -> u64 {
    timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
}

/// Delivers `CrawlEvent`s to a job's subscribed webhooks. Cheap to clone
/// (an `Arc` around the shared queue/client); `enqueue` is non-blocking.
#[derive(Clone)]
pub struct WebhookDispatcher {
    inner: Arc<Inner>,
}

struct Inner {
    client: reqwest::Client,
    backoffs: [Duration; 2],
    queues: Mutex<Queues>,
    /// Something to deliver, or a slot to deliver it with.
    notify: Notify,
    queue_full_warned_at: Mutex<Option<Instant>>,
    progress_last_sent: Mutex<HashMap<String, Instant>>,
}

/// Who a delivery takes its turn for.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Tenant {
    Project(Arc<str>),
    /// A job without a project (standalone).
    Job(Arc<str>),
}

/// One hook of one job: `(job id, URL)`.
type Lane = Arc<(String, String)>;

struct Delivery {
    tenant: Tenant,
    /// Shared by the deliveries of the job: many may wait for one hook.
    hook: Arc<WebhookConfig>,
    job_id: String,
    /// Shared by the hooks it goes to: a job's start lists all its URLs.
    event: Arc<CrawlEvent>,
    /// `event`'s webhook event, computed by `enqueue`.
    mapped: WebhookEvent,
    /// Enqueue order.
    seq: u64,
    /// Attempts made.
    attempts: u32,
    /// Timestamp and delivery id, the same for every attempt.
    request: Option<(i64, String)>,
}

impl Delivery {
    fn lane(&self) -> Lane {
        Arc::new((self.job_id.clone(), self.hook.url.clone()))
    }
}

/// What losing a delivery costs, cheapest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Loss {
    /// High-frequency, each superseded by the next one or by
    /// `crawl_completed`'s final counts.
    Progress,
    Started,
    /// How the job ended: nothing tells it again.
    End,
}

impl Loss {
    const ALL: [Self; 3] = [Self::Progress, Self::Started, Self::End];

    fn of(event: &WebhookEvent) -> Self {
        match event {
            WebhookEvent::ProgressUpdate
            | WebhookEvent::PageCrawled
            | WebhookEvent::PageIndexed
            | WebhookEvent::PageError => Self::Progress,
            WebhookEvent::CrawlStarted | WebhookEvent::BatchSent => Self::Started,
            WebhookEvent::CrawlCompleted | WebhookEvent::CrawlFailed => Self::End,
        }
    }
}

/// Deliveries waiting for a slot or for their retry, and the slots in use.
/// Every operation costs the logarithm of what waits, never a scan of it:
/// events are queued by the one consumer that serves all projects.
struct Queues {
    capacity: usize,
    slots: usize,
    slots_per_tenant: usize,
    /// Slots that a tenant with a delivery in flight may use.
    shared_slots: usize,
    tenants: HashMap<Tenant, TenantQueues>,
    /// Tenants with a non-empty lane by turn, the next one to serve first.
    turn: BTreeMap<u64, Tenant>,
    next_turn: u64,
    /// By [`Loss`], the tenants with such a delivery waiting, each with the
    /// number of all its waiting deliveries: the busiest one last.
    busiest: [BTreeSet<(usize, Tenant)>; 3],
    /// Failed deliveries by the time of their next attempt (and `seq`).
    retries: BTreeMap<(Instant, u64), Delivery>,
    /// Deliveries in lanes and `retries`.
    waiting: usize,
    in_flight: usize,
    next_seq: u64,
}

#[derive(Default)]
struct TenantQueues {
    /// Its key in `Queues::turn`, while it has a lane.
    turn_at: u64,
    /// Never empty ones.
    lanes: HashMap<Lane, LaneQueue>,
    turn: BTreeMap<u64, Lane>,
    /// Its waiting deliveries (retries included) by [`Loss`], then `seq`.
    waiting: [BTreeMap<u64, Place>; 3],
    in_flight: usize,
}

struct LaneQueue {
    /// Its key in `TenantQueues::turn`.
    turn_at: u64,
    /// In `seq` order.
    deliveries: VecDeque<Delivery>,
}

/// Where a delivery waits.
enum Place {
    Lane(Lane),
    Retry(Instant),
}

impl TenantQueues {
    fn total(&self) -> usize {
        self.waiting.iter().map(BTreeMap::len).sum()
    }
}

impl Queues {
    fn new(slots: usize, capacity: usize) -> Self {
        Self {
            capacity,
            slots,
            slots_per_tenant: (slots / PROJECT_SHARE).max(1),
            shared_slots: slots - slots / RESERVE_SHARE,
            tenants: HashMap::new(),
            turn: BTreeMap::new(),
            next_turn: 0,
            busiest: Default::default(),
            retries: BTreeMap::new(),
            waiting: 0,
            in_flight: 0,
            next_seq: 0,
        }
    }

    /// Queue a new delivery. Returns whether one had to be dropped.
    fn push(&mut self, mut delivery: Delivery) -> bool {
        delivery.seq = self.next_seq;
        self.next_seq += 1;
        self.queue(delivery);
        self.shed()
    }

    /// Have a failed delivery wait for its next attempt.
    fn retry(&mut self, delivery: Delivery, at: Instant) -> bool {
        self.count_waiting(&delivery, Place::Retry(at));
        self.retries.insert((at, delivery.seq), delivery);
        self.shed()
    }

    /// Note where a delivery waits, and count it if it did not wait yet.
    fn count_waiting(&mut self, delivery: &Delivery, place: Place) {
        let tenant = self.tenants.entry(delivery.tenant.clone()).or_default();
        let before = tenant.total();
        let waiting = &mut tenant.waiting[Loss::of(&delivery.mapped) as usize];
        if waiting.insert(delivery.seq, place).is_none() {
            self.waiting += 1;
            self.rank(&delivery.tenant, before);
        }
    }

    fn uncount_waiting(&mut self, delivery: &Delivery) {
        let Some(tenant) = self.tenants.get_mut(&delivery.tenant) else {
            return;
        };
        let before = tenant.total();
        let waiting = &mut tenant.waiting[Loss::of(&delivery.mapped) as usize];
        if waiting.remove(&delivery.seq).is_some() {
            self.waiting = self.waiting.saturating_sub(1);
            self.rank(&delivery.tenant, before);
        }
    }

    /// Update `busiest` for a tenant that had `before` deliveries waiting.
    fn rank(&mut self, key: &Tenant, before: usize) {
        let Some(tenant) = self.tenants.get(key) else {
            return;
        };
        let total = tenant.total();
        let mut entry = (before, key.clone());
        for (ranking, waiting) in self.busiest.iter_mut().zip(&tenant.waiting) {
            entry.0 = before;
            ranking.remove(&entry);
            if !waiting.is_empty() {
                entry.0 = total;
                ranking.insert(entry.clone());
            }
        }
    }

    /// Put a delivery in its lane.
    fn queue(&mut self, delivery: Delivery) {
        let mut key = delivery.lane();
        // One copy of the key for all that wait in the lane.
        let tenant = self.tenants.get(&delivery.tenant);
        if let Some((lane, _)) = tenant.and_then(|t| t.lanes.get_key_value(&key)) {
            key = lane.clone();
        }
        self.count_waiting(&delivery, Place::Lane(key.clone()));
        let tenant = self.tenants.entry(delivery.tenant.clone()).or_default();
        if tenant.lanes.is_empty() {
            tenant.turn_at = self.next_turn;
            self.turn.insert(self.next_turn, delivery.tenant.clone());
        }
        let turn = &mut tenant.turn;
        let lane = tenant.lanes.entry(key).or_insert_with_key(|key| {
            turn.insert(self.next_turn, key.clone());
            LaneQueue {
                turn_at: self.next_turn,
                deliveries: VecDeque::new(),
            }
        });
        self.next_turn += 1;
        let at = lane.deliveries.partition_point(|d| d.seq < delivery.seq);
        lane.deliveries.insert(at, delivery);
    }

    /// The next delivery to attempt, which takes a slot (see `release`).
    fn take(&mut self, now: Instant) -> Option<Delivery> {
        while let Some(due) = self.retries.first_entry().filter(|r| r.key().0 <= now) {
            let delivery = due.remove();
            self.queue(delivery);
        }
        if self.in_flight >= self.slots {
            return None;
        }
        // Only tenants with a delivery in flight are passed over, so at most
        // as many as there are slots.
        for _ in 0..self.turn.len() {
            let (_, key) = self.turn.pop_first()?;
            let Some(tenant) = self.tenants.get_mut(&key) else {
                continue;
            };
            let reserved = tenant.in_flight > 0 && self.in_flight >= self.shared_slots;
            let mut taken = None;
            if !reserved && tenant.in_flight < self.slots_per_tenant {
                if let Some((_, lane)) = tenant.turn.pop_first() {
                    if let Some(queue) = tenant.lanes.get_mut(&lane) {
                        taken = queue.deliveries.pop_front();
                        if queue.deliveries.is_empty() {
                            tenant.lanes.remove(&lane);
                        } else {
                            queue.turn_at = self.next_turn;
                            tenant.turn.insert(self.next_turn, lane);
                        }
                    }
                }
            }
            if taken.is_some() {
                tenant.in_flight += 1;
                self.in_flight += 1;
            }
            if !tenant.lanes.is_empty() {
                tenant.turn_at = self.next_turn;
                self.turn.insert(self.next_turn, key);
            }
            self.next_turn += 1;
            if let Some(delivery) = taken {
                self.uncount_waiting(&delivery);
                return Some(delivery);
            }
        }
        None
    }

    /// Give back the slot of an attempt.
    fn release(&mut self, key: &Tenant) {
        self.in_flight = self.in_flight.saturating_sub(1);
        if let Some(tenant) = self.tenants.get_mut(key) {
            tenant.in_flight = tenant.in_flight.saturating_sub(1);
        }
        self.forget_idle(key);
    }

    fn forget_idle(&mut self, key: &Tenant) {
        if let Some(tenant) = self.tenants.get(key) {
            if tenant.in_flight == 0 && tenant.total() == 0 {
                self.tenants.remove(key);
            }
        }
    }

    /// Drop deliveries until the rest fits. Returns whether it dropped any.
    fn shed(&mut self) -> bool {
        let mut dropped = false;
        while self.waiting > self.capacity {
            let Some((key, loss)) = self.cheapest_loss() else {
                break;
            };
            if !self.drop_oldest(&key, loss) {
                break;
            }
            dropped = true;
        }
        dropped
    }

    /// The tenant to take a delivery from, and which kind.
    fn cheapest_loss(&self) -> Option<(Tenant, Loss)> {
        Loss::ALL.into_iter().find_map(|loss| {
            let (_, busiest) = self.busiest[loss as usize].last()?;
            Some((busiest.clone(), loss))
        })
    }

    fn drop_oldest(&mut self, key: &Tenant, loss: Loss) -> bool {
        let Some(tenant) = self.tenants.get(key) else {
            return false;
        };
        let dropped = match tenant.waiting[loss as usize].first_key_value() {
            Some((seq, Place::Retry(at))) => self.retries.remove(&(*at, *seq)),
            Some((seq, Place::Lane(lane))) => {
                let (seq, lane) = (*seq, lane.clone());
                self.remove_from_lane(key, &lane, seq)
            }
            None => None,
        };
        let Some(dropped) = dropped else {
            return false;
        };
        self.uncount_waiting(&dropped);
        self.forget_idle(key);
        true
    }

    fn remove_from_lane(&mut self, key: &Tenant, lane: &Lane, seq: u64) -> Option<Delivery> {
        let tenant = self.tenants.get_mut(key)?;
        let queue = tenant.lanes.get_mut(lane)?;
        let at = queue
            .deliveries
            .binary_search_by_key(&seq, |d| d.seq)
            .ok()?;
        let removed = queue.deliveries.remove(at);
        if queue.deliveries.is_empty() {
            tenant.turn.remove(&queue.turn_at);
            tenant.lanes.remove(lane);
            if tenant.lanes.is_empty() {
                self.turn.remove(&tenant.turn_at);
            }
        }
        removed
    }
}

impl WebhookDispatcher {
    /// Build a dispatcher backed by `client` (build it with
    /// `scrapix_crawler::safe_client_builder(None, allow_private)` so
    /// webhook targets go through the same SSRF protections as crawling),
    /// allowing up to `max_concurrent_deliveries` attempts at once (one
    /// project at most a [`PROJECT_SHARE`]th of them), and spawn its background drain loop.
    pub fn new(client: reqwest::Client, max_concurrent_deliveries: usize) -> Self {
        Self::build(
            client,
            DEFAULT_BACKOFF,
            max_concurrent_deliveries.max(1),
            QUEUE_CAPACITY,
        )
    }

    /// Same as [`Self::new`] but with a caller-supplied backoff sequence —
    /// used by tests so `retries_on_503_then_gives_up_after_3` doesn't
    /// actually wait 1s + 5s.
    #[cfg(test)]
    pub(crate) fn new_with_backoff(client: reqwest::Client, backoffs: [Duration; 2]) -> Self {
        Self::build(
            client,
            backoffs,
            DEFAULT_MAX_CONCURRENT_DELIVERIES,
            QUEUE_CAPACITY,
        )
    }

    /// Full test constructor: shortened backoff, a small queue `capacity`
    /// (so drop-oldest tests don't need to enqueue thousands of jobs to
    /// fill it) and an explicit concurrency cap (so head-of-line-blocking
    /// tests can prove one slow hook doesn't starve another).
    #[cfg(test)]
    pub(crate) fn new_for_test(
        client: reqwest::Client,
        backoffs: [Duration; 2],
        max_concurrent_deliveries: usize,
        capacity: usize,
    ) -> Self {
        Self::build(client, backoffs, max_concurrent_deliveries.max(1), capacity)
    }

    fn build(
        client: reqwest::Client,
        backoffs: [Duration; 2],
        max_concurrent_deliveries: usize,
        capacity: usize,
    ) -> Self {
        let inner = Arc::new(Inner {
            client,
            backoffs,
            queues: Mutex::new(Queues::new(max_concurrent_deliveries, capacity)),
            notify: Notify::new(),
            queue_full_warned_at: Mutex::new(None),
            progress_last_sent: Mutex::new(HashMap::new()),
        });
        tokio::spawn(run_worker(inner.clone()));
        Self { inner }
    }

    /// Enqueue a delivery for `event` to every hook in `hooks` that is
    /// enabled and subscribed to `event`'s mapped `WebhookEvent`. A no-op
    /// for events with no webhook mapping (see the module docs) or a
    /// `ProgressUpdate` arriving inside this job's throttle window.
    ///
    /// `project` is the job's (`None` in standalone); the deliveries of a
    /// project share its part of the slots.
    ///
    /// `job_id` is the job `event` belongs to. Every `CrawlEvent` variant
    /// already carries its own `job_id` field, but there's no cheap generic
    /// accessor across all 16 variants, so callers (which already have the
    /// job id in scope from `process_event`) pass it explicitly instead.
    pub fn enqueue(
        &self,
        hooks: &[Arc<WebhookConfig>],
        project: Option<&str>,
        job_id: &str,
        event: &CrawlEvent,
    ) {
        let Some(mapped) = map_event(event) else {
            return;
        };

        // Prune throttle bookkeeping the moment a job reaches a terminal
        // state, regardless of whether it has any webhooks at all — this
        // is the only place that ever removes an entry, so it must not be
        // gated on `hooks` being non-empty.
        if matches!(
            mapped,
            WebhookEvent::CrawlCompleted | WebhookEvent::CrawlFailed
        ) {
            self.inner.progress_last_sent.lock().remove(job_id);
        }

        if hooks.is_empty() {
            return;
        }
        let matching: Vec<&Arc<WebhookConfig>> = hooks
            .iter()
            .filter(|h| h.enabled && h.events.contains(&mapped))
            .collect();
        if matching.is_empty() {
            return;
        }

        if mapped == WebhookEvent::ProgressUpdate {
            let now = Instant::now();
            let mut last_sent = self.inner.progress_last_sent.lock();
            if let Some(prev) = last_sent.get(job_id) {
                if now.duration_since(*prev) < PROGRESS_THROTTLE {
                    return;
                }
            }
            last_sent.insert(job_id.to_string(), now);
        }

        let tenant = match project {
            Some(project) => Tenant::Project(project.into()),
            None => Tenant::Job(job_id.into()),
        };
        let event = Arc::new(event.clone());
        let mut dropped = false;
        {
            let mut queues = self.inner.queues.lock();
            for hook in matching {
                dropped |= queues.push(Delivery {
                    tenant: tenant.clone(),
                    hook: hook.clone(),
                    job_id: job_id.to_string(),
                    event: event.clone(),
                    mapped: mapped.clone(),
                    seq: 0,
                    attempts: 0,
                    request: None,
                });
            }
        }
        if dropped {
            self.inner.warn_full();
        }
        self.inner.notify.notify_one();
    }
}

impl Inner {
    fn warn_full(&self) {
        let now = Instant::now();
        let mut warned_at = self.queue_full_warned_at.lock();
        if warned_at.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(60)) {
            warn!(
                capacity = self.queues.lock().capacity,
                "webhook delivery queue is full; dropping queued deliveries of the busiest \
                 project (page and progress events first)"
            );
            *warned_at = Some(now);
        }
    }
}

/// The slot of one attempt, given back on drop (a panic included). A delivery
/// left in `retry` is queued for its next attempt first.
struct Slot {
    inner: Arc<Inner>,
    tenant: Tenant,
    retry: Option<(Delivery, Instant)>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut dropped = false;
        {
            let mut queues = self.inner.queues.lock();
            if let Some((delivery, at)) = self.retry.take() {
                dropped = queues.retry(delivery, at);
            }
            queues.release(&self.tenant);
        }
        if dropped {
            self.inner.warn_full();
        }
        self.inner.notify.notify_one();
    }
}

/// Background loop: hand each delivery that may start to a task of its own.
/// It only waits for something to deliver, a free slot, or the time of a
/// retry.
async fn run_worker(inner: Arc<Inner>) {
    loop {
        let next_retry = loop {
            // The lock is released before the spawn: a runtime that is
            // stopping drops the task at once, and its `Slot` takes the lock.
            let delivery = {
                let mut queues = inner.queues.lock();
                match queues.take(Instant::now()) {
                    Some(delivery) => delivery,
                    None => break queues.retries.first_key_value().map(|((at, _), _)| *at),
                }
            };
            let slot = Slot {
                inner: inner.clone(),
                tenant: delivery.tenant.clone(),
                retry: None,
            };
            tokio::spawn(attempt(slot, delivery));
        };
        match next_retry {
            Some(at) => tokio::select! {
                _ = inner.notify.notified() => {}
                _ = tokio::time::sleep_until(at.into()) => {}
            },
            None => inner.notify.notified().await,
        }
    }
}

/// Make one attempt, and plan the next one if it is worth it.
async fn attempt(mut slot: Slot, mut delivery: Delivery) {
    if !post(&slot.inner.client, &mut delivery).await {
        return;
    }
    let backoff = slot.inner.backoffs.get(delivery.attempts as usize);
    delivery.attempts += 1;
    match backoff.filter(|_| delivery.attempts < MAX_ATTEMPTS) {
        Some(backoff) => slot.retry = Some((delivery, Instant::now() + *backoff)),
        None => warn!(
            webhook = %scheme_and_host(&delivery.hook.url),
            job_id = %delivery.job_id,
            attempts = MAX_ATTEMPTS,
            "webhook delivery exhausted all retries; giving up"
        ),
    }
}

#[derive(Serialize)]
struct WebhookPayload<'a> {
    event: &'static str,
    job_id: &'a str,
    timestamp: i64,
    data: &'a CrawlEvent,
}

/// Send `job` once. Returns whether it failed in a way worth a retry.
async fn post(client: &reqwest::Client, job: &mut Delivery) -> bool {
    let wire_name = wire_name(&job.mapped);
    let (timestamp, delivery_id) = job.request.get_or_insert_with(|| {
        let id = uuid::Uuid::new_v4().to_string();
        (chrono::Utc::now().timestamp_millis(), id)
    });
    // Written again for each attempt, the same: a body can be large, and
    // many deliveries may wait for their retry.
    let payload = WebhookPayload {
        event: wire_name,
        job_id: &job.job_id,
        timestamp: *timestamp,
        data: &job.event,
    };
    let body = match serde_json::to_vec(&payload) {
        Ok(body) => body,
        Err(e) => {
            warn!(
                error = %e,
                webhook = %scheme_and_host(&job.hook.url),
                "failed to serialize webhook payload; dropping delivery"
            );
            return false;
        }
    };
    // Defense in depth: `validate_crawl_config` already clamps this at job
    // creation, but re-clamp here in case a `JobState.webhooks` entry ever
    // reaches delivery through a path that skipped that validation.
    let timeout_ms = clamp_timeout_ms(job.hook.timeout_ms);

    let mut req = client
        .post(&job.hook.url)
        .header("Content-Type", "application/json")
        .header("X-Scrapix-Event", wire_name)
        .header("X-Scrapix-Delivery", delivery_id.as_str())
        .timeout(Duration::from_millis(timeout_ms));
    req = apply_auth(req, job.hook.auth.as_ref(), &body);
    req = req.body(body);

    // Only the URL's scheme+host is logged, never the full URL: a
    // webhook URL can carry a capability token in its path or query
    // (e.g. `https://hooks.example.com/t/SECRET-TOKEN`), which must
    // never end up in logs.
    let webhook = scheme_and_host(&job.hook.url);
    let attempt = job.attempts + 1;

    match req.send().await {
        Ok(resp) if resp.status().is_success() => false,
        Ok(resp) if resp.status().is_client_error() => {
            warn!(
                webhook = %webhook,
                status = %resp.status(),
                job_id = %job.job_id,
                "webhook delivery rejected (4xx); not retrying"
            );
            false
        }
        Ok(resp) => {
            warn!(
                webhook = %webhook,
                status = %resp.status(),
                attempt,
                job_id = %job.job_id,
                "webhook delivery failed (server error)"
            );
            true
        }
        Err(e) => {
            warn!(
                webhook = %webhook,
                error = %e.without_url(),
                attempt,
                job_id = %job.job_id,
                "webhook delivery failed (network error)"
            );
            true
        }
    }
}

/// `scheme://host[:port]` of a webhook URL, safe to log. A webhook URL's
/// path or query can carry a capability token (many webhook providers put
/// the secret there instead of, or in addition to, an auth header), so the
/// full URL must never be logged.
fn scheme_and_host(url_str: &str) -> String {
    match url::Url::parse(url_str) {
        Ok(u) => match u.port() {
            Some(port) => format!("{}://{}:{port}", u.scheme(), u.host_str().unwrap_or("?")),
            None => format!("{}://{}", u.scheme(), u.host_str().unwrap_or("?")),
        },
        Err(_) => "<invalid-url>".to_string(),
    }
}

fn apply_auth(
    req: reqwest::RequestBuilder,
    auth: Option<&WebhookAuth>,
    body: &[u8],
) -> reqwest::RequestBuilder {
    match auth {
        None => req,
        Some(WebhookAuth::Bearer { token }) => req.bearer_auth(token),
        Some(WebhookAuth::Headers { headers }) => {
            let mut req = req;
            for (name, value) in headers {
                req = req.header(name, value);
            }
            req
        }
        Some(WebhookAuth::Hmac {
            secret,
            algorithm,
            header,
        }) => {
            if algorithm != "sha256" {
                // Validated away at job creation (`validate_crawl_config`);
                // if it somehow gets here, skip the signature rather than
                // panic or send a bogus one.
                warn!(algorithm = %algorithm, "unsupported HMAC algorithm; sending webhook unsigned");
                return req;
            }
            req.header(header.as_str(), sign_sha256(secret.as_bytes(), body))
        }
    }
}

/// `sha256=<hex hmac-sha256(body, secret)>` — webhook and lab-event signatures.
pub(crate) fn sign_sha256(secret: &[u8], body: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret)
        .expect("HMAC-SHA256 accepts any key length");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn map_event(event: &CrawlEvent) -> Option<WebhookEvent> {
    match event {
        CrawlEvent::JobStarted { .. } => Some(WebhookEvent::CrawlStarted),
        CrawlEvent::JobCompleted { .. } => Some(WebhookEvent::CrawlCompleted),
        CrawlEvent::JobFailed { .. } => Some(WebhookEvent::CrawlFailed),
        CrawlEvent::PageCrawled { .. } => Some(WebhookEvent::PageCrawled),
        CrawlEvent::DocumentIndexed { .. } => Some(WebhookEvent::PageIndexed),
        CrawlEvent::PageFailed { .. } | CrawlEvent::DocumentFailed { .. } => {
            Some(WebhookEvent::PageError)
        }
        CrawlEvent::FrontierProgress { .. } => Some(WebhookEvent::ProgressUpdate),
        _ => None,
    }
}

fn wire_name(event: &WebhookEvent) -> &'static str {
    match event {
        WebhookEvent::CrawlStarted => "crawl_started",
        WebhookEvent::CrawlCompleted => "crawl_completed",
        WebhookEvent::CrawlFailed => "crawl_failed",
        WebhookEvent::ProgressUpdate => "progress_update",
        WebhookEvent::PageCrawled => "page_crawled",
        WebhookEvent::PageIndexed => "page_indexed",
        WebhookEvent::PageError => "page_error",
        WebhookEvent::BatchSent => "batch_sent",
    }
}

/// Validate a webhook URL the same way proxy URLs are validated
/// (`lib.rs::validate_proxy_config`): must be `http`/`https`, and if the
/// host is a raw IP literal, it must be public. Hostnames are re-checked at
/// delivery time by `SafeResolver` (via `safe_client_builder`).
pub(crate) fn validate_webhook_url(url_str: &str) -> Result<(), String> {
    if url_str.len() > MAX_URL_BYTES {
        return Err(format!(
            "a webhook URL can have at most {MAX_URL_BYTES} bytes"
        ));
    }
    // Errors show scheme and host only: the path and query of a webhook URL
    // often carry a token.
    let parsed = url::Url::parse(url_str).map_err(|e| format!("invalid webhook URL: {e}"))?;
    let shown = scrapix_core::redact::url_origin_for_display(&parsed);
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "unsupported webhook URL scheme '{other}' in '{shown}' (use http or https)"
            ))
        }
    }
    let ip = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => Some(std::net::IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(std::net::IpAddr::V6(ip)),
        Some(url::Host::Domain(_)) => None,
        None => return Err(format!("webhook URL '{shown}' has no host")),
    };
    if let Some(ip) = ip {
        if !scrapix_crawler::is_public_ip(ip) {
            return Err(format!(
                "webhook URL '{shown}' points to a non-public address"
            ));
        }
    }
    Ok(())
}

/// Header names (case-insensitive) and prefixes this module itself sets on
/// every delivery, or that would otherwise change the request in ways a
/// webhook author shouldn't be able to (the body's content type, or the
/// destination host). A custom `Headers` auth entry may not override any
/// of these.
fn is_reserved_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "content-type" || lower == "host" || lower.starts_with("x-scrapix-")
}

/// Validate one custom auth header's name and value are syntactically
/// legal HTTP (so an invalid one fails job creation with a clear error,
/// instead of silently failing — and burning 3 retries — at delivery
/// time), and that it isn't one of [`is_reserved_header`]'s reserved names.
fn validate_custom_header(name: &str, value: &str) -> Result<(), String> {
    reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|e| format!("invalid webhook header name '{name}': {e}"))?;
    reqwest::header::HeaderValue::from_str(value)
        .map_err(|e| format!("invalid webhook header value for '{name}': {e}"))?;
    if is_reserved_header(name) {
        return Err(format!(
            "webhook header '{name}' is reserved (set by the delivery itself) and cannot be overridden"
        ));
    }
    Ok(())
}

/// Validate a single webhook config at job-creation time: the URL (see
/// [`validate_webhook_url`]), that HMAC auth only ever requests the one
/// algorithm this module implements, and that `Headers` auth doesn't try
/// to smuggle in an invalid or reserved header. Does **not** validate
/// `timeout_ms` — that's clamped, not rejected (see [`clamp_timeout_ms`]),
/// by the caller (`lib.rs::validate_crawl_config`) before this runs.
pub(crate) fn validate_webhook_config(hook: &WebhookConfig) -> Result<(), String> {
    validate_webhook_url(&hook.url)?;
    match &hook.auth {
        Some(WebhookAuth::Hmac { algorithm, .. }) if algorithm != "sha256" => {
            return Err(format!(
                "unsupported HMAC algorithm '{algorithm}' for webhook '{}' (only sha256 is supported)",
                hook.url
            ));
        }
        Some(WebhookAuth::Headers { headers }) => {
            for (name, value) in headers {
                validate_custom_header(name, value)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Redact webhook auth secrets in a JSON-serialized `CrawlConfig` before it
/// is persisted or ever handed back over the API — the same treatment
/// `meilisearch.api_key` already gets. `config_json` is mutated in place;
/// no-op if there's no `webhooks` array or it isn't shaped as expected.
pub(crate) fn redact_webhooks_json(config_json: &mut serde_json::Value) {
    let Some(hooks) = config_json
        .get_mut("webhooks")
        .and_then(|w| w.as_array_mut())
    else {
        return;
    };
    for hook in hooks.iter_mut() {
        let Some(auth) = hook.get_mut("auth").and_then(|a| a.as_object_mut()) else {
            continue;
        };
        if let Some(bearer) = auth.get_mut("bearer").and_then(|b| b.as_object_mut()) {
            bearer.insert(
                "token".to_string(),
                serde_json::Value::String("***".to_string()),
            );
        }
        if let Some(hmac) = auth.get_mut("hmac").and_then(|b| b.as_object_mut()) {
            hmac.insert(
                "secret".to_string(),
                serde_json::Value::String("***".to_string()),
            );
        }
        if let Some(headers_variant) = auth.get_mut("headers").and_then(|b| b.as_object_mut()) {
            if let Some(headers) = headers_variant
                .get_mut("headers")
                .and_then(|h| h.as_object_mut())
            {
                for (_, value) in headers.iter_mut() {
                    *value = serde_json::Value::String("***".to_string());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrapix_core::WebhookConfig;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn client() -> reqwest::Client {
        scrapix_crawler::safe_client_builder(None, true)
            .build()
            .unwrap()
    }

    fn dispatcher() -> WebhookDispatcher {
        WebhookDispatcher::new_with_backoff(
            client(),
            [Duration::from_millis(20), Duration::from_millis(20)],
        )
    }

    fn hook(url: &str, events: Vec<WebhookEvent>) -> WebhookConfig {
        WebhookConfig {
            url: url.to_string(),
            events,
            auth: None,
            enabled: true,
            timeout_ms: 5_000,
            name: None,
        }
    }

    /// Poll `count()` until it reaches `expected`, bounded (2s total)
    /// instead of a fixed sleep — used everywhere a test used to
    /// `sleep(Duration::from_millis(N))` and hope N was enough.
    async fn wait_for_count(count: impl Fn() -> usize, expected: usize) {
        for _ in 0..200 {
            if count() >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "timed out waiting for {expected} deliveries, got {}",
            count()
        );
    }

    async fn received_count(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    async fn wait_until_received(server: &MockServer, expected: usize) {
        for _ in 0..200 {
            if received_count(server).await >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "timed out waiting for {expected} requests, got {}",
            received_count(server).await
        );
    }

    fn completed_event(job_id: &str) -> CrawlEvent {
        CrawlEvent::JobCompleted {
            job_id: job_id.to_string(),
            account_id: None,
            pages_crawled: 3,
            documents_indexed: 3,
            errors: 0,
            bytes_downloaded: 100,
            duration_secs: 1,
            timestamp: chrono::Utc::now().timestamp_millis(),
        }
    }

    #[tokio::test]
    async fn delivers_completed_event_with_auth_header() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .and(header("Authorization", "Bearer secret-token"))
            .and(header("X-Scrapix-Event", "crawl_completed"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let dispatcher = dispatcher();
        let mut h = hook(
            &format!("{}/hook", server.uri()),
            vec![WebhookEvent::CrawlCompleted],
        );
        h.auth = Some(WebhookAuth::Bearer {
            token: "secret-token".to_string(),
        });

        dispatcher.enqueue(&[h.into()], None, "job-1", &completed_event("job-1"));

        wait_until_received(&server, 1).await;
    }

    #[tokio::test]
    async fn hmac_signature_matches_body() {
        let server = MockServer::start().await;
        let secret = "shh";

        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(move |req: &Request| {
                let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()).unwrap();
                mac.update(&req.body);
                let expected = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
                let got = req
                    .headers
                    .get("X-Scrapix-Signature")
                    .map(|v| v.to_str().unwrap().to_string());
                assert_eq!(got, Some(expected), "HMAC signature must match the body");
                ResponseTemplate::new(200)
            })
            .expect(1)
            .mount(&server)
            .await;

        let dispatcher = dispatcher();
        let mut h = hook(
            &format!("{}/hook", server.uri()),
            vec![WebhookEvent::CrawlCompleted],
        );
        h.auth = Some(WebhookAuth::Hmac {
            secret: secret.to_string(),
            algorithm: "sha256".to_string(),
            header: "X-Scrapix-Signature".to_string(),
        });

        dispatcher.enqueue(&[h.into()], None, "job-1", &completed_event("job-1"));
        wait_until_received(&server, 1).await;
    }

    #[tokio::test]
    async fn retries_on_503_then_gives_up_after_3() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(503))
            .expect(3)
            .mount(&server)
            .await;

        let dispatcher = dispatcher();
        let h = hook(
            &format!("{}/hook", server.uri()),
            vec![WebhookEvent::CrawlCompleted],
        );
        dispatcher.enqueue(&[h.into()], None, "job-1", &completed_event("job-1"));

        wait_until_received(&server, 3).await;
    }

    #[tokio::test]
    async fn does_not_retry_4xx() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;

        let dispatcher = dispatcher();
        let h = hook(
            &format!("{}/hook", server.uri()),
            vec![WebhookEvent::CrawlCompleted],
        );
        dispatcher.enqueue(&[h.into()], None, "job-1", &completed_event("job-1"));

        wait_until_received(&server, 1).await;
        // Give a would-be (wrong) retry a chance to show up before asserting
        // there isn't one.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(received_count(&server).await, 1, "4xx must not be retried");
    }

    #[tokio::test]
    async fn skips_disabled_and_unsubscribed_hooks() {
        let server = MockServer::start().await;
        // No mocks mounted at all: any request is a hard failure (wiremock
        // returns 404 for unmatched requests, but we assert zero calls via
        // the request log instead of relying on that).
        let dispatcher = dispatcher();

        let mut disabled = hook(
            &format!("{}/hook", server.uri()),
            vec![WebhookEvent::CrawlCompleted],
        );
        disabled.enabled = false;
        let unsubscribed = hook(
            &format!("{}/hook", server.uri()),
            vec![WebhookEvent::PageCrawled], // not CrawlCompleted
        );

        dispatcher.enqueue(
            &[disabled.into(), unsubscribed.into()],
            None,
            "job-1",
            &completed_event("job-1"),
        );

        // There's nothing to wait for a positive signal on (nothing should
        // ever arrive), so give the (nonexistent) delivery a window to show
        // up before asserting it didn't.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "disabled/unsubscribed hooks must not receive any request"
        );
    }

    #[tokio::test]
    async fn progress_updates_are_throttled() {
        let server = MockServer::start().await;
        let count = Arc::new(AtomicUsize::new(0));
        let count_clone = count.clone();
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(move |_: &Request| {
                count_clone.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200)
            })
            .mount(&server)
            .await;

        let dispatcher = dispatcher();
        let h = hook(
            &format!("{}/hook", server.uri()),
            vec![WebhookEvent::ProgressUpdate],
        );

        let progress = |job_id: &str| CrawlEvent::FrontierProgress {
            job_id: job_id.to_string(),
            instance_id: "i1".to_string(),
            received: 1,
            admitted: 1,
            dispatched: 1,
            rejected: 0,
            dropped: 0,
            queued: 0,
            timestamp: chrono::Utc::now().timestamp_millis(),
        };

        // Five rapid FrontierProgress events for the same job within the
        // 5s throttle window: only the first is delivered.
        for _ in 0..5 {
            dispatcher.enqueue(&[h.clone().into()], None, "job-1", &progress("job-1"));
        }

        wait_for_count(|| count.load(Ordering::SeqCst), 1).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "only the first ProgressUpdate in the throttle window should be delivered"
        );
    }

    /// SCR-72 fix round 1, item 1: a hook that never responds must not
    /// delay another job's delivery. Job A's hook sleeps far longer than
    /// this test's window; job B's hook is instant. With per-delivery
    /// spawned tasks (bounded by a semaphore well above 2), B must not wait
    /// behind A.
    #[tokio::test]
    async fn slow_hook_does_not_delay_another_jobs_delivery() {
        let slow_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&slow_server)
            .await;

        let fast_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&fast_server)
            .await;

        let dispatcher = WebhookDispatcher::new_for_test(
            client(),
            [Duration::from_millis(20), Duration::from_millis(20)],
            8,
            100,
        );

        let slow_hook = hook(
            &format!("{}/hook", slow_server.uri()),
            vec![WebhookEvent::CrawlCompleted],
        );
        let fast_hook = hook(
            &format!("{}/hook", fast_server.uri()),
            vec![WebhookEvent::CrawlCompleted],
        );

        dispatcher.enqueue(
            &[slow_hook.into()],
            None,
            "job-slow",
            &completed_event("job-slow"),
        );
        dispatcher.enqueue(
            &[fast_hook.into()],
            None,
            "job-fast",
            &completed_event("job-fast"),
        );

        // If delivery were still serial/inline, this would have to wait
        // out job-slow's 5s delay first. Bounded well under that proves
        // job-fast wasn't stuck behind it.
        tokio::time::timeout(Duration::from_secs(2), wait_until_received(&fast_server, 1))
            .await
            .expect("job-fast's delivery must not be blocked by job-slow's slow hook");
    }

    /// SCR-72 fix round 1, item 1: under a full queue, `progress_update`
    /// deliveries are dropped before `crawl_completed`/`crawl_failed` ones.
    #[tokio::test]
    async fn full_queue_keeps_terminal_events() {
        // A tiny capacity so the test doesn't need to enqueue thousands of
        // deliveries, and concurrency 0-ish (1, the minimum) so nothing
        // actually drains while we fill the queue up — the dispatcher's
        // client points at a server that never responds in time, keeping
        // whatever *does* get picked up occupied rather than freeing a
        // queue slot mid-test.
        let stalling_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
            .mount(&stalling_server)
            .await;

        let dispatcher = WebhookDispatcher::new_for_test(
            client(),
            [Duration::from_millis(20), Duration::from_millis(20)],
            1,
            4,
        );

        let progress_hook = hook(
            &format!("{}/hook", stalling_server.uri()),
            vec![WebhookEvent::ProgressUpdate],
        );
        let terminal_hook = hook(
            &format!("{}/hook", stalling_server.uri()),
            vec![WebhookEvent::CrawlCompleted, WebhookEvent::CrawlFailed],
        );

        let progress = |job_id: &str| CrawlEvent::FrontierProgress {
            job_id: job_id.to_string(),
            instance_id: "i1".to_string(),
            received: 1,
            admitted: 1,
            dispatched: 1,
            rejected: 0,
            dropped: 0,
            queued: 0,
            timestamp: chrono::Utc::now().timestamp_millis(),
        };

        // Fill the 4-slot queue: 1 terminal event for job-a, then enough
        // progress_update noise (from other jobs, so the throttle doesn't
        // suppress them) to overflow past capacity.
        dispatcher.enqueue(
            &[terminal_hook.into()],
            None,
            "job-a",
            &CrawlEvent::JobCompleted {
                job_id: "job-a".to_string(),
                account_id: None,
                pages_crawled: 1,
                documents_indexed: 1,
                errors: 0,
                bytes_downloaded: 1,
                duration_secs: 1,
                timestamp: chrono::Utc::now().timestamp_millis(),
            },
        );
        for i in 0..10 {
            dispatcher.enqueue(
                &[progress_hook.clone().into()],
                None,
                &format!("job-noise-{i}"),
                &progress(&format!("job-noise-{i}")),
            );
        }

        // The queue held at most 4 at once and is fed faster than the
        // single (stalled) worker can drain it, so by now it settled at
        // capacity with progress_update entries evicted first. Assert the
        // terminal job's delivery is still queued (or already picked up —
        // either way it was never evicted) by checking the stalling
        // server eventually receives job-a's request, not one of the
        // later, higher-numbered noise jobs that should have been dropped
        // to make room instead.
        //
        // A direct queue inspection isn't exposed publicly, so this is
        // asserted behaviorally: give the single worker enough pops to get
        // through the queue (it can only have room for a handful given
        // capacity 4), then check job-a's request did arrive.
        wait_until_received(&stalling_server, 1).await;
        let reqs = stalling_server.received_requests().await.unwrap();
        assert!(
            reqs.iter().any(|r| {
                r.headers
                    .get("X-Scrapix-Event")
                    .map(|v| v == "crawl_completed")
                    .unwrap_or(false)
            }),
            "job-a's crawl_completed must have survived the full queue"
        );
    }

    fn page_event(job_id: &str) -> CrawlEvent {
        CrawlEvent::PageFailed {
            job_id: job_id.to_string(),
            account_id: None,
            url: "https://a.test".to_string(),
            error: "x".to_string(),
            retry_count: 0,
            timestamp: 0,
            status: None,
            url_message_id: String::new(),
        }
    }

    async fn answering(response: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    const ALL: [WebhookEvent; 2] = [WebhookEvent::PageError, WebhookEvent::CrawlCompleted];

    /// An endpoint that never answers holds its own project's slots only,
    /// however many deliveries (and jobs) wait for it.
    #[tokio::test]
    async fn a_stalled_project_does_not_hold_up_another() {
        let stalled =
            answering(ResponseTemplate::new(200).set_delay(Duration::from_secs(30))).await;
        let fast = answering(ResponseTemplate::new(200)).await;
        for (slow, other) in [(Some("p1"), Some("p2")), (None, None)] {
            let dispatcher =
                WebhookDispatcher::new_for_test(client(), [Duration::from_millis(20); 2], 2, 100);
            let before = received_count(&fast).await;
            for _ in 0..10 {
                let hook = hook(&stalled.uri(), ALL.to_vec());
                dispatcher.enqueue(&[hook.into()], slow, "slow", &page_event("slow"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let hook = hook(&fast.uri(), ALL.to_vec());
            dispatcher.enqueue(&[hook.into()], other, "fast", &completed_event("fast"));
            wait_until_received(&fast, before + 1).await;
        }
    }

    /// The only slot is free while a delivery waits for its retry.
    #[tokio::test]
    async fn a_backoff_holds_no_slot() {
        let failing = answering(ResponseTemplate::new(503)).await;
        let fast = answering(ResponseTemplate::new(200)).await;
        let dispatcher =
            WebhookDispatcher::new_for_test(client(), [Duration::from_secs(60); 2], 1, 100);
        let bad = hook(&failing.uri(), ALL.to_vec());
        dispatcher.enqueue(&[bad.into()], Some("p1"), "bad", &completed_event("bad"));
        wait_until_received(&failing, 1).await;
        let good = hook(&fast.uri(), ALL.to_vec());
        dispatcher.enqueue(&[good.into()], Some("p2"), "good", &completed_event("good"));
        wait_until_received(&fast, 1).await;
    }

    /// Retries send the same delivery again: same id, same body.
    #[tokio::test]
    async fn retries_repeat_the_same_delivery() {
        let failing = answering(ResponseTemplate::new(503)).await;
        let dispatcher = dispatcher();
        let h = hook(&failing.uri(), ALL.to_vec());
        dispatcher.enqueue(&[h.into()], None, "j", &completed_event("j"));
        wait_until_received(&failing, 3).await;
        let requests = failing.received_requests().await.unwrap();
        for r in &requests {
            assert_eq!(r.body, requests[0].body);
            let id = |r: &Request| r.headers.get("X-Scrapix-Delivery").cloned();
            assert_eq!(id(r), id(&requests[0]));
        }
        // Everything is given back once it is over.
        for _ in 0..200 {
            if dispatcher.inner.queues.lock().tenants.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let queues = dispatcher.inner.queues.lock();
        assert!(queues.tenants.is_empty() && queues.turn.is_empty());
        assert_eq!((queues.waiting, queues.in_flight), (0, 0));
    }

    fn delivery(project: &str, job_id: &str, mapped: WebhookEvent) -> Delivery {
        Delivery {
            tenant: Tenant::Project(project.into()),
            hook: hook("https://a.test/hook", vec![]).into(),
            job_id: job_id.to_string(),
            event: page_event(job_id).into(),
            mapped,
            seq: 0,
            attempts: 0,
            request: None,
        }
    }

    fn take_all(queues: &mut Queues, at: Instant) -> Vec<(String, u64)> {
        std::iter::from_fn(|| {
            let d = queues.take(at)?;
            queues.release(&d.tenant);
            Some((d.job_id, d.seq))
        })
        .collect()
    }

    #[test]
    fn projects_then_jobs_take_turns_in_event_order() {
        let mut q = Queues::new(8, 100);
        for job in ["a1", "a1", "a1", "a2", "a2"] {
            q.push(delivery("a", job, WebhookEvent::PageError));
        }
        q.push(delivery("b", "b1", WebhookEvent::CrawlCompleted));
        let order = take_all(&mut q, Instant::now());
        let jobs: Vec<&str> = order.iter().map(|(j, _)| j.as_str()).collect();
        assert_eq!(jobs, ["a1", "b1", "a2", "a1", "a2", "a1"]);
        let of_a1: Vec<u64> = order.iter().filter(|o| o.0 == "a1").map(|o| o.1).collect();
        assert_eq!(of_a1, [0, 1, 2]);
        assert!(q.tenants.is_empty() && q.turn.is_empty());
    }

    #[test]
    fn a_project_never_uses_more_than_its_share_of_the_slots() {
        let mut q = Queues::new(8, 100);
        for _ in 0..10 {
            q.push(delivery("a", "a1", WebhookEvent::PageError));
        }
        let now = Instant::now();
        assert!(q.take(now).is_some() && q.take(now).is_some());
        assert!(q.take(now).is_none(), "2 of the 8 slots");
        q.release(&Tenant::Project("a".into()));
        assert!(q.take(now).is_some());
    }

    /// Busy projects together leave the reserved slots to the others.
    #[test]
    fn busy_projects_together_leave_a_slot_to_another() {
        let mut q = Queues::new(16, 1000);
        for project in ["a", "b", "c", "d", "e"] {
            for _ in 0..10 {
                q.push(delivery(project, project, WebhookEvent::PageError));
            }
        }
        let now = Instant::now();
        let held = std::iter::from_fn(|| q.take(now)).count();
        assert_eq!(held, 14, "2 of the 16 slots are reserved");
        q.push(delivery("z", "z", WebhookEvent::CrawlCompleted));
        assert_eq!(q.take(now).unwrap().job_id, "z");
    }

    /// A stopping runtime drops the attempts it is given at once, in the
    /// worker's own thread: that must not block the worker, which the runtime
    /// waits for.
    #[test]
    fn a_stopping_runtime_does_not_block_the_worker() {
        // Never run: its own worker stays idle.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        let dispatcher = {
            let _in_rt = rt.enter();
            WebhookDispatcher::new_for_test(client(), [Duration::from_millis(20); 2], 4, 100)
        };
        for _ in 0..10 {
            let hook = hook("http://127.0.0.1:9/hook", ALL.to_vec());
            dispatcher.enqueue(&[hook.into()], Some("p1"), "j", &page_event("j"));
        }
        drop(rt);
        let inner = dispatcher.inner.clone();
        let (done, stopped) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _in_rt = handle.enter();
            let waits = futures::FutureExt::now_or_never(run_worker(inner)).is_none();
            let _ = done.send(waits);
        });
        assert_eq!(stopped.recv_timeout(Duration::from_secs(10)), Ok(true));
        let queues = dispatcher.inner.queues.lock();
        assert_eq!((queues.waiting, queues.in_flight), (0, 0));
    }

    /// A due retry goes before the later events of its hook.
    #[test]
    fn a_retry_waits_its_backoff_then_goes_first() {
        let mut q = Queues::new(8, 100);
        for _ in 0..3 {
            q.push(delivery("a", "a1", WebhookEvent::PageError));
        }
        let now = Instant::now();
        let first = q.take(now).unwrap();
        let later = now + Duration::from_secs(1);
        q.retry(first, later);
        q.release(&Tenant::Project("a".into()));
        assert_eq!(q.take(now).unwrap().seq, 1);
        assert_eq!(
            take_all(&mut q, later),
            [("a1".into(), 0), ("a1".into(), 2)]
        );
    }

    /// Full: page events go first, from the busiest project, whether they
    /// wait in a lane or for a retry; then `crawl_started`; ends last.
    #[test]
    fn a_full_queue_drops_the_cheapest_of_the_busiest_project() {
        let mut q = Queues::new(8, 4);
        q.push(delivery("b", "b1", WebhookEvent::PageError));
        q.push(delivery("a", "a1", WebhookEvent::CrawlStarted));
        q.push(delivery("a", "a1", WebhookEvent::PageError));
        let retried = delivery("a", "a1", WebhookEvent::PageError);
        assert!(!q.retry(Delivery { seq: 90, ..retried }, Instant::now()));
        let waiting = |q: &Queues, p: &str| {
            q.tenants
                .get(&Tenant::Project(p.into()))
                .map_or([0; 3], |t| t.waiting.each_ref().map(BTreeMap::len))
        };
        assert!(q.push(delivery("a", "a1", WebhookEvent::CrawlCompleted)));
        assert!(q.push(delivery("a", "a1", WebhookEvent::CrawlCompleted)));
        assert_eq!(waiting(&q, "a"), [0, 1, 2]);
        assert!(q.retries.is_empty());
        assert_eq!(waiting(&q, "b"), [1, 0, 0], "not the busiest");
        q.push(delivery("a", "a1", WebhookEvent::CrawlCompleted));
        q.push(delivery("a", "a1", WebhookEvent::CrawlCompleted));
        assert_eq!(waiting(&q, "a"), [0, 0, 4]);
        // A page event never costs an end: it is the one dropped.
        assert!(q.push(delivery("c", "c1", WebhookEvent::PageError)));
        assert_eq!((waiting(&q, "a"), q.waiting), ([0, 0, 4], 4));
        assert_eq!(q.tenants.len(), 1);
        assert_eq!(take_all(&mut q, Instant::now()).len(), 4);
    }

    /// Everything waiting, read from where it waits: tenant, loss, seq.
    fn waiting_in(q: &Queues) -> Vec<(Tenant, Loss, u64)> {
        let lanes = q.tenants.values().flat_map(|t| t.lanes.values());
        lanes
            .flat_map(|lane| &lane.deliveries)
            .chain(q.retries.values())
            .map(|d| (d.tenant.clone(), Loss::of(&d.mapped), d.seq))
            .collect()
    }

    /// Any mix of events, attempts and retries: the indexes agree with what
    /// waits, and each drop is the documented one.
    #[test]
    fn drops_follow_the_rule_whatever_happened_before() {
        // Xorshift: the same run every time.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let start = Instant::now();
        let mut q = Queues::new(8, 12);
        let mut flying: Vec<Delivery> = Vec::new();
        let mut drops = 0;
        for step in 0..20_000 {
            let now = start + Duration::from_millis(step);
            let before = waiting_in(&q);
            let added = match random(5) {
                0..=2 => {
                    let mapped = match random(8) {
                        0 => WebhookEvent::CrawlStarted,
                        1..=3 => WebhookEvent::CrawlCompleted,
                        _ => WebhookEvent::PageError,
                    };
                    let loss = Loss::of(&mapped);
                    let mut d = delivery(&format!("p{}", random(4)), "j", mapped);
                    Arc::make_mut(&mut d.hook).url = format!("https://a.test/{}", random(4));
                    let added = (d.tenant.clone(), loss, q.next_seq);
                    q.push(d);
                    Some(added)
                }
                3 => {
                    flying.extend(q.take(now));
                    None
                }
                _ if flying.is_empty() => None,
                _ => {
                    let d = flying.swap_remove(random(flying.len() as u64) as usize);
                    let tenant = d.tenant.clone();
                    let added = (tenant.clone(), Loss::of(&d.mapped), d.seq);
                    let retried = random(2) == 0;
                    if retried {
                        q.retry(d, now + Duration::from_millis(random(40)));
                    }
                    q.release(&tenant);
                    retried.then_some(added)
                }
            };
            let after = waiting_in(&q);
            if let Some(added) = added {
                let all: Vec<_> = before.into_iter().chain([added]).collect();
                let lost: Vec<_> = all.iter().filter(|d| !after.contains(d)).collect();
                assert_eq!(lost.len(), all.len().saturating_sub(12));
                if let Some((tenant, loss, seq)) = lost.first() {
                    drops += 1;
                    let total = |t: &Tenant| all.iter().filter(|d| d.0 == *t).count();
                    let cheapest = all.iter().map(|d| d.1).min().unwrap();
                    assert_eq!(*loss, cheapest);
                    let of_loss = || all.iter().filter(|d| d.1 == cheapest);
                    let busiest = of_loss().map(|d| total(&d.0)).max().unwrap();
                    assert_eq!(total(tenant), busiest);
                    let oldest = of_loss().filter(|d| d.0 == *tenant).map(|d| d.2).min();
                    assert_eq!(Some(*seq), oldest);
                }
            }
            assert_eq!(q.waiting, after.len());
            let with_lanes = q.tenants.values().filter(|t| !t.lanes.is_empty()).count();
            assert_eq!(q.turn.len(), with_lanes);
            for (key, tenant) in &q.tenants {
                assert_eq!(tenant.turn.len(), tenant.lanes.len());
                assert!(tenant.lanes.values().all(|l| !l.deliveries.is_empty()));
                assert_eq!(tenant.total(), after.iter().filter(|d| d.0 == *key).count());
                for (loss, ranking) in q.busiest.iter().enumerate() {
                    let ranked = ranking.contains(&(tenant.total(), key.clone()));
                    assert_eq!(ranked, !tenant.waiting[loss].is_empty());
                }
            }
            for (loss, ranking) in q.busiest.iter().enumerate() {
                let having = q.tenants.values().filter(|t| !t.waiting[loss].is_empty());
                assert_eq!(ranking.len(), having.count());
            }
        }
        assert!(drops > 1_000, "{drops}");
        for d in flying {
            q.release(&d.tenant);
        }
        take_all(&mut q, start + Duration::from_secs(60));
        assert!(q.tenants.is_empty() && q.turn.is_empty() && q.waiting == 0);
        assert!(q.busiest.iter().all(BTreeSet::is_empty));
    }

    /// What waits for one hook shares its configuration, however long.
    #[test]
    fn waiting_deliveries_share_their_hook() {
        let mut q = Queues::new(1, 100);
        let first = delivery("p", "j", WebhookEvent::PageError);
        let hook = first.hook.clone();
        q.push(first);
        for _ in 0..9 {
            let mut d = delivery("p", "j", WebhookEvent::PageError);
            d.hook = hook.clone();
            q.push(d);
        }
        assert_eq!(Arc::strong_count(&hook), 11);
        let tenant = q.tenants.values().next().unwrap();
        // The lane's key, its turn, and the place of each delivery.
        let lane = tenant.lanes.keys().next().unwrap();
        assert_eq!(Arc::strong_count(lane), 12);
    }

    /// Dropping from a full queue looks neither at every lane, nor at every
    /// retry, nor at every project: this took minutes when it did.
    #[test]
    fn a_full_queue_costs_little_however_it_is_spread() {
        const FULL: usize = 10_000;
        let to = |project: String, url: usize| {
            let mut d = delivery(&project, "j", WebhookEvent::PageError);
            Arc::make_mut(&mut d.hook).url = format!("https://a.test/{url}");
            d
        };
        let started = Instant::now();
        for spread in ["hooks", "retries", "projects"] {
            let mut q = Queues::new(64, FULL);
            let later = Instant::now() + Duration::from_secs(3600);
            for i in 0..FULL {
                match spread {
                    "retries" => {
                        q.push(to("a".into(), i));
                        let d = q.take(Instant::now()).unwrap();
                        let tenant = d.tenant.clone();
                        q.retry(d, later);
                        q.release(&tenant);
                    }
                    "projects" => drop(q.push(to(format!("p{i}"), i))),
                    _ => drop(q.push(to("a".into(), i))),
                }
            }
            for i in 0..3 * FULL {
                assert!(q.push(to("a".into(), FULL + i)));
            }
            assert_eq!(q.waiting, FULL);
        }
        let took = started.elapsed();
        assert!(took < Duration::from_secs(20), "{took:?}");
    }

    #[test]
    fn validate_webhook_url_rejects_private_ip() {
        for url in [
            "http://127.0.0.1/hook",
            "http://10.0.0.5/hook",
            "http://169.254.169.254/hook",
            "ftp://example.com/hook",
        ] {
            assert!(
                validate_webhook_url(url).is_err(),
                "{url} should have been rejected"
            );
        }
    }

    #[test]
    fn validate_webhook_url_limits_the_length() {
        let url = |len: usize| format!("https://a.test/{}", "x".repeat(len - 15));
        assert!(validate_webhook_url(&url(MAX_URL_BYTES)).is_ok());
        let err = validate_webhook_url(&url(MAX_URL_BYTES + 1)).unwrap_err();
        assert!(err.contains("8192") && !err.contains("xxx"), "{err}");
    }

    #[test]
    fn validate_webhook_url_errors_show_scheme_and_host_only() {
        for url in [
            "http://10.0.0.1/hook?token=abc123",
            "ftp://example.org/hook?token=abc123",
            "http://user:abc123@127.0.0.1:9/cb",
            "http://exa mple.com/hook?token=abc123",
        ] {
            let err = validate_webhook_url(url).expect_err(url);
            assert!(!err.contains("abc123"), "{url}: {err}");
            assert!(
                !err.contains("/hook") && !err.contains("/cb"),
                "{url}: {err}"
            );
        }
        let err = validate_webhook_url("http://10.0.0.1/hook?token=abc123").unwrap_err();
        assert!(err.contains("http://10.0.0.1"), "{err}");
    }

    #[test]
    fn validate_webhook_url_accepts_public_https() {
        assert!(validate_webhook_url("https://example.com/hook").is_ok());
    }

    #[test]
    fn validate_webhook_config_rejects_non_sha256_hmac() {
        let mut h = hook(
            "https://example.com/hook",
            vec![WebhookEvent::CrawlCompleted],
        );
        h.auth = Some(WebhookAuth::Hmac {
            secret: "s".to_string(),
            algorithm: "sha1".to_string(),
            header: "X-Sig".to_string(),
        });
        assert!(validate_webhook_config(&h).is_err());
    }

    #[test]
    fn validate_webhook_config_rejects_reserved_header_override() {
        for name in ["Content-Type", "content-type", "Host", "X-Scrapix-Event"] {
            let mut headers = HashMap::new();
            headers.insert(name.to_string(), "whatever".to_string());
            let mut h = hook(
                "https://example.com/hook",
                vec![WebhookEvent::CrawlCompleted],
            );
            h.auth = Some(WebhookAuth::Headers { headers });
            assert!(
                validate_webhook_config(&h).is_err(),
                "{name} must be rejected as a reserved header"
            );
        }
    }

    #[test]
    fn validate_webhook_config_rejects_invalid_header_name() {
        let mut headers = HashMap::new();
        headers.insert("bad header\nname".to_string(), "v".to_string());
        let mut h = hook(
            "https://example.com/hook",
            vec![WebhookEvent::CrawlCompleted],
        );
        h.auth = Some(WebhookAuth::Headers { headers });
        assert!(validate_webhook_config(&h).is_err());
    }

    #[test]
    fn validate_webhook_config_accepts_custom_non_reserved_header() {
        let mut headers = HashMap::new();
        headers.insert("X-Api-Key".to_string(), "abc".to_string());
        let mut h = hook(
            "https://example.com/hook",
            vec![WebhookEvent::CrawlCompleted],
        );
        h.auth = Some(WebhookAuth::Headers { headers });
        assert!(validate_webhook_config(&h).is_ok());
    }

    #[test]
    fn clamp_timeout_ms_bounds_both_directions() {
        assert_eq!(clamp_timeout_ms(0), MIN_TIMEOUT_MS);
        assert_eq!(clamp_timeout_ms(500), MIN_TIMEOUT_MS);
        assert_eq!(clamp_timeout_ms(5_000), 5_000);
        assert_eq!(clamp_timeout_ms(60_000), MAX_TIMEOUT_MS);
    }

    #[test]
    fn scheme_and_host_strips_path_and_query() {
        assert_eq!(
            scheme_and_host("https://hooks.example.com/t/SECRET-TOKEN?x=1"),
            "https://hooks.example.com"
        );
        assert_eq!(
            scheme_and_host("http://example.com:8080/hook?token=abc"),
            "http://example.com:8080"
        );
    }

    #[test]
    fn redact_webhooks_json_masks_all_auth_variants() {
        let mut v = serde_json::json!({
            "webhooks": [
                {"url": "https://a.test", "events": [], "enabled": true, "timeout_ms": 1000,
                 "auth": {"bearer": {"token": "top-secret"}}},
                {"url": "https://b.test", "events": [], "enabled": true, "timeout_ms": 1000,
                 "auth": {"hmac": {"secret": "top-secret", "algorithm": "sha256", "header": "X-Sig"}}},
                {"url": "https://c.test", "events": [], "enabled": true, "timeout_ms": 1000,
                 "auth": {"headers": {"headers": {"X-Api-Key": "top-secret"}}}},
            ]
        });
        redact_webhooks_json(&mut v);
        let hooks = v["webhooks"].as_array().unwrap();
        assert_eq!(hooks[0]["auth"]["bearer"]["token"], "***");
        assert_eq!(hooks[1]["auth"]["hmac"]["secret"], "***");
        assert_eq!(hooks[2]["auth"]["headers"]["headers"]["X-Api-Key"], "***");
    }

    #[test]
    fn webhook_auth_debug_redacts_secrets() {
        let bearer = WebhookAuth::Bearer {
            token: "top-secret".to_string(),
        };
        assert!(!format!("{bearer:?}").contains("top-secret"));

        let hmac = WebhookAuth::Hmac {
            secret: "top-secret".to_string(),
            algorithm: "sha256".to_string(),
            header: "X-Sig".to_string(),
        };
        let hmac_dbg = format!("{hmac:?}");
        assert!(!hmac_dbg.contains("top-secret"));
        assert!(hmac_dbg.contains("sha256"), "non-secret fields still show");

        let mut headers = HashMap::new();
        headers.insert("X-Api-Key".to_string(), "top-secret".to_string());
        let headers_auth = WebhookAuth::Headers { headers };
        let headers_dbg = format!("{headers_auth:?}");
        assert!(!headers_dbg.contains("top-secret"));
        assert!(
            headers_dbg.contains("X-Api-Key"),
            "header names aren't secret and still show"
        );
    }
}
