//! Bodies that are copied for the HTTP cache while they are read.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use switchy_http_cache::{HttpCache, MemoryStorage, Policy as CachePolicy, Storage as _};

use crate::body::{BodyStream, BoxFuture};
use crate::error::NetworkError;

pub type Cache = Mutex<HttpCache<MemoryStorage>>;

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
        Self {
            cache: Arc::new(Mutex::new(HttpCache::new(
                MemoryStorage::new(bytes),
                CachePolicy::default(),
            ))),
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

    /// The bytes it takes.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .storage()
            .size()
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
