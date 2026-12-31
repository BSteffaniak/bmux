//! Bodies that are copied for the HTTP cache while they are read.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use switchy_http_cache::{Entry, HttpCache, MemoryStorage, Policy as CachePolicy, Storage};

use crate::body::{BodyStream, BoxFuture};
use crate::error::NetworkError;

pub type Cache = Mutex<HttpCache<Stored>>;

/// Where the entries of a cache are.
pub enum Stored {
    Memory(MemoryStorage),
    #[cfg(feature = "disk-cache")]
    Disk(switchy_http_cache::DiskStorage),
}

impl Stored {
    fn storage(&mut self) -> &mut dyn Storage {
        match self {
            Self::Memory(storage) => storage,
            #[cfg(feature = "disk-cache")]
            Self::Disk(storage) => storage,
        }
    }

    const fn memory_size(&self) -> usize {
        match self {
            Self::Memory(storage) => storage.size(),
            #[cfg(feature = "disk-cache")]
            Self::Disk(storage) => storage.memory_size(),
        }
    }
}

impl Storage for Stored {
    fn get(&mut self, url: &str) -> Vec<Entry> {
        self.storage().get(url)
    }

    fn put(&mut self, entry: Entry) {
        self.storage().put(entry);
    }

    fn remove(&mut self, url: &str) {
        self.storage().remove(url);
    }

    fn clear(&mut self) {
        self.storage().clear();
    }
}

/// An HTTP cache that several fetchers use, such as those of all documents of a profile.
///
/// What it holds is told apart by [`FetchConfig::cache_partition`](crate::FetchConfig), so that
/// a site cannot learn from it what others loaded. Clones share it.
#[derive(Clone)]
pub struct SharedCache {
    pub(crate) cache: Arc<Cache>,
    pub(crate) copies: Copies,
}

impl SharedCache {
    /// A cache in memory of at most `bytes`; what was not used for longest goes first.
    #[must_use]
    pub fn new(bytes: usize) -> Self {
        Self::of(Stored::Memory(MemoryStorage::new(bytes)), bytes)
    }

    /// A cache in the files of `directory`, which lasts until the next run: of at most
    /// `disk_bytes` there, and of `bytes` in memory for what was used last (and as much again
    /// for what waits to be written). A thread of its own writes; what was read is written
    /// when the last clone is dropped, at the latest.
    ///
    /// The files tell what a user visited. Only the user can read them, but make the directory
    /// one that others cannot look into, and have none for what should leave no trace.
    ///
    /// # Errors
    ///
    /// * The directory cannot be created, or the thread not be started.
    #[cfg(feature = "disk-cache")]
    pub fn on_disk(
        directory: &std::path::Path,
        disk_bytes: u64,
        bytes: usize,
    ) -> std::io::Result<Self> {
        let storage = switchy_http_cache::DiskStorage::open(switchy_http_cache::DiskConfig {
            directory: directory.to_owned(),
            disk_bytes,
            memory_bytes: bytes,
        })?;
        Ok(Self::of(Stored::Disk(storage), bytes))
    }

    fn of(stored: Stored, bytes: usize) -> Self {
        Self {
            cache: Arc::new(Mutex::new(HttpCache::new(stored, CachePolicy::default()))),
            copies: Copies::new(bytes),
        }
    }

    /// Forgets everything.
    pub fn clear(&self) {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .storage()
            .clear();
    }

    /// The bytes it takes in memory.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .storage()
            .memory_size()
    }

    pub(crate) const fn limit(&self) -> usize {
        self.copies.limit
    }
}

impl std::fmt::Debug for SharedCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedCache")
            .field("limit", &self.limit())
            .finish_non_exhaustive()
    }
}

/// A response on its way to the cache.
pub struct NewEntry {
    pub cache: Arc<Cache>,
    pub request: switchy_http_cache::Request,
    pub head: switchy_http_cache::Response,
    pub request_time: SystemTime,
    pub response_time: SystemTime,
}

impl NewEntry {
    pub fn store(self, body: Vec<u8>) {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .store(
                &self.request,
                &self.head,
                body,
                self.request_time,
                self.response_time,
            );
    }
}

/// What all unfinished copies of a fetcher take together.
#[derive(Clone)]
pub struct Copies {
    used: Arc<AtomicUsize>,
    limit: usize,
}

impl Copies {
    pub fn new(limit: usize) -> Self {
        Self {
            used: Arc::default(),
            limit,
        }
    }

    pub fn bytes(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    fn take(&self, bytes: usize) -> bool {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|used| *used <= self.limit)
            })
            .is_ok()
    }
}

/// One copy, which counts with what it has allocated.
struct Copy {
    entry: NewEntry,
    bytes: Vec<u8>,
    counted: Counted,
}

/// A part of [`Copies`], given back when it goes.
struct Counted {
    copies: Copies,
    bytes: usize,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.copies.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl Copy {
    /// Adds `chunk` if the copy gets no longer than `limit` and all copies have room for it.
    fn add(&mut self, chunk: &[u8], limit: usize) -> bool {
        let size = self.bytes.len() + chunk.len();
        if size > limit {
            return false;
        }
        let capacity = self.counted.bytes;
        if size > capacity {
            let copies = &self.counted.copies;
            // Twice as much at a time, as long as there is room for it.
            let more = size.max(capacity.saturating_mul(2).min(limit)) - capacity;
            let more = if copies.take(more) {
                more
            } else if copies.take(size - capacity) {
                size - capacity
            } else {
                return false;
            };
            self.counted.bytes += more;
            self.bytes
                .reserve_exact(self.counted.bytes - self.bytes.len());
        }
        self.bytes.extend_from_slice(chunk);
        true
    }
}

/// A body whose copy goes to the cache once its end was read. The copy goes, and the body goes
/// on, when it gets longer than `limit` or all copies together get too long.
pub struct CopiedStream {
    inner: Box<dyn BodyStream>,
    limit: usize,
    copy: Option<Copy>,
}

impl CopiedStream {
    pub fn new(
        inner: Box<dyn BodyStream>,
        limit: Option<usize>,
        entry: NewEntry,
        copies: Copies,
    ) -> Self {
        Self {
            inner,
            limit: limit.unwrap_or(usize::MAX).min(copies.limit),
            copy: Some(Copy {
                entry,
                bytes: Vec::new(),
                counted: Counted { copies, bytes: 0 },
            }),
        }
    }
}

impl BodyStream for CopiedStream {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, NetworkError>> {
        Box::pin(async move {
            let chunk = self.inner.next_chunk().await;
            match &chunk {
                Ok(Some(chunk)) => {
                    if !self
                        .copy
                        .as_mut()
                        .is_some_and(|copy| copy.add(chunk, self.limit))
                    {
                        self.copy = None;
                    }
                }
                Ok(None) => {
                    if let Some(Copy {
                        entry, mut bytes, ..
                    }) = self.copy.take()
                    {
                        bytes.shrink_to_fit();
                        entry.store(bytes);
                    }
                }
                Err(_) => self.copy = None,
            }
            chunk
        })
    }
}
