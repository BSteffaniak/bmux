//! The page font system every text path shares: the platform's fonts (CSS font matching
//! with per-character fallback) plus BMUX's bundled diagram face, which also answers when
//! nothing else matches.
//!
//! Layout's script geometry (`native::fonts`), SVG text (`bmux_svg`), canvas text
//! (`bmux_canvas`) and script text measurement (`text_metrics`: canvas `measureText`, SVG
//! `getBBox` and `getComputedTextLength`) all select faces here, so text a script measures
//! is set in the face that is painted, and labels libraries such as D3 or Mermaid lay out
//! fit the space they reserved.
//!
//! The database is built once per process (scanning the platform font directories);
//! selections are cached.

// Each backend uses part of this: SVG text alone does not measure, layout alone does not
// fall back per character.
#![cfg_attr(
    not(all(any(feature = "bmux_js", feature = "quickjs"), feature = "svg-raster")),
    allow(dead_code)
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use bmux_fonts::system::{FaceId, Family, FontDatabase, FontQuery};

/// A face: SFNT data and its index in a collection.
#[derive(Debug, Clone)]
pub struct FaceData {
    /// The font data.
    pub data: Arc<[u8]>,
    /// The face index.
    pub index: u32,
}

struct Inner {
    database: FontDatabase,
    selected: BTreeMap<String, Option<FaceId>>,
    loaded: BTreeMap<FaceId, FaceData>,
}

/// The process's page fonts.
pub struct PageFonts {
    // The lock only serializes the database's lazy indexing and caches.
    inner: Mutex<Inner>,
    bundled: FaceData,
}

impl std::fmt::Debug for PageFonts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageFonts").finish_non_exhaustive()
    }
}

/// The page fonts, built on first use.
pub fn page_fonts() -> &'static PageFonts {
    static FONTS: OnceLock<PageFonts> = OnceLock::new();
    FONTS.get_or_init(|| {
        let mut database = FontDatabase::new();
        database.load_system_fonts();
        let bundled: Arc<[u8]> = Arc::from(bmux_fonts::DIAGRAM_FONT);
        database.load_font_data(Arc::clone(&bundled));
        PageFonts {
            inner: Mutex::new(Inner {
                database,
                selected: BTreeMap::new(),
                loaded: BTreeMap::new(),
            }),
            bundled: FaceData {
                data: bundled,
                index: 0,
            },
        }
    })
}

impl PageFonts {
    /// Finds the platform's fonts and reads the usual ones, before the first page needs them.
    pub fn prepare(&self) {
        for family in [Family::Serif, Family::SansSerif, Family::Monospace] {
            let query = FontQuery {
                families: vec![family],
                ..FontQuery::default()
            };
            drop(self.select(&query));
        }
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn load(inner: &mut Inner, id: FaceId) -> Option<FaceData> {
        if let Some(face) = inner.loaded.get(&id) {
            return Some(face.clone());
        }
        let (data, index) = inner.database.face_data(id)?;
        let face = FaceData { data, index };
        inner.loaded.insert(id, face.clone());
        Some(face)
    }

    /// The face for `query` (the first of its families that matches, then the browser
    /// default `serif`), or the bundled face when the platform has none.
    #[must_use]
    pub fn select(&self, query: &FontQuery) -> FaceData {
        let mut query = query.clone();
        // Browsers fall back to their default (serif) family.
        query.families.push(Family::Serif);
        let key = format!("{query:?}");
        let mut inner = self.inner();
        let state = &mut *inner;
        let id = *state
            .selected
            .entry(key)
            .or_insert_with(|| state.database.query(&query));
        let face = id.and_then(|id| Self::load(&mut inner, id));
        drop(inner);
        face.unwrap_or_else(|| self.bundled.clone())
    }

    /// A face covering `ch` when the selected one does not, preferring faces close to
    /// `query`.
    #[must_use]
    pub fn fallback(&self, ch: char, query: &FontQuery) -> Option<FaceData> {
        let mut inner = self.inner();
        let id = inner.database.fallback(ch, query)?;
        let face = Self::load(&mut inner, id);
        drop(inner);
        face
    }

    /// The bundled diagram face.
    #[must_use]
    pub fn bundled(&self) -> FaceData {
        self.bundled.clone()
    }
}

/// `bmux_svg` text through the page fonts.
#[cfg(feature = "svg-raster")]
#[derive(Debug, Clone, Copy, Default)]
pub struct SvgFonts;

#[cfg(feature = "svg-raster")]
impl bmux_svg::FontResolver for SvgFonts {
    fn select(&self, query: &FontQuery) -> Option<bmux_svg::FontData> {
        let face = page_fonts().select(query);
        Some(bmux_svg::FontData {
            data: face.data,
            index: face.index,
        })
    }

    fn fallback(&self, ch: char, query: &FontQuery) -> Option<bmux_svg::FontData> {
        page_fonts()
            .fallback(ch, query)
            .map(|face| bmux_svg::FontData {
                data: face.data,
                index: face.index,
            })
    }
}

/// `bmux_canvas` text through the page fonts.
#[cfg(all(feature = "canvas", any(feature = "bmux_js", feature = "quickjs")))]
#[derive(Debug, Clone, Copy, Default)]
pub struct CanvasFonts;

#[cfg(all(feature = "canvas", any(feature = "bmux_js", feature = "quickjs")))]
impl CanvasFonts {
    fn query(font: &bmux_canvas::text::Font) -> FontQuery {
        use bmux_canvas::text::Family as CanvasFamily;
        FontQuery {
            families: font
                .families
                .iter()
                .map(|family| match family {
                    CanvasFamily::Named(name) => Family::Name(name.clone()),
                    CanvasFamily::Generic(name) => Family::parse(name),
                })
                .collect(),
            weight: font.weight,
            stretch: font.stretch,
            style: match font.style {
                bmux_canvas::text::FontStyle::Normal => bmux_fonts::system::Style::Normal,
                bmux_canvas::text::FontStyle::Italic => bmux_fonts::system::Style::Italic,
                bmux_canvas::text::FontStyle::Oblique(_) => bmux_fonts::system::Style::Oblique,
            },
        }
    }
}

#[cfg(all(feature = "canvas", any(feature = "bmux_js", feature = "quickjs")))]
impl bmux_canvas::text::FontProvider for CanvasFonts {
    fn resolve(&self, font: &bmux_canvas::text::Font) -> Option<bmux_canvas::text::FontData> {
        let face = page_fonts().select(&Self::query(font));
        Some(bmux_canvas::text::FontData {
            data: face.data,
            index: face.index,
        })
    }

    fn fallback(
        &self,
        font: &bmux_canvas::text::Font,
        ch: char,
    ) -> Option<bmux_canvas::text::FontData> {
        page_fonts()
            .fallback(ch, &Self::query(font))
            .map(|face| bmux_canvas::text::FontData {
                data: face.data,
                index: face.index,
            })
    }
}
