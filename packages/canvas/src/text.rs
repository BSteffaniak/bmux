//! Text: the `font` attribute (CSS font shorthand through `bmux_css`), font resolution
//! through a [`FontProvider`] (`bmux_fonts` faces), shaping, glyph outlines and
//! `TextMetrics`.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
#[cfg(feature = "system")]
use std::sync::Mutex;

use bmux_css::properties::keywords::FontVariantCaps;
use bmux_css::properties::values::{
    FontFamily, FontSize, FontStyle as CssFontStyle, GenericFamily,
};
use bmux_css::properties::{PropertyDeclaration, PropertyDeclarationBlock};
use bmux_css::values::length::{ClampMode, FontMetrics as CssFontMetrics, LengthContext};
use bmux_fonts::shape::{Feature, Script, shape_directed};
use bmux_fonts::{Face, OutlineSink};

use crate::matrix::Matrix;
use crate::path::Path2D;

/// `font-style` of a canvas font.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum FontStyle {
    /// Upright.
    #[default]
    Normal,
    /// Italic.
    Italic,
    /// Oblique with an angle in degrees.
    Oblique(f32),
}

/// A family in a canvas font's family list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Family {
    /// A named family.
    Named(String),
    /// A generic family keyword (`serif`, `sans-serif`, `monospace`, ...).
    Generic(String),
}

/// The parsed value of the `font` attribute.
#[derive(Debug, Clone, PartialEq)]
pub struct Font {
    /// Style.
    pub style: FontStyle,
    /// Whether `small-caps` was given.
    pub small_caps: bool,
    /// Weight (1..=1000).
    pub weight: f32,
    /// Stretch as a percentage.
    pub stretch: f32,
    /// Size in CSS px.
    pub size: f64,
    /// Families in preference order.
    pub families: Vec<Family>,
}

impl Default for Font {
    /// `10px sans-serif`, the initial canvas font.
    fn default() -> Self {
        Self {
            style: FontStyle::Normal,
            small_caps: false,
            weight: 400.0,
            stretch: 100.0,
            size: 10.0,
            families: vec![Family::Generic("sans-serif".into())],
        }
    }
}

const STRETCH_KEYWORDS: [(f32, &str); 9] = [
    (50.0, "ultra-condensed"),
    (62.5, "extra-condensed"),
    (75.0, "condensed"),
    (87.5, "semi-condensed"),
    (100.0, "normal"),
    (112.5, "semi-expanded"),
    (125.0, "expanded"),
    (150.0, "extra-expanded"),
    (200.0, "ultra-expanded"),
];

const fn generic_name(family: GenericFamily) -> &'static str {
    match family {
        GenericFamily::Serif => "serif",
        GenericFamily::SansSerif => "sans-serif",
        GenericFamily::Monospace => "monospace",
        GenericFamily::Cursive => "cursive",
        GenericFamily::Fantasy => "fantasy",
        GenericFamily::SystemUi => "system-ui",
        GenericFamily::UiSerif => "ui-serif",
        GenericFamily::UiSansSerif => "ui-sans-serif",
        GenericFamily::UiMonospace => "ui-monospace",
        GenericFamily::UiRounded => "ui-rounded",
        GenericFamily::Math => "math",
        GenericFamily::Emoji => "emoji",
        GenericFamily::Fangsong => "fangsong",
    }
}

