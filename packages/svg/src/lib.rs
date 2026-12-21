//! An owned SVG renderer for BMUX: SVG 1.1 and the static subset of SVG 2.
//!
//! The pipeline is: XML ([`xml`], an owned bounded parser) or a `bmux_dom` subtree (the
//! `dom` feature) → one internal document model with the CSS cascade applied through
//! `bmux_css` → a resolved render [`Tree`] (groups, paths, images; text converted to
//! glyph outlines with `bmux_fonts`) → [`render`] onto a premultiplied
//! [`bmux_raster::path::Pixmap`].
//!
//! ```
//! use bmux_svg::{Options, Tree, render};
//! use bmux_raster::path::{Pixmap, Transform};
//!
//! let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4">
//!   <rect width="4" height="4" fill="red"/></svg>"#;
//! let tree = Tree::from_str(svg, &Options::default()).unwrap();
//! let mut pixmap = Pixmap::new(4, 4);
//! render(&tree, Transform::IDENTITY, &mut pixmap);
//! assert_eq!(pixmap.pixel(1, 1), [255, 0, 0, 255]);
//! ```
//!
//! Supported: shapes, full path data (arcs included), fill / stroke with every stroke
//! property, opacity, transforms (SVG and CSS syntax), `viewBox` / `preserveAspectRatio`,
//! nested `<svg>`, `<g>`, `<use>` (cycle-safe), `<symbol>`, `<switch>`, linear / radial
//! gradients, patterns, clip paths, masks, markers, images (PNG, JPEG, GIF, BMP, WebP and
//! nested SVG), text with `<tspan>` / `<textPath>`, and the common filter primitives. See the
//! README for the exact coverage and the documented gaps.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod convert;
mod css;
mod doc;
#[cfg(feature = "dom")]
mod dom;
pub mod fonts;
mod render;
pub mod tree;
mod values;
pub mod xml;

use std::fmt;
use std::sync::Arc;

pub use bmux_raster::path::{Pixmap, Transform};
pub use fonts::{FontData, FontDb, FontResolver};
pub use render::render;
pub use tree::{Group, Node, Rect, Size};

/// Loads an image `href` that is not a `data:` URL, returning its bytes.
pub type ImageLoader = dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync;

/// Resource bounds applied while parsing, converting and rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Most elements and text runs, counting `<use>` clones.
    pub max_elements: usize,
    /// Deepest element nesting (also bounds `<use>` and paint server recursion).
    pub max_depth: usize,
    /// Most `<use>` expansions.
    pub max_use_expansions: usize,
    /// Largest filter region in device pixels (larger filtered elements are skipped).
    pub max_filter_pixels: u64,
    /// Largest decoded image in pixels.
    pub max_image_pixels: u64,
    /// Largest image data in bytes.
    pub max_image_bytes: usize,
    /// Deepest nesting of SVG images inside SVG images.
    pub max_image_nesting: u32,
    /// Largest offscreen layer or pattern tile in pixels.
    pub max_layer_pixels: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_elements: 500_000,
            max_depth: 128,
            max_use_expansions: 100_000,
            max_filter_pixels: 16 << 20,
            max_image_pixels: 64 << 20,
            max_image_bytes: 64 << 20,
            max_image_nesting: 4,
            max_layer_pixels: 64 << 20,
        }
    }
}

/// Parsing and conversion options.
#[derive(Clone)]
pub struct Options {
    /// Pixels per inch for absolute units.
    pub dpi: f32,
    /// Family used when `font-family` is not set.
    pub font_family: String,
    /// `font-size` of the root (and of `medium`).
    pub font_size: f32,
    /// Languages for `systemLanguage` (BCP 47, preference order).
    pub languages: Vec<String>,
    /// Size used when the root `<svg>` has neither a size nor a `viewBox`.
    pub default_size: Size,
    /// An extra style sheet applied after the document's own.
    pub style_sheet: Option<String>,
    /// Font selection for text; text is skipped when `None`.
    pub fonts: Option<Arc<dyn FontResolver>>,
    /// Loader for non-`data:` image references; such images are skipped when `None`.
    pub image_loader: Option<Arc<ImageLoader>>,
    /// Resource bounds.
    pub limits: Limits,
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("dpi", &self.dpi)
            .field("font_family", &self.font_family)
            .field("font_size", &self.font_size)
            .field("languages", &self.languages)
            .field("default_size", &self.default_size)
            .field("style_sheet", &self.style_sheet)
            .field("fonts", &self.fonts.is_some())
            .field("image_loader", &self.image_loader.is_some())
            .field("limits", &self.limits)
            .finish()
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dpi: 96.0,
            font_family: "Times New Roman".to_owned(),
            font_size: 12.0,
            languages: vec!["en".to_owned()],
            default_size: Size::from_wh(100.0, 100.0).unwrap_or_else(|| unreachable!()),
            style_sheet: None,
            fonts: None,
            image_loader: None,
            limits: Limits::default(),
        }
    }
}

