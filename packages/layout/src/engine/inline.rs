//! Inline formatting contexts (CSS 2.1 §9.4.2, §10.8; CSS Text 3 §4 white space processing).
//!
//! The inline-level content of a block container is flattened into items (text, inline box
//! start / end, atomic inlines, floats, absolutely positioned boxes and forced breaks), its
//! text is white-space processed into one string, measured through the [`TextMeasurer`],
//! broken into line boxes greedily, aligned vertically (`vertical-align`, `line-height`) and
//! horizontally (`text-align`), and turned into line fragments.
//!
//! [`TextMeasurer`]: crate::text::TextMeasurer

use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::{
    Overflow, OverflowWrap, TextAlign, TextAlignLast, TextWrapMode, WhiteSpaceCollapse, WordBreak,
};
use bmux_css::properties::values::VerticalAlign;

use super::block::{Bfc, FlowCb, FlowOut, layout_float};
use super::{BoxCache, Constraint, Engine, Hoisted, Input, Mode, Needs, Sizing};
use crate::boxtree::{BoxId, BoxKind};
use crate::fragment::{Child, Fragment, FragmentKind, TextFragment};
use crate::geom::{AvailableSpace, Point, Size};
use crate::style::{StyleExt, resolve_lp_or_zero};
use crate::text::{BreakAfter, FontMetrics, TextSegment};

const EPSILON: f32 = 0.01;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    /// Text `[start, end)` of the context string.
    Text {
        start: usize,
        end: usize,
    },
    Open,
    Close,
    Atomic,
    Float,
    Abs,
    /// A forced line break; `visible` when it gives the line height (`<br>`, preserved
    /// newline).
    Break,
}

#[derive(Debug, Clone, Copy)]
struct Item {
    kind: ItemKind,
    box_id: BoxId,
    /// Index into `Prepared::maps` for text items.
    map: usize,
}

/// Mapping from context-string offsets to source text offsets for one text box.
#[derive(Debug, Clone, Default)]
struct SourceMap {
    /// `(context offset, source offset)` breakpoints, ascending.
    points: Vec<(usize, usize)>,
}

impl SourceMap {
    fn source(&self, offset: usize) -> usize {
        let index = self.points.partition_point(|&(c, _)| c <= offset);
        if index == 0 {
            return 0;
        }
        let (c, s) = self.points[index - 1];
        s + (offset - c)
    }
}

#[derive(Debug, Clone, Copy)]
enum PieceKind {
    Text {
        item: usize,
        start: usize,
        end: usize,
        width: f32,
        hanging: f32,
        whitespace: bool,
    },
    Open {
        item: usize,
        width: f32,
    },
    Close {
        item: usize,
        width: f32,
    },
    Atomic {
        item: usize,
    },
    Float {
        item: usize,
    },
    Abs {
        item: usize,
    },
    Break {
        item: usize,
    },
}

#[derive(Debug, Clone, Copy)]
struct Piece {
    kind: PieceKind,
    break_after: bool,
}

impl Prepared {
    /// Whether atomic inlines are among the content.
    fn has_atomics(&self) -> bool {
        self.pieces
            .iter()
            .any(|piece| matches!(piece.kind, PieceKind::Atomic { .. }))
    }
}

/// The prepared content of one inline formatting context.
#[derive(Debug)]
pub struct Prepared {
    /// Whether any float is among the content.
    has_floats: bool,
    /// Whether an inline box's edges use percentages (the content was prepared for one
    /// percentage basis).
    basis_dependent: bool,
    /// Bidi levels per byte of `text`, when any text is right-to-left.
    levels: Option<Vec<u8>>,
    text: Arc<str>,
    items: Vec<Item>,
    maps: Vec<SourceMap>,
    pieces: Vec<Piece>,
}

struct Collector {
    text: String,
    items: Vec<Item>,
    maps: Vec<SourceMap>,
    /// The last emitted character is a collapsible space.
    prev_space: bool,
}

fn collapses_spaces(style: &ComputedValues) -> bool {
    matches!(
        style.inherited.white_space_collapse,
        WhiteSpaceCollapse::Collapse
            | WhiteSpaceCollapse::PreserveBreaks
            | WhiteSpaceCollapse::Discard
    )
}

fn preserves_breaks(style: &ComputedValues) -> bool {
    matches!(
        style.inherited.white_space_collapse,
        WhiteSpaceCollapse::Preserve
            | WhiteSpaceCollapse::PreserveBreaks
            | WhiteSpaceCollapse::BreakSpaces
    )
}

impl Collector {
    fn collect(&mut self, e: &Engine<'_>, container: BoxId) {
        let tree = e.tree;
        for &child in &tree.get(container).children {
            let b = tree.get(child);
            if b.style.is_absolutely_positioned() {
                self.items.push(Item {
                    kind: ItemKind::Abs,
                    box_id: child,
                    map: 0,
                });
                continue;
            }
            if b.style.is_floated() {
                self.items.push(Item {
                    kind: ItemKind::Float,
                    box_id: child,
                    map: 0,
                });
                continue;
            }
            match &b.kind {
                BoxKind::Text(text) => self.push_text(child, text, &b.style),
                BoxKind::Inline => {
                    self.items.push(Item {
                        kind: ItemKind::Open,
                        box_id: child,
                        map: 0,
                    });
                    self.collect(e, child);
                    self.items.push(Item {
                        kind: ItemKind::Close,
                        box_id: child,
                        map: 0,
                    });
                }
                BoxKind::LineBreak => {
                    self.trim_trailing_space();
                    self.items.push(Item {
                        kind: ItemKind::Break,
                        box_id: child,
                        map: 0,
                    });
                    self.prev_space = true;
                }
                _ => {
                    self.items.push(Item {
                        kind: ItemKind::Atomic,
                        box_id: child,
                        map: 0,
                    });
                    self.prev_space = false;
                }
            }
        }
    }

    /// Removes a collapsible space emitted just before a preserved break.
    fn trim_trailing_space(&mut self) {
        if !self.prev_space || !self.text.ends_with(' ') {
            return;
        }
        if let Some(item) = self.items.last_mut()
            && let ItemKind::Text { start, end } = &mut item.kind
            && *end == self.text.len()
            && *end > *start
        {
            *end -= 1;
            self.text.pop();
        }
    }

    #[allow(clippy::too_many_lines)]
    // White space processing is one character loop with its mapping state.
    fn push_text(&mut self, box_id: BoxId, source: &str, style: &ComputedValues) {
        let collapse = collapses_spaces(style);
        let breaks = preserves_breaks(style);
        let tab_spaces = match style.inherited.tab_size {
            bmux_css::properties::values::TabSize::Number(n) => n.max(0.0).round(),
            bmux_css::properties::values::TabSize::Length(_) => 8.0,
        };
        let mut map = SourceMap::default();
        let mut start = self.text.len();
        let mut delta_known = false;
        let mut last_delta: isize = 0;
        let record = |text_len: usize,
                      src: usize,
                      map: &mut SourceMap,
                      delta_known: &mut bool,
                      last_delta: &mut isize| {
            #[allow(clippy::cast_possible_wrap)]
            // Offsets are far below isize::MAX.
            let delta = src as isize - text_len as isize;
            if !*delta_known || delta != *last_delta {
                map.points.push((text_len, src));
                *last_delta = delta;
                *delta_known = true;
            }
        };
        let mut chars = source.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            let is_ws = matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{c}');
            if ch == '\n' && breaks {
                // A preserved segment break: end the text item, emit a break.
                if collapse {
                    self.trim_trailing_space_in_progress(start);
                }
                let end = self.text.len();
                if end > start {
                    self.items.push(Item {
                        kind: ItemKind::Text { start, end },
                        box_id,
                        map: self.maps.len(),
                    });
                    self.maps.push(std::mem::take(&mut map));
                    delta_known = false;
                }
                self.items.push(Item {
                    kind: ItemKind::Break,
                    box_id,
                    map: 0,
                });
                start = self.text.len();
                self.prev_space = collapse;
                continue;
            }
            if ch == '\r' && chars.peek().is_some_and(|&(_, n)| n == '\n') {
                continue;
            }
            if is_ws && collapse {
                if !self.prev_space {
                    record(
                        self.text.len(),
                        index,
                        &mut map,
                        &mut delta_known,
                        &mut last_delta,
                    );
                    self.text.push(' ');
                    self.prev_space = true;
                }
                continue;
            }
            if ch == '\t' && !collapse {
                record(
                    self.text.len(),
                    index,
                    &mut map,
                    &mut delta_known,
                    &mut last_delta,
                );
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                // tab_spaces is a small rounded non-negative number.
                let count = tab_spaces as usize;
                for _ in 0..count.max(1) {
                    self.text.push(' ');
                }
                delta_known = false;
                self.prev_space = false;
                continue;
            }
            let ch = if matches!(ch, '\n' | '\r' | '\u{c}') {
                ' '
            } else {
                ch
            };
            record(
                self.text.len(),
                index,
                &mut map,
                &mut delta_known,
                &mut last_delta,
            );
            self.text.push(ch);
            self.prev_space = false;
        }
        let end = self.text.len();
        if end > start {
            self.items.push(Item {
                kind: ItemKind::Text { start, end },
                box_id,
                map: self.maps.len(),
            });
            self.maps.push(map);
        }
    }

    fn trim_trailing_space_in_progress(&mut self, start: usize) {
        if self.prev_space && self.text.len() > start && self.text.ends_with(' ') {
            self.text.pop();
        } else {
            self.trim_trailing_space();
        }
    }
}

/// Inline start / end widths of an inline box (margin + border + padding), honouring split
/// flags.
fn inline_edges(e: &Engine<'_>, id: BoxId, cb_width: Option<f32>) -> (f32, f32) {
    let b = e.tree.get(id);
    let margin = b.style.margin_or_zero(cb_width);
    let pb = b.style.padding_border(cb_width);
    let start = margin.left + pb.left;
    let end = margin.right + pb.right;
    (
        if b.split.first { start } else { 0.0 },
        if b.split.last { end } else { 0.0 },
    )
}