fn format_number(value: f64) -> String {
    let text = format!("{value:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" {
        "0".into()
    } else {
        text.to_owned()
    }
}

impl Font {
    /// Parse a CSS `font` shorthand value as the `font` attribute does: CSS-wide keywords
    /// and `var()` are rejected, relative sizes resolve against 10px.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let declarations = PropertyDeclarationBlock::parse_property("font", text)?;
        let parent = 10.0f32;
        let context = LengthContext {
            font: CssFontMetrics::approximate(f64::from(parent)),
            root_font: CssFontMetrics::approximate(16.0),
            viewport_width: 0.0,
            viewport_height: 0.0,
            vertical: false,
            container: None,
        };
        let mut font = Self::default();
        let mut have_size = false;
        let mut have_family = false;
        for declaration in declarations {
            match declaration {
                PropertyDeclaration::WithVariables(..) => return None,
                PropertyDeclaration::FontStyle(style) => {
                    font.style = match style {
                        CssFontStyle::Normal => FontStyle::Normal,
                        CssFontStyle::Italic => FontStyle::Italic,
                        CssFontStyle::Oblique(angle) => FontStyle::Oblique(angle),
                    };
                }
                PropertyDeclaration::FontVariantCaps(caps) => {
                    font.small_caps = caps == FontVariantCaps::SmallCaps;
                }
                PropertyDeclaration::FontWeight(weight) => font.weight = weight.compute(400.0),
                PropertyDeclaration::FontStretch(stretch) => font.stretch = stretch,
                PropertyDeclaration::FontSize(size) => {
                    have_size = true;
                    font.size = f64::from(match size {
                        FontSize::Keyword(scale) => scale * 16.0,
                        FontSize::Larger => parent * 1.2,
                        FontSize::Smaller => parent / 1.2,
                        FontSize::LengthPercentage(lp) => {
                            lp.compute(&context, ClampMode::NonNegative).resolve(parent)
                        }
                    });
                }
                PropertyDeclaration::FontFamily(list) => {
                    have_family = true;
                    font.families = list
                        .0
                        .iter()
                        .map(|family| match family {
                            FontFamily::Named(name) => Family::Named(name.to_string()),
                            FontFamily::Generic(generic) => {
                                Family::Generic(generic_name(*generic).into())
                            }
                        })
                        .collect();
                }
                // Shorthand expansion resets the longhands it does not set to `initial`
                // (CSS-wide declarations); a CSS-wide keyword as the whole value leaves size
                // and family unset.
                _ => {}
            }
        }
        (have_size && have_family && font.size.is_finite()).then_some(font)
    }

    /// The serialization the `font` attribute returns (no line height; defaults omitted).
    #[must_use]
    pub fn serialize(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        match self.style {
            FontStyle::Normal => {}
            FontStyle::Italic => parts.push("italic".into()),
            FontStyle::Oblique(angle) if (angle - 14.0).abs() < f32::EPSILON => {
                parts.push("oblique".into());
            }
            FontStyle::Oblique(angle) => {
                parts.push(format!("oblique {}deg", format_number(f64::from(angle))));
            }
        }
        if self.small_caps {
            parts.push("small-caps".into());
        }
        if (self.weight - 400.0).abs() > f32::EPSILON {
            if (self.weight - 700.0).abs() < f32::EPSILON {
                parts.push("bold".into());
            } else {
                parts.push(format_number(f64::from(self.weight)));
            }
        }
        if (self.stretch - 100.0).abs() > f32::EPSILON {
            match STRETCH_KEYWORDS
                .iter()
                .find(|(v, _)| (v - self.stretch).abs() < f32::EPSILON)
            {
                Some((_, name)) => parts.push((*name).into()),
                None => parts.push(format!("{}%", format_number(f64::from(self.stretch)))),
            }
        }
        parts.push(format!("{}px", format_number(self.size)));
        let families: Vec<String> = self
            .families
            .iter()
            .map(|family| match family {
                Family::Generic(name) => name.clone(),
                Family::Named(name) => format!("\"{}\"", name.replace('"', "\\\"")),
            })
            .collect();
        parts.push(families.join(", "));
        parts.join(" ")
    }
}

/// SFNT data for one face.
#[derive(Clone, PartialEq, Eq)]
pub struct FontData {
    /// SFNT bytes.
    pub data: Arc<[u8]>,
    /// Collection index.
    pub index: u32,
}

impl fmt::Debug for FontData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FontData")
            .field("len", &self.data.len())
            .field("index", &self.index)
            .finish()
    }
}

