//! An image's bytes, shared by everything that shows it.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;
use switchy_thread::sync::atomic::{AtomicU64, Ordering};

/// Bytes that never change. A clone shares them, so passing an image on costs no copy.
///
/// They also carry the number a [`ContentCache`](crate::content_cache::ContentCache) gave them,
/// so that every image sharing them is known to be the same content.
#[derive(Clone, Default)]
pub struct ImageBytes(Arc<Shared>);

#[derive(Default)]
struct Shared {
    bytes: Vec<u8>,
    /// Zero until numbered.
    content: AtomicU64,
    /// Their CRC-32 with [`SUMMED`] set, zero until it was asked for.
    checksum: AtomicU64,
}

const SUMMED: u64 = 1 << 32;

impl ImageBytes {
    /// Whether both are the same allocation.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[cfg(all(test, feature = "kitty", feature = "sixel"))]
    pub(crate) fn capacity(&self) -> usize {
        self.0.bytes.capacity()
    }

    /// The CRC-32 of the bytes, computed once.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // The low half is the checksum.
    pub fn checksum(&self) -> u32 {
        let known = self.0.checksum.load(Ordering::Relaxed);
        if known != 0 {
            return known as u32;
        }
        let checksum = switchy_deflate::crc32(self);
        self.0
            .checksum
            .store(u64::from(checksum) | SUMMED, Ordering::Relaxed);
        checksum
    }

    /// The id a cache gave these bytes, if it did.
    #[must_use]
    pub fn content_id(&self) -> Option<crate::content_cache::ContentId> {
        self.content().map(crate::content_cache::ContentId)
    }

    fn content(&self) -> Option<u64> {
        // Acquire: whoever reads the number sees what the cache wrote before giving it.
        Some(self.0.content.load(Ordering::Acquire)).filter(|content| *content != 0)
    }

    pub(crate) fn set_content(&self, content: u64) {
        self.0.content.store(content, Ordering::Release);
    }
}

impl From<Vec<u8>> for ImageBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(Arc::new(Shared {
            bytes,
            ..Shared::default()
        }))
    }
}

impl Deref for ImageBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0.bytes
    }
}

impl PartialEq for ImageBytes {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other) || **self == **other
    }
}

impl Eq for ImageBytes {}

impl fmt::Debug for ImageBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ImageBytes({} bytes)", self.len())
    }
}

/// Encoded as the byte vector it holds.
impl Serialize for ImageBytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.bytes.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ImageBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<u8>::deserialize(deserializer).map(Self::from)
    }
}