/// A context's lines laid out ahead ([`super::parallel`]), for its cache.
pub struct Warmed {
    container: BoxId,
    width: f32,
    prepared: Arc<Prepared>,
    /// The lines, when they are cacheable (no floats and no atomic inlines in the content).
    lines: Option<CachedLines>,
}

impl Warmed {
    /// The context's block container.
    pub const fn container(&self) -> BoxId {
        self.container
    }
}

/// Whether `cache` holds lines for content `width`.
pub fn lines_cached(cache: &BoxCache, width: f32) -> bool {
    cache
        .lines
        .iter()
        .flatten()
        .any(|(key, lines)| key.width == width.to_bits() || lines.fits(width))
}

/// The prepared content `cache` holds that applies at containing-block `width`.
pub fn cached_prepared(cache: &BoxCache, width: f32) -> Option<Arc<Prepared>> {
    cache
        .inline
        .as_ref()
        .filter(|(key, prepared)| !prepared.basis_dependent || *key == Some(width.to_bits()))
        .map(|(_, prepared)| Arc::clone(prepared))
}

/// Whether `cache` holds the prepared content of its context, for whatever width.
pub const fn is_prepared(cache: &BoxCache) -> bool {
    cache.inline.is_some()
}

/// The content of a context prepared as its intrinsic size needs it, for [`store_prepared`].
/// Touches no cache.
pub fn prepare_ahead(e: &Engine<'_>, container: BoxId) -> Arc<Prepared> {
    let mut prepared = prepare(e, container, None);
    prepared.levels = bidi_levels(e, container, &prepared);
    Arc::new(prepared)
}

/// Stores what [`prepare_ahead`] gave in its container's cache.
pub fn store_prepared(cache: &mut BoxCache, prepared: Arc<Prepared>) {
    cache.inline = Some((None, prepared));
}

/// Lays out `container`'s lines at content `width` as the flow would with no float
/// around, for [`store_warmed`]. Touches no cache: content with atomic inlines (laid out
/// through the cache) or floats is only prepared.
pub fn warm(
    e: &mut Engine<'_>,
    container: BoxId,
    width: f32,
    prepared: Option<Arc<Prepared>>,
) -> Warmed {
    let prepared = prepared.unwrap_or_else(|| {
        let mut prepared = prepare(e, container, Some(width));
        prepared.levels = bidi_levels(e, container, &prepared);
        Arc::new(prepared)
    });
    let lines = (!prepared.pieces.is_empty() && !prepared.has_floats && !prepared.has_atomics())
        .then(|| {
            let mut bfc = Bfc::default();
            let cb = FlowCb {
                x: 0.0,
                width,
                height: None,
                mode: Mode::Layout,
            };
            let mut out = FlowOut::default();
            let last_visible_top = layout_lines(e, container, &prepared, &mut bfc, cb, &mut out);
            CachedLines::new(e, (container, &prepared), out, last_visible_top, bfc.pos)
        });
    Warmed {
        container,
        width,
        prepared,
        lines,
    }
}

/// Stores lines laid out ahead in their container's cache, where the flow finds them.
pub fn store_warmed(cache: &mut BoxCache, warmed: Warmed, trash: &mut super::Trash) {
    let width = warmed.width.to_bits();
    if cache
        .inline
        .as_ref()
        .is_none_or(|(key, prepared)| prepared.basis_dependent && *key != Some(width))
    {
        cache.inline = Some((Some(width), Arc::clone(&warmed.prepared)));
    }
    let Some(lines) = warmed.lines else {
        return;
    };
    if lines_cached(cache, warmed.width) {
        return;
    }
    let key = InlineKey {
        width,
        height: None,
        layout: true,
    };
    cache.lines.swap(0, 1);
    trash.lines(cache.lines[0].replace((key, Arc::new(lines))));
}

/// The bidi levels of `container`'s prepared content: none (every character strong
/// left-to-right) in lines of `text-orientation: upright` text (CSS Writing Modes 4 §5.1).
fn bidi_levels(e: &Engine<'_>, container: BoxId, prepared: &Prepared) -> Option<Vec<u8>> {
    use bmux_css::properties::keywords::TextOrientation;
    let style = &e.tree.get(container).style;
    let upright = style.inherited.text_orientation == TextOrientation::Upright
        && crate::text::upright_orientation(style).is_some();
    if prepared.pieces.is_empty() || upright {
        return None;
    }
    e.measurer.bidi_levels(&prepared.text, style.is_rtl())
}

/// The prepared content of a context with bidi levels, from the box's cache when it was
/// prepared for the same percentage basis since the box (or anything inside it) changed:
/// collecting and measuring text does not depend on the line width.
fn prepared(e: &mut Engine<'_>, container: BoxId, cb_width: Option<f32>) -> Arc<Prepared> {
    // Content without percentage inline margins or padding prepares the same for any
    // basis (one entry); other content is kept for the latest basis.
    let key = cb_width.map(f32::to_bits);
    let cache = &e.cache[container.index()].inline;
    if e.resume.is_none()
        && let Some((cached, prepared)) = cache
        && (!prepared.basis_dependent || *cached == key)
    {
        return Arc::clone(prepared);
    }
    let mut prepared = prepare(e, container, cb_width);
    prepared.levels = bidi_levels(e, container, &prepared);
    let prepared = Arc::new(prepared);
    if e.resume.is_none() {
        e.cache[container.index()].inline = Some((key, Arc::clone(&prepared)));
    }
    prepared
}

/// The inline content of a context resuming at a source text offset `resumed` holds: what
/// precedes it goes (text, atomic inlines, floats and positioned boxes that do not go on,
/// inline boxes that closed), the text item holding it starts there, and the inline boxes
/// still open around it stay open. Of several offsets the last counts (the others are of
/// earlier pages). When none is left but text was shown to its end, what follows that text
/// stays. `None` when the context holds no such text.
fn resume_items(
    e: &Engine<'_>,
    text: &str,
    items: &[Item],
    maps: &[SourceMap],
    resumed: &crate::fragmentation::Resumed,
) -> Option<Vec<Item>> {
    let tree = e.tree;
    // The first item to stay (and where it starts), and the node saying so.
    let mut first: Option<(usize, Option<usize>)> = None;
    let mut last = None;
    for (index, item) in items.iter().enumerate() {
        let ItemKind::Text { start, end } = item.kind else {
            continue;
        };
        let Some(node) = tree.get(item.box_id).node else {
            continue;
        };
        let Some(&offset) = resumed.texts.get(&node) else {
            continue;
        };
        if offset == crate::fragmentation::Resumed::SHOWN {
            first = Some((index + 1, None));
            continue;
        }
        if last == Some(node) {
            continue;
        }
        let map = &maps[item.map];
        // The first context offset at or past the source offset, within this item.
        let mut position = start;
        while position < end {
            if map.source(position) >= offset {
                first = Some((index, Some(position)));
                last = Some(node);
                break;
            }
            position += text[position..].chars().next().map_or(1, char::len_utf8);
        }
    }
    let (index, at) = first?;
    let goes_on = |item: &Item| {
        matches!(item.kind, ItemKind::Float | ItemKind::Abs) && resumed.aside.contains(&item.box_id)
    };
    let mut open: Vec<usize> = Vec::new();
    let mut aside: Vec<usize> = Vec::new();
    for (i, item) in items[..index].iter().enumerate() {
        match item.kind {
            ItemKind::Open => open.push(i),
            ItemKind::Close => {
                if let Some(position) = open.iter().rposition(|&o| items[o].box_id == item.box_id) {
                    open.remove(position);
                }
            }
            _ if goes_on(item) => aside.push(i),
            _ => {}
        }
    }
    open.extend(aside);
    open.sort_unstable();
    let mut out: Vec<Item> = open.into_iter().map(|i| items[i]).collect();
    let mut rest = items[index..].iter().copied();
    if let Some(at) = at
        && let Some(mut item) = rest.next()
    {
        if let ItemKind::Text { end, .. } = item.kind {
            item.kind = ItemKind::Text { start: at, end };
        }
        out.push(item);
    }
    out.extend(rest);
    Some(out)
}

/// Whether an inline box's margins, borders and padding depend on the percentage basis.
fn edges_depend_on_basis(e: &Engine<'_>, id: BoxId) -> bool {
    inline_edges(e, id, Some(0.0)) != inline_edges(e, id, Some(1000.0))
}