/// Resolves canvas fonts to faces.
pub trait FontProvider: Send + Sync + fmt::Debug {
    /// The face for `font` (the first family that matches, per CSS font matching).
    fn resolve(&self, font: &Font) -> Option<FontData>;

    /// A face that covers `ch` when the primary face does not.
    fn fallback(&self, _font: &Font, _ch: char) -> Option<FontData> {
        None
    }
}

/// The bundled diagram face for every font (deterministic; the default provider).
#[derive(Debug, Clone, Copy, Default)]
pub struct BundledFonts;

impl FontProvider for BundledFonts {
    fn resolve(&self, _font: &Font) -> Option<FontData> {
        Some(FontData {
            data: Arc::from(bmux_fonts::DIAGRAM_FONT),
            index: 0,
        })
    }
}

/// Faces registered by family name (as `@font-face` or `FontFace` would add them), falling
/// back to another provider.
#[derive(Debug)]
pub struct FontSet {
    families: BTreeMap<String, Vec<(FontData, f32, bool)>>,
    fallback: Arc<dyn FontProvider>,
}

impl FontSet {
    /// An empty set falling back to `fallback`.
    #[must_use]
    pub fn new(fallback: Arc<dyn FontProvider>) -> Self {
        Self {
            families: BTreeMap::new(),
            fallback,
        }
    }

    /// Register `data` as `family` with a weight and italic flag.
    pub fn register(&mut self, family: &str, data: FontData, weight: f32, italic: bool) {
        self.families
            .entry(family.to_ascii_lowercase())
            .or_default()
            .push((data, weight, italic));
    }
}

impl FontProvider for FontSet {
    fn resolve(&self, font: &Font) -> Option<FontData> {
        let italic = !matches!(font.style, FontStyle::Normal);
        for family in &font.families {
            let name = match family {
                Family::Named(name) | Family::Generic(name) => name.to_ascii_lowercase(),
            };
            if let Some(faces) = self.families.get(&name) {
                let best = faces.iter().min_by(|a, b| {
                    let score =
                        |f: &(FontData, f32, bool)| (f.2 != italic, (f.1 - font.weight).abs());
                    let (ia, wa) = score(a);
                    let (ib, wb) = score(b);
                    ia.cmp(&ib).then(wa.total_cmp(&wb))
                });
                if let Some((data, _, _)) = best {
                    return Some(data.clone());
                }
            }
        }
        self.fallback.resolve(font)
    }

    fn fallback(&self, font: &Font, ch: char) -> Option<FontData> {
        self.fallback.fallback(font, ch)
    }
}

/// System fonts through `bmux_fonts::system::FontDatabase` (CSS font matching and
/// per-character fallback).
#[cfg(feature = "system")]
pub struct SystemFonts {
    database: Mutex<bmux_fonts::system::FontDatabase>,
    cache: Mutex<BTreeMap<usize, FontData>>,
}

#[cfg(feature = "system")]
impl fmt::Debug for SystemFonts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SystemFonts").finish_non_exhaustive()
    }
}

#[cfg(feature = "system")]
impl SystemFonts {
    /// Scan the platform font directories.
    #[must_use]
    pub fn load() -> Self {
        let mut database = bmux_fonts::system::FontDatabase::new();
        database.load_system_fonts();
        Self::from_database(database)
    }

