//! Font selection for `<text>`: a resolver trait and a `bmux_fonts` database adapter.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bmux_fonts::system::FaceId;
pub use bmux_fonts::system::{Family, FontDatabase, FontQuery, Style};

/// SFNT data and a collection index.
#[derive(Debug, Clone)]
pub struct FontData {
    /// The SFNT bytes (WOFF already decoded).
    pub data: Arc<[u8]>,
    /// The face index within a collection.
    pub index: u32,
}

impl FontData {
    /// Whether two handles name the same face.
    #[must_use]
    pub fn same_face(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.data, &other.data) && self.index == other.index
    }
}

/// Chooses faces for text (CSS font matching and per-character fallback).
pub trait FontResolver: Send + Sync {
    /// The best face for `query`, if any family matches.
    fn select(&self, query: &FontQuery) -> Option<FontData>;

    /// A face that covers `ch`, preferring faces close to `query`.
    fn fallback(&self, ch: char, query: &FontQuery) -> Option<FontData>;
}

struct Inner {
    db: FontDatabase,
    loaded: BTreeMap<FaceId, FontData>,
}

/// A [`FontResolver`] over a `bmux_fonts` [`FontDatabase`], caching loaded face data.
pub struct FontDb {
    // Text conversion runs on one thread at a time per tree; the lock only serializes the
    // database's lazy indexing and caches. simulation-safe: no switch points inside.
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for FontDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontDb").finish_non_exhaustive()
    }
}

impl FontDb {
    /// Wrap a database.
    #[must_use]
    pub const fn new(db: FontDatabase) -> Self {
        Self {
            inner: Mutex::new(Inner {
                db,
                loaded: BTreeMap::new(),
            }),
        }
    }

    /// A database holding only BMUX's bundled diagram font, used for every generic family
    /// (no system font scanning).
    #[must_use]
    pub fn diagram() -> Self {
        let mut db = FontDatabase::new();
        db.load_font_data(bmux_fonts::DIAGRAM_FONT.to_vec());
        let family = vec![bmux_fonts::DIAGRAM_FONT_FAMILY.to_owned()];
        for generic in [
            Family::Serif,
            Family::SansSerif,
            Family::Monospace,
            Family::Cursive,
            Family::Fantasy,
            Family::SystemUi,
        ] {
            db.set_generic_families(&generic, family.clone());
        }
        Self::new(db)
    }

    fn load(inner: &mut Inner, id: FaceId) -> Option<FontData> {
        if let Some(d) = inner.loaded.get(&id) {
            return Some(d.clone());
        }
        let (data, index) = inner.db.face_data(id)?;
        let d = FontData { data, index };
        inner.loaded.insert(id, d.clone());
        Some(d)
    }
}

impl FontResolver for FontDb {
    fn select(&self, query: &FontQuery) -> Option<FontData> {
        let mut inner = self.inner.lock().ok()?;
        let id = inner.db.query(query)?;
        let data = Self::load(&mut inner, id);
        drop(inner);
        data
    }

    fn fallback(&self, ch: char, query: &FontQuery) -> Option<FontData> {
        let mut inner = self.inner.lock().ok()?;
        let id = inner.db.fallback(ch, query)?;
        let data = Self::load(&mut inner, id);
        drop(inner);
        data
    }
}
