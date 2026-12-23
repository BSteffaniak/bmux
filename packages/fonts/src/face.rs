//! A parsed font face: metrics, character mapping, variations, outlines and rasterization.

use crate::outline::{OutlineSink, Path, Transform};
use crate::raster::{FillRule, Mask, rasterize};
use crate::reader::Tag;
use crate::sfnt::{FontError, FontRef};
use crate::tables::basic::{
    Head, Metrics, MetricsHeader, NameRecord, Os2, Post, best_name, name_id, names, num_glyphs,
};
use crate::tables::cff::Cff;
use crate::tables::cmap::{Cmap, VariantGlyph};
use crate::tables::glyf::{Glyf, GlyphContext};
use crate::tables::var::{
    Axis, Gvar, NamedInstance, fvar_axes, fvar_instances, hvar_advance_delta, mvar_delta, normalize,
};

/// Common tags.
pub mod tags {
    use crate::reader::Tag;
    /// `head`.
    pub const HEAD: Tag = Tag::new(b"head");
    /// `hhea`.
    pub const HHEA: Tag = Tag::new(b"hhea");
    /// `hmtx`.
    pub const HMTX: Tag = Tag::new(b"hmtx");
    /// `vhea`.
    pub const VHEA: Tag = Tag::new(b"vhea");
    /// `vmtx`.
    pub const VMTX: Tag = Tag::new(b"vmtx");
    /// `maxp`.
    pub const MAXP: Tag = Tag::new(b"maxp");
    /// `cmap`.
    pub const CMAP: Tag = Tag::new(b"cmap");
    /// `name`.
    pub const NAME: Tag = Tag::new(b"name");
    /// `OS/2`.
    pub const OS2: Tag = Tag::new(b"OS/2");
    /// `post`.
    pub const POST: Tag = Tag::new(b"post");
    /// `loca`.
    pub const LOCA: Tag = Tag::new(b"loca");
    /// `glyf`.
    pub const GLYF: Tag = Tag::new(b"glyf");
    /// `CFF `.
    pub const CFF: Tag = Tag::new(b"CFF ");
    /// `CFF2`.
    pub const CFF2: Tag = Tag::new(b"CFF2");
    /// `fvar`.
    pub const FVAR: Tag = Tag::new(b"fvar");
    /// `avar`.
    pub const AVAR: Tag = Tag::new(b"avar");
    /// `gvar`.
    pub const GVAR: Tag = Tag::new(b"gvar");
    /// `HVAR`.
    pub const HVAR: Tag = Tag::new(b"HVAR");
    /// `MVAR`.
    pub const MVAR: Tag = Tag::new(b"MVAR");
    /// `GDEF`.
    pub const GDEF: Tag = Tag::new(b"GDEF");
    /// `GSUB`.
    pub const GSUB: Tag = Tag::new(b"GSUB");
    /// `GPOS`.
    pub const GPOS: Tag = Tag::new(b"GPOS");
    /// `kern`.
    pub const KERN: Tag = Tag::new(b"kern");
    /// `COLR`.
    pub const COLR: Tag = Tag::new(b"COLR");
    /// `CPAL`.
    pub const CPAL: Tag = Tag::new(b"CPAL");
    /// `sbix`.
    pub const SBIX: Tag = Tag::new(b"sbix");
    /// `CBLC`.
    pub const CBLC: Tag = Tag::new(b"CBLC");
    /// `CBDT`.
    pub const CBDT: Tag = Tag::new(b"CBDT");
}

/// A glyph's ink box in font units (`HarfBuzz`'s `hb_glyph_extents_t`): `y_bearing` is the
/// top edge and `height` is negative for glyphs with ink.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GlyphExtents {
    /// Left edge relative to the origin.
    pub x_bearing: i32,
    /// Top edge relative to the baseline.
    pub y_bearing: i32,
    /// Width.
    pub width: i32,
    /// Height (bottom minus top).
    pub height: i32,
}

/// Vertical font metrics in font units.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FontMetrics {
    /// Units per em.
    pub units_per_em: u16,
    /// Ascent above the baseline (positive).
    pub ascent: f32,
    /// Descent (negative below the baseline, as stored).
    pub descent: f32,
    /// Line gap.
    pub line_gap: f32,
    /// x-height, if known.
    pub x_height: Option<f32>,
    /// Cap height, if known.
    pub cap_height: Option<f32>,
    /// Underline position (negative below the baseline).
    pub underline_position: f32,
    /// Underline thickness.
    pub underline_thickness: f32,
    /// Strikeout position.
    pub strikeout_position: f32,
    /// Strikeout thickness.
    pub strikeout_thickness: f32,
}

