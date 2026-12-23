//! Meshes and textures as shared values with an identity, so a recorded scene can hold them and
//! a backend can keep what it made of one (a vertex buffer, a texture) from frame to frame.

use std::fmt;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::mesh::Mesh;
use super::texture::Texture;

/// A mesh recorded scenes can hold: see [`Asset`].
pub type MeshRef = Asset<Mesh>;

/// A texture recorded scenes can hold: see [`Asset`].
pub type TextureRef = Asset<Texture>;

/// Which asset, with which content.
///
/// Two assets with equal keys have equal content, for as long as the process runs: neither
/// number is ever given twice. A cache keyed by [`Self::id`] that sees another
/// [`Self::version`] replaces what it kept, rather than keeping both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssetKey {
    /// The asset, whatever it holds now.
    pub id: u64,
    /// What it holds: a new number every time it changes.
    pub version: u64,
}

/// The next number for an [`AssetKey`]. They name cache entries and never reach a drawn frame.
fn next_number() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A shared `T` with an identity ([`AssetKey`]).
///
/// Cloning it shares the content. [`Self::update`] changes it and its version: a recorded scene
/// (or anything else) holding a clone keeps what it had.
pub struct Asset<T>(Arc<Stored<T>>);

#[derive(Clone)]
struct Stored<T> {
    key: AssetKey,
    value: T,
}

impl<T> Asset<T> {
    /// Share `value` under a new identity.
    #[must_use]
    pub fn new(value: T) -> Self {
        let number = next_number();
        Self(Arc::new(Stored {
            key: AssetKey {
                id: number,
                version: number,
            },
            value,
        }))
    }

    /// Its identity and the version of its content.
    #[must_use]
    pub fn key(&self) -> AssetKey {
        self.0.key
    }

    /// Change the content. It is copied first when it is shared.
    pub fn update<R>(&mut self, change: impl FnOnce(&mut T) -> R) -> R
    where
        T: Clone,
    {
        let stored = Arc::make_mut(&mut self.0);
        // Before the change: if it panics, what it left is no longer the old version.
        stored.key.version = next_number();
        change(&mut stored.value)
    }
}

impl<T> Clone for Asset<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Deref for Asset<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0.value
    }
}

impl<T> From<T> for Asset<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: Default> Default for Asset<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for Asset<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Asset")
            .field("key", &self.0.key)
            .field("value", &self.0.value)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_color::Rgb;

    #[test]
    fn a_change_keeps_the_identity_and_gives_a_new_version() {
        let mut texture = TextureRef::new(Texture::filled(2, 2, Some(Rgb::BLACK)));
        let before = texture.key();
        assert_eq!(texture.clone().key(), before);
        texture.update(|texture| texture.set(0, 0, None));
        assert_eq!(texture.key().id, before.id);
        assert_ne!(texture.key().version, before.version);
        assert_ne!(TextureRef::default().key().id, before.id);
    }

    #[test]
    fn clones_keep_what_they_had_and_never_share_a_version_with_other_content() {
        let mut texture = TextureRef::new(Texture::filled(1, 1, Some(Rgb::BLACK)));
        let mut other = texture.clone();
        texture.update(|texture| texture.set(0, 0, None));
        assert_eq!(other.texel(0, 0), Some(Rgb::BLACK));
        other.update(|texture| texture.set(0, 0, Some(Rgb::WHITE)));
        assert_eq!(texture.texel(0, 0), None);
        assert_ne!(texture.key(), other.key());
    }
}
