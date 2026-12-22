//! Pages waiting on disk for a Meilisearch that does not take them yet.
//!
//! A spooled page is still un-acked, so its file is only overflow memory:
//! it is unlinked as soon as it is open, and whatever it holds when the
//! process ends is redelivered by the message bus.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tracing::warn;

use crate::room::{Reserved, Share, Space};

/// The disk space the spools of a worker share.
pub(crate) struct SpoolSpace {
    dir: PathBuf,
    max_bytes: u64,
    space: Arc<Space>,
}

impl SpoolSpace {
    /// `max_bytes` for all the spools together, shared as [`Share::reserve`]
    /// says.
    pub(crate) fn new(dir: PathBuf, max_bytes: u64) -> Self {
        Self {
            dir,
            max_bytes,
            space: Space::new(max_bytes, 0),
        }
    }

    /// This space, or none at all when its directory cannot be written:
    /// checked and logged once, at startup.
    pub(crate) fn checked(self) -> Self {
        if self.max_bytes == 0 {
            return self;
        }
        match create(&self.dir).and_then(|mut file| file.write_all(b"ok")) {
            Ok(()) => self,
            Err(e) => {
                warn!(
                    dir = %self.dir.display(),
                    error = %e,
                    "SPOOL_DIR is not writable: while a Meilisearch does not answer, the pages \
                     that do not fit in memory wait on a topic instead of on disk"
                );
                Self::new(self.dir, 0)
            }
        }
    }
}

struct Entry<T> {
    offset: u64,
    len: usize,
    item: T,
}

struct Inner<T> {
    file: Option<File>,
    /// Bytes written. The file is dropped, and its room given back, once
    /// every entry was taken.
    written: u64,
    room: Option<Reserved>,
    entries: VecDeque<Entry<T>>,
    /// Someone is taking the entries out.
    draining: bool,
}

/// First in, first out: `T` stays in memory, its bytes go to disk.
pub(crate) struct Spool<T> {
    space: Arc<SpoolSpace>,
    share: Arc<Share>,
    inner: Mutex<Inner<T>>,
}

impl<T> Spool<T> {
    pub(crate) fn new(space: Arc<SpoolSpace>) -> Self {
        Self {
            share: Share::new(space.space.clone()),
            space,
            inner: Mutex::new(Inner {
                file: None,
                written: 0,
                room: None,
                entries: VecDeque::new(),
                draining: false,
            }),
        }
    }

    /// Room for a page of `bytes`. `None` = there is none left.
    pub(crate) fn reserve(&self, bytes: u64) -> Option<Reserved> {
        self.share.reserve(bytes)
    }

    /// The disk failed: do not count on it for a while.
    pub(crate) fn close_for(&self, time: Duration) {
        self.space.space.close_for(time);
    }

    /// Whether nothing waits here.
    pub(crate) fn is_idle(&self) -> bool {
        !self.inner.lock().draining
    }

    /// Append `bytes`, described by `item`, in the `room` reserved for them.
    /// Blocking I/O. `true` = nobody drains the spool: the caller must.
    pub(crate) fn push(&self, bytes: &[u8], item: T, room: Reserved) -> io::Result<bool> {
        let mut inner = self.inner.lock();
        append(&mut inner, &self.space.dir, bytes)?;
        let offset = inner.written;
        inner.written += bytes.len() as u64;
        match inner.room.as_mut() {
            Some(held) => held.merge(room),
            None => inner.room = Some(room),
        }
        inner.entries.push_back(Entry {
            offset,
            len: bytes.len(),
            item,
        });
        Ok(!std::mem::replace(&mut inner.draining, true))
    }

    /// Read `of` the oldest entry's item.
    pub(crate) fn peek<R>(&self, of: impl FnOnce(&T) -> R) -> Option<R> {
        self.inner.lock().entries.front().map(|e| of(&e.item))
    }

    /// Stop draining if nothing is left. `false` = something is.
    pub(crate) fn finish(&self) -> bool {
        let mut inner = self.inner.lock();
        let empty = inner.entries.is_empty();
        if empty {
            reset(&mut inner);
        }
        empty
    }