#[allow(clippy::too_many_lines)]
// Collection, measurement and break opportunities of one context.
fn prepare(e: &Engine<'_>, container: BoxId, cb_width: Option<f32>) -> Prepared {
    let mut collector = Collector {
        text: String::new(),
        items: Vec::new(),
        maps: Vec::new(),
        prev_space: true,
    };
    collector.collect(e, container);
    let Collector {
        text,
        mut items,
        maps,
        ..
    } = collector;
    if let Some(resume) = e.resume
        && let Some(resumed) = resume_items(e, &text, &items, &maps, resume)
    {
        items = resumed;
    }
    let tree = e.tree;
    let mut pieces: Vec<Piece> = Vec::with_capacity(items.len() * 2);
    let mut segments: Vec<TextSegment> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match item.kind {
            ItemKind::Text { start, end } => {
                let style = &tree.get(item.box_id).style;
                let slice = &text[start..end];
                segments.clear();
                e.measurer.segments(slice, style, &mut segments);
                let nowrap = style.inherited.text_wrap_mode == TextWrapMode::Nowrap;
                let collapse = collapses_spaces(style);
                let mut seg_start = start;
                let count = segments.len();
                for (n, segment) in segments.iter().enumerate() {
                    let seg_end = start + segment.end;
                    let ends_in_space =
                        segment.hanging_width > 0.0 || text[seg_start..seg_end].ends_with(' ');
                    let break_after = !nowrap
                        && match segment.break_after {
                            BreakAfter::Allowed => true,
                            BreakAfter::None => n + 1 == count && ends_in_space,
                        };
                    let whitespace =
                        collapse && text[seg_start..seg_end].bytes().all(|b| b == b' ');
                    pieces.push(Piece {
                        kind: PieceKind::Text {
                            item: index,
                            start: seg_start,
                            end: seg_end,
                            width: segment.width,
                            hanging: segment.hanging_width,
                            whitespace,
                        },
                        break_after,
                    });
                    seg_start = seg_end;
                }
            }
            ItemKind::Open => {
                let (start, _) = inline_edges(e, item.box_id, cb_width);
                pieces.push(Piece {
                    kind: PieceKind::Open {
                        item: index,
                        width: start,
                    },
                    break_after: false,
                });
            }
            ItemKind::Close => {
                let (_, end) = inline_edges(e, item.box_id, cb_width);
                pieces.push(Piece {
                    kind: PieceKind::Close {
                        item: index,
                        width: end,
                    },
                    break_after: false,
                });
            }
            ItemKind::Atomic => {
                // A break is allowed before and after an atomic inline.
                for piece in pieces.iter_mut().rev() {
                    match piece.kind {
                        PieceKind::Open { .. } => {}
                        PieceKind::Text { .. }
                        | PieceKind::Atomic { .. }
                        | PieceKind::Close { .. } => {
                            if !matches!(piece.kind, PieceKind::Close { .. }) || piece.break_after {
                                piece.break_after = true;
                            }
                            break;
                        }
                        _ => break,
                    }
                }
                pieces.push(Piece {
                    kind: PieceKind::Atomic { item: index },
                    break_after: true,
                });
            }
            ItemKind::Float => pieces.push(Piece {
                kind: PieceKind::Float { item: index },
                break_after: false,
            }),
            ItemKind::Abs => pieces.push(Piece {
                kind: PieceKind::Abs { item: index },
                break_after: false,
            }),
            ItemKind::Break => pieces.push(Piece {
                kind: PieceKind::Break { item: index },
                break_after: true,
            }),
        }
    }
    // Close pieces stick to the text before them: move break opportunities past them.
    for i in 1..pieces.len() {
        if matches!(pieces[i].kind, PieceKind::Close { .. })
            && pieces[i - 1].break_after
            && !matches!(pieces[i - 1].kind, PieceKind::Break { .. })
        {
            pieces[i - 1].break_after = false;
            pieces[i].break_after = true;
        }
    }
    Prepared {
        has_floats: items.iter().any(|item| item.kind == ItemKind::Float),
        basis_dependent: items
            .iter()
            .any(|item| item.kind == ItemKind::Open && edges_depend_on_basis(e, item.box_id)),
        levels: None,
        text: Arc::from(text),
        items,
        maps,
        pieces,
    }
}

/// The layout bounds of an inline box relative to its own baseline.
#[derive(Debug, Clone, Copy)]
struct Bounds {
    top: f32,
    bottom: f32,
}

fn line_height_px(style: &ComputedValues, metrics: &FontMetrics) -> f32 {
    match style.inherited.line_height {
        bmux_css::properties::values::ComputedLineHeight::Normal => metrics.normal_line_height(),
        _ => style.line_height_px(),
    }
}

fn strut_bounds(style: &ComputedValues, metrics: &FontMetrics) -> Bounds {
    let line_height = line_height_px(style, metrics);
    let half_leading = (line_height - metrics.content_height()) / 2.0;
    Bounds {
        top: -(metrics.ascent + half_leading),
        bottom: metrics.descent + half_leading,
    }
}

/// Atomic inline placement data.
#[derive(Debug, Clone)]
struct AtomicLayout {
    /// Margin-box size.
    outer: Size,
    /// Baseline from the margin-box top.
    baseline: f32,
    margin_left: f32,
    margin_top: f32,
    fragment: Option<Arc<Fragment>>,
    hoisted: Vec<Hoisted>,
}

fn layout_atomic(e: &mut Engine<'_>, id: BoxId, cb: FlowCb) -> AtomicLayout {
    let tree = e.tree;
    let b = tree.get(id);
    let margin = b.style.margin_or_zero(Some(cb.width));
    let input = Input {
        known: Size::NONE,
        parent: Size::new(Some(cb.width), cb.height),
        available: Size::new(
            AvailableSpace::Definite(cb.width),
            AvailableSpace::MaxContent,
        ),
        mode: cb.mode,
        needs: Needs::All,
        sizing: Sizing::Inherent,
        definite: crate::geom::Size::new(true, true),
    };
    let output = e.layout_box(id, input);
    let outer = Size::new(
        output.size.width + margin.horizontal(),
        output.size.height + margin.vertical(),
    );
    let clips = b.style.css().reset.overflow_x != Overflow::Visible
        || b.style.css().reset.overflow_y != Overflow::Visible;
    let own_baseline = match b.kind {
        BoxKind::Block if clips => None,
        BoxKind::Block => output.last_baseline,
        BoxKind::Flex | BoxKind::Grid | BoxKind::Table => output.first_baseline,
        BoxKind::Replaced(content) if content.text_baseline => {
            // One line of text centred in the content box: its baseline sits
            // `(height - (ascent + descent)) / 2 + ascent` below the content top, as a line
            // box of any height centred there would put it.
            let metrics = e.measurer.metrics(&b.style);
            let pb = b.style.padding_border(Some(cb.width));
            let content_height = output.size.height - pb.top - pb.bottom;
            Some(
                pb.top
                    + (content_height - (metrics.ascent + metrics.descent)) / 2.0
                    + metrics.ascent,
            )
        }
        _ => None,
    };
    let baseline = own_baseline.map_or(outer.height, |b| margin.top + b);
    let mut fragment = output.fragment;
    if let Some(f) = &mut fragment {
        let mut owned = (**f).clone();
        owned.margin = margin;
        *f = Arc::new(owned);
    }
    AtomicLayout {
        outer,
        baseline,
        margin_left: margin.left,
        margin_top: margin.top,
        fragment,
        hoisted: output.hoisted,
    }
}

/// A piece placed on a line.
/// Marks a placed `Abs` item as a forced line break (`<br>`) of the item in the low bits.
const BREAK_ITEM: usize = 1 << (usize::BITS - 1);

#[derive(Debug, Clone)]
enum Placed {
    Text {
        item: usize,
        start: usize,
        end: usize,
        x: f32,
        width: f32,
    },
    Open {
        item: usize,
        x: f32,
    },
    Close {
        item: usize,
        x: f32,
    },
    Atomic {
        item: usize,
        x: f32,
    },
    Abs {
        item: usize,
        x: f32,
    },
}

/// One inline box on a line during vertical alignment.
#[derive(Debug, Clone)]
struct LineBox {
    /// The box (`None` for the root inline box).
    box_id: Option<BoxId>,
    parent: Option<usize>,
    bounds: Bounds,
    metrics: FontMetrics,
    /// Baseline shift relative to the parent's baseline (positive is down).
    shift: f32,
    /// `top` / `bottom` alignment.
    edge: Option<bool>,
    /// Final baseline position from the line top.
    baseline: f32,
    start_x: f32,
    end_x: f32,
    first: bool,
    last: bool,
}

fn vertical_shift(
    va: &VerticalAlign<f32>,
    parent_metrics: &FontMetrics,
    parent_font_size: f32,
    bounds: Bounds,
) -> (f32, Option<bool>) {
    match va {
        VerticalAlign::Baseline => (0.0, None),
        VerticalAlign::Sub => (parent_font_size / 5.0 + 1.0, None),
        VerticalAlign::Super => (-(parent_font_size / 3.0 + 1.0), None),
        VerticalAlign::TextTop => (-parent_metrics.ascent - bounds.top, None),
        VerticalAlign::TextBottom => (parent_metrics.descent - bounds.bottom, None),
        VerticalAlign::Middle => (
            -(parent_metrics.x_height / 2.0) - f32::midpoint(bounds.top, bounds.bottom),
            None,
        ),
        VerticalAlign::LengthPercentage(v) => (-v, None),
        VerticalAlign::Top => (0.0, Some(true)),
        VerticalAlign::Bottom => (0.0, Some(false)),
    }
}

/// The working lists of one line ([`layout_lines`]), reused from line to line and, through
/// [`Engine::line_scratch`], from one inline formatting context to the next.
#[derive(Default)]
pub struct LineScratch {
    placed: Vec<Placed>,
    abs_here: Vec<(usize, f32)>,
    boxes: Vec<LineBox>,
    stack: Vec<usize>,
    box_of_item: Vec<(usize, usize)>,
    placed_box: Vec<usize>,
    rel: Vec<f32>,
    root_of: Vec<usize>,
    extents: Vec<(f32, f32)>,
    shifts: Vec<f32>,
    grown: Vec<f32>,
    frames: Vec<(usize, Vec<Child>)>,
}

struct LineState {
    cursor: usize,
    /// Byte offset into the text piece at `cursor` (emergency breaks).
    offset: Option<usize>,
    open: Vec<usize>,
    atomics: Vec<Option<AtomicLayout>>,
    first_line: bool,
}

