// Placeholder for benchmark library

use futures::executor::block_on;
use scrapix_core::CrawlUrl;
use scrapix_frontier::{Admission, FrontierStore, JobRunState, MemoryFrontierStore};

/// The in-memory frontier of one running job, called without a runtime (its
/// calls never wait).
pub struct Frontier(MemoryFrontierStore);

impl Frontier {
    const JOB: &'static str = "job";

    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let store = MemoryFrontierStore::default();
        block_on(store.ensure_job(Self::JOB, "{}", None, None, JobRunState::Running))
            .expect("the memory store never fails");
        Self(store)
    }

    /// Offer a URL to the frontier; true if it was new.
    pub fn offer(&self, url: &str, depth: u32) -> bool {
        block_on(
            self.0
                .admit(Self::JOB, &CrawlUrl::new(url, depth), usize::MAX),
        )
        .expect("the job exists")
            == Admission::Admitted
    }

    /// Up to `n` URLs to crawl now.
    pub fn next(&self, n: usize) -> Vec<CrawlUrl> {
        block_on(self.0.pop_ready(Self::JOB, n, 0)).expect("the memory store never fails")
    }
}
