//! Real font metrics for script geometry: each style's font is matched in the system font
//! database (CSS Fonts 4 matching over the platform's fonts, generic families mapped as
//! browsers do), and text is measured and shaped with it through `bmux_text`, so
//! `getBoundingClientRect` widths and `line-height: normal` follow the fonts a browser on
//! this machine would use.
//!
//! The database is loaded once per process. Matched faces are parsed once and kept for the
//! process (their data is leaked into `'static`: the set of faces pages ask for is small).
//! Without system fonts the bundled diagram face measures everything.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use bmux_css::properties::ComputedValues;
use bmux_css::properties::values::{FontFamily, FontStyle, GenericFamily};
use bmux_fonts::Face;
use bmux_fonts::system::{FaceId, Family, FontDatabase, FontQuery, Style};
use bmux_fonts::text::TextFace;
use bmux_layout::text::{FontMetrics, TextMeasurer, TextSegment};
use bmux_layout::text_engine::TextEngineMeasurer;

struct Registry {
    database: FontDatabase,
    faces: BTreeMap<FaceId, &'static TextFace<'static>>,
    queries: BTreeMap<String, Option<FaceId>>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut database = FontDatabase::new();
        database.load_system_fonts();
        Mutex::new(Registry {
            database,
            faces: BTreeMap::new(),
            queries: BTreeMap::new(),
        })
    })
}

fn bundled() -> &'static TextFace<'static> {
    static BUNDLED: OnceLock<TextFace<'static>> = OnceLock::new();
    BUNDLED.get_or_init(|| {
        TextFace::new(
            Face::parse(bmux_fonts::DIAGRAM_FONT, 0).expect("the bundled diagram font parses"),
        )
    })
}

const fn generic(family: GenericFamily) -> Family {
    match family {
        GenericFamily::Serif | GenericFamily::UiSerif | GenericFamily::Fangsong => Family::Serif,
        GenericFamily::Monospace | GenericFamily::UiMonospace => Family::Monospace,
        GenericFamily::Cursive => Family::Cursive,
        GenericFamily::Fantasy => Family::Fantasy,
        GenericFamily::SystemUi => Family::SystemUi,
        GenericFamily::Emoji => Family::Emoji,
        GenericFamily::Math => Family::Math,
        GenericFamily::SansSerif | GenericFamily::UiSansSerif | GenericFamily::UiRounded => {
            Family::SansSerif
        }
    }
}

/// The face a style's text is set in.
fn face_for(style: &ComputedValues) -> &'static TextFace<'static> {
    let inherited = &style.inherited;
    let mut families: Vec<Family> = inherited
        .font_family
        .0
        .iter()
        .map(|family| match family {
            FontFamily::Named(name) => Family::Name(name.to_string()),
            FontFamily::Generic(family) => generic(*family),
        })
        .collect();
    // Browsers fall back to their default (serif) family.
    families.push(Family::Serif);
    let query = FontQuery {
        families,
        weight: inherited.font_weight,
        stretch: inherited.font_stretch,
        style: match inherited.font_style {
            FontStyle::Normal => Style::Normal,
            FontStyle::Italic => Style::Italic,
            FontStyle::Oblique(_) => Style::Oblique,
        },
    };
    let key = format!("{query:?}");
    let mut registry = registry().lock().unwrap_or_else(PoisonError::into_inner);
    let state = &mut *registry;
    let id = *state
        .queries
        .entry(key)
        .or_insert_with(|| state.database.query(&query));
    let Some(id) = id else {
        return bundled();
    };
    if let Some(face) = registry.faces.get(&id) {
        return face;
    }
    let Some((data, index)) = registry.database.face_data(id) else {
        return bundled();
    };
    // Kept for the process: faces are few and parsed views borrow their data.
    let data: &'static [u8] = Box::leak(data.to_vec().into_boxed_slice());
    let Ok(face) = Face::parse(data, index) else {
        return bundled();
    };
    let face: &'static TextFace<'static> = Box::leak(Box::new(TextFace::new(face)));
    registry.faces.insert(id, face);
    face
}

/// A text measurer that sets each style's text in its matched system font.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemFontMeasurer;

impl SystemFontMeasurer {
    fn measurer(style: &ComputedValues) -> TextEngineMeasurer<'static> {
        TextEngineMeasurer::new(face_for(style))
    }
}

impl TextMeasurer for SystemFontMeasurer {
    fn metrics(&self, style: &ComputedValues) -> FontMetrics {
        // Browsers round the ascent, descent and line gap to whole pixels before adding
        // them up for `line-height: normal`.
        let mut metrics = Self::measurer(style).metrics(style);
        metrics.ascent = metrics.ascent.round();
        metrics.descent = metrics.descent.round();
        metrics.line_gap = metrics.line_gap.round();
        metrics
    }

    fn segments(&self, text: &str, style: &ComputedValues, out: &mut Vec<TextSegment>) {
        Self::measurer(style).segments(text, style, out);
    }

    fn clusters(&self, text: &str, style: &ComputedValues, out: &mut Vec<(usize, f32)>) {
        Self::measurer(style).clusters(text, style, out);
    }

    fn bidi_levels(&self, text: &str, rtl: bool) -> Option<Vec<u8>> {
        TextEngineMeasurer::new(bundled()).bidi_levels(text, rtl)
    }

    fn width(&self, text: &str, style: &ComputedValues) -> f32 {
        Self::measurer(style).width(text, style)
    }
}