/// Lays out an inline formatting context into line boxes.
#[allow(clippy::too_many_lines)]
// Line breaking, vertical alignment and fragment building share per-line state.
pub fn layout_inline_content(
    e: &mut Engine<'_>,
    container: BoxId,
    bfc: &mut Bfc,
    cb: FlowCb,
    out: &mut FlowOut,
) {
    let prepared = prepared(e, container, Some(cb.width));
    if prepared.pieces.is_empty() {
        return;
    }
    // Without floats, in the context or among the lines' content, the lines do not depend
    // on where they start: reuse the box's lines from an earlier layout at the same width,
    // moved to the current position.
    let cacheable = bfc.floats.is_empty() && !prepared.has_floats;
    let key = InlineKey {
        width: cb.width.to_bits(),
        height: cb.height.map(f32::to_bits),
        layout: cb.mode == super::Mode::Layout,
    };
    let base = Point::new(cb.x, bfc.current());
    // Lines laid out with fragments also answer size-only requests. Without atomic inlines
    // (laid out per mode, sized against the containing block's height) lines are the same
    // in either mode and at any height.
    let atomics = prepared.has_atomics();
    let cached = e.cache[container.index()]
        .lines
        .iter()
        .flatten()
        .find(|(cached_key, _)| {
            cached_key.width == key.width
                && (!atomics
                    || (cached_key.height == key.height && (cached_key.layout || !key.layout)))
        })
        .map(|(_, lines)| Arc::clone(lines));
    // One line laid out at another width that fits this one lays out the same, in a line
    // box of this width.
    let resized = || {
        e.cache[container.index()]
            .lines
            .iter()
            .flatten()
            .find(|(_, lines)| !atomics && lines.fits(cb.width))
            .map(|(_, lines)| Arc::clone(lines))
    };
    if cacheable
        && cached.is_none()
        && let Some(lines) = resized()
        && let [(point, line)] = lines.out.children.as_slice()
    {
        e.stats.cache_hits += 1;
        // They hold while no float reaches below where they start (a flow record of what
        // holds them must know).
        bfc.floats.note(base.y);
        let mut line = Fragment::clone(line);
        line.size.width = cb.width;
        line.compute_overflow();
        if let Some(last_top) = lines.last_visible_top {
            bfc.commit();
            bfc.pos = base.y + lines.end;
            bfc.floats.raise_ceiling(base.y + last_top);
        }
        out.children.push((*point + base, Arc::new(line)));
        if out.first_baseline.is_none() {
            out.first_baseline = lines.out.first_baseline.map(|b| b + base.y);
        }
        if let Some(last) = lines.out.last_baseline {
            out.last_baseline = Some(last + base.y);
        }
        return;
    }
    if cacheable && let Some(lines) = cached {
        e.stats.cache_hits += 1;
        bfc.floats.note(base.y);
        if let Some(last_top) = lines.last_visible_top {
            bfc.commit();
            bfc.pos = base.y + lines.end;
            bfc.floats.raise_ceiling(base.y + last_top);
        }
        out.children.extend(
            lines
                .out
                .children
                .iter()
                .map(|(point, fragment)| (*point + base, Arc::clone(fragment))),
        );
        out.hoisted
            .extend(lines.out.hoisted.iter().map(|h| h.translated(base)));
        if out.first_baseline.is_none() {
            out.first_baseline = lines.out.first_baseline.map(|b| b + base.y);
        }
        if let Some(last) = lines.out.last_baseline {
            out.last_baseline = Some(last + base.y);
        }
        return;
    }
    if !cacheable {
        layout_lines(e, container, &prepared, bfc, cb, out);
        return;
    }
    let mut own = FlowOut::default();
    let last_visible_top = layout_lines(e, container, &prepared, bfc, cb, &mut own);
    // The output takes the lines where they are; the cache keeps them (not a copy)
    // relative to where they start.
    out.children.extend(
        own.children
            .iter()
            .map(|(point, fragment)| (*point, Arc::clone(fragment))),
    );
    out.hoisted.extend(own.hoisted.iter().cloned());
    if out.first_baseline.is_none() {
        out.first_baseline = own.first_baseline;
    }
    if own.last_baseline.is_some() {
        out.last_baseline = own.last_baseline;
    }
    let back = Point::new(-base.x, -base.y);
    for child in &mut own.children {
        child.0 = child.0 + back;
    }
    for hoisted in &mut own.hoisted {
        *hoisted = hoisted.translated(back);
    }
    own.first_baseline = own.first_baseline.map(|b| b - base.y);
    own.last_baseline = own.last_baseline.map(|b| b - base.y);
    let lines = CachedLines::new(
        e,
        (container, &prepared),
        own,
        last_visible_top.map(|top| top - base.y),
        bfc.pos - base.y,
    );
    // Two entries (a flex or grid container may size its items at another width than it
    // lays them out at), the latest first; an entry for the same size is replaced.
    let entries = &mut e.cache[container.index()].lines;
    let same = entries[1]
        .as_ref()
        .is_some_and(|(k, _)| k.width == key.width && (!atomics || k.height == key.height));
    if !same {
        entries.swap(0, 1);
    }
    let old = entries[0].replace((key, Arc::new(lines)));
    e.trash.lines(old);
}

/// What lines were laid out for: the containing block's width and height and the mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineKey {
    width: u32,
    height: Option<u32>,
    layout: bool,
}

/// A context's lines laid out without floats, relative to where they started (the
/// containing block's left edge and the position content would start at).
#[derive(Debug)]
pub struct CachedLines {
    out: FlowOut,
    /// The top of the last line that took space, when any did.
    last_visible_top: Option<f32>,
    /// The block position after the last line.
    end: f32,
    /// The right edge of the content when the lines are one line that lays out the same
    /// in any containing block at least that wide ([`single_line`]).
    single: Option<f32>,
}

impl CachedLines {
    fn new(
        e: &Engine<'_>,
        (container, prepared): (BoxId, &Prepared),
        out: FlowOut,
        last_visible_top: Option<f32>,
        end: f32,
    ) -> Self {
        let single = single_line(e, container, prepared, &out);
        Self {
            out,
            last_visible_top,
            end,
            single,
        }
    }

    /// Whether the lines are one line that a containing block `width` wide lays out the
    /// same (but for the line box's width).
    fn fits(&self, width: f32) -> bool {
        self.single.is_some_and(|right| right <= width + EPSILON)
    }
}

/// The right edge of the content of lines laid out in `out`, when they are one line that
/// any containing block at least that wide lays out the same but for the line box's
/// width: one line, start aligned, left to right, with no atomic inlines, floats or
/// out-of-flow boxes, inline edges and indent that do not depend on the width. Greedy
/// line breaking puts all of the content on one line wherever it fits, and nothing on
/// such a line moves with the line's width.
fn single_line(
    e: &Engine<'_>,
    container: BoxId,
    prepared: &Prepared,
    out: &FlowOut,
) -> Option<f32> {
    let [(_, line)] = out.children.as_slice() else {
        return None;
    };
    let style = &e.tree.get(container).style;
    let indent = &style.inherited.text_indent;
    let fixed_indent =
        (resolve_lp_or_zero(indent, Some(0.0)) - resolve_lp_or_zero(indent, Some(1.0e4))).abs()
            < EPSILON;
    let start = matches!(
        effective_align(style, true),
        TextAlign::Start | TextAlign::Left
    );
    (matches!(line.kind, FragmentKind::Line { .. })
        && out.hoisted.is_empty()
        && !prepared.has_floats
        && !prepared.basis_dependent
        && !prepared.has_atomics()
        && !style.is_rtl()
        && fixed_indent
        && start)
        .then(|| {
            line.children
                .iter()
                .map(|child| child.offset.x + child.fragment.size.width)
                .fold(0.0, f32::max)
        })
}

