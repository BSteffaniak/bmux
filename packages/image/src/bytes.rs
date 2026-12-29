//! An image's bytes, shared by everything that shows it.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::OnceLock;
use switchy_thread::sync::atomic::{AtomicU64, Ordering};

use crate::content_cache::{ContentId, ContentUse};

/// Bytes that never change. A clone shares them, so passing an image on costs no copy.
///
/// They also carry the number a [`ContentCache`](crate::content_cache::ContentCache) gave them,
/// so that every image sharing them is known to be the same content.
#[derive(Clone, Default)]
pub struct ImageBytes(Arc<Shared>);

#[derive(Default)]
struct Shared {
    kept: Arc<KeptBytes>,
    /// What the cache that numbered them gave them. When the last image with it goes, the cache
    /// learns that nothing shows the content any more.
    content: OnceLock<Arc<ContentUse>>,
}

/// The bytes alone, as a cache keeps them: not in use because of that.
#[derive(Default)]
pub(crate) struct KeptBytes {
    bytes: Vec<u8>,
    /// Their CRC-32 with [`SUMMED`] set, zero until it was asked for.
    checksum: AtomicU64,
}

const SUMMED: u64 = 1 << 32;

impl ImageBytes {
    /// Whether both are the same allocation.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0.kept, &other.0.kept)
    }

    #[cfg(all(test, feature = "kitty", feature = "sixel"))]
    pub(crate) fn capacity(&self) -> usize {
        self.0.kept.bytes.capacity()
    }

    /// The CRC-32 of the bytes, computed once.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // The low half is the checksum.
    pub fn checksum(&self) -> u32 {
        let known = self.0.kept.checksum.load(Ordering::Relaxed);
        if known != 0 {
            return known as u32;
        }
        let checksum = switchy_deflate::crc32(self);
        self.0
            .kept
            .checksum
            .store(u64::from(checksum) | SUMMED, Ordering::Relaxed);
        checksum
    }

    /// The id a cache gave these bytes, if it did.
    #[must_use]
    pub fn content_id(&self) -> Option<ContentId> {
        self.0.content.get().map(|content| content.id())
    }

    /// Give these bytes their content, unless they have one; returns the id they have then.
    pub(crate) fn set_content(&self, content: Arc<ContentUse>) -> ContentId {
        self.0.content.get_or_init(|| content).id()
    }

    pub(crate) fn kept(&self) -> Arc<KeptBytes> {
        Arc::clone(&self.0.kept)
    }
}

/// Bytes a cache kept, for whoever asks: not known to it as an image that shows them.
impl From<Arc<KeptBytes>> for ImageBytes {
    fn from(kept: Arc<KeptBytes>) -> Self {
        Self(Arc::new(Shared {
            kept,
            content: OnceLock::new(),
        }))
    }
}

impl From<Vec<u8>> for ImageBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Arc::new(KeptBytes {
            bytes,
            ..KeptBytes::default()
        })
        .into()
    }
}

impl Deref for ImageBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0.kept.bytes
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
        self.0.kept.bytes.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ImageBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<u8>::deserialize(deserializer).map(Self::from)
    }
}
