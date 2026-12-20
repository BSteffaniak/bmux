//! Owned font handling for BMUX: bundled font presets, OpenType / TrueType parsing
//! (TrueType and CFF / CFF2 outlines, variations, colour glyph tables), an OpenType
//! shaper, an anti-aliased glyph rasterizer, WOFF / WOFF2 decoding and system font
//! discovery with CSS font matching.
//!
//! Everything below is pure Rust with no third-party dependencies; see the README for the
//! supported tables and known gaps.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod color;
pub mod face;
/// Path geometry, shared with SVG and Canvas through `bmux_raster::path`.
pub mod outline {
    pub use bmux_raster::path::PathSink as OutlineSink;
    pub use bmux_raster::path::{Path, PathCommand, Point, Transform};
}
/// The anti-aliased path rasterizer from `bmux_raster::path`, used for glyphs.
pub mod raster {
    pub use bmux_raster::path::fill::SUBSAMPLES;
    pub use bmux_raster::path::{FillRule, Mask, rasterize, rasterize_in};
}
pub mod reader;
pub mod sfnt;
pub mod shape;
#[cfg(feature = "system")]
pub mod system;
pub mod tables;
#[cfg(feature = "woff")]
pub mod woff;
#[cfg(feature = "woff2")]
pub mod woff2;

pub use face::{Face, FontMetrics, OutlineFormat};
pub use outline::{OutlineSink, Path, PathCommand, Point, Transform};
pub use raster::{FillRule, Mask};
pub use reader::Tag;
pub use sfnt::{FontError, FontRef, face_count};

/// Font shared by Mermaid measurement and SVG painting. Deliberately regular:
/// the guest measures advances without style-dependent font selection.
pub const DIAGRAM_FONT_FAMILY: &str = "BMUX Diagram";
pub const DIAGRAM_FONT: &[u8] = include_bytes!("../assets/diagram/BmuxDiagram-Regular.ttf");

use ab_glyph::{FontArc, FontVec};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontPreset {
    GhosttyNerd,
    SystemMonospace,
}

#[derive(Debug, Clone, Copy)]
pub enum FontStyle {
    Regular,
    Bold,
    Italic,
    BoldItalic,
}

#[derive(Debug, Clone, Copy)]
pub struct EmbeddedFont {
    pub family: &'static str,
    pub style: FontStyle,
    pub data: &'static [u8],
}

#[must_use]
pub fn default_families_for_preset(preset: FontPreset) -> Vec<String> {
    match preset {
        FontPreset::GhosttyNerd => vec![
            "JetBrainsMono Nerd Font".to_string(),
            "JetBrains Mono".to_string(),
            "JetBrainsMono NF".to_string(),
            "Symbols Nerd Font Mono".to_string(),
            "SF Mono".to_string(),
            "Menlo".to_string(),
            "Monaco".to_string(),
            "DejaVu Sans Mono".to_string(),
            "Liberation Mono".to_string(),
        ],
        FontPreset::SystemMonospace => vec![
            "SF Mono".to_string(),
            "Menlo".to_string(),
            "Monaco".to_string(),
            "DejaVu Sans Mono".to_string(),
            "Liberation Mono".to_string(),
        ],
    }
}

pub fn register_preset_fonts(db: &mut fontdb::Database, preset: FontPreset) -> usize {
    let mut count = 0usize;
    for font in bundled_fonts_for_preset(preset) {
        db.load_font_data(font.data.to_vec());
        count = count.saturating_add(1);
    }
    count
}

pub fn load_preset_fonts_for_ab_glyph(preset: FontPreset) -> Vec<FontArc> {
    bundled_fonts_for_preset(preset)
        .iter()
        .filter_map(|font| FontVec::try_from_vec(font.data.to_vec()).ok())
        .map(FontArc::new)
        .collect()
}

#[must_use]
pub const fn bundled_fonts_for_preset(preset: FontPreset) -> &'static [EmbeddedFont] {
    match preset {
        FontPreset::GhosttyNerd => nerd_jetbrains_fonts(),
        FontPreset::SystemMonospace => &[],
    }
}

#[cfg(feature = "bundled-nerd-fonts")]
fn nerd_jetbrains_fonts() -> &'static [EmbeddedFont] {
    &[
        EmbeddedFont {
            family: "JetBrainsMono Nerd Font",
            style: FontStyle::Regular,
            data: include_bytes!("../assets/nerd-fonts/JetBrainsMonoNerdFont-Regular.ttf"),
        },
        EmbeddedFont {
            family: "JetBrainsMono Nerd Font",
            style: FontStyle::Bold,
            data: include_bytes!("../assets/nerd-fonts/JetBrainsMonoNerdFont-Bold.ttf"),
        },
        EmbeddedFont {
            family: "JetBrainsMono Nerd Font",
            style: FontStyle::Italic,
            data: include_bytes!("../assets/nerd-fonts/JetBrainsMonoNerdFont-Italic.ttf"),
        },
        EmbeddedFont {
            family: "JetBrainsMono Nerd Font",
            style: FontStyle::BoldItalic,
            data: include_bytes!("../assets/nerd-fonts/JetBrainsMonoNerdFont-BoldItalic.ttf"),
        },
    ]
}

#[cfg(not(feature = "bundled-nerd-fonts"))]
const fn nerd_jetbrains_fonts() -> &'static [EmbeddedFont] {
    &[]
}

/// SFNT bytes for any supported container: SFNT and collections are borrowed, WOFF and
/// WOFF2 are decoded (with the `woff` / `woff2` features), refusing output over `limit`.
///
/// # Errors
///
/// Returns [`FontError::UnknownFormat`] for unrecognised data, [`FontError::Unsupported`]
/// when the needed feature is not compiled in, and decoding errors from the WOFF decoders.
pub fn decode_font(data: &[u8], limit: usize) -> Result<std::borrow::Cow<'_, [u8]>, FontError> {
    match sfnt::container(data) {
        Some(
            sfnt::Container::TrueType | sfnt::Container::OpenTypeCff | sfnt::Container::Collection,
        ) => Ok(std::borrow::Cow::Borrowed(data)),
        #[cfg(feature = "woff")]
        Some(sfnt::Container::Woff) => woff::decode(data, limit).map(std::borrow::Cow::Owned),
        #[cfg(not(feature = "woff"))]
        Some(sfnt::Container::Woff) => {
            let _ = limit;
            Err(FontError::Unsupported("WOFF needs the `woff` feature"))
        }
        #[cfg(feature = "woff2")]
        Some(sfnt::Container::Woff2) => woff2::decode(data, limit).map(std::borrow::Cow::Owned),
        #[cfg(not(feature = "woff2"))]
        Some(sfnt::Container::Woff2) => {
            Err(FontError::Unsupported("WOFF2 needs the `woff2` feature"))
        }
        None => Err(FontError::UnknownFormat),
    }
}