/// Lays out the lines of a context into `out`. Returns the top of the last line that took
/// space, if any.
#[allow(clippy::too_many_lines)]
// The line breaking loop keeps its state in one place.
fn layout_lines(
    e: &mut Engine<'_>,
    container: BoxId,
    prepared: &Prepared,
    bfc: &mut Bfc,
    cb: FlowCb,
    out: &mut FlowOut,
) -> Option<f32> {
    let tree = e.tree;
    let container_box = tree.get(container);
    let style = &container_box.style;
    let mut last_visible_top = None;
    let root_metrics = e.measurer.metrics(style);
    let root_bounds = strut_bounds(style, &root_metrics);
    let strut_height = root_bounds.bottom - root_bounds.top;
    let indent = resolve_lp_or_zero(&style.inherited.text_indent, Some(cb.width));
    let rtl = style.is_rtl();
    let overflow_wrap = style.inherited.overflow_wrap;
    // By item; empty (read only for atomic items) when there are none.
    let mut atomics: Vec<Option<AtomicLayout>> = Vec::new();
    for (index, item) in prepared.items.iter().enumerate() {
        if item.kind == ItemKind::Atomic {
            if atomics.is_empty() {
                atomics = vec![None; prepared.items.len()];
            }
            atomics[index] = Some(layout_atomic(e, item.box_id, cb));
        }
    }
    let mut state = LineState {
        cursor: 0,
        offset: None,
        open: Vec::new(),
        atomics,
        first_line: true,
    };
    let mut deferred_floats: Vec<usize> = Vec::new();
    // Before this piece, every float is placed or deferred already: a line that goes back to a
    // break before a float does not take it again.
    let mut floats_taken = 0;
    let pieces = &prepared.pieces;
    // Each line's working lists, kept across lines and contexts (their allocations are
    // reused; a context laid out inside this one's lines starts from empty lists).
    let mut scratch = std::mem::take(&mut e.line_scratch);
    while state.cursor < pieces.len() {
        let line_top_guess = bfc.current();
        let (mut left, mut right) =
            bfc.floats
                .available(line_top_guess, strut_height, cb.x, cb.x + cb.width);
        let line_indent = if state.first_line { indent } else { 0.0 };
        let mut placed: Vec<Placed> = std::mem::take(&mut scratch.placed);
        placed.clear();
        let mut width = line_indent;
        let mut has_content = false;
        let mut visible = false;
        let mut last_break: Option<(usize, usize, Option<usize>, f32)> = None;
        let mut forced = false;
        let line_start_cursor = (state.cursor, state.offset);
        let open_at_start = state.open.clone();
        let mut abs_here: Vec<(usize, f32)> = std::mem::take(&mut scratch.abs_here);
        abs_here.clear();
        while state.cursor < pieces.len() {
            let piece = pieces[state.cursor];
            let avail = right - left;
            match piece.kind {
                PieceKind::Break { item } => {
                    // A `<br>` keeps a zero-width box at the end of its line (for geometry
                    // queries), marked in the item index.
                    placed.push(Placed::Abs {
                        item: BREAK_ITEM | item,
                        x: width,
                    });
                    state.cursor += 1;
                    forced = true;
                    visible = true;
                    break;
                }
                PieceKind::Float { item } => {
                    if state.cursor < floats_taken {
                        state.cursor += 1;
                        continue;
                    }
                    floats_taken = state.cursor + 1;
                    let id = prepared.items[item].box_id;
                    let size = float_outer_size(e, id, cb);
                    if width + size.width <= avail + EPSILON || !has_content {
                        let (origin, fragment, hoisted) =
                            layout_float(e, id, bfc, cb, line_top_guess);
                        out.hoisted
                            .extend(hoisted.into_iter().map(|h| h.translated(origin)));
                        out.children.push((origin, fragment));
                        let band = bfc.floats.available(
                            line_top_guess,
                            strut_height,
                            cb.x,
                            cb.x + cb.width,
                        );
                        left = band.0;
                        right = band.1;
                    } else {
                        deferred_floats.push(item);
                    }
                    state.cursor += 1;
                }
                PieceKind::Abs { item } => {
                    abs_here.push((item, width));
                    placed.push(Placed::Abs { item, x: width });
                    state.cursor += 1;
                }
                PieceKind::Open { item, width: w } => {
                    placed.push(Placed::Open { item, x: width });
                    state.open.push(item);
                    width += w;
                    if w > 0.0 {
                        visible = true;
                    }
                    state.cursor += 1;
                }
                PieceKind::Close { item, width: w } => {
                    placed.push(Placed::Close { item, x: width });
                    let id = prepared.items[item].box_id;
                    state.open.retain(|&i| prepared.items[i].box_id != id);
                    width += w;
                    if w > 0.0 {
                        visible = true;
                    }
                    state.cursor += 1;
                    if piece.break_after {
                        last_break = Some((placed.len(), state.cursor, None, width));
                    }
                }
                PieceKind::Atomic { item } => {
                    let w = state.atomics[item].as_ref().map_or(0.0, |a| a.outer.width);
                    if has_content
                        && width + w > avail + EPSILON
                        && let Some(bp) = last_break
                    {
                        rollback(&mut state, &mut placed, bp, prepared);
                        width = bp.3;
                        break;
                    }
                    placed.push(Placed::Atomic { item, x: width });
                    width += w;
                    has_content = true;
                    visible = true;
                    state.cursor += 1;
                    last_break = Some((placed.len(), state.cursor, None, width));
                }
                PieceKind::Text {
                    item,
                    start,
                    end,
                    width: w,
                    hanging,
                    whitespace,
                    ..
                } => {
                    let start = state.offset.unwrap_or(start);
                    let (w, hanging) = if state.offset.is_some() {
                        let style = &tree.get(prepared.items[item].box_id).style;
                        let w = e.measurer.width(&prepared.text[start..end], style);
                        (w, hanging.min(w))
                    } else {
                        (w, hanging)
                    };
                    // Collapsible white space at the start of a line is removed.
                    if whitespace && !has_content {
                        state.cursor += 1;
                        state.offset = None;
                        continue;
                    }
                    let sticky = if piece.break_after {
                        0.0
                    } else {
                        trailing_close_width(pieces, state.cursor)
                    };
                    let fits = width + w - hanging + sticky <= avail + EPSILON;
                    if !fits
                        && has_content
                        && let Some(bp) = last_break
                    {
                        rollback(&mut state, &mut placed, bp, prepared);
                        width = bp.3;
                        break;
                    }
                    if !fits
                        && matches!(
                            overflow_wrap,
                            OverflowWrap::Anywhere | OverflowWrap::BreakWord
                        )
                        && last_break.is_none()
                    {
                        // Emergency break inside the segment.
                        let style = &tree.get(prepared.items[item].box_id).style;
                        let mut clusters = Vec::new();
                        e.measurer
                            .clusters(&prepared.text[start..end], style, &mut clusters);
                        let mut used = 0.0;
                        let mut split = None;
                        for (n, &(cluster_end, cw)) in clusters.iter().enumerate() {
                            if width + used + cw > avail + EPSILON && (n > 0 || has_content) {
                                break;
                            }
                            used += cw;
                            split = Some(start + cluster_end);
                        }
                        match split {
                            Some(split) if split < end => {
                                placed.push(Placed::Text {
                                    item,
                                    start,
                                    end: split,
                                    x: width,
                                    width: used,
                                });
                                width += used;
                                state.offset = Some(split);
                                visible = true;
                                break;
                            }
                            None if has_content => break,
                            _ => {}
                        }
                    }
                    placed.push(Placed::Text {
                        item,
                        start,
                        end,
                        x: width,
                        width: w,
                    });
                    width += w;
                    if !whitespace {
                        has_content = true;
                        visible = true;
                    } else if !collapses_spaces(&tree.get(prepared.items[item].box_id).style) {
                        visible = true;
                    }
                    state.cursor += 1;
                    state.offset = None;
                    if piece.break_after {
                        last_break = Some((placed.len(), state.cursor, None, width));
                    }
                }
            }
        }
        if placed.is_empty()
            && state.cursor == line_start_cursor.0
            && state.offset == line_start_cursor.1
        {
            // Nothing fit and nothing advanced: force progress.
            state.cursor += 1;
            continue;
        }
        // Trailing white space hangs.
        let mut trailing = 0.0;
        for p in placed.iter().rev() {
            match p {
                Placed::Text {
                    item,
                    start,
                    end,
                    width: w,
                    ..
                } => {
                    let style = &tree.get(prepared.items[*item].box_id).style;
                    if !crate::text::trailing_spaces_hang(style) {
                        break;
                    }
                    let text = &prepared.text[*start..*end];
                    let trimmed = text.trim_end_matches(' ');
                    if trimmed.len() == text.len() {
                        break;
                    }
                    let space_w = e.measurer.width(&text[trimmed.len()..], style);
                    trailing += space_w.min(*w);
                    if !trimmed.is_empty() {
                        break;
                    }
                }
                Placed::Close { .. } | Placed::Abs { .. } => {}
                _ => break,
            }
        }
        let content_width = width - trailing;
        if let Some(levels) = &prepared.levels {
            let base = u8::from(rtl);
            let end = trailing_end(&placed, prepared);
            let bidi = LineBidi {
                levels,
                base,
                trailing_end: end,
                open_at_start: &open_at_start,
                cb_width: cb.width,
            };
            reorder_line(&mut placed, &bidi, prepared, e, &state.atomics);
        }

        // Vertical alignment.
        let mut boxes: Vec<LineBox> = std::mem::take(&mut scratch.boxes);
        boxes.clear();
        boxes.push(LineBox {
            box_id: None,
            parent: None,
            bounds: root_bounds,
            metrics: root_metrics,
            shift: 0.0,
            edge: None,
            baseline: 0.0,
            start_x: 0.0,
            end_x: content_width,
            first: true,
            last: true,
        });
        let mut stack: Vec<usize> = std::mem::take(&mut scratch.stack);
        stack.clear();
        stack.push(0);
        let mut box_of_item: Vec<(usize, usize)> = std::mem::take(&mut scratch.box_of_item);
        box_of_item.clear();
        let open_box = |boxes: &mut Vec<LineBox>,
                        stack: &mut Vec<usize>,
                        item: usize,
                        x: f32,
                        continued: bool| {
            let id = prepared.items[item].box_id;
            let b = tree.get(id);
            let metrics = e.measurer.metrics(&b.style);
            let bounds = strut_bounds(&b.style, &metrics);
            let parent = *stack.last().unwrap_or(&0);
            let parent_metrics = boxes[parent].metrics;
            let parent_font = boxes[parent].box_id.map_or(style.inherited.font_size, |p| {
                tree.get(p).style.inherited.font_size
            });
            let (shift, edge) = vertical_shift(
                &b.style.reset.vertical_align,
                &parent_metrics,
                parent_font,
                bounds,
            );
            boxes.push(LineBox {
                box_id: Some(id),
                parent: Some(parent),
                bounds,
                metrics,
                shift,
                edge,
                baseline: 0.0,
                start_x: x,
                end_x: x,
                first: b.split.first && !continued,
                last: false,
            });
            let index = boxes.len() - 1;
            stack.push(index);
            index
        };
        for &item in &open_at_start {
            let index = open_box(&mut boxes, &mut stack, item, 0.0, true);
            box_of_item.push((item, index));
        }
        // Atomic inlines are leaves with their own bounds.
        let mut placed_box: Vec<usize> = std::mem::take(&mut scratch.placed_box);
        placed_box.clear();
        placed_box.resize(placed.len(), usize::MAX);
        for (pi, p) in placed.iter().enumerate() {
            match p {
                Placed::Open { item, x } => {
                    let index = open_box(&mut boxes, &mut stack, *item, *x, false);
                    box_of_item.push((*item, index));
                    placed_box[pi] = index;
                }
                Placed::Close { item, x } => {
                    let open_item = prepared_open_of(prepared, *item);
                    if let Some(&(_, index)) =
                        box_of_item.iter().rev().find(|(i, _)| *i == open_item)
                    {
                        let (_, end) =
                            inline_edges(e, prepared.items[*item].box_id, Some(cb.width));
                        boxes[index].end_x = *x + end;
                        boxes[index].last = tree.get(prepared.items[*item].box_id).split.last;
                        if let Some(pos) = stack.iter().rposition(|&s| s == index) {
                            stack.truncate(pos);
                        }
                    }
                }
                Placed::Atomic { item, .. } => {
                    let id = prepared.items[*item].box_id;
                    let b = tree.get(id);
                    let layout = state.atomics[*item].as_ref();
                    let (outer_h, baseline) =
                        layout.map_or((0.0, 0.0), |a| (a.outer.height, a.baseline));
                    let bounds = Bounds {
                        top: -baseline,
                        bottom: outer_h - baseline,
                    };
                    let parent = *stack.last().unwrap_or(&0);
                    let parent_metrics = boxes[parent].metrics;
                    let parent_font = boxes[parent].box_id.map_or(style.inherited.font_size, |p| {
                        tree.get(p).style.inherited.font_size
                    });
                    let (shift, edge) = vertical_shift(
                        &b.style.reset.vertical_align,
                        &parent_metrics,
                        parent_font,
                        bounds,
                    );
                    boxes.push(LineBox {
                        box_id: Some(id),
                        parent: Some(parent),
                        bounds,
                        metrics: parent_metrics,
                        shift,
                        edge,
                        baseline: 0.0,
                        start_x: 0.0,
                        end_x: 0.0,
                        first: true,
                        last: true,
                    });
                    placed_box[pi] = boxes.len() - 1;
                }
                _ => {}
            }
        }
        for &index in &stack[1..] {
            boxes[index].end_x = content_width.max(boxes[index].start_x);
        }
        // Baselines relative to the alignment root (root or a top/bottom aligned ancestor).
        let count = boxes.len();
        let mut rel = std::mem::take(&mut scratch.rel);
        rel.clear();
        rel.resize(count, 0.0f32);
        let mut root_of = std::mem::take(&mut scratch.root_of);
        root_of.clear();
        root_of.resize(count, 0usize);
        for i in 1..count {
            let parent = boxes[i].parent.unwrap_or(0);
            if boxes[i].edge.is_some() {
                rel[i] = 0.0;
                root_of[i] = i;
            } else {
                rel[i] = rel[parent] + boxes[i].shift;
                root_of[i] = root_of[parent];
            }
        }
        let mut top = f32::INFINITY;
        let mut bottom = f32::NEG_INFINITY;
        let mut extents: Vec<(f32, f32)> = std::mem::take(&mut scratch.extents);
        extents.clear();
        extents.resize(count, (f32::INFINITY, f32::NEG_INFINITY));
        for i in 0..count {
            let r = root_of[i];
            let t = rel[i] + boxes[i].bounds.top;
            let bt = rel[i] + boxes[i].bounds.bottom;
            extents[r].0 = extents[r].0.min(t);
            extents[r].1 = extents[r].1.max(bt);
        }
        if visible {
            top = top.min(extents[0].0);
            bottom = bottom.max(extents[0].1);
        }
        if !top.is_finite() {
            top = 0.0;
            bottom = 0.0;
        }
        let mut line_height = bottom - top;
        for i in 1..count {
            if boxes[i].edge.is_some() && visible {
                line_height = line_height.max(extents[i].1 - extents[i].0);
            }
        }
        // Absolute baselines from the line top.
        let root_baseline = -top;
        for i in 0..count {
            let r = root_of[i];
            let base = if r == 0 {
                root_baseline
            } else if boxes[r].edge == Some(true) {
                -extents[r].0
            } else {
                line_height - extents[r].1
            };
            boxes[i].baseline = base + rel[i];
        }
        if !visible {
            line_height = 0.0;
        }

        let line_top = if visible { bfc.commit() } else { bfc.current() };
        if visible {
            bfc.pos = line_top + line_height;
            bfc.floats.raise_ceiling(line_top);
            last_visible_top = Some(line_top);
        }

        // Horizontal alignment.
        let avail = right - left;
        let last_line = forced || state.cursor >= pieces.len();
        let align = effective_align(style, last_line);
        let free = avail - content_width;
        let mut justify_extra = 0.0;
        let offset = match align {
            TextAlign::Left | TextAlign::WebkitLeft => 0.0,
            TextAlign::Right | TextAlign::WebkitRight => free,
            TextAlign::Center | TextAlign::WebkitCenter => free / 2.0,
            TextAlign::End => {
                if rtl {
                    0.0
                } else {
                    free
                }
            }
            TextAlign::Justify => {
                let opportunities = count_opportunities(&placed, prepared);
                if opportunities > 0 && free > 0.0 {
                    #[allow(clippy::cast_precision_loss)]
                    // Opportunity counts are small.
                    let per = free / opportunities as f32;
                    justify_extra = per;
                }
                if rtl && justify_extra == 0.0 {
                    free
                } else {
                    0.0
                }
            }
            _ => {
                if rtl {
                    free
                } else {
                    0.0
                }
            }
        };
        let offset = if free < 0.0
            && !matches!(
                align,
                TextAlign::Right | TextAlign::WebkitRight | TextAlign::End
            )
            && !rtl
        {
            0.0
        } else {
            offset
        };
        let line_x0 = left - cb.x + offset;

        // Justification shifts every piece by the expansion before it.
        let mut shifts: Vec<f32> = std::mem::take(&mut scratch.shifts);
        shifts.clear();
        shifts.reserve(placed.len());
        let mut grown: Vec<f32> = std::mem::take(&mut scratch.grown);
        grown.clear();
        grown.reserve(placed.len());
        let mut acc = 0.0;
        for p in &placed {
            shifts.push(acc);
            let grow = match p {
                Placed::Text { start, end, .. } if justify_extra > 0.0 => {
                    let n = prepared.text[*start..*end]
                        .trim_end_matches(' ')
                        .matches(' ')
                        .count()
                        + usize::from(
                            prepared.text[*start..*end].ends_with(' ')
                                && *end < trailing_end(&placed, prepared),
                        );
                    #[allow(clippy::cast_precision_loss)]
                    // Counts are small.
                    let n = n as f32;
                    justify_extra * n
                }
                _ => 0.0,
            };
            grown.push(grow);
            acc += grow;
        }
        // How far the pieces up to each one reach (empty where nothing is expanded).
        let mut reach: Vec<f32> = Vec::new();
        if acc > 0.0 {
            let mut farthest = f32::NEG_INFINITY;
            reach.extend(placed.iter().map(|p| {
                let px = match p {
                    Placed::Text { x, .. }
                    | Placed::Open { x, .. }
                    | Placed::Close { x, .. }
                    | Placed::Atomic { x, .. }
                    | Placed::Abs { x, .. } => *x,
                };
                farthest = farthest.max(px);
                farthest
            }));
        }
        let shift_at = |x: f32| -> f32 {
            // The expansion accumulated before position x.
            let before = reach.partition_point(|&px| px <= x + EPSILON);
            before.checked_sub(1).map_or(0.0, |i| shifts[i])
        };

        // Fragments.
        let mut frames: Vec<(usize, Vec<Child>)> = std::mem::take(&mut scratch.frames);
        frames.clear();
        // The line's own children: at most one per placed piece.
        frames.push((0, Vec::with_capacity(placed.len())));
        for &item in &open_at_start {
            let index = box_of_item
                .iter()
                .find(|(i, _)| *i == item)
                .map_or(0, |&(_, b)| b);
            frames.push((index, Vec::new()));
        }
        for (pi, p) in placed.iter().enumerate() {
            match p {
                Placed::Text {
                    item,
                    start,
                    end,
                    x,
                    width: w,
                } => {
                    let text_box = prepared.items[*item].box_id;
                    let frame_box = frames.last().map_or(0, |f| f.0);
                    let metrics = boxes[frame_box].metrics;
                    let baseline_y = boxes[frame_box].baseline;
                    let map = &prepared.maps[prepared.items[*item].map];
                    let mut fragment = Fragment::new(
                        FragmentKind::Text(TextFragment {
                            text: prepared.text.clone(),
                            range: *start..*end,
                            source_range: map.source(*start)..map.source(*end),
                            baseline: metrics.ascent,
                            rtl: prepared
                                .levels
                                .as_ref()
                                .is_some_and(|l| l.get(*start).is_some_and(|v| v & 1 == 1)),
                            vertical: false,
                        }),
                        Size::new(*w + grown[pi], metrics.content_height()),
                    );
                    fragment.box_id = Some(text_box);
                    fragment.node = tree.get(text_box).node;
                    let abs = Point::new(line_x0 + *x + shifts[pi], baseline_y - metrics.ascent);
                    if !merge_text(&mut frames, &fragment, abs) {
                        push_frame_child(
                            &mut frames,
                            &boxes,
                            line_x0,
                            abs,
                            Arc::new(fragment),
                            &shift_at,
                        );
                    }
                }
                Placed::Open { .. } => {
                    frames.push((placed_box[pi], Vec::new()));
                }
                Placed::Close { .. } => {
                    if frames.len() > 1 {
                        close_frame(e, &mut frames, &boxes, line_x0, cb, &shift_at);
                    }
                }
                Placed::Atomic { item, x } => {
                    let box_index = placed_box[pi];
                    let Some(layout) = state.atomics[*item].as_ref() else {
                        continue;
                    };
                    let id = prepared.items[*item].box_id;
                    let b = tree.get(id);
                    let margin_top_y = boxes[box_index].baseline - layout.baseline;
                    let relative = b
                        .style
                        .relative_offset(Size::new(Some(cb.width), cb.height));
                    let abs = Point::new(
                        line_x0 + *x + shifts[pi] + layout.margin_left,
                        margin_top_y + layout.margin_top,
                    ) + relative;
                    if let Some(fragment) = &layout.fragment {
                        let line_origin = Point::new(cb.x, line_top);
                        out.hoisted.extend(
                            layout
                                .hoisted
                                .iter()
                                .map(|h| h.translated(line_origin + abs)),
                        );
                        push_frame_child(
                            &mut frames,
                            &boxes,
                            line_x0,
                            abs,
                            fragment.clone(),
                            &shift_at,
                        );
                    }
                }
                Placed::Abs { item, x } => {
                    if *item == usize::MAX {
                        continue;
                    }
                    if *item & BREAK_ITEM != 0 {
                        let id = prepared.items[*item & !BREAK_ITEM].box_id;
                        let frame_box = frames.last().map_or(0, |f| f.0);
                        let metrics = boxes[frame_box].metrics;
                        let baseline_y = boxes[frame_box].baseline;
                        let mut fragment = Fragment::new(
                            FragmentKind::Box,
                            Size::new(0.0, metrics.content_height()),
                        );
                        fragment.box_id = Some(id);
                        fragment.node = tree.get(id).node;
                        let abs =
                            Point::new(line_x0 + *x + shifts[pi], baseline_y - metrics.ascent);
                        push_frame_child(
                            &mut frames,
                            &boxes,
                            line_x0,
                            abs,
                            Arc::new(fragment),
                            &shift_at,
                        );
                        continue;
                    }
                    let id = prepared.items[*item].box_id;
                    let static_pos = Point::new(cb.x + line_x0 + *x + shifts[pi], line_top);
                    // In rtl lines the hypothetical box ends at the static position.
                    let rtl = e
                        .tree
                        .get(id)
                        .parent
                        .is_some_and(|p| e.tree.get(p).style.is_rtl());
                    out.hoisted.push(Hoisted {
                        id,
                        static_pos,
                        align: Some(super::StaticAlign {
                            area: Size::ZERO,
                            x: f32::from(u8::from(rtl)),
                            y: 0.0,
                            fallback: None,
                        }),
                    });
                }
            }
        }
        while frames.len() > 1 {
            close_frame(e, &mut frames, &boxes, line_x0, cb, &shift_at);
        }
        let children = frames.pop().map_or_default(|f| f.1);
        let baseline = boxes[0].baseline;
        let mut line = Fragment::new(
            FragmentKind::Line { baseline },
            Size::new(cb.width, line_height),
        );
        line.box_id = Some(container);
        line.children = children;
        line.compute_overflow();
        if visible {
            if out.first_baseline.is_none() {
                out.first_baseline = Some(line_top + baseline);
            }
            out.last_baseline = Some(line_top + baseline);
        }
        if !line.children.is_empty() || visible {
            out.children
                .push((Point::new(cb.x, line_top), Arc::new(line)));
        }
        scratch = LineScratch {
            placed,
            abs_here,
            boxes,
            stack,
            box_of_item,
            placed_box,
            rel,
            root_of,
            extents,
            shifts,
            grown,
            frames,
        };
        state.first_line = false;
        // Floats that did not fit go below the line.
        for item in std::mem::take(&mut deferred_floats) {
            let id = prepared.items[item].box_id;
            let min_y = line_top + line_height;
            let (origin, fragment, hoisted) = layout_float(e, id, bfc, cb, min_y);
            out.hoisted
                .extend(hoisted.into_iter().map(|h| h.translated(origin)));
            out.children.push((origin, fragment));
        }
    }
    e.line_scratch = scratch;
    last_visible_top
}

