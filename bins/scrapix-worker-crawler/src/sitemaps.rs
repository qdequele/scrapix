//! Running a job's sitemap discoveries: apart from the page that starts one,
//! for a bounded time, and so that each ends with its `SitemapPublished`
//! (the job waits for it to complete).
//!
//! A discovery is a task of this worker, started once its page's event is
//! sent. One owner (project, or job without one) runs a limited number at
//! once and reads a limited number of files, so it neither takes every slot
//! nor all the memory; what is over waits its turn. A discovery that waits or
//! reads for too long, or that a stopping worker cannot finish, is settled
//! with what it found, marked incomplete.
//!
//! Only a worker that is killed (not stopped) loses a discovery: its job then
//! never balances, and ends as stalled, unless the page is redelivered.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use scrapix_queue::{CrawlEvent, UrlMessage};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::warn;

use crate::CrawlerWorker;

/// Discoveries run at once, by one owner and by all of them. Each may keep
/// 32 MB of URLs.
const RUNNING_PER_OWNER: usize = 8;
const RUNNING: usize = 32;

/// Sitemap files read at once, by one owner and by all of them. Each may take
/// 50 MB, twice when it is a `.gz`.
const FILES_PER_OWNER: usize = 4;
const FILES: usize = 16;

/// Discoveries one owner may have, waiting ones included. Those over it are
/// settled at once, as incomplete.
const PENDING_PER_OWNER: usize = 2_000;

/// How often a discovery checks whether it must end.
const STOP_POLL: Duration = Duration::from_millis(200);

/// How long a stopping worker waits for the events of its discoveries, past
/// [`Timing::grace`].
const SETTLE_TIMEOUT: Duration = Duration::from_secs(6);

/// Longest wait between two attempts to publish `SitemapPublished`.
const MAX_PUBLISH_BACKOFF: Duration = Duration::from_secs(30);

/// How long a discovery may take. The two first together stay under the time
/// after which a job without progress counts as stalled (30 minutes).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    /// Waiting for its turn.
    pub wait: Duration,
    /// Reading the sitemaps.
    pub read: Duration,
    /// Going on once the worker is asked to stop.
    pub grace: Duration,
}

impl Timing {
    /// `shutdown_timeout` bounds the whole stop of the worker.
    pub(crate) fn new(shutdown_timeout: Duration) -> Self {
        Self {
            wait: Duration::from_secs(15 * 60),
            read: Duration::from_secs(4 * 60),
            grace: Duration::from_secs(15).min(shutdown_timeout / 4),
        }
    }
}

/// One sitemap discovery to run.
#[derive(Debug, Clone)]
pub(crate) struct PendingDiscovery {
    /// Scheme, host and port the sitemaps are looked up on.
    pub origin: String,
    pub domain: String,
    /// The page that started it.
    pub parent: UrlMessage,
}

/// Why a discovery was ended early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cut {
    Deadline,
    /// Its job was cancelled or is finished.
    JobOver,
    /// This worker is stopping.
    Shutdown,
}

/// What the discoveries of one owner share.
pub(crate) struct Owner {
    running: Semaphore,
    files: Arc<Semaphore>,
}

/// The discoveries of a worker.
pub(crate) struct Discoveries {
    tasks: parking_lot::Mutex<JoinSet<()>>,
    /// The owners with a discovery, each kept by its tasks.
    owners: parking_lot::Mutex<HashMap<String, Weak<Owner>>>,
    running: Semaphore,
    files: Arc<Semaphore>,
    /// When the worker was first seen stopping.
    stopping_since: OnceLock<Instant>,
    pub timing: Timing,
}

impl Discoveries {
    pub(crate) fn new(timing: Timing) -> Self {
        Self {
            tasks: parking_lot::Mutex::default(),
            owners: parking_lot::Mutex::default(),
            running: Semaphore::new(RUNNING),
            files: Arc::new(Semaphore::new(FILES)),
            stopping_since: OnceLock::new(),
            timing,
        }
    }

