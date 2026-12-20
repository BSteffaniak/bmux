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
pub mod outline;
pub mod raster;
pub mod reader;
pub mod sfnt;
pub mod shape;
pub mod tables;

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