/// Line inputs for [`reorder_line`].
struct LineBidi<'a> {
    levels: &'a [u8],
    base: u8,
    trailing_end: usize,
    open_at_start: &'a [usize],
    cb_width: f32,
}

/// One leaf of a line for reordering: a text run of one level, an atomic inline or an
/// absolutely positioned placeholder, with the inline boxes (open items) containing it.
struct BidiUnit {
    piece: Placed,
    level: u8,
    width: f32,
    stack: Vec<usize>,
}

/// Reorders a line visually (UAX #9 L2 over the whole line). Inline boxes are split into
/// fragments around the reordered leaves they contain (CSS Writing Modes 4 §2.4): a box's
/// start edge decorations go on its first visual fragment and its end edge on its last.
#[allow(clippy::too_many_lines)]
// Collecting leaves, ordering them and re-emitting box fragments share the box stacks.
fn reorder_line(
    placed: &mut Vec<Placed>,
    line: &LineBidi<'_>,
    prepared: &Prepared,
    e: &Engine<'_>,
    atomics: &[Option<AtomicLayout>],
) {
    let tree = e.tree;
    let levels = line.levels;
    let base = line.base;
    let start_x = placed.first().map_or(0.0, |p| match p {
        Placed::Text { x, .. }
        | Placed::Open { x, .. }
        | Placed::Close { x, .. }
        | Placed::Atomic { x, .. }
        | Placed::Abs { x, .. } => *x,
    });
    let mut stack: Vec<usize> = line.open_at_start.to_vec();
    let mut closed_here: Vec<usize> = Vec::new();
    let mut units: Vec<BidiUnit> = Vec::new();
    for piece in placed.iter() {
        match *piece {
            Placed::Text {
                item,
                start,
                end,
                width,
                ..
            } => {
                let style = &tree.get(prepared.items[item].box_id).style;
                let level_at = |i: usize| -> u8 {
                    if i >= line.trailing_end && prepared.text.as_bytes().get(i) == Some(&b' ') {
                        base
                    } else {
                        levels.get(i).copied().unwrap_or(base)
                    }
                };
                let mut run_start = start;
                let mut current = level_at(start);
                let mut runs = Vec::new();
                for (offset, _) in prepared.text[start..end].char_indices() {
                    let i = start + offset;
                    let level = level_at(i);
                    if level != current {
                        runs.push((run_start, i, current));
                        run_start = i;
                        current = level;
                    }
                }
                runs.push((run_start, end, current));
                let single = runs.len() == 1;
                for (a, b, level) in runs {
                    let w = if single {
                        width
                    } else {
                        e.measurer.width(&prepared.text[a..b], style)
                    };
                    units.push(BidiUnit {
                        piece: Placed::Text {
                            item,
                            start: a,
                            end: b,
                            x: 0.0,
                            width: w,
                        },
                        level,
                        width: w,
                        stack: stack.clone(),
                    });
                }
            }
            Placed::Atomic { item, .. } => {
                let w = atomics[item].as_ref().map_or(0.0, |a| a.outer.width);
                let level = units.last().map_or(base, |u| u.level);
                units.push(BidiUnit {
                    piece: Placed::Atomic { item, x: 0.0 },
                    level,
                    width: w,
                    stack: stack.clone(),
                });
            }
            Placed::Abs { item, .. } => {
                let level = units.last().map_or(base, |u| u.level);
                units.push(BidiUnit {
                    piece: Placed::Abs { item, x: 0.0 },
                    level,
                    width: 0.0,
                    stack: stack.clone(),
                });
            }
            Placed::Open { item, .. } => stack.push(item),
            Placed::Close { item, .. } => {
                let open = prepared_open_of(prepared, item);
                if let Some(pos) = stack.iter().rposition(|&s| s == open) {
                    stack.truncate(pos);
                }
                closed_here.push(open);
            }
        }
    }
    if units.iter().all(|u| u.level == base) && base & 1 == 0 {
        return;
    }
    let unit_levels: Vec<u8> = units.iter().map(|u| u.level).collect();
    let order = visual_order(&unit_levels);
    // First and last visual unit of every box.
    let mut first_seen: Vec<(usize, usize)> = Vec::new();
    let mut last_seen: Vec<(usize, usize)> = Vec::new();
    for (pos, &u) in order.iter().enumerate() {
        for &open in &units[u].stack {
            if !first_seen.iter().any(|&(o, _)| o == open) {
                first_seen.push((open, pos));
            }
            if let Some(entry) = last_seen.iter_mut().find(|(o, _)| *o == open) {
                entry.1 = pos;
            } else {
                last_seen.push((open, pos));
            }
        }
    }
    let close_of = |open: usize| -> usize {
        let id = prepared.items[open].box_id;
        (open + 1..prepared.items.len())
            .find(|&i| prepared.items[i].kind == ItemKind::Close && prepared.items[i].box_id == id)
            .unwrap_or(open)
    };
    let edges = |open: usize| inline_edges(e, prepared.items[open].box_id, Some(line.cb_width));
    let mut out: Vec<Placed> = Vec::with_capacity(placed.len() + 4);
    let mut current: Vec<usize> = line.open_at_start.to_vec();
    let mut x = start_x;
    for (pos, &u) in order.iter().enumerate() {
        let target = &units[u].stack;
        let common = current
            .iter()
            .zip(target)
            .take_while(|(a, b)| a == b)
            .count();
        while current.len() > common {
            let open = current.pop().unwrap_or(0);
            out.push(Placed::Close {
                item: close_of(open),
                x,
            });
            let last = last_seen.iter().any(|&(o, p)| o == open && p < pos);
            if last && closed_here.contains(&open) {
                x += edges(open).1;
            }
        }
        for &open in &target[common..] {
            out.push(Placed::Open { item: open, x });
            let first = first_seen.iter().any(|&(o, p)| o == open && p == pos);
            if first && !line.open_at_start.contains(&open) {
                x += edges(open).0;
            }
            current.push(open);
        }
        let mut piece = units[u].piece.clone();
        match &mut piece {
            Placed::Text { x: px, .. }
            | Placed::Atomic { x: px, .. }
            | Placed::Abs { x: px, .. } => {
                *px = x;
            }
            _ => {}
        }
        x += units[u].width;
        out.push(piece);
    }
    // Boxes that end on this line close after the last leaf; boxes continuing to the next
    // line stay open.
    while let Some(open) = current.pop() {
        if closed_here.contains(&open) {
            out.push(Placed::Close {
                item: close_of(open),
                x,
            });
            x += edges(open).1;
        } else {
            current.push(open);
            break;
        }
    }
    *placed = out;
}