    /// Use an existing database.
    #[must_use]
    pub const fn from_database(database: bmux_fonts::system::FontDatabase) -> Self {
        Self {
            database: Mutex::new(database),
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    fn query(font: &Font) -> bmux_fonts::system::FontQuery {
        use bmux_fonts::system::{Family as SysFamily, FontQuery, Style};
        FontQuery {
            families: font
                .families
                .iter()
                .map(|family| match family {
                    Family::Named(name) => SysFamily::Name(name.clone()),
                    Family::Generic(name) => SysFamily::parse(name),
                })
                .collect(),
            weight: font.weight,
            stretch: font.stretch,
            style: match font.style {
                FontStyle::Normal => Style::Normal,
                FontStyle::Italic => Style::Italic,
                FontStyle::Oblique(_) => Style::Oblique,
            },
        }
    }

    fn data(&self, id: bmux_fonts::system::FaceId) -> Option<FontData> {
        if let Some(data) = self.cache.lock().ok()?.get(&id.0) {
            return Some(data.clone());
        }
        let (data, index) = self.database.lock().ok()?.face_data(id)?;
        let data = FontData { data, index };
        self.cache.lock().ok()?.insert(id.0, data.clone());
        Some(data)
    }
}

#[cfg(feature = "system")]
impl FontProvider for SystemFonts {
    fn resolve(&self, font: &Font) -> Option<FontData> {
        let id = self.database.lock().ok()?.query(&Self::query(font))?;
        self.data(id)
    }

    fn fallback(&self, font: &Font, ch: char) -> Option<FontData> {
        let id = self
            .database
            .lock()
            .ok()?
            .fallback(ch, &Self::query(font))?;
        self.data(id)
    }
}

/// `textAlign`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAlign {
    /// `start`.
    #[default]
    Start,
    /// `end`.
    End,
    /// `left`.
    Left,
    /// `right`.
    Right,
    /// `center`.
    Center,
}

impl TextAlign {
    /// Parse the IDL value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "start" => Self::Start,
            "end" => Self::End,
            "left" => Self::Left,
            "right" => Self::Right,
            "center" => Self::Center,
            _ => return None,
        })
    }

    /// The IDL value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::End => "end",
            Self::Left => "left",
            Self::Right => "right",
            Self::Center => "center",
        }
    }
}

/// `textBaseline`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextBaseline {
    /// `top`.
    Top,
    /// `hanging`.
    Hanging,
    /// `middle`.
    Middle,
    /// `alphabetic`.
    #[default]
    Alphabetic,
    /// `ideographic`.
    Ideographic,
    /// `bottom`.
    Bottom,
}

impl TextBaseline {
    /// Parse the IDL value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "top" => Self::Top,
            "hanging" => Self::Hanging,
            "middle" => Self::Middle,
            "alphabetic" => Self::Alphabetic,
            "ideographic" => Self::Ideographic,
            "bottom" => Self::Bottom,
            _ => return None,
        })
    }

    /// The IDL value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Hanging => "hanging",
            Self::Middle => "middle",
            Self::Alphabetic => "alphabetic",
            Self::Ideographic => "ideographic",
            Self::Bottom => "bottom",
        }
    }
}

/// `direction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Direction {
    /// `ltr`.
    Ltr,
    /// `rtl`.
    Rtl,
    /// `inherit` (left-to-right for canvases outside a document).
    #[default]
    Inherit,
}

impl Direction {
    /// Parse the IDL value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "ltr" => Self::Ltr,
            "rtl" => Self::Rtl,
            "inherit" => Self::Inherit,
            _ => return None,
        })
    }

    /// The IDL value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ltr => "ltr",
            Self::Rtl => "rtl",
            Self::Inherit => "inherit",
        }
    }

    /// Whether text runs right to left.
    #[must_use]
    pub const fn is_rtl(self) -> bool {
        matches!(self, Self::Rtl)
    }
}

/// `fontKerning`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontKerning {
    /// `auto`.
    #[default]
    Auto,
    /// `normal`.
    Normal,
    /// `none`.
    None,
}

impl FontKerning {
    /// Parse the IDL value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "auto" => Self::Auto,
            "normal" => Self::Normal,
            "none" => Self::None,
            _ => return None,
        })
    }

    /// The IDL value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Normal => "normal",
            Self::None => "none",
        }
    }
}

