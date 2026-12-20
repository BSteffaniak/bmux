//! `<text>`, `<tspan>`, `<tref>` and `<textPath>`: whitespace processing, character
//! positioning, font matching and shaping with `bmux_fonts`, and conversion of glyph
//! outlines to paths.

use bmux_fonts::Face;
use bmux_fonts::reader::Tag;
use bmux_fonts::shape::{Feature, Script, shape_directed};
use bmux_raster::path::{Path, PathSink, Transform};

use crate::doc::{Kind, NodeId};
use crate::fonts::{Family, FontData, FontQuery, Style};
use crate::tree::{Group, Node, PathNode, Rect, Units};
use crate::values::{
    Unit, concat, parse_length, parse_length_list, parse_number_list, parse_path_data,
    parse_transform, rotate, segs_to_path,
};

use super::{Axis, Converter, State};

/// One addressable character.
#[derive(Debug, Clone)]
struct Char {
    ch: char,
    /// The element whose style applies.
    owner: NodeId,
    /// The `textPath` the character belongs to.
    text_path: Option<NodeId>,
    x: Option<f32>,
    y: Option<f32>,
    dx: f32,
    dy: f32,
    rotate: f32,
}

/// A run of characters shaped together.
struct Run {
    start: usize,
    end: usize,
    font: Option<FontData>,
}

/// A placed glyph.
struct PlacedGlyph {
    owner: NodeId,
    path: Path,
    /// Pen position before and after (for anchoring and decorations).
    x0: f32,
    x1: f32,
    y: f32,
    chunk: usize,
    text_path: Option<NodeId>,
    /// Advance and baseline origin for text-path layout.
    advance: f32,
    rotate: f32,
    font_size: f32,
    metrics: (f32, f32, f32, f32),
    /// The line box top and bottom (ascent and descent around the shifted baseline).
    top: f32,
    bottom: f32,
}

fn font_weight(v: &str, parent: f32) -> f32 {
    match v.trim() {
        "normal" => 400.0,
        "bold" => 700.0,
        "bolder" => {
            if parent < 350.0 {
                400.0
            } else if parent < 550.0 {
                700.0
            } else {
                900.0_f32.max(parent)
            }
        }
        "lighter" => {
            if parent < 550.0 {
                100.0
            } else if parent < 750.0 {
                400.0
            } else {
                700.0
            }
        }
        n => n
            .parse::<f32>()
            .ok()
            .filter(|w| (1.0..=1000.0).contains(w))
            .unwrap_or(parent),
    }
}

fn font_stretch(v: &str) -> f32 {
    match v.trim() {
        "ultra-condensed" => 50.0,
        "extra-condensed" => 62.5,
        "condensed" => 75.0,
        "semi-condensed" => 87.5,
        "semi-expanded" => 112.5,
        "expanded" => 125.0,
        "extra-expanded" => 150.0,
        "ultra-expanded" => 200.0,
        s => s
            .strip_suffix('%')
            .and_then(|p| p.trim().parse().ok())
            .unwrap_or(100.0),
    }
}

fn detect_script(text: &str) -> (Script, bool) {
    for c in text.chars() {
        let cp = u32::from(c);
        let s = match cp {
            0x0590..=0x05FF | 0xFB1D..=0xFB4F => return (Script::HEBREW, true),
            0x0600..=0x06FF
            | 0x0750..=0x077F
            | 0x08A0..=0x08FF
            | 0xFB50..=0xFDFF
            | 0xFE70..=0xFEFF => {
                return (Script::ARABIC, true);
            }
            0x0700..=0x074F => return (Script::SYRIAC, true),
            0x0400..=0x052F => Script::CYRILLIC,
            0x0370..=0x03FF => Script::GREEK,
            0x3040..=0x309F => Script::HIRAGANA,
            0x30A0..=0x30FF => Script::KATAKANA,
            0xAC00..=0xD7AF | 0x1100..=0x11FF => Script::HANGUL,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF => Script::HAN,
            0x0900..=0x097F => Script(*b"Deva"),
            0x0D00..=0x0D7F => Script(*b"Mlym"),
            _ if c.is_alphabetic() => Script::LATIN,
            _ => continue,
        };
        return (s, false);
    }
    (Script::LATIN, false)
}