/// UAX #9 rule L2: the visual order of units with the given levels.
fn visual_order(levels: &[u8]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..levels.len()).collect();
    let Some(&max) = levels.iter().max() else {
        return order;
    };
    let min_odd = levels
        .iter()
        .copied()
        .filter(|l| l & 1 == 1)
        .min()
        .unwrap_or(max + 1);
    let mut level = max;
    while level >= min_odd && level > 0 {
        let mut i = 0;
        while i < order.len() {
            if levels[order[i]] >= level {
                let start = i;
                while i < order.len() && levels[order[i]] >= level {
                    i += 1;
                }
                order[start..i].reverse();
            } else {
                i += 1;
            }
        }
        level -= 1;
    }
    order
}

/// Widths of the `Close` pieces directly after piece `index` (they stay on its line).
fn trailing_close_width(pieces: &[Piece], index: usize) -> f32 {
    let mut total = 0.0;
    for piece in &pieces[index + 1..] {
        match piece.kind {
            PieceKind::Close { width, .. } => {
                total += width;
                if piece.break_after {
                    break;
                }
            }
            PieceKind::Abs { .. } => {}
            _ => break,
        }
    }
    total
}

/// Extends the previous text fragment of the same text box when this one continues it.
fn merge_text(frames: &mut [(usize, Vec<Child>)], fragment: &Fragment, abs: Point) -> bool {
    let Some(frame) = frames.last_mut() else {
        return false;
    };
    let Some(previous) = frame.1.last_mut() else {
        return false;
    };
    let (FragmentKind::Text(prev), FragmentKind::Text(next)) =
        (&previous.fragment.kind, &fragment.kind)
    else {
        return false;
    };
    if previous.fragment.box_id != fragment.box_id
        || prev.rtl != next.rtl
        || prev.range.end != next.range.start
        || (previous.offset.y - abs.y).abs() > EPSILON
        || (previous.offset.x + previous.fragment.size.width - abs.x).abs() > EPSILON
    {
        return false;
    }
    // The line holds the only reference to a text fragment it is building: grow it in place.
    let merged = Arc::make_mut(&mut previous.fragment);
    if let FragmentKind::Text(text) = &mut merged.kind {
        text.range.end = next.range.end;
        text.source_range.end = next.source_range.end;
    }
    merged.size.width += fragment.size.width;
    merged.overflow = crate::geom::Rect::from_origin_size(Point::ZERO, merged.size);
    true
}

fn trailing_end(placed: &[Placed], prepared: &Prepared) -> usize {
    for p in placed.iter().rev() {
        if let Placed::Text { start, end, .. } = p {
            let text = &prepared.text[*start..*end];
            return start + text.trim_end_matches(' ').len();
        }
    }
    0
}