/// `TextMetrics`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TextMetrics {
    /// Advance width.
    pub width: f64,
    /// Distance from the alignment point to the left of the ink bounds (positive leftward).
    pub actual_bounding_box_left: f64,
    /// Distance from the alignment point to the right of the ink bounds.
    pub actual_bounding_box_right: f64,
    /// Distance from the baseline to the top of the font's ascent.
    pub font_bounding_box_ascent: f64,
    /// Distance from the baseline to the bottom of the font's descent.
    pub font_bounding_box_descent: f64,
    /// Distance from the baseline to the top of the ink bounds.
    pub actual_bounding_box_ascent: f64,
    /// Distance from the baseline to the bottom of the ink bounds.
    pub actual_bounding_box_descent: f64,
    /// Distance from the baseline to the top of the em square.
    pub em_height_ascent: f64,
    /// Distance from the baseline to the bottom of the em square.
    pub em_height_descent: f64,
    /// Distance from the baseline to the hanging baseline.
    pub hanging_baseline: f64,
    /// Distance from the baseline to the alphabetic baseline.
    pub alphabetic_baseline: f64,
    /// Distance from the baseline to the ideographic baseline.
    pub ideographic_baseline: f64,
}

/// Text attributes that shape layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TextStyle {
    pub align: TextAlign,
    pub baseline: TextBaseline,
    pub direction: Direction,
    pub letter_spacing: f64,
    pub word_spacing: f64,
    pub kerning: FontKerning,
}

/// A glyph positioned in text space (px, y down, alignment point at the origin).
#[derive(Debug, Clone, Copy)]
struct PlacedGlyph {
    face: usize,
    glyph: u16,
    x: f64,
    y: f64,
}

/// Shaped and positioned text.
#[derive(Debug, Default)]
pub(crate) struct TextLayout {
    faces: Vec<FontData>,
    glyphs: Vec<PlacedGlyph>,
    scales: Vec<f64>,
    /// Total advance.
    pub width: f64,
    /// Font ascent / descent of the primary face in px (descent positive).
    ascent: f64,
    descent: f64,
    em_ascent: f64,
    em_descent: f64,
    /// Hanging baseline above the alphabetic one, px.
    hanging: f64,
    /// Ideographic baseline below the alphabetic one, px (positive downward).
    ideographic: f64,
}

fn script_of(ch: char) -> Option<Script> {
    let c = u32::from(ch);
    Some(match c {
        0x0590..=0x05FF | 0xFB1D..=0xFB4F => Script::HEBREW,
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => {
            Script::ARABIC
        }
        0x0700..=0x074F => Script::SYRIAC,
        0x0370..=0x03FF | 0x1F00..=0x1FFF => Script::GREEK,
        0x0400..=0x052F => Script::CYRILLIC,
        0x3040..=0x309F => Script::HIRAGANA,
        0x30A0..=0x30FF => Script::KATAKANA,
        0xAC00..=0xD7AF | 0x1100..=0x11FF => Script::HANGUL,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF => Script::HAN,
        _ if ch.is_alphabetic() => Script::LATIN,
        _ => return None,
    })
}

/// Replace the space characters of the HTML Standard with U+0020.
fn prepare(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\t' | '\n' | '\u{c}' | '\r' => ' ',
            other => other,
        })
        .collect()
}