/// A flattened path for `textPath` layout.
struct Guide {
    points: Vec<(f32, f32)>,
    lengths: Vec<f32>,
}

impl Guide {
    fn new(path: &Path) -> Option<Self> {
        let polys = path.flatten_subpaths(0.05);
        let mut points = Vec::new();
        for (i, (poly, closed)) in polys.into_iter().enumerate() {
            if i > 0 {
                // Only the first subpath is used for layout.
                break;
            }
            points.extend(poly.iter().map(|p| (p.x, p.y)));
            if closed && let Some(&first) = points.first() {
                points.push(first);
            }
        }
        if points.len() < 2 {
            return None;
        }
        let mut lengths = vec![0.0f32];
        for w in points.windows(2) {
            let d = libm::hypotf(w[1].0 - w[0].0, w[1].1 - w[0].1);
            lengths.push(lengths[lengths.len() - 1] + d);
        }
        Some(Self { points, lengths })
    }

    fn total(&self) -> f32 {
        self.lengths.last().copied().unwrap_or(0.0)
    }

    /// Position and tangent angle (degrees) at distance `d`, if on the path.
    #[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
    fn at(&self, d: f32) -> Option<(f32, f32, f32)> {
        if d < 0.0 || d > self.total() {
            return None;
        }
        let i = self
            .lengths
            .partition_point(|&l| l < d)
            .max(1)
            .min(self.points.len() - 1);
        let (a, b) = (self.points[i - 1], self.points[i]);
        let seg = self.lengths[i] - self.lengths[i - 1];
        let t = if seg > 0.0 {
            (d - self.lengths[i - 1]) / seg
        } else {
            0.0
        };
        #[allow(clippy::cast_possible_truncation)]
        let angle = libm::atan2(f64::from(b.1 - a.1), f64::from(b.0 - a.0)).to_degrees() as f32;
        Some((
            (b.0 - a.0).mul_add(t, a.0),
            (b.1 - a.1).mul_add(t, a.1),
            angle,
        ))
    }
}

/// Collects glyph outlines into a path with a transform.
struct GlyphSink<'a> {
    out: &'a mut Path,
    ts: Transform,
    started: bool,
}

impl PathSink for GlyphSink<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.ts.apply(x, y);
        self.out.move_to(x, y);
        self.started = true;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.ts.apply(x, y);
        self.out.line_to(x, y);
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let (cx, cy) = self.ts.apply(cx, cy);
        let (x, y) = self.ts.apply(x, y);
        self.out.quad_to(cx, cy, x, y);
    }
    fn curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        let (c1x, c1y) = self.ts.apply(c1x, c1y);
        let (c2x, c2y) = self.ts.apply(c2x, c2y);
        let (x, y) = self.ts.apply(x, y);
        self.out.curve_to(c1x, c1y, c2x, c2y, x, y);
    }
    fn close(&mut self) {
        self.out.close();
    }
}

fn transform_path(path: &Path, ts: &Transform, out: &mut Path) {
    let mut sink = GlyphSink {
        out,
        ts: *ts,
        started: false,
    };
    path.replay(&mut sink);
    let _ = sink.started;
}