/// Why a document could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Not well-formed XML.
    Xml(xml::XmlError),
    /// The root element is not an SVG `<svg>`.
    NotAnSvg,
    /// The document's size is zero, negative or not finite.
    InvalidSize,
    /// The element, nesting or `<use>` expansion limit was exceeded.
    ElementsLimitReached,
    /// Gzip (`.svgz`) data could not be decompressed.
    Decompression,
    /// The bytes are not valid UTF-8 / UTF-16.
    Encoding,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Xml(e) => write!(f, "invalid XML: {e}"),
            Self::NotAnSvg => f.write_str("the root element is not <svg>"),
            Self::InvalidSize => f.write_str("the SVG has an invalid size"),
            Self::ElementsLimitReached => f.write_str("the SVG exceeds the element limits"),
            Self::Decompression => f.write_str("invalid gzip data"),
            Self::Encoding => f.write_str("invalid text encoding"),
        }
    }
}

impl std::error::Error for Error {}

/// A resolved SVG document, ready to render.
#[derive(Debug, Clone)]
pub struct Tree {
    size: Size,
    view_box: Rect,
    root: Group,
    max_layer_pixels: u64,
    max_filter_pixels: u64,
}

impl Tree {
    /// Parse an SVG document from text.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] for malformed XML, a non-SVG root, an invalid size or exceeded
    /// limits.
    #[allow(clippy::should_implement_trait)] // Takes options, unlike `FromStr`.
    pub fn from_str(text: &str, options: &Options) -> Result<Self, Error> {
        Self::from_str_nested(text, options, 0)
    }

    pub(crate) fn from_str_nested(
        text: &str,
        options: &Options,
        nesting: u32,
    ) -> Result<Self, Error> {
        let limits = &options.limits;
        let xml_limits = xml::XmlLimits {
            max_nodes: limits.max_elements.saturating_mul(2),
            max_depth: limits.max_depth.saturating_add(64),
            max_entity_bytes: 4 << 20,
        };
        let parsed = xml::parse(text, &xml_limits).map_err(Error::Xml)?;
        let mut doc = doc::from_xml(&parsed, limits)?;
        drop(parsed);
        doc.finish(options.style_sheet.as_deref(), limits)?;
        convert::convert(&doc, options, nesting)
    }

    /// Parse SVG bytes: UTF-8 / UTF-16 text, or gzip-compressed (`.svgz`) data.
    ///
    /// # Errors
    ///
    /// As [`Tree::from_str`], plus decompression and encoding errors.
    pub fn from_data(data: &[u8], options: &Options) -> Result<Self, Error> {
        Self::from_data_nested(data, options, 0)
    }

    pub(crate) fn from_data_nested(
        data: &[u8],
        options: &Options,
        nesting: u32,
    ) -> Result<Self, Error> {
        if data.starts_with(&[0x1f, 0x8b]) {
            let inflated = switchy_deflate::decompress(
                switchy_deflate::Format::Gzip,
                data,
                options.limits.max_image_bytes,
            )
            .map_err(|_| Error::Decompression)?;
            return Self::from_data_nested(&inflated, options, nesting);
        }
        let text = xml::decode(data).map_err(|_| Error::Encoding)?;
        Self::from_str_nested(&text, options, nesting)
    }

    /// Build a tree from an inline `<svg>` element of a `bmux_dom` document (SVG
    /// namespace elements only; `<style>` children apply, page style sheets do not unless
    /// passed as [`Options::style_sheet`]).
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotAnSvg`] when `svg` is not an SVG `<svg>` element, plus size and
    /// limit errors.
    #[cfg(feature = "dom")]
    pub fn from_dom(
        dom: &bmux_dom::Dom,
        svg: bmux_dom::node::NodeId,
        options: &Options,
    ) -> Result<Self, Error> {
        let mut doc = dom::from_dom(dom, svg, &options.limits)?;
        doc.finish(options.style_sheet.as_deref(), &options.limits)?;
        convert::convert(&doc, options, 0)
    }

    /// The document size in pixels (from `width` / `height`, else the `viewBox`).
    #[must_use]
    pub const fn size(&self) -> Size {
        self.size
    }

    /// The root `viewBox` (or `0 0 width height`).
    #[must_use]
    pub const fn view_box(&self) -> Rect {
        self.view_box
    }

    /// The root group; its transform maps the `viewBox` onto `size`.
    #[must_use]
    pub const fn root(&self) -> &Group {
        &self.root
    }

    /// The first node whose element id is `id`.
    #[must_use]
    pub fn node_by_id(&self, id: &str) -> Option<&Node> {
        fn find<'a>(g: &'a Group, id: &str) -> Option<&'a Node> {
            for c in &g.children {
                if c.id() == id {
                    return Some(c);
                }
                if let Node::Group(sub) = c
                    && let Some(n) = find(sub, id)
                {
                    return Some(n);
                }
            }
            None
        }
        if id.is_empty() {
            return None;
        }
        find(&self.root, id)
    }
}