impl TextLayout {
    /// Shape `text` with `font`.
    #[allow(clippy::cast_precision_loss, clippy::too_many_lines)] // Font units are small.
    pub(crate) fn new(
        text: &str,
        font: &Font,
        style: &TextStyle,
        provider: &dyn FontProvider,
    ) -> Self {
        let text = prepare(text);
        let Some(primary) = provider.resolve(font) else {
            return Self::default();
        };
        let mut layout = Self {
            faces: vec![primary.clone()],
            ..Self::default()
        };
        let Ok(face) = Face::parse(&primary.data, primary.index) else {
            return Self::default();
        };
        let metrics = face.metrics();
        let upem = f64::from(metrics.units_per_em.max(1));
        let scale = font.size / upem;
        layout.ascent = f64::from(metrics.ascent) * scale;
        layout.descent = -f64::from(metrics.descent) * scale;
        let (hang, ideo) = base_baselines(&face);
        layout.hanging = hang.map_or(layout.ascent * 0.8, |v| v * scale);
        layout.ideographic = ideo.map_or(layout.descent, |v| -v * scale);
        let total = layout.ascent + layout.descent;
        if total > 0.0 {
            layout.em_ascent = font.size * layout.ascent / total;
            layout.em_descent = font.size * layout.descent / total;
        } else {
            layout.em_ascent = font.size * 0.8;
            layout.em_descent = font.size * 0.2;
        }
        // Split into runs by face (fallback for uncovered characters).
        let mut runs: Vec<(usize, String)> = Vec::new();
        for ch in text.chars() {
            let index = if face.glyph_index(ch) == 0
                && !ch.is_whitespace()
                && let Some(data) = provider.fallback(font, ch)
            {
                if let Some(i) = layout.faces.iter().position(|f| *f == data) {
                    i
                } else {
                    layout.faces.push(data);
                    layout.faces.len() - 1
                }
            } else {
                0
            };
            match runs.last_mut() {
                Some((face, run)) if *face == index => run.push(ch),
                _ => runs.push((index, ch.to_string())),
            }
        }
        let rtl = style.direction.is_rtl();
        if rtl {
            runs.reverse();
        }
        let mut features = Vec::new();
        if style.kerning == FontKerning::None {
            features.push(Feature {
                tag: bmux_fonts::Tag::new(b"kern"),
                value: 0,
                start: 0,
                end: u32::MAX,
            });
        }
        let mut pen = 0.0f64;
        layout.scales = vec![0.0; layout.faces.len()];
        for (face_index, run) in runs {
            let data = layout.faces[face_index].clone();
            let Ok(run_face) = Face::parse(&data.data, data.index) else {
                continue;
            };
            let run_scale = font.size / f64::from(run_face.metrics().units_per_em.max(1));
            layout.scales[face_index] = run_scale;
            let script = run.chars().find_map(script_of).unwrap_or(Script::LATIN);
            let glyphs = shape_directed(&run, script, rtl, None, &features, &run_face);
            let mut previous_cluster = None;
            for g in &glyphs {
                let cluster_text = run
                    .get(g.cluster as usize..)
                    .and_then(|rest| rest.chars().next());
                layout.glyphs.push(PlacedGlyph {
                    face: face_index,
                    glyph: g.glyph_id,
                    x: f64::from(g.x_offset).mul_add(run_scale, pen),
                    y: -f64::from(g.y_offset) * run_scale,
                });
                pen = f64::from(g.x_advance).mul_add(run_scale, pen);
                if previous_cluster != Some(g.cluster) {
                    pen += style.letter_spacing;
                    if cluster_text == Some(' ') {
                        pen += style.word_spacing;
                    }
                }
                previous_cluster = Some(g.cluster);
            }
        }
        layout.width = pen;
        layout
    }

    /// The vertical offset (px, y down) from the anchor to the alphabetic baseline.
    pub(crate) fn baseline_shift(&self, baseline: TextBaseline) -> f64 {
        match baseline {
            TextBaseline::Alphabetic => 0.0,
            TextBaseline::Top => self.em_ascent,
            TextBaseline::Hanging => self.hanging,
            TextBaseline::Middle => (self.em_ascent - self.em_descent) / 2.0,
            TextBaseline::Ideographic => -self.ideographic,
            TextBaseline::Bottom => -self.em_descent,
        }
    }

    /// The horizontal offset from the anchor to the start of the text.
    pub(crate) const fn align_shift(style: &TextStyle, width: f64) -> f64 {
        let rtl = style.direction.is_rtl();
        match (style.align, rtl) {
            (TextAlign::Left, _) | (TextAlign::Start, false) | (TextAlign::End, true) => 0.0,
            (TextAlign::Right, _) | (TextAlign::End, false) | (TextAlign::Start, true) => -width,
            (TextAlign::Center, _) => -width / 2.0,
        }
    }

