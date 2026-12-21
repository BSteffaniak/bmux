//! Real font metrics for script geometry: each style's font is matched in the system font
//! database (CSS Fonts 4 matching over the platform's fonts, generic families mapped as
//! browsers do), and text is measured and shaped with it through `bmux_text`, so
//! `getBoundingClientRect` widths and `line-height: normal` follow the fonts a browser on
//! this machine would use.
//!
//! Faces come from the page fonts (`crate::fonts`), which SVG, canvas and script text
//! measurement share. Matched faces are parsed once and kept for the process (their data is
//! leaked into `'static`: the set of faces pages ask for is small). Without system fonts the
//! bundled diagram face measures everything.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Mutex, OnceLock, PoisonError};

use bmux_css::properties::ComputedValues;
use bmux_css::properties::values::{FontFamily, FontStyle, GenericFamily};
use bmux_fonts::Face;
use bmux_fonts::system::{Family, FontQuery, Style};
use bmux_fonts::text::TextFace;
use bmux_layout::text::{FontMetrics, TextMeasurer, TextSegment};
use bmux_layout::text_engine::{ShapeCache, TextEngineMeasurer};

/// Text faces parsed from the page fonts, by font data and index.
fn text_faces() -> &'static Mutex<BTreeMap<(usize, u32), &'static TextFace<'static>>> {
    static FACES: OnceLock<Mutex<BTreeMap<(usize, u32), &'static TextFace<'static>>>> =
        OnceLock::new();
    FACES.get_or_init(|| Mutex::new(BTreeMap::new()))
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

/// A face's identity: its font data and index.
type FaceKey = (usize, u32);

/// What selects a style's face: font families, weight, stretch and style.
type QueryKey = (String, u32, u32, u8);

fn query_key(style: &ComputedValues) -> QueryKey {
    let inherited = &style.inherited;
    let mut families = String::new();
    for family in inherited.font_family.0.iter() {
        match family {
            FontFamily::Named(name) => {
                families.push('"');
                families.push_str(name.as_ref());
            }
            FontFamily::Generic(family) => {
                let _ = write!(families, "{family:?}");
            }
        }
        families.push(',');
    }
    let slant = match inherited.font_style {
        FontStyle::Normal => 0,
        FontStyle::Italic => 1,
        FontStyle::Oblique(_) => 2,
    };
    (
        families,
        inherited.font_weight.to_bits(),
        inherited.font_stretch.to_bits(),
        slant,
    )
}

/// The face a style's text is set in.
fn face_for(style: &ComputedValues) -> (FaceKey, &'static TextFace<'static>) {
    let inherited = &style.inherited;
    let families: Vec<Family> = inherited
        .font_family
        .0
        .iter()
        .map(|family| match family {
            FontFamily::Named(name) => Family::Name(name.to_string()),
            FontFamily::Generic(family) => generic(*family),
        })
        .collect();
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
    // The page fonts add the browser default (serif) family and the bundled fallback.
    let data = crate::fonts::page_fonts().select(&query);
    let key = (
        std::sync::Arc::as_ptr(&data.data).cast::<u8>() as usize,
        data.index,
    );
    let mut faces = text_faces().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(face) = faces.get(&key) {
        return (key, face);
    }
    // Kept for the process: faces are few and parsed views borrow their data.
    let bytes: &'static [u8] = Box::leak(data.data.to_vec().into_boxed_slice());
    let Ok(face) = Face::parse(bytes, data.index) else {
        return ((0, 0), bundled());
    };
    let face: &'static TextFace<'static> = Box::leak(Box::new(TextFace::new(face)));
    faces.insert(key, face);
    drop(faces);
    (key, face)
}

/// Words shaped with each face, shared by every page of the process (faces live as long).
fn shaped_words() -> &'static Mutex<BTreeMap<FaceKey, ShapeCache>> {
    static SHAPED: OnceLock<Mutex<BTreeMap<FaceKey, ShapeCache>>> = OnceLock::new();
    SHAPED.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// A text measurer that sets each style's text in its matched system font.
///
/// It remembers each style's face (a page keeps one across layouts); the words it shapes
/// are kept for the process.
#[derive(Debug, Default)]
pub struct SystemFontMeasurer {
    faces: RefCell<BTreeMap<QueryKey, (FaceKey, &'static TextFace<'static>)>>,
}

impl SystemFontMeasurer {
    fn with<R>(&self, style: &ComputedValues, measure: impl FnOnce(&TextEngineMeasurer) -> R) -> R {
        let query = query_key(style);
        let found = self.faces.borrow().get(&query).copied();
        let (key, face) = found.unwrap_or_else(|| {
            let found = face_for(style);
            self.faces.borrow_mut().insert(query, found);
            found
        });
        let mut shaped = shaped_words()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cache = shaped.entry(key).or_default();
        let measured = measure(&TextEngineMeasurer::with_cache(face, cache));
        drop(shaped);
        measured
    }
}

impl TextMeasurer for SystemFontMeasurer {
    fn metrics(&self, style: &ComputedValues) -> FontMetrics {
        // Browsers round the ascent, descent and line gap to whole pixels before adding
        // them up for `line-height: normal`.
        let mut metrics = self.with(style, |measurer| measurer.metrics(style));
        metrics.ascent = metrics.ascent.round();
        metrics.descent = metrics.descent.round();
        metrics.line_gap = metrics.line_gap.round();
        metrics
    }

    fn segments(&self, text: &str, style: &ComputedValues, out: &mut Vec<TextSegment>) {
        self.with(style, |measurer| measurer.segments(text, style, out));
    }

    fn clusters(&self, text: &str, style: &ComputedValues, out: &mut Vec<(usize, f32)>) {
        self.with(style, |measurer| measurer.clusters(text, style, out));
    }

    fn bidi_levels(&self, text: &str, rtl: bool) -> Option<Vec<u8>> {
        TextEngineMeasurer::new(bundled()).bidi_levels(text, rtl)
    }

    fn width(&self, text: &str, style: &ComputedValues) -> f32 {
        self.with(style, |measurer| measurer.width(text, style))
    }
}