/// The outline technology of a face.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlineFormat {
    /// `glyf` quadratic outlines.
    TrueType,
    /// `CFF ` cubic outlines.
    Cff,
    /// `CFF2` variable cubic outlines.
    Cff2,
    /// No outlines (bitmap-only or broken).
    None,
}

/// A parsed face borrowing font data.
#[derive(Debug, Clone)]
pub struct Face<'a> {
    font: FontRef<'a>,
    index: u32,
    head: Head,
    hhea: MetricsHeader,
    vhea: Option<MetricsHeader>,
    os2: Option<Os2>,
    post: Option<Post<'a>>,
    glyph_count: u16,
    cmap: Cmap<'a>,
    hmtx: Metrics<'a>,
    vmtx: Option<Metrics<'a>>,
    glyf: Option<Glyf<'a>>,
    cff: Option<Cff<'a>>,
    format: OutlineFormat,
    axes: Vec<Axis>,
    coords: Vec<f32>,
}

impl<'a> Face<'a> {
    /// Parse face `index` of SFNT or collection `data`.
    ///
    /// # Errors
    ///
    /// Returns a [`FontError`] when the container is unknown or `head`, `hhea`, `hmtx` or
    /// `maxp` is missing or malformed.
    pub fn parse(data: &'a [u8], index: u32) -> Result<Self, FontError> {
        let font = FontRef::new(data, index)?;
        let head = font
            .table(tags::HEAD)
            .and_then(Head::parse)
            .ok_or(FontError::MissingTable(tags::HEAD))?;
        let glyph_count = font
            .table(tags::MAXP)
            .and_then(num_glyphs)
            .ok_or(FontError::MissingTable(tags::MAXP))?;
        let hhea = font
            .table(tags::HHEA)
            .and_then(MetricsHeader::parse)
            .unwrap_or_default();
        let hmtx = Metrics::new(
            font.table(tags::HMTX).unwrap_or(&[]),
            hhea.number_of_metrics.min(glyph_count),
        );
        let vhea = font.table(tags::VHEA).and_then(MetricsHeader::parse);
        let vmtx = vhea.and_then(|v| {
            font.table(tags::VMTX)
                .map(|d| Metrics::new(d, v.number_of_metrics.min(glyph_count)))
        });
        let glyf = match (font.table(tags::LOCA), font.table(tags::GLYF)) {
            (Some(loca), Some(g)) => Some(Glyf::new(loca, g, head.index_to_loc_format != 0)),
            _ => None,
        };
        let (cff, format) = if glyf.is_some() {
            (None, OutlineFormat::TrueType)
        } else if let Some(c) = font.table(tags::CFF2).and_then(Cff::parse_cff2) {
            (Some(c), OutlineFormat::Cff2)
        } else if let Some(c) = font.table(tags::CFF).and_then(Cff::parse) {
            (Some(c), OutlineFormat::Cff)
        } else {
            (None, OutlineFormat::None)
        };
        let axes = font.table(tags::FVAR).map(fvar_axes).unwrap_or_default();
        let coords = vec![0.0; axes.len()];
        Ok(Self {
            font,
            index,
            head,
            hhea,
            vhea,
            os2: font.table(tags::OS2).and_then(Os2::parse),
            post: font.table(tags::POST).and_then(Post::parse),
            glyph_count,
            cmap: font.table(tags::CMAP).map(Cmap::parse).unwrap_or_default(),
            hmtx,
            vmtx,
            glyf,
            cff,
            format,
            axes,
            coords,
        })
    }