fn count_opportunities(placed: &[Placed], prepared: &Prepared) -> usize {
    let end_limit = trailing_end(placed, prepared);
    let mut count = 0;
    for p in placed {
        if let Placed::Text { start, end, .. } = p {
            let limit = (*end).min(end_limit.max(*start));
            count += prepared.text[*start..limit].matches(' ').count();
        }
    }
    count
}

fn effective_align(style: &ComputedValues, last_line: bool) -> TextAlign {
    let align = style.inherited.text_align;
    if last_line {
        match style.inherited.text_align_last {
            TextAlignLast::Auto => {
                if align == TextAlign::Justify {
                    TextAlign::Start
                } else {
                    align
                }
            }

            TextAlignLast::End => TextAlign::End,
            TextAlignLast::Left => TextAlign::Left,
            TextAlignLast::Right => TextAlign::Right,
            TextAlignLast::Center => TextAlign::Center,
            TextAlignLast::Justify => TextAlign::Justify,
            TextAlignLast::Start | TextAlignLast::MatchParent => TextAlign::Start,
        }
    } else {
        align
    }
}

/// The item index of the `Open` matching a `Close` item.
fn prepared_open_of(prepared: &Prepared, close_item: usize) -> usize {
    let id = prepared.items[close_item].box_id;
    (0..close_item)
        .rev()
        .find(|&i| prepared.items[i].kind == ItemKind::Open && prepared.items[i].box_id == id)
        .unwrap_or(close_item)
}

fn rollback(
    state: &mut LineState,
    placed: &mut Vec<Placed>,
    bp: (usize, usize, Option<usize>, f32),
    prepared: &Prepared,
) {
    let (len, cursor, offset, _) = bp;
    // Re-open boxes whose Open was rolled back off this line, and un-close boxes whose
    // Close was rolled back.
    for p in placed.drain(len..) {
        match p {
            Placed::Open { item, .. } => state.open.retain(|&i| i != item),
            Placed::Close { item, .. } => {
                let open = prepared_open_of(prepared, item);
                state.open.push(open);
            }
            _ => {}
        }
    }
    state.cursor = cursor;
    state.offset = offset;
}

fn float_outer_size(e: &mut Engine<'_>, id: BoxId, cb: FlowCb) -> Size {
    let tree = e.tree;
    let margin = tree.get(id).style.margin_or_zero(Some(cb.width));
    let input = Input {
        known: Size::NONE,
        parent: Size::new(Some(cb.width), cb.height),
        available: Size::new(
            AvailableSpace::Definite(cb.width),
            AvailableSpace::MaxContent,
        ),
        mode: Mode::Size,
        needs: Needs::Size,
        sizing: Sizing::Inherent,
        definite: crate::geom::Size::new(true, true),
    };
    let size = e.layout_box(id, input).size;
    Size::new(
        size.width + margin.horizontal(),
        size.height + margin.vertical(),
    )
}

/// Adds a child (positioned in line coordinates) to the innermost open frame.
fn push_frame_child(
    frames: &mut [(usize, Vec<Child>)],
    _boxes: &[LineBox],
    _line_x0: f32,
    abs: Point,
    fragment: Arc<Fragment>,
    _shift_at: &dyn Fn(f32) -> f32,
) {
    if let Some(frame) = frames.last_mut() {
        frame.1.push(Child {
            offset: abs,
            fragment,
        });
    }
}

/// Closes the innermost inline box frame into an inline box fragment.
fn close_frame(
    e: &Engine<'_>,
    frames: &mut Vec<(usize, Vec<Child>)>,
    boxes: &[LineBox],
    line_x0: f32,
    cb: FlowCb,
    shift_at: &dyn Fn(f32) -> f32,
) {
    let Some((index, children)) = frames.pop() else {
        return;
    };
    let line_box = &boxes[index];
    let Some(id) = line_box.box_id else {
        return;
    };
    let tree = e.tree;
    let b = tree.get(id);
    let margin = b.style.margin_or_zero(Some(cb.width));
    let padding = b.style.padding(Some(cb.width));
    let border = b.style.border();
    let first = line_box.first;
    let last = line_box.last;
    let start = line_box.start_x + if first { margin.left } else { 0.0 };
    let end = line_box.end_x - if last { margin.right } else { 0.0 };
    let x0 = line_x0 + start + shift_at(line_box.start_x);
    let x1 = line_x0 + end + shift_at(line_box.end_x);
    let top = line_box.baseline - line_box.metrics.ascent - padding.top - border.top;
    let height = line_box.metrics.content_height() + padding.vertical() + border.vertical();
    let relative = b
        .style
        .relative_offset(Size::new(Some(cb.width), cb.height));
    let origin = Point::new(x0, top) + relative;
    let mut fragment = Fragment::new(
        FragmentKind::InlineBox { first, last },
        Size::new((x1 - x0).max(0.0), height),
    );
    fragment.box_id = Some(id);
    fragment.node = b.node;
    let mut used_padding = padding;
    let mut used_border = border;
    let mut used_margin = margin;
    if !first {
        used_padding.left = 0.0;
        used_border.left = 0.0;
        used_margin.left = 0.0;
    }
    if !last {
        used_padding.right = 0.0;
        used_border.right = 0.0;
        used_margin.right = 0.0;
    }
    fragment.padding = used_padding;
    fragment.border = used_border;
    fragment.margin = used_margin;
    fragment.baseline = Some(line_box.baseline - top);
    fragment.children = children
        .into_iter()
        .map(|child| Child {
            offset: child.offset - origin,
            fragment: child.fragment,
        })
        .collect();
    fragment.compute_overflow();
    if let Some(parent) = frames.last_mut() {
        parent.1.push(Child {
            offset: origin,
            fragment: Arc::new(fragment),
        });
    }
}

/// The intrinsic inline size of an inline formatting context's content.
#[allow(clippy::too_many_lines)]
// One pass per constraint over the same pieces.
pub fn intrinsic_inline(e: &mut Engine<'_>, container: BoxId, constraint: Constraint) -> f32 {
    let tree = e.tree;
    let style = &tree.get(container).style;
    let prepared = prepared(e, container, None);
    let indent = resolve_lp_or_zero(&style.inherited.text_indent, None);
    let anywhere = style.inherited.overflow_wrap == OverflowWrap::Anywhere
        || style.inherited.word_break == WordBreak::BreakWord;
    let mut best: f32 = 0.0;
    match constraint {
        Constraint::Max => {
            let mut line = indent;
            let mut trailing = 0.0;
            for piece in &prepared.pieces {
                match piece.kind {
                    PieceKind::Text { width, hanging, .. } => {
                        line += width;
                        trailing = hanging;
                    }
                    PieceKind::Open { width, .. } | PieceKind::Close { width, .. } => {
                        line += width;
                        if matches!(piece.kind, PieceKind::Open { .. }) {
                            trailing = 0.0;
                        }
                    }
                    PieceKind::Atomic { item } => {
                        line += e.contribution(prepared.items[item].box_id, Constraint::Max);
                        trailing = 0.0;
                    }
                    PieceKind::Float { item } => {
                        line += e.contribution(prepared.items[item].box_id, Constraint::Max);
                    }
                    PieceKind::Break { .. } => {
                        best = best.max(line - trailing);
                        line = 0.0;
                        trailing = 0.0;
                    }
                    PieceKind::Abs { .. } => {}
                }
            }
            best = best.max(line - trailing);
        }
        Constraint::Min => {
            let mut run = indent;
            for piece in &prepared.pieces {
                match piece.kind {
                    PieceKind::Text {
                        item,
                        start,
                        end,
                        width,
                        hanging,
                        whitespace,
                        ..
                    } => {
                        if whitespace && run <= indent + EPSILON && piece.break_after {
                            continue;
                        }
                        if anywhere {
                            let style = &tree.get(prepared.items[item].box_id).style;
                            let mut clusters = Vec::new();
                            e.measurer
                                .clusters(&prepared.text[start..end], style, &mut clusters);
                            for &(_, w) in &clusters {
                                best = best.max(w);
                            }
                            run = 0.0;
                            continue;
                        }
                        if piece.break_after {
                            best = best.max(run + width - hanging);
                            run = 0.0;
                        } else {
                            run += width;
                        }
                    }
                    PieceKind::Open { width, .. } => run += width,
                    PieceKind::Close { width, .. } => {
                        run += width;
                        if piece.break_after {
                            best = best.max(run);
                            run = 0.0;
                        }
                    }
                    PieceKind::Atomic { item } => {
                        best = best.max(run);
                        let c = e.contribution(prepared.items[item].box_id, Constraint::Min);
                        best = best.max(c);
                        run = 0.0;
                    }
                    PieceKind::Float { item } => {
                        let c = e.contribution(prepared.items[item].box_id, Constraint::Min);
                        best = best.max(c);
                    }
                    PieceKind::Break { .. } => {
                        best = best.max(run);
                        run = 0.0;
                    }
                    PieceKind::Abs { .. } => {}
                }
            }
            best = best.max(run);
        }
    }
    best.max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_order_reverses_odd_runs() {
        assert_eq!(visual_order(&[0, 1, 1, 0]), vec![0, 2, 1, 3]);
        assert_eq!(visual_order(&[1, 1, 2, 2, 1]), vec![4, 2, 3, 1, 0]);
    }

    #[test]
    fn source_map_tracks_collapsed_runs() {
        let map = SourceMap {
            points: vec![(0, 0), (2, 4)],
        };
        assert_eq!(map.source(1), 1);
        assert_eq!(map.source(2), 4);
        assert_eq!(map.source(3), 5);
    }

    #[test]
    fn vertical_shift_middle_centers_on_x_height() {
        let metrics = FontMetrics {
            ascent: 8.0,
            descent: 2.0,
            line_gap: 0.0,
            x_height: 4.0,
        };
        let (shift, edge) = vertical_shift(
            &VerticalAlign::Middle,
            &metrics,
            10.0,
            Bounds {
                top: -10.0,
                bottom: 0.0,
            },
        );
        assert!(edge.is_none());
        assert!((shift - 3.0).abs() < 0.001);
    }
}