    /// The glyph outlines as a path, with the text-space to user-space matrix `m`.
    pub(crate) fn outline(&self, m: &Matrix) -> Path2D {
        let mut path = Path2D::new();
        let faces: Vec<Option<Face<'_>>> = self
            .faces
            .iter()
            .map(|d| Face::parse(&d.data, d.index).ok())
            .collect();
        for g in &self.glyphs {
            let Some(Some(face)) = faces.get(g.face) else {
                continue;
            };
            let s = self.scales.get(g.face).copied().unwrap_or(0.0);
            let glyph_matrix = m.multiply(&Matrix::new(s, 0.0, 0.0, -s, g.x, g.y));
            let mut sink = GlyphSink {
                path: &mut path,
                m: glyph_matrix,
                open: false,
            };
            face.outline(g.glyph, &mut sink);
            sink.finish();
        }
        path
    }

    /// Ink bounds `[x0, y0, x1, y1]` in text space (y down), if any glyph has ink.
    pub(crate) fn ink_bounds(&self) -> Option<[f64; 4]> {
        let path = self.outline(&Matrix::IDENTITY);
        let raster = path.to_raster(&Matrix::IDENTITY);
        raster.control_bounds().map(|b| b.map(f64::from))
    }

    /// `TextMetrics` for the layout drawn with `style`.
    pub(crate) fn metrics(&self, style: &TextStyle) -> TextMetrics {
        let shift = self.baseline_shift(style.baseline);
        let x = Self::align_shift(style, self.width);
        let (left, right, top, bottom) = self
            .ink_bounds()
            .map_or((0.0, 0.0, 0.0, 0.0), |[x0, y0, x1, y1]| (x0, x1, y0, y1));
        TextMetrics {
            width: self.width,
            actual_bounding_box_left: -(left + x),
            actual_bounding_box_right: right + x,
            font_bounding_box_ascent: self.ascent - shift,
            font_bounding_box_descent: self.descent + shift,
            actual_bounding_box_ascent: -top - shift,
            actual_bounding_box_descent: bottom + shift,
            em_height_ascent: self.em_ascent - shift,
            em_height_descent: self.em_descent + shift,
            hanging_baseline: self.hanging - shift,
            alphabetic_baseline: -shift,
            ideographic_baseline: -self.ideographic - shift,
        }
    }
}

/// The hanging and ideographic baselines from the `BASE` table (font units, relative to
/// the alphabetic baseline, y up), for the Latin script or the default one.
fn base_baselines(face: &Face<'_>) -> (Option<f64>, Option<f64>) {
    let Some(data) = face.table(bmux_fonts::Tag::new(b"BASE")) else {
        return (None, None);
    };
    let u16_at = |at: usize| -> Option<usize> {
        Some(usize::from(u16::from_be_bytes([
            *data.get(at)?,
            *data.get(at + 1)?,
        ])))
    };
    let i16_at = |at: usize| -> Option<f64> {
        Some(f64::from(i16::from_be_bytes([
            *data.get(at)?,
            *data.get(at + 1)?,
        ])))
    };
    let tag_at = |at: usize| -> Option<[u8; 4]> { data.get(at..at + 4)?.try_into().ok() };
    let parse = || -> Option<(Option<f64>, Option<f64>)> {
        let axis = u16_at(4)?;
        if axis == 0 {
            return None;
        }
        let tag_list = axis + u16_at(axis)?;
        let script_list = axis + u16_at(axis + 2)?;
        let tags: Vec<[u8; 4]> = (0..u16_at(tag_list)?)
            .map(|i| tag_at(tag_list + 2 + 4 * i))
            .collect::<Option<_>>()?;
        let scripts = u16_at(script_list)?;
        let mut chosen = None;
        for i in 0..scripts {
            let record = script_list + 2 + 6 * i;
            let tag = tag_at(record)?;
            let offset = script_list + u16_at(record + 4)?;
            if &tag == b"latn" || (chosen.is_none() && (&tag == b"DFLT" || i == 0)) {
                chosen = Some(offset);
            }
        }
        let script = chosen?;
        let values = script + u16_at(script)?;
        let count = u16_at(values + 2)?;
        let coord = |name: &[u8; 4]| -> Option<f64> {
            let index = tags.iter().position(|t| t == name)?;
            if index >= count {
                return None;
            }
            let at = values + u16_at(values + 4 + 2 * index)?;
            i16_at(at + 2)
        };
        let roman = coord(b"romn").unwrap_or(0.0);
        Some((
            coord(b"hang").map(|v| v - roman),
            coord(b"ideo").map(|v| v - roman),
        ))
    };
    parse().unwrap_or((None, None))
}