    /// The underlying SFNT face.
    #[must_use]
    pub const fn font_ref(&self) -> &FontRef<'a> {
        &self.font
    }

    /// The collection index of this face.
    #[must_use]
    pub const fn index(&self) -> u32 {
        self.index
    }

    /// The raw bytes of table `tag`.
    #[must_use]
    pub fn table(&self, tag: Tag) -> Option<&'a [u8]> {
        self.font.table(tag)
    }

    /// The `head` table.
    #[must_use]
    pub const fn head(&self) -> &Head {
        &self.head
    }

    /// The `OS/2` table, if present.
    #[must_use]
    pub const fn os2(&self) -> Option<&Os2> {
        self.os2.as_ref()
    }

    /// The `post` table, if present.
    #[must_use]
    pub const fn post(&self) -> Option<&Post<'a>> {
        self.post.as_ref()
    }

    /// Units per em.
    #[must_use]
    pub const fn units_per_em(&self) -> u16 {
        self.head.units_per_em
    }

    /// Number of glyphs.
    #[must_use]
    pub const fn glyph_count(&self) -> u16 {
        self.glyph_count
    }

    /// The outline technology.
    #[must_use]
    pub const fn outline_format(&self) -> OutlineFormat {
        self.format
    }

    /// The character map.
    #[must_use]
    pub const fn cmap(&self) -> &Cmap<'a> {
        &self.cmap
    }

    /// The glyph for `ch` (0, `.notdef`, when unmapped).
    #[must_use]
    pub fn glyph_index(&self, ch: char) -> u16 {
        let g = self.cmap.map(u32::from(ch));
        if g < self.glyph_count { g } else { 0 }
    }

    /// The glyph for `ch` followed by variation selector `selector`.
    #[must_use]
    pub fn glyph_variant(&self, ch: char, selector: char) -> Option<u16> {
        match self.cmap.map_variant(u32::from(ch), u32::from(selector))? {
            VariantGlyph::UseDefault => Some(self.glyph_index(ch)),
            VariantGlyph::Glyph(g) => (g < self.glyph_count).then_some(g),
        }
    }

    /// Variation axes (empty for static fonts).
    #[must_use]
    pub fn axes(&self) -> &[Axis] {
        &self.axes
    }

    /// Named instances of a variable font.
    #[must_use]
    pub fn named_instances(&self) -> Vec<NamedInstance> {
        self.table(tags::FVAR)
            .map(fvar_instances)
            .unwrap_or_default()
    }

    /// Set user-space variation coordinates (`wght` = 700, ...). Unlisted axes use their
    /// defaults. `avar` is applied.
    pub fn set_variations(&mut self, settings: &[(Tag, f32)]) {
        self.coords = normalize(&self.axes, settings, self.table(tags::AVAR));
    }

    /// Normalized coordinates (`F2Dot14` precision).
    #[must_use]
    pub fn coords(&self) -> &[f32] {
        &self.coords
    }

    /// Set normalized coordinates directly.
    pub fn set_normalized_coords(&mut self, coords: &[f32]) {
        self.coords = self
            .axes
            .iter()
            .enumerate()
            .map(|(i, _)| crate::tables::var::quantize(coords.get(i).copied().unwrap_or(0.0)))
            .collect();
    }

    fn is_varied(&self) -> bool {
        self.coords.iter().any(|&c| c != 0.0)
    }

    /// The default (unvaried) horizontal advance and left side bearing.
    #[must_use]
    pub fn h_metrics(&self, glyph: u16) -> (u16, i16) {
        (
            self.hmtx.advance(glyph).unwrap_or(0),
            self.hmtx.side_bearing(glyph).unwrap_or(0),
        )
    }

    /// The horizontal advance of `glyph` in font units, with variations.
    #[must_use]
    pub fn advance(&self, glyph: u16) -> f32 {
        let base = f32::from(self.hmtx.advance(glyph).unwrap_or(0));
        if !self.is_varied() {
            return base;
        }
        if let Some(hvar) = self.table(tags::HVAR) {
            return base + hvar_advance_delta(hvar, glyph, &self.coords);
        }
        if let (Some(glyf), Some(_)) = (self.glyf, self.table(tags::GVAR)) {
            let hm = |g: u16| self.h_metrics(g);
            let ctx = GlyphContext {
                gvar: self.table(tags::GVAR).map(Gvar::new),
                coords: &self.coords,
                hmetrics: &hm,
            };
            if let Some(points) = glyf.points(glyph, &ctx) {
                return points.advance();
            }
        }
        base
    }

    /// The vertical advance of `glyph`, if the font has vertical metrics.
    #[must_use]
    pub fn vertical_advance(&self, glyph: u16) -> Option<f32> {
        self.vmtx.and_then(|m| m.advance(glyph)).map(f32::from)
    }

    /// The vertical header, if present.
    #[must_use]
    pub const fn vertical_header(&self) -> Option<&MetricsHeader> {
        self.vhea.as_ref()
    }

    /// The ink extents of `glyph` in font units: the `glyf` bounding box (recomputed
    /// under variations), or the rounded control-point bounds of a CFF outline. `None`
    /// when the glyph has no outline data.
    #[must_use]
    pub fn glyph_extents(&self, glyph: u16) -> Option<GlyphExtents> {
        if glyph >= self.glyph_count {
            return None;
        }
        if let Some(glyf) = self.glyf
            && !self.is_varied()
        {
            let Some(b) = glyf.bbox(glyph) else {
                // An empty glyph: zero extents.
                return Some(GlyphExtents::default());
            };
            return Some(GlyphExtents {
                x_bearing: i32::from(b[0]),
                y_bearing: i32::from(b[3]),
                width: i32::from(b[2]) - i32::from(b[0]),
                height: i32::from(b[1]) - i32::from(b[3]),
            });
        }
        if self.glyf.is_none() && self.cff.is_none() {
            return None;
        }
        let Some(b) = self.glyph_path(glyph).and_then(|p| p.control_bounds()) else {
            return Some(GlyphExtents::default());
        };
        #[allow(clippy::cast_possible_truncation)] // Font-unit coordinates.
        let round = |v: f32| v.round() as i32;
        let x_bearing = round(b[0]);
        let y_bearing = round(b[3]);
        Some(GlyphExtents {
            x_bearing,
            y_bearing,
            width: round(b[2]) - x_bearing,
            height: round(b[1]) - y_bearing,
        })
    }

    /// The vertical origin of `glyph` (`(x, y)` in font units, y up): `VORG` when present,
    /// else the top phantom point of a `glyf` glyph with `vmtx` (y maximum plus top side
    /// bearing), else the glyph centred in the font's ascender-descender box.
    #[must_use]
    pub fn vertical_origin(&self, glyph: u16) -> (i32, i32) {
        #[allow(clippy::cast_possible_truncation)] // Font-unit advances.
        let x = (self.advance(glyph).round() as i32) / 2;
        if let Some(vorg) = self.table(Tag::new(b"VORG")) {
            let count = crate::reader::u16_at(vorg, 6).unwrap_or(0);
            let default = crate::reader::i16_at(vorg, 4).map_or(0, i32::from);
            let (mut lo, mut hi) = (0usize, usize::from(count));
            while lo < hi {
                let mid = usize::midpoint(lo, hi);
                let g = crate::reader::u16_at(vorg, 8 + mid * 4).unwrap_or(0);
                match g.cmp(&glyph) {
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                    std::cmp::Ordering::Equal => {
                        let y =
                            crate::reader::i16_at(vorg, 10 + mid * 4).map_or(default, i32::from);
                        return (x, y);
                    }
                }
            }
            return (x, default);
        }
        if let (Some(vmtx), Some(glyf)) = (self.vmtx, self.glyf) {
            let tsb = i32::from(vmtx.side_bearing(glyph).unwrap_or(0));
            let y_max = glyf.bbox(glyph).map_or(0, |b| i32::from(b[3]));
            return (x, y_max + tsb);
        }
        let m = self.metrics();
        #[allow(clippy::cast_possible_truncation)] // Font-unit metrics.
        let (ascender, descender) = (m.ascent.round() as i32, m.descent.round() as i32);
        let y = self.glyph_extents(glyph).map_or(ascender, |e| {
            e.y_bearing + ((ascender - descender - -e.height) >> 1)
        });
        (x, y)
    }

    /// The vertical advance of `glyph` for vertical layout (positive, font units): `vmtx`,
    /// else the ascender-descender height.
    #[must_use]
    pub fn vertical_layout_advance(&self, glyph: u16) -> i32 {
        if self.vmtx.is_some() {
            return self
                .vmtx
                .and_then(|m| m.advance(glyph))
                .map_or(0, i32::from);
        }
        let m = self.metrics();
        #[allow(clippy::cast_possible_truncation)] // Font-unit metrics.
        let advance = (m.ascent - m.descent).round() as i32;
        advance
    }

    fn mvar(&self, tag: [u8; 4]) -> f32 {
        if !self.is_varied() {
            return 0.0;
        }
        self.table(tags::MVAR)
            .map_or(0.0, |m| mvar_delta(m, Tag::new(&tag), &self.coords))
    }

    /// Vertical metrics: typographic metrics when `USE_TYPO_METRICS` is set, otherwise
    /// `hhea`, falling back to typographic then Windows metrics when `hhea` is empty.
    #[must_use]
    pub fn metrics(&self) -> FontMetrics {
        let os2 = self.os2;
        let use_typo = os2.is_some_and(|o| o.use_typo_metrics());
        let (mut ascent, mut descent, mut gap) = if use_typo {
            let (a, d, g) = os2.map(|o| o.typo).unwrap_or_default();
            (f32::from(a), f32::from(d), f32::from(g))
        } else {
            (
                f32::from(self.hhea.ascender),
                f32::from(self.hhea.descender),
                f32::from(self.hhea.line_gap),
            )
        };
        if ascent == 0.0
            && descent == 0.0
            && let Some(o) = os2
        {
            if o.typo.0 != 0 || o.typo.1 != 0 {
                ascent = f32::from(o.typo.0);
                descent = f32::from(o.typo.1);
                gap = f32::from(o.typo.2);
            } else {
                ascent = f32::from(o.win.0);
                descent = -f32::from(o.win.1);
                gap = 0.0;
            }
        }
        let (asc_tag, desc_tag, gap_tag) = if use_typo {
            (b"hasc", b"hdsc", b"hlgp")
        } else {
            (b"hcla", b"hcld", b"hlgp")
        };
        ascent += self.mvar(*asc_tag);
        descent += self.mvar(*desc_tag);
        gap += self.mvar(*gap_tag);
        let upem = self.head.units_per_em;
        let (ul_pos, ul_thick) = self.post.map_or((0.0, 0.0), |p| {
            (
                f32::from(p.underline_position),
                f32::from(p.underline_thickness),
            )
        });
        let (so_size, so_pos) = os2.map_or_else(
            || (f32::from(upem) / 20.0, f32::from(upem) * 0.3),
            |o| (f32::from(o.strikeout.0), f32::from(o.strikeout.1)),
        );
        FontMetrics {
            units_per_em: upem,
            ascent,
            descent,
            line_gap: gap,
            x_height: os2
                .and_then(|o| o.x_height)
                .map(|v| f32::from(v) + self.mvar(*b"xhgt")),
            cap_height: os2
                .and_then(|o| o.cap_height)
                .map(|v| f32::from(v) + self.mvar(*b"cpht")),
            underline_position: ul_pos + self.mvar(*b"undo"),
            underline_thickness: ul_thick + self.mvar(*b"unds"),
            strikeout_position: so_pos + self.mvar(*b"stro"),
            strikeout_thickness: so_size + self.mvar(*b"strs"),
        }
    }

    /// Draw the outline of `glyph` (font units, y up). Returns false when the glyph has no
    /// outline or the outline data is malformed.
    pub fn outline(&self, glyph: u16, sink: &mut impl OutlineSink) -> bool {
        if glyph >= self.glyph_count {
            return false;
        }
        if let Some(glyf) = self.glyf {
            let hm = |g: u16| self.h_metrics(g);
            let ctx = GlyphContext {
                gvar: if self.is_varied() {
                    self.table(tags::GVAR).map(Gvar::new)
                } else {
                    None
                },
                coords: &self.coords,
                hmetrics: &hm,
            };
            return glyf.points(glyph, &ctx).is_some_and(|p| {
                p.outline(sink);
                !p.points.is_empty()
            });
        }
        if let Some(cff) = &self.cff {
            return cff.outline(glyph, &self.coords, sink).is_some();
        }
        false
    }

    /// The outline of `glyph` as a [`Path`].
    #[must_use]
    pub fn glyph_path(&self, glyph: u16) -> Option<Path> {
        let mut path = Path::new();
        if self.outline(glyph, &mut path) && !path.is_empty() {
            Some(path)
        } else {
            None
        }
    }

    /// Rasterize `glyph` at `px_per_em`, with the pen at (`x`, `y`) pixels (fractions give
    /// sub-pixel positioning). The mask's `left` / `top` are in that pixel space, y down.
    #[must_use]
    pub fn rasterize(&self, glyph: u16, px_per_em: f32, x: f32, y: f32) -> Mask {
        let Some(path) = self.glyph_path(glyph) else {
            return Mask::default();
        };
        let s = px_per_em / f32::from(self.head.units_per_em);
        let t = Transform {
            m: [s, 0.0, 0.0, -s, x, y],
        };
        rasterize(&path, &t, FillRule::NonZero)
    }

    /// All decodable `name` records.
    #[must_use]
    pub fn names(&self) -> Vec<NameRecord> {
        self.table(tags::NAME).map(names).unwrap_or_default()
    }

    /// The decodable `name` records with one of the name ids `ids`.
    #[must_use]
    pub fn names_with_ids(&self, ids: &[u16]) -> Vec<NameRecord> {
        self.table(tags::NAME)
            .map(|data| crate::tables::basic::names_with_ids(data, Some(ids)))
            .unwrap_or_default()
    }

    /// The best string for `id` from the `name` table.
    #[must_use]
    pub fn name(&self, id: u16) -> Option<String> {
        best_name(&self.names(), id)
    }

    /// The family name (typographic family preferred).
    #[must_use]
    pub fn family_name(&self) -> Option<String> {
        let names = self.names();
        best_name(&names, name_id::TYPOGRAPHIC_FAMILY)
            .or_else(|| best_name(&names, name_id::FAMILY))
    }

    /// The PostScript name.
    #[must_use]
    pub fn postscript_name(&self) -> Option<String> {
        self.name(name_id::POSTSCRIPT_NAME)
    }

    /// The CSS weight (100..=900), from `OS/2` or the `wght` axis default.
    #[must_use]
    pub fn weight(&self) -> u16 {
        self.os2
            .map(|o| o.weight_class)
            .filter(|w| (1..=1000).contains(w))
            .unwrap_or(if self.head.mac_style & 1 != 0 {
                700
            } else {
                400
            })
    }

    /// The CSS stretch as a percentage (50..=200) from `OS/2.usWidthClass`.
    #[must_use]
    pub fn stretch(&self) -> f32 {
        const TABLE: [f32; 9] = [50.0, 62.5, 75.0, 87.5, 100.0, 112.5, 125.0, 150.0, 200.0];
        self.os2
            .map(|o| o.width_class)
            .filter(|w| (1..=9).contains(w))
            .map_or(100.0, |w| TABLE[usize::from(w - 1)])
    }

    /// Whether the face is italic (`OS/2` or `head.macStyle`).
    #[must_use]
    pub fn is_italic(&self) -> bool {
        self.os2
            .map_or(self.head.mac_style & 2 != 0, |o| o.fs_selection & 1 != 0)
    }

    /// Whether the face is oblique (`OS/2` bit 9).
    #[must_use]
    pub fn is_oblique(&self) -> bool {
        self.os2.is_some_and(|o| o.fs_selection & (1 << 9) != 0)
    }

    /// Whether the face is monospaced (`post.isFixedPitch`).
    #[must_use]
    pub fn is_monospace(&self) -> bool {
        self.post.is_some_and(|p| p.is_fixed_pitch)
    }

    /// Whether the face has colour glyphs (`COLR`, `sbix` or `CBDT`).
    #[must_use]
    pub fn has_color_glyphs(&self) -> bool {
        self.font.has_table(tags::COLR)
            || self.font.has_table(tags::SBIX)
            || self.font.has_table(tags::CBDT)
    }
}

impl<'a> Face<'a> {
    /// The colour bitmap for `glyph` nearest `ppem` (`sbix`, then `CBLC` / `CBDT`).
    #[must_use]
    pub fn bitmap_glyph(
        &self,
        glyph: u16,
        ppem: u16,
    ) -> Option<crate::tables::bitmap::BitmapGlyph<'a>> {
        if let Some(sbix) = self.table(tags::SBIX)
            && let Some(g) = crate::tables::bitmap::sbix_glyph(sbix, glyph, self.glyph_count, ppem)
        {
            return Some(g);
        }
        let (cblc, cbdt) = (self.table(tags::CBLC)?, self.table(tags::CBDT)?);
        crate::tables::bitmap::cbdt_glyph(cblc, cbdt, glyph, ppem)
    }

    /// Render the `COLR` colour glyph for `glyph`, if it has one.
    #[must_use]
    pub fn render_color_glyph(
        &self,
        glyph: u16,
        palette: u16,
        foreground: crate::color::Rgba,
        px_per_em: f32,
        x: f32,
        y: f32,
    ) -> Option<crate::color::ColorImage> {
        crate::color::render_color_glyph(self, glyph, palette, foreground, px_per_em, x, y)
    }
}
