//! An owned implementation of the HTML Canvas 2D rendering context model: the drawing
//! state machine behind `CanvasRenderingContext2D`, `Path2D`, `CanvasGradient`,
//! `CanvasPattern`, `ImageData` and `TextMetrics`, without any script bindings.
//!
//! - [`Canvas2d`]: the bitmap (premultiplied RGBA8) and the context: the state stack,
//!   transforms, compositing (every Porter-Duff operator and blend mode), image smoothing,
//!   filters, shadows, styles, line styles, text, the current default path, rectangles,
//!   `drawImage`, pixel manipulation and PNG encoding.
//! - [`Path2D`]: path objects, including SVG path data and `addPath`.
//! - [`CanvasGradient`] / [`CanvasPattern`] / [`Style`]: fill and stroke styles.
//! - [`Image`] / [`ImageData`]: image sources and unpremultiplied pixel data.
//! - [`Font`], [`FontProvider`], [`TextMetrics`]: fonts through `bmux_css` (the `font`
//!   shorthand) and `bmux_fonts` (faces, shaping, outlines).
//!
//! Geometry is rasterized by `bmux_raster::path` (anti-aliased scanline coverage, the
//! stroker and the compositing operators).

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod color;
pub mod composite;
pub mod context;
pub mod encode;
pub mod error;
pub mod filter;
pub mod image;
pub mod matrix;
pub mod paint;
pub mod path;
mod svg_path;
pub mod text;

pub use color::Rgba;
pub use composite::CompositeOp;
pub use context::{Blob, Canvas2d, FillRule, LineCap, LineJoin, MAX_CANVAS_SIDE};
pub use error::CanvasError;
pub use filter::FilterOp;
pub use image::{Image, ImageData, SmoothingQuality};
pub use matrix::Matrix;
pub use paint::{CanvasGradient, CanvasPattern, GradientKind, Repetition, Style};
pub use path::{Path2D, Radius, Segment};
#[cfg(feature = "system")]
pub use text::SystemFonts;
pub use text::{
    BundledFonts, Direction, Family, Font, FontData, FontKerning, FontProvider, FontSet, FontStyle,
    TextAlign, TextBaseline, TextMetrics,
};