    /// Take the oldest entry out. Blocking I/O. `None` = there is none.
    pub(crate) fn pop(&self) -> Option<(io::Result<Vec<u8>>, T)> {
        let mut inner = self.inner.lock();
        let Entry { offset, len, item } = inner.entries.pop_front()?;
        let bytes = match inner.file.as_mut() {
            Some(file) => read_at(file, offset, len),
            None => Err(io::ErrorKind::NotFound.into()),
        };
        Some((bytes, item))
    }

    /// Take every item out, without reading, and stop draining.
    pub(crate) fn take_all(&self) -> Vec<T> {
        let mut inner = self.inner.lock();
        let items = inner.entries.drain(..).map(|e| e.item).collect();
        reset(&mut inner);
        items
    }
}

fn reset<T>(inner: &mut Inner<T>) {
    inner.room = None;
    inner.written = 0;
    inner.file = None;
    inner.draining = false;
}

fn append<T>(inner: &mut Inner<T>, dir: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = match inner.file.take() {
        Some(file) => file,
        None => create(dir)?,
    };
    // Over whatever a failed write left past the last entry.
    let written = file
        .seek(SeekFrom::Start(inner.written))
        .and_then(|_| file.write_all(bytes));
    inner.file = Some(file);
    written
}

fn read_at(file: &mut File, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; len];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// A new file in `dir` that only this process can open.
fn create(dir: &Path) -> io::Result<File> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("scrapix-pages-{}", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(max_bytes: u64) -> Arc<SpoolSpace> {
        Arc::new(SpoolSpace::new(std::env::temp_dir(), max_bytes))
    }

    fn push<T>(spool: &Spool<T>, bytes: &[u8], item: T) -> bool {
        let room = spool.reserve(bytes.len() as u64).expect("room");
        spool.push(bytes, item, room).unwrap()
    }

    #[test]
    fn entries_come_out_in_order_and_free_their_space() {
        let space = space(100);
        let spool = Spool::new(space.clone());
        assert!(spool.is_idle());
        assert!(push(&spool, b"one", 1));
        assert!(!push(&spool, b"three", 3));
        assert!(!spool.is_idle());
        assert_eq!(spool.peek(|n| *n), Some(1));
        let (bytes, item) = spool.pop().unwrap();
        assert_eq!((bytes.unwrap().as_slice(), item), (&b"one"[..], 1));
        assert!(!push(&spool, b"five!", 5));
        for expected in [(&b"three"[..], 3), (&b"five!"[..], 5)] {
            let (bytes, item) = spool.pop().unwrap();
            assert_eq!((bytes.unwrap().as_slice(), item), expected);
        }
        assert!(spool.pop().is_none());
        assert!(spool.finish());
        assert_eq!(space.space.used(), 0);
        assert!(push(&spool, b"again", 6));
        assert_eq!(spool.take_all(), vec![6]);
        assert_eq!(space.space.used(), 0);
    }

    #[test]
    fn one_spool_leaves_half_the_space_to_the_others() {
        let space = space(20);
        let (a, b) = (Spool::new(space.clone()), Spool::new(space.clone()));
        push(&a, &[0; 10], ());
        assert!(a.reserve(1).is_none());
        push(&b, &[0; 5], ());
        assert!(b.reserve(1).is_none());
        drop(a);
        assert_eq!(space.space.used(), 5);
    }

    #[test]
    fn a_directory_that_cannot_be_written_is_an_error() {
        let space = Arc::new(SpoolSpace::new("/dev/null/spool".into(), 100));
        let spool = Spool::new(space.clone());
        let room = spool.reserve(1).unwrap();
        assert!(spool.push(b"x", (), room).is_err());
        assert_eq!(space.space.used(), 0);
        // Checked at startup, it is not tried again for each page.
        let checked = SpoolSpace::new("/dev/null/spool".into(), 100).checked();
        assert!(Spool::<()>::new(Arc::new(checked)).reserve(1).is_none());
        let usable = SpoolSpace::new(std::env::temp_dir(), 100).checked();
        assert_eq!(usable.max_bytes, 100);
    }
}
