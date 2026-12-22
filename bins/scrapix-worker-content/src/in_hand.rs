//! The pages this worker works on, so that it does each of them once.
//!
//! A page put back on its topic has several copies there. After a restart or
//! a rebalance they may all be delivered again, because an older page still
//! waiting holds back the commit point. Only one of them is processed.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use parking_lot::Mutex;
use scrapix_core::Ack;

/// Finished pages remembered; past it the oldest is forgotten.
const MAX_FINISHED: usize = 50_000;

#[derive(Default)]
struct Inner {
    /// By `message_id`.
    held: HashSet<Arc<str>>,
    finished: HashSet<Arc<str>>,
    order: VecDeque<Arc<str>>,
}

#[derive(Default)]
pub(crate) struct PagesInHand(Mutex<Inner>);

/// A page being worked on, until dropped.
struct Held {
    pages: Arc<PagesInHand>,
    id: Arc<str>,
    acked: bool,
}

impl PagesInHand {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.lock().held.is_empty()
    }

    /// Whether a copy of the page is being worked on.
    pub(crate) fn is_held(&self, id: &str) -> bool {
        self.0.lock().held.contains(id)
    }

    /// Whether the page reached its outcome: a copy only needs its ack.
    pub(crate) fn is_finished(&self, id: &str) -> bool {
        self.0.lock().finished.contains(id)
    }

    /// Take a page to work on it until its ack is used or dropped. Gives the
    /// ack back when another copy is in hand or finished.
    pub(crate) fn take(self: &Arc<Self>, id: &str, ack: Ack) -> Result<Ack, Ack> {
        let id: Arc<str> = id.into();
        {
            let mut inner = self.0.lock();
            if inner.held.contains(&id) || inner.finished.contains(&id) {
                return Err(ack);
            }
            inner.held.insert(id.clone());
        }
        let mut held = Held {
            pages: self.clone(),
            id,
            acked: false,
        };
        Ok(Ack::from_fn(move || {
            held.acked = true;
            drop(held);
            ack.ack();
        }))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut inner = self.pages.0.lock();
        inner.held.remove(&self.id);
        if self.acked && inner.finished.insert(self.id.clone()) {
            inner.order.push_back(self.id.clone());
            if inner.order.len() > MAX_FINISHED {
                if let Some(oldest) = inner.order.pop_front() {
                    inner.finished.remove(&oldest);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_is_in_hand_once_until_it_is_finished() {
        let pages = Arc::new(PagesInHand::default());
        let first = pages.take("a", Ack::noop()).ok().unwrap();
        assert!(pages.take("a", Ack::noop()).is_err(), "in hand");
        assert!(!pages.is_finished("a"));

        // Given up un-acked: its redelivery is processed.
        drop(first);
        assert!(pages.is_empty());
        let second = pages.take("a", Ack::noop()).ok().unwrap();
        assert!(pages.is_held("a"));

        second.ack();
        assert!(pages.is_finished("a"));
        assert!(pages.take("a", Ack::noop()).is_err(), "finished");
        assert!(pages.is_empty());
    }

    #[test]
    fn finished_pages_are_forgotten_oldest_first() {
        let pages = Arc::new(PagesInHand::default());
        for n in 0..=MAX_FINISHED {
            pages.take(&n.to_string(), Ack::noop()).ok().unwrap().ack();
        }
        assert!(!pages.is_finished("0"));
        assert!(pages.is_finished("1"));
        assert_eq!(pages.0.lock().finished.len(), MAX_FINISHED);
    }
}