impl Converter<'_> {
    fn font_query(&self, node: NodeId) -> FontQuery {
        let families = self.doc.prop(node, "font-family").map_or_else(
            || vec![Family::parse(&self.opt.font_family)],
            |v| {
                v.split(',')
                    .map(|f| f.trim().trim_matches(['"', '\'']).trim())
                    .filter(|f| !f.is_empty())
                    .map(Family::parse)
                    .collect()
            },
        );
        let mut weight = 400.0;
        let mut chain = Vec::new();
        let mut cur = Some(node);
        while let Some(n) = cur {
            chain.push(n);
            cur = self.doc.parent(n);
        }
        for &n in chain.iter().rev() {
            if let Some(v) = self.doc.attr(n, "font-weight") {
                weight = font_weight(v, weight);
            }
        }
        let style = match self.doc.prop(node, "font-style") {
            Some("italic") => Style::Italic,
            Some(s) if s.starts_with("oblique") => Style::Oblique,
            _ => Style::Normal,
        };
        let stretch = self
            .doc
            .prop(node, "font-stretch")
            .map_or(100.0, font_stretch);
        let mut families = families;
        if families.is_empty() {
            families.push(Family::parse(&self.opt.font_family));
        }
        FontQuery {
            families,
            weight,
            stretch,
            style,
        }
    }

    /// Collect raw characters with owners and the raw ranges of positioning elements.
    fn collect_chars(
        &self,
        node: NodeId,
        text_path: Option<NodeId>,
        raw: &mut Vec<(char, NodeId, Option<NodeId>, bool)>,
        ranges: &mut Vec<(NodeId, usize, usize)>,
        depth: usize,
    ) {
        if depth > 64 {
            return;
        }
        let start = raw.len();
        let preserve = self.doc.prop(node, "xml:space") == Some("preserve")
            || matches!(
                self.doc.prop(node, "white-space"),
                Some("pre" | "pre-wrap" | "break-spaces")
            );
        for &c in self.doc.children(node) {
            match &self.doc.nodes[c].kind {
                Kind::Text(t) => {
                    for ch in t.chars() {
                        raw.push((ch, node, text_path, preserve));
                    }
                }
                Kind::Element { tag, .. } => {
                    if self.doc.attr(c, "display").map(str::trim) == Some("none")
                        || !self.passes_conditions(c)
                    {
                        continue;
                    }
                    match tag.as_str() {
                        "tspan" | "a" => self.collect_chars(c, text_path, raw, ranges, depth + 1),
                        "textPath" if text_path.is_none() => {
                            let has_path = self.doc.href(c).is_some_and(|t| self.doc.is(t, "path"))
                                || self.doc.attr(c, "path").is_some();
                            if has_path {
                                self.collect_chars(c, Some(c), raw, ranges, depth + 1);
                            }
                        }
                        "tref" => {
                            if let Some(t) = self.doc.href(c) {
                                let text = self.doc.text_content(t);
                                let s = raw.len();
                                for ch in text.chars() {
                                    raw.push((ch, c, text_path, preserve));
                                }
                                ranges.push((c, s, raw.len()));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        ranges.push((node, start, raw.len()));
    }

    #[allow(clippy::too_many_lines)] // The text layout pipeline, stage by stage.
    pub fn convert_text(&mut self, node: NodeId, state: &State, out: &mut Vec<Node>) {
        let Some(fonts) = self.opt.fonts.clone() else {
            return;
        };
        let mut raw = Vec::new();
        let mut ranges = Vec::new();
        self.collect_chars(node, None, &mut raw, &mut ranges, 0);
        // Ranges were pushed in post-order; positioning applies ancestors first.
        ranges.sort_by_key(|&(n, s, e)| (s, std::cmp::Reverse(e), n));

        // Whitespace processing (CSS white-space: normal / SVG xml:space).
        let mut map: Vec<Option<usize>> = Vec::with_capacity(raw.len());
        let mut chars: Vec<Char> = Vec::with_capacity(raw.len());
        let mut prev_space = true;
        for &(ch, owner, text_path, preserve) in &raw {
            let ch = if matches!(ch, '\n' | '\r' | '\t') {
                ' '
            } else {
                ch
            };
            if !preserve && ch == ' ' {
                if prev_space {
                    map.push(None);
                    continue;
                }
                prev_space = true;
            } else {
                // A preserved space still absorbs collapsible spaces after it.
                prev_space = ch == ' ';
            }
            map.push(Some(chars.len()));
            chars.push(Char {
                ch,
                owner,
                text_path,
                x: None,
                y: None,
                dx: 0.0,
                dy: 0.0,
                rotate: 0.0,
            });
        }
        while let Some(last) = chars.last() {
            let preserve = raw
                .iter()
                .rev()
                .find(|r| r.1 == last.owner)
                .is_some_and(|r| r.3);
            if last.ch == ' ' && !preserve {
                chars.pop();
            } else {
                break;
            }
        }
        if chars.is_empty() {
            return;
        }
        let processed = |raw_index: usize, map: &[Option<usize>]| -> usize {
            map.iter()
                .skip(raw_index)
                .find_map(|m| *m)
                .unwrap_or(usize::MAX)
        };

        // Positioning attributes, ancestors first so descendants override.
        for &(el, s, e) in &ranges {
            let ps = processed(s, &map).min(chars.len());
            let pe = if e == 0 {
                0
            } else {
                processed(e, &map).min(chars.len())
            };
            if ps >= pe {
                continue;
            }
            let count = pe - ps;
            let lengths = |c: &mut Self, name: &str, axis: Axis| -> Vec<f32> {
                c.doc
                    .attr(el, name)
                    .map(parse_length_list)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|l| c.user_length(el, l, axis, state, Units::UserSpaceOnUse))
                    .collect()
            };
            let xs = lengths(self, "x", Axis::X);
            let ys = lengths(self, "y", Axis::Y);
            let dxs = lengths(self, "dx", Axis::X);
            let dys = lengths(self, "dy", Axis::Y);
            let rot = self
                .doc
                .attr(el, "rotate")
                .map(parse_number_list)
                .unwrap_or_default();
            for i in 0..count {
                let c = &mut chars[ps + i];
                if let Some(&v) = xs.get(i) {
                    c.x = Some(v);
                }
                if let Some(&v) = ys.get(i) {
                    c.y = Some(v);
                }
                if let Some(&v) = dxs.get(i) {
                    c.dx = v;
                }
                if let Some(&v) = dys.get(i) {
                    c.dy = v;
                }
                if !rot.is_empty() {
                    c.rotate = rot[i.min(rot.len() - 1)];
                }
            }
        }

        // Runs: same owner style and face.
        let mut runs: Vec<Run> = Vec::new();
        let mut queries: Vec<(NodeId, FontQuery)> = Vec::new();
        for i in 0..chars.len() {
            let owner = chars[i].owner;
            let query = if let Some((_, q)) = queries.iter().find(|(n, _)| *n == owner) {
                q.clone()
            } else {
                let q = self.font_query(owner);
                queries.push((owner, q.clone()));
                q
            };
            let ch = chars[i].ch;
            let primary = fonts.select(&query);
            let covers = |f: &FontData| {
                Face::parse(&f.data, f.index).is_ok_and(|face| face.glyph_index(ch) != 0)
            };
            let font = match primary {
                Some(p) if ch.is_whitespace() || ch.is_control() || covers(&p) => Some(p),
                p => fonts.fallback(ch, &query).or(p),
            };
            let same = runs.last().is_some_and(|r| {
                let prev = &chars[r.end - 1];
                r.end == i
                    && prev.owner == owner
                    && prev.text_path == chars[i].text_path
                    && match (&r.font, &font) {
                        (Some(a), Some(b)) => a.same_face(b),
                        (None, None) => true,
                        _ => false,
                    }
                    && chars[i].x.is_none()
                    && chars[i].y.is_none()
            });
            if same {
                if let Some(r) = runs.last_mut() {
                    r.end = i + 1;
                }
            } else {
                runs.push(Run {
                    start: i,
                    end: i + 1,
                    font,
                });
            }
        }

        // Shape and place.
        let mut glyphs: Vec<PlacedGlyph> = Vec::new();
        let (mut pen_x, mut pen_y) = (0.0f32, 0.0f32);
        let mut chunk = 0usize;
        let mut chunk_anchor: Vec<(f32, NodeId)> = Vec::new();
        for run in &runs {
            let owner = chars[run.start].owner;
            let font_size = self.font_size(owner);
            let letter_spacing = self
                .length_prop(owner, "letter-spacing", Axis::X, state)
                .unwrap_or(0.0);
            let word_spacing = self
                .length_prop(owner, "word-spacing", Axis::X, state)
                .unwrap_or(0.0);
            let text: String = chars[run.start..run.end].iter().map(|c| c.ch).collect();
            let byte_to_char: Vec<usize> = {
                let mut v = vec![0usize; text.len() + 1];
                for (ci, (bi, ch)) in text.char_indices().enumerate() {
                    for k in 0..ch.len_utf8() {
                        v[bi + k] = ci;
                    }
                }
                v[text.len()] = run.end - run.start;
                v
            };
            let Some(font) = &run.font else {
                // No face: advance by nothing, but honour explicit positions.
                for c in &chars[run.start..run.end] {
                    if let Some(x) = c.x {
                        pen_x = x;
                    }
                    if let Some(y) = c.y {
                        pen_y = y;
                    }
                }
                continue;
            };
            let Ok(mut face) = Face::parse(&font.data, font.index) else {
                continue;
            };
            let query = queries
                .iter()
                .find(|(n, _)| *n == owner)
                .map(|(_, q)| q.clone())
                .unwrap_or_default();
            let mut variations: Vec<(Tag, f32)> = Vec::new();
            if face.axes().iter().any(|a| a.tag == Tag::new(b"wght")) {
                variations.push((Tag::new(b"wght"), query.weight));
            }
            if face.axes().iter().any(|a| a.tag == Tag::new(b"wdth")) {
                variations.push((Tag::new(b"wdth"), query.stretch));
            }
            if let Some(v) = self.doc.prop(owner, "font-variation-settings") {
                for item in v.split(',') {
                    let item = item.trim();
                    let Some(q) = item.chars().next().filter(|c| *c == '"' || *c == '\'') else {
                        continue;
                    };
                    let rest = &item[1..];
                    let Some(close) = rest.find(q) else { continue };
                    let tag = &rest[..close];
                    if let (Ok(t), Ok(val)) = (
                        <[u8; 4]>::try_from(tag.as_bytes()),
                        rest[close + 1..].trim().parse::<f32>(),
                    ) {
                        variations.retain(|(x, _)| x.0 != t);
                        variations.push((Tag(t), val));
                    }
                }
            }
            if !variations.is_empty() {
                face.set_variations(&variations);
            }
            let metrics = face.metrics();
            let upem = f32::from(metrics.units_per_em.max(1));
            let scale = font_size / upem;
            let mut features: Vec<Feature> = Vec::new();
            if self.doc.prop(owner, "font-kerning") == Some("none") {
                features.push(Feature::off(*b"kern"));
            }
            if letter_spacing != 0.0 {
                features.push(Feature::off(*b"liga"));
                features.push(Feature::off(*b"clig"));
            }
            if let Some(v) = self.doc.prop(owner, "font-feature-settings") {
                features.extend(v.split(',').filter_map(Feature::parse_css));
            }
            let (script, rtl) = detect_script(&text);
            let shaped = shape_directed(&text, script, rtl, None, &features, &face);
            let baseline_offset = self.dominant_baseline_offset(owner, &metrics) * scale;
            let baseline_shift = self.baseline_shift(owner, state, script_offsets(&face, upem));
            let x_height = metrics.x_height.unwrap_or(metrics.ascent * 0.5);
            let glyph_metrics = (
                metrics.underline_position * scale,
                metrics.underline_thickness.max(upem / 20.0) * scale,
                metrics.strikeout_position * scale,
                x_height * scale,
            );
            let mut last_cluster: Option<usize> = None;
            for g in &shaped {
                let ci = byte_to_char.get(g.cluster as usize).copied().unwrap_or(0);
                let char_index = run.start + ci;
                let new_cluster = last_cluster != Some(ci);
                if new_cluster {
                    // Characters between the previous cluster and this one (inside a
                    // ligature) contribute their offsets too.
                    let c = &chars[char_index];
                    if c.x.is_some() || c.y.is_some() {
                        if char_index > 0 {
                            chunk += 1;
                        }
                        if let Some(x) = c.x {
                            pen_x = x;
                        }
                        if let Some(y) = c.y {
                            pen_y = y;
                        }
                    }
                    pen_x += c.dx;
                    pen_y += c.dy;
                }
                if chunk_anchor.len() <= chunk {
                    chunk_anchor.push((pen_x, chars[char_index].owner));
                }
                #[allow(clippy::cast_precision_loss)] // Font units are small integers.
                let (adv, xo, yo) = (
                    g.x_advance as f32 * scale,
                    g.x_offset as f32 * scale,
                    g.y_offset as f32 * scale,
                );
                let gx = pen_x + xo;
                let gy = pen_y - yo + baseline_offset - baseline_shift;
                let mut path = Path::new();
                if let Some(outline) = face.glyph_path(g.glyph_id) {
                    let rot = chars[char_index].rotate;
                    let mut ts = Transform::translate(gx, gy);
                    if rot != 0.0 {
                        ts = concat(&ts, &rotate(rot));
                    }
                    ts = concat(&ts, &Transform::scale(scale, -scale));
                    transform_path(&outline, &ts, &mut path);
                }
                let mut advance = adv;
                if new_cluster {
                    advance += letter_spacing;
                    if matches!(chars[char_index].ch, ' ' | '\u{a0}') {
                        advance += word_spacing;
                    }
                }
                glyphs.push(PlacedGlyph {
                    owner: chars[char_index].owner,
                    path,
                    x0: pen_x,
                    x1: pen_x + advance,
                    y: pen_y,
                    chunk,
                    text_path: chars[char_index].text_path,
                    advance,
                    rotate: chars[char_index].rotate,
                    font_size,
                    metrics: glyph_metrics,
                    top: f32::mul_add(
                        metrics.ascent,
                        -scale,
                        pen_y + baseline_offset - baseline_shift,
                    ),
                    bottom: f32::mul_add(
                        metrics.descent,
                        -scale,
                        pen_y + baseline_offset - baseline_shift,
                    ),
                });
                pen_x += advance;
                last_cluster = Some(ci);
            }
        }
        if glyphs.is_empty() {
            return;
        }

        // text-anchor per chunk.
        let chunks = chunk_anchor.len();
        for (ci, &(start_x, anchor_owner)) in chunk_anchor.iter().enumerate().take(chunks) {
            let end_x = glyphs
                .iter()
                .filter(|g| g.chunk == ci)
                .map(|g| g.x1)
                .fold(start_x, f32::max);
            let width = end_x - start_x;
            let shift = match self.doc.prop(anchor_owner, "text-anchor") {
                Some("middle") => -width / 2.0,
                Some("end") => -width,
                _ => 0.0,
            };
            if shift != 0.0 {
                for g in glyphs.iter_mut().filter(|g| g.chunk == ci) {
                    g.path = g.path.transformed(&Transform::translate(shift, 0.0));
                    g.x0 += shift;
                    g.x1 += shift;
                }
            }
        }

        // textPath layout.
        self.layout_text_paths(&mut glyphs, state);

        // Spans: one path per owner run, plus decorations.
        let mut nodes: Vec<Node> = Vec::new();
        // The text bounding box is the union of the glyph cells (advance by line box), as
        // browsers use for objectBoundingBox units and effects.
        let mut text_bbox: Option<Rect> = None;
        for g in &glyphs {
            let cell = if g.text_path.is_some() {
                super::path_bbox(&g.path)
            } else {
                Some(Rect::new(
                    g.x0.min(g.x1),
                    g.top,
                    (g.x1 - g.x0).abs(),
                    g.bottom - g.top,
                ))
            };
            if let Some(b) = cell {
                text_bbox = Some(text_bbox.map_or(b, |t| t.union(&b)));
            }
        }
        let mut spans: Vec<(NodeId, Path)> = Vec::new();
        for g in &glyphs {
            if g.path.is_empty() {
                continue;
            }
            match spans.last_mut() {
                Some((o, p)) if *o == g.owner => g.path.replay(p),
                _ => spans.push((g.owner, g.path.clone())),
            }
        }
        let mut under: Vec<Node> = Vec::new();
        let mut over: Vec<Node> = Vec::new();
        self.decorations(node, &glyphs, state, &mut under, &mut over);
        for (owner, path) in spans {
            if let Some(mut p) = self.path_node(owner, state, path) {
                if !p.visible {
                    continue;
                }
                p.id = String::new();
                nodes.push(Node::Path(Box::new(p)));
            }
        }
        let mut all = under;
        all.extend(nodes);
        all.extend(over);
        for n in &mut all {
            if let Node::Path(p) = n {
                p.paint_bbox = text_bbox;
            }
        }
        if let Some(b) = text_bbox
            && !all.is_empty()
        {
            // An invisible cell so group bounding boxes see the text box.
            if let Node::Path(mut cell) = super::rect_path_node(b) {
                cell.visible = false;
                cell.fill = None;
                all.push(Node::Path(cell));
            }
        }
        if !all.is_empty() {
            out.push(Node::Group(Box::new(Group {
                children: all,
                ..Group::default()
            })));
        }
    }

    /// `baseline-shift` in user units; `offsets` are the face's (subscript, superscript)
    /// offsets as fractions of the em.
    fn baseline_shift(&mut self, owner: NodeId, state: &State, offsets: (f32, f32)) -> f32 {
        // baseline-shift accumulates over tspan ancestors within the text element.
        let mut total = 0.0;
        let mut cur = Some(owner);
        while let Some(n) = cur {
            // The text element itself has no baseline to shift from.
            if self.doc.is(n, "text") {
                break;
            }
            if let Some(v) = self.doc.attr(n, "baseline-shift").map(str::trim) {
                let fs = self.font_size(n);
                total += match v {
                    "sub" => -offsets.0 * fs,
                    "super" => offsets.1 * fs,
                    "baseline" => 0.0,
                    s => parse_length(s).map_or(0.0, |l| {
                        if l.unit == Unit::Percent {
                            fs * l.n / 100.0
                        } else {
                            self.user_length(n, l, Axis::Y, state, Units::UserSpaceOnUse)
                        }
                    }),
                };
            }
            if self.doc.is(n, "text") {
                break;
            }
            cur = self.doc.parent(n);
        }
        total
    }

    /// The baseline offset (font units, y down) for `dominant-baseline` /
    /// `alignment-baseline`.
    fn dominant_baseline_offset(&self, owner: NodeId, m: &bmux_fonts::FontMetrics) -> f32 {
        let value = self
            .doc
            .attr(owner, "alignment-baseline")
            .filter(|v| !matches!(v.trim(), "auto" | "baseline"))
            .or_else(|| self.doc.prop(owner, "dominant-baseline"))
            .unwrap_or("auto");
        let x_height = m.x_height.unwrap_or(m.ascent * 0.5);
        match value.trim() {
            "middle" => x_height / 2.0,
            "central" => f32::midpoint(m.ascent, m.descent),
            "hanging" => m.ascent * 0.8,
            "text-before-edge" | "text-top" | "before-edge" => m.ascent,
            "text-after-edge" | "text-bottom" | "after-edge" | "ideographic" => m.descent,
            "mathematical" => m.ascent * 0.5,
            _ => 0.0,
        }
    }

    fn layout_text_paths(&mut self, glyphs: &mut [PlacedGlyph], state: &State) {
        let mut done: Vec<NodeId> = Vec::new();
        for i in 0..glyphs.len() {
            let Some(tp) = glyphs[i].text_path else {
                continue;
            };
            if done.contains(&tp) {
                continue;
            }
            done.push(tp);
            let path = if let Some(d) = self.doc.attr(tp, "path") {
                segs_to_path(&parse_path_data(d))
            } else if let Some(target) = self.doc.href(tp) {
                let p = segs_to_path(&parse_path_data(self.doc.attr(target, "d").unwrap_or("")));
                match self.doc.attr(target, "transform").and_then(parse_transform) {
                    Some(ts) => p.transformed(&ts),
                    None => p,
                }
            } else {
                Path::new()
            };
            let guide = Guide::new(&path);
            let total = guide.as_ref().map_or(0.0, Guide::total);
            let offset = self
                .doc
                .attr(tp, "startOffset")
                .and_then(parse_length)
                .map_or(0.0, |l| {
                    if l.unit == Unit::Percent {
                        total * l.n / 100.0
                    } else {
                        self.user_length(tp, l, Axis::X, state, Units::UserSpaceOnUse)
                    }
                });
            let first_x = glyphs
                .iter()
                .filter(|g| g.text_path == Some(tp))
                .map(|g| g.x0)
                .fold(f32::MAX, f32::min);
            let side_right = self.doc.attr(tp, "side").map(str::trim) == Some("right");
            for g in glyphs.iter_mut().filter(|g| g.text_path == Some(tp)) {
                let Some(guide) = &guide else {
                    g.path = Path::new();
                    continue;
                };
                // Undo the straight-line placement: glyph origin back to (0, baseline).
                let local = g.path.transformed(&Transform::translate(-g.x0, -g.y));
                let mid = offset + (g.x0 - first_x) + g.advance / 2.0;
                let mid = if side_right { total - mid } else { mid };
                match guide.at(mid) {
                    Some((px, py, angle)) => {
                        let angle = if side_right { angle + 180.0 } else { angle };
                        let mut ts = Transform::translate(px, py);
                        ts = concat(&ts, &rotate(angle));
                        ts = concat(&ts, &Transform::translate(-g.advance / 2.0, g.y));
                        g.path = local.transformed(&ts);
                    }
                    None => g.path = Path::new(),
                }
                let _ = (g.rotate, g.font_size);
            }
        }
    }

    /// `text-decoration` lines for elements that declare them.
    fn decorations(
        &mut self,
        text: NodeId,
        glyphs: &[PlacedGlyph],
        state: &State,
        under: &mut Vec<Node>,
        over: &mut Vec<Node>,
    ) {
        // (declaring element, kind) -> rects
        let mut lines: Vec<(NodeId, u8, Path)> = Vec::new();
        for g in glyphs {
            if g.text_path.is_some() {
                continue;
            }
            let mut cur = Some(g.owner);
            while let Some(n) = cur {
                if let Some(v) = self.doc.attr(n, "text-decoration") {
                    let (ul_pos, thick, strike, x_height) = g.metrics;
                    for (kind, word) in [(0u8, "underline"), (1, "overline"), (2, "line-through")] {
                        if !v.split_ascii_whitespace().any(|w| w == word) {
                            continue;
                        }
                        let y = match kind {
                            0 => g.y - ul_pos - thick / 2.0,
                            1 => g.y - (g.font_size - x_height).max(x_height * 2.0) - thick / 2.0,
                            _ => g.y - strike - thick / 2.0,
                        };
                        let rect = Rect::new(g.x0, y, g.x1 - g.x0, thick);
                        match lines.iter_mut().find(|(o, k, _)| *o == n && *k == kind) {
                            Some((_, _, p)) => rect.to_path().replay(p),
                            None => lines.push((n, kind, rect.to_path())),
                        }
                    }
                    break;
                }
                if n == text {
                    break;
                }
                cur = self.doc.parent(n);
            }
        }
        for (owner, kind, path) in lines {
            if let Some(p) = self.path_node(owner, state, path) {
                let node = Node::Path(Box::new(PathNode {
                    id: String::new(),
                    ..p
                }));
                if kind == 2 {
                    over.push(node);
                } else {
                    under.push(node);
                }
            }
        }
    }
}

/// The `OS/2` subscript and superscript y offsets as fractions of the em (defaults when the
/// table is missing, matching common browser fallbacks).
fn script_offsets(face: &Face<'_>, upem: f32) -> (f32, f32) {
    let read = |table: &[u8], at: usize| -> Option<f32> {
        let b = table.get(at..at + 2)?;
        Some(f32::from(i16::from_be_bytes([b[0], b[1]])))
    };
    face.table(bmux_fonts::face::tags::OS2)
        .and_then(|t| Some((read(t, 16)? / upem, read(t, 24)? / upem)))
        .filter(|(sub, sup)| *sub > 0.0 && *sup > 0.0)
        .unwrap_or((0.2, 1.0 / 3.0))
}