/// Writes glyph outlines (font units, y up) into a canvas path through a matrix, closing
/// each contour.
struct GlyphSink<'a> {
    path: &'a mut Path2D,
    m: Matrix,
    open: bool,
}

impl GlyphSink<'_> {
    fn finish(&mut self) {
        if self.open {
            self.path.close_path();
            self.open = false;
        }
    }
}

impl OutlineSink for GlyphSink<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.finish();
        self.path.move_to_with(&self.m, f64::from(x), f64::from(y));
        self.open = true;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to_with(&self.m, f64::from(x), f64::from(y));
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.path.quadratic_curve_to_with(
            &self.m,
            f64::from(cx),
            f64::from(cy),
            f64::from(x),
            f64::from(y),
        );
    }
    fn curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        self.path.bezier_curve_to_with(
            &self.m,
            [
                f64::from(c1x),
                f64::from(c1y),
                f64::from(c2x),
                f64::from(c2y),
                f64::from(x),
                f64::from(y),
            ],
        );
    }
    fn close(&mut self) {
        self.finish();
    }
}

/// A shared provider handle that compares by identity.
#[derive(Debug, Clone)]
pub(crate) struct ProviderHandle(pub Arc<dyn FontProvider>);

impl Default for ProviderHandle {
    fn default() -> Self {
        Self(Arc::new(BundledFonts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_serializes_fonts() {
        let f = Font::parse("20px serif").unwrap();
        assert_eq!(f.size, 20.0);
        assert_eq!(f.serialize(), "20px serif");
        let f = Font::parse("italic small-caps bold 2em/3 'Times New Roman', monospace").unwrap();
        assert_eq!(f.size, 20.0);
        assert_eq!(
            f.serialize(),
            "italic small-caps bold 20px \"Times New Roman\", monospace"
        );
        assert_eq!(Font::parse("50% sans-serif").unwrap().size, 5.0);
        assert!(Font::parse("inherit").is_none());
        assert!(Font::parse("20px").is_none());
        assert!(Font::parse("var(--x)").is_none());
        assert_eq!(Font::default().serialize(), "10px sans-serif");
    }

    #[test]
    fn lays_out_and_measures_text() {
        let style = TextStyle {
            align: TextAlign::Start,
            baseline: TextBaseline::Alphabetic,
            direction: Direction::Ltr,
            letter_spacing: 0.0,
            word_spacing: 0.0,
            kerning: FontKerning::Auto,
        };
        let font = Font::parse("10px sans-serif").unwrap();
        let one = TextLayout::new("W", &font, &style, &BundledFonts);
        let two = TextLayout::new("WW", &font, &style, &BundledFonts);
        assert!(one.width > 0.0);
        assert!(2.0f64.mul_add(-one.width, two.width).abs() < 1e-9);
        let m = one.metrics(&style);
        assert!(m.actual_bounding_box_ascent > 0.0 && m.font_bounding_box_descent > 0.0);
        let spaced = TextLayout::new(
            "WW",
            &font,
            &TextStyle {
                letter_spacing: 3.0,
                ..style
            },
            &BundledFonts,
        );
        assert!((spaced.width - two.width - 6.0).abs() < 1e-9);
        assert!(!one.outline(&Matrix::IDENTITY).is_empty());
    }
}