    /// The owner of `page`'s discovery, or `None` when it has too many.
    fn owner(&self, page: &UrlMessage) -> Option<Arc<Owner>> {
        let key = page.account_id.as_ref().unwrap_or(&page.job_id);
        let mut owners = self.owners.lock();
        if let Some(owner) = owners.get(key).and_then(Weak::upgrade) {
            return (Arc::strong_count(&owner) <= PENDING_PER_OWNER).then_some(owner);
        }
        owners.retain(|_, owner| owner.strong_count() > 0);
        let owner = Arc::new(Owner {
            running: Semaphore::new(RUNNING_PER_OWNER),
            files: Arc::new(Semaphore::new(FILES_PER_OWNER)),
        });
        owners.insert(key.clone(), Arc::downgrade(&owner));
        Some(owner)
    }

    /// Whether a discovery is running or waiting.
    pub(crate) fn any(&self) -> bool {
        let owners = self.owners.lock();
        owners.values().any(|owner| owner.strong_count() > 0)
    }

    /// The permits one file is read with, the owner's first: it queues for
    /// the shared ones with no more than its share.
    pub(crate) fn files(&self, owner: &Owner) -> Vec<Arc<Semaphore>> {
        vec![owner.files.clone(), self.files.clone()]
    }
}

impl CrawlerWorker {
    /// Run `discovery` in a task of its own.
    pub(crate) fn start_discovery(self: &Arc<Self>, discovery: PendingDiscovery) {
        let owner = self.discoveries.owner(&discovery.parent);
        let worker = self.clone();
        let mut tasks = self.discoveries.tasks.lock();
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            worker.discover_sitemaps(&discovery, owner.as_deref()).await;
        });
    }

    /// Wait, for a bounded time, until the discoveries of a stopping worker
    /// are settled.
    pub(crate) async fn finish_discoveries(&self) {
        let mut tasks = std::mem::take(&mut *self.discoveries.tasks.lock());
        let left = self.stop_grace_left() + SETTLE_TIMEOUT;
        let settled = async { while tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(left, settled).await.is_err() {
            warn!(
                discoveries = tasks.len(),
                "Sitemap discoveries not settled at shutdown: their jobs may end as stalled"
            );
        }
    }

    /// What a stopping worker's discoveries have left to go on.
    fn stop_grace_left(&self) -> Duration {
        let since = self.discoveries.stopping_since.get_or_init(Instant::now);
        self.discoveries
            .timing
            .grace
            .saturating_sub(since.elapsed())
    }

    /// Wait until `owner` may run one more discovery. The permits are held
    /// while it runs; an owner queues for the shared ones with no more than
    /// its share.
    pub(crate) async fn discovery_turn<'a>(
        &'a self,
        job_id: &str,
        owner: &'a Owner,
    ) -> Result<(SemaphorePermit<'a>, SemaphorePermit<'a>), Cut> {
        let turn = async {
            let own = owner.running.acquire().await.ok()?;
            Some((own, self.discoveries.running.acquire().await.ok()?))
        };
        tokio::select! {
            biased;
            cut = self.discovery_cut(job_id, self.discoveries.timing.wait) => Err(cut),
            // The semaphores are never closed.
            turn = turn => turn.ok_or(Cut::Shutdown),
        }
    }

    /// Returns why a discovery must end, once it must: at the latest in
    /// `longest`.
    pub(crate) async fn discovery_cut(&self, job_id: &str, longest: Duration) -> Cut {
        let deadline = Instant::now() + longest;
        loop {
            if self.cancelled.contains(job_id) {
                return Cut::JobOver;
            }
            if self.shutdown.load(Ordering::Relaxed) && self.stop_grace_left().is_zero() {
                return Cut::Shutdown;
            }
            if Instant::now() >= deadline {
                return Cut::Deadline;
            }
            tokio::time::sleep(STOP_POLL).await;
        }
    }

    /// Publish the event that settles a discovery, until it is sent or the
    /// job is over ([`Self::finish_discoveries`] ends it at shutdown).
    pub(crate) async fn publish_settled(&self, job_id: &str, event: &CrawlEvent) {
        let mut backoff = Duration::from_secs(1);
        while let Err(e) = self.publish_event(job_id, event).await {
            warn!(job_id, error = %e, "Failed to publish SitemapPublished; the job cannot complete without it");
            tokio::time::sleep(backoff).await;
            if self.cancelled.contains(job_id) {
                return;
            }
            backoff = (backoff * 2).min(MAX_PUBLISH_BACKOFF);
        }
    }
}
