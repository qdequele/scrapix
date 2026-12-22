//! Room for the pages waiting for a Meilisearch, in memory or on disk.
//!
//! Room is reserved before a page is processed, so that a page whose
//! destination has none costs nothing (parsing, AI, OCR), and given back when
//! the reservation is dropped.

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

struct Used {
    bytes: u64,
    closed_until: Option<Instant>,
}

/// Bytes shared by every destination of a worker.
pub(crate) struct Space {
    max: u64,
    /// What a destination may always use, whatever the others hold.
    floor: u64,
    used: Mutex<Used>,
}

impl Space {
    pub(crate) fn new(max: u64, floor: u64) -> Arc<Self> {
        Arc::new(Self {
            max,
            floor,
            used: Mutex::new(Used {
                bytes: 0,
                closed_until: None,
            }),
        })
    }

    /// Reserve nothing here for a while.
    pub(crate) fn close_for(&self, time: Duration) {
        self.used.lock().closed_until = Some(Instant::now() + time);
    }

    #[cfg(test)]
    pub(crate) fn used(&self) -> u64 {
        self.used.lock().bytes
    }
}

/// What one destination uses of a [`Space`].
pub(crate) struct Share {
    space: Arc<Space>,
    /// Changed with `space.used` locked.
    bytes: Mutex<u64>,
}

impl Share {
    pub(crate) fn new(space: Arc<Space>) -> Arc<Self> {
        Arc::new(Self {
            space,
            bytes: Mutex::new(0),
        })
    }

    /// Reserve `bytes`, as long as this destination uses less than what is
    /// free: one alone takes half of the space, and each of several leaves
    /// room for the next. The size of the page does not matter, so a large
    /// one is never refused forever; the space is exceeded by one page at
    /// most.
    pub(crate) fn reserve(self: &Arc<Self>, bytes: u64) -> Option<Reserved> {
        let mut used = self.space.used.lock();
        if used
            .closed_until
            .is_some_and(|until| Instant::now() < until)
        {
            return None;
        }
        let mut own = self.bytes.lock();
        let free = self.space.max.saturating_sub(used.bytes);
        if *own >= free.max(self.space.floor) {
            return None;
        }
        used.bytes += bytes;
        *own += bytes;
        Some(Reserved {
            share: self.clone(),
            bytes,
        })
    }

    /// Count `bytes` that are used whether there is room or not.
    pub(crate) fn count(self: &Arc<Self>, bytes: u64) -> Reserved {
        let mut reserved = Reserved {
            share: self.clone(),
            bytes: 0,
        };
        reserved.resize(bytes);
        reserved
    }
}

/// Room that is given back when dropped.
pub(crate) struct Reserved {
    share: Arc<Share>,
    bytes: u64,
}

impl Reserved {
    /// Count the actual size, once it is known.
    pub(crate) fn resize(&mut self, bytes: u64) {
        let mut used = self.share.space.used.lock();
        let mut own = self.share.bytes.lock();
        used.bytes = used.bytes - self.bytes + bytes;
        *own = *own - self.bytes + bytes;
        self.bytes = bytes;
    }

    /// Give back `other` together with this one. Both are of one share.
    pub(crate) fn merge(&mut self, mut other: Reserved) {
        self.bytes += std::mem::take(&mut other.bytes);
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        self.resize(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stuck_destinations_leave_room_for_the_others() {
        let space = Space::new(1000, 10);
        let mut held = Vec::new();
        let mut shares = Vec::new();
        for _ in 0..5 {
            let share = Share::new(space.clone());
            while let Some(room) = share.reserve(10) {
                held.push(room);
            }
            shares.push(*share.bytes.lock());
        }
        assert_eq!(shares, vec![500, 250, 130, 60, 30]);
        assert_eq!(space.used(), 970);
        // Any number of others still get the floor.
        for _ in 0..20 {
            held.extend(Share::new(space.clone()).reserve(10));
        }
        assert_eq!(held.len(), 97 + 20);
        held.clear();
        assert_eq!(space.used(), 0);
    }

    #[test]
    fn a_page_counts_for_its_size_until_dropped() {
        let space = Space::new(100, 0);
        let share = Share::new(space.clone());
        let mut large = share.reserve(5000).expect("never refused for its size");
        assert!(share.reserve(1).is_none());
        large.resize(20);
        let other = share.reserve(5).unwrap();
        large.merge(other);
        assert_eq!(space.used(), 25);
        let counted = share.count(200);
        assert!(share.reserve(1).is_none());
        drop(counted);
        drop(large);
        assert_eq!(space.used(), 0);

        space.close_for(Duration::from_secs(60));
        assert!(share.reserve(1).is_none());
        assert!(Share::new(Space::new(0, 0)).reserve(1).is_none());
    }
}
