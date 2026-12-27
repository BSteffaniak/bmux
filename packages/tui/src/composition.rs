//! Fundamental measurable composition containers.

use std::hash::{Hash, Hasher};
use std::ops::Range;

use crate::chrome::{Border, BorderSet, BorderSide, BorderSides};
use crate::component::LogicalInsets;
use crate::component::{
    ChildLayout, Component, ComponentRevision, Constraints, Element, ElementObject,
    IntoElementObject, LayoutCx, LayoutId, LayoutNode, LogicalSize, combine_child_revisions,
};
use crate::geometry::Rect;
use crate::hit::{HitId, HitRegion, HitRole};
use crate::paint::{LocalRect, PaintCx};
use crate::selection::{
    SelectionContentId, SelectionScopeId, painted_text_cells, plain_text_fragments,
};
use crate::source_map::SourceMapped;
use crate::style::Style;
use crate::text::{Line, Text, TextWrap, TextWrapGeometry};
use crate::text_block::Alignment;

/// A revision of what `hash` writes, the same in every process (see [`crate::fingerprint`]).
fn stable_revision(hash: impl FnOnce(&mut bmux_fingerprint::Fingerprint)) -> u64 {
    bmux_fingerprint::fingerprint(hash)
}

fn event_single_child(
    child: &(impl Component + ?Sized),
    event: &crate::event::Event,
    layout: &LayoutNode,
    cx: &mut crate::component::EventCx<'_>,
) -> crate::event::EventOutcome {
    layout
        .children
        .first()
        .map_or(crate::event::EventOutcome::Ignored, |resolved| {
            cx.with_bounds(layout.size, |cx| {
                cx.with_child(resolved, |cx| child.event(event, &resolved.node, cx))
            })
        })
}

fn event_children(
    children: &[impl Component],
    event: &crate::event::Event,
    layout: &LayoutNode,
    cx: &mut crate::component::EventCx<'_>,
) -> crate::event::EventOutcome {
    cx.with_bounds(layout.size, |cx| {
        children
            .iter()
            .rev()
            .zip(layout.children.iter().rev())
            .find_map(|(child, resolved)| {
                let outcome = cx.with_child(resolved, |cx| child.event(event, &resolved.node, cx));
                outcome.is_handled().then_some(outcome)
            })
            .unwrap_or(crate::event::EventOutcome::Ignored)
    })
}

fn hash_insets(insets: LogicalInsets, state: &mut impl Hasher) {
    insets.top.hash(state);
    insets.right.hash(state);
    insets.bottom.hash(state);
    insets.left.hash(state);
}

fn hash_border(border: Option<&Border>, state: &mut impl Hasher) {
    let Some(border) = border else {
        0u8.hash(state);
        return;
    };
    1u8.hash(state);
    border.set.top_left.hash(state);
    border.set.top_right.hash(state);
    border.set.bottom_left.hash(state);
    border.set.bottom_right.hash(state);
    border.set.horizontal.hash(state);
    border.set.vertical.hash(state);
    border.style.hash(state);
    border.sides.top.hash(state);
    border.sides.right.hash(state);
    border.sides.bottom.hash(state);
    border.sides.left.hash(state);
    border.side_styles.hash(state);
    border.gradient.hash(state);
}

/// Horizontal placement inside an assigned component rectangle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HorizontalAlignment {
    /// Place the child at the leading edge.
    #[default]
    Start,
    /// Center the child.
    Center,
    /// Place the child at the trailing edge.
    End,
    /// Expand the child to the assigned width.
    Stretch,
}

/// Vertical placement inside an assigned component rectangle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VerticalAlignment {
    /// Place the child at the top edge.
    #[default]
    Start,
    /// Center the child.
    Center,
    /// Place the child at the bottom edge.
    End,
    /// Expand the child to the assigned height.
    Stretch,
}

/// One rendered rich-text row and its UTF-8 byte range in the logical source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextProjectionRow {
    /// Styled rendered row.
    pub line: Line,
    /// Zero-based source line index.
    pub source_line: usize,
    /// UTF-8 byte range in the newline-separated logical text.
    pub source_range: Range<usize>,
}

/// Measured rows of a [`TextBlock`] inside one row range.
///
/// Produced by [`TextBlock::projection_window`] from retained layout geometry
/// without materializing rows outside the range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextProjectionWindow {
    first_row: u64,
    total_rows: u64,
    rows: Vec<TextProjectionRow>,
}

impl TextProjectionWindow {
    /// Measured row index of the first projected row.
    #[must_use]
    pub const fn first_row(&self) -> u64 {
        self.first_row
    }

    /// Measured height of the whole block.
    #[must_use]
    pub const fn total_rows(&self) -> u64 {
        self.total_rows
    }

    /// Measured rows covered by this window, after clamping.
    #[must_use]
    pub fn row_range(&self) -> Range<u64> {
        let len = u64::try_from(self.rows.len()).unwrap_or(u64::MAX);
        self.first_row..self.first_row.saturating_add(len)
    }

    /// Projected rows in order, starting at [`Self::first_row`].
    #[must_use]
    pub fn rows(&self) -> &[TextProjectionRow] {
        &self.rows
    }

    /// Projected rows paired with their measured row index.
    pub fn indexed_rows(&self) -> impl Iterator<Item = (u64, &TextProjectionRow)> {
        (self.first_row..).zip(self.rows.iter())
    }

    /// Take ownership of the projected rows.
    #[must_use]
    pub fn into_rows(self) -> Vec<TextProjectionRow> {
        self.rows
    }
}

/// UTF-8 source offsets mapped to measured rows of one retained
/// [`TextBlock`] layout. See [`TextBlock::source_rows`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSourceRows<'a> {
    rows: &'a [crate::component::TextRowGeometry],
    source_len: usize,
}

impl TextSourceRows<'_> {
    /// Measured row count.
    #[must_use]
    pub fn len(&self) -> u64 {
        u64::try_from(self.rows.len()).unwrap_or(u64::MAX)
    }

    /// Whether no rows are retained.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn first_row_starting_at(&self, start: usize) -> u64 {
        let row = self
            .rows
            .partition_point(|row| row.source_range.start < start);
        u64::try_from(row).unwrap_or(u64::MAX)
    }
}

impl SourceMapped<usize> for TextSourceRows<'_> {
    fn row_for_source(&self, position: &usize) -> Option<u64> {
        if self.rows.is_empty() || *position > self.source_len {
            return None;
        }
        // Row starts are non-decreasing in measured order.
        let covering = self
            .rows
            .partition_point(|row| row.source_range.start <= *position)
            .saturating_sub(1);
        Some(self.first_row_starting_at(self.rows[covering].source_range.start))
    }

    fn source_for_row(&self, row: u64) -> Option<(usize, u64)> {
        let start = self
            .rows
            .get(usize::try_from(row).ok()?)?
            .source_range
            .start;
        Some((start, self.first_row_starting_at(start)))
    }
}

/// A clickable UTF-8 source byte range of a [`TextBlock`], such as an inline
/// link. See [`TextBlock::span_hits`].
///
/// The range uses the block's source coordinates: byte offsets into the
/// newline-separated source text, as [`TextBlock::row_for_source_offset`] and
/// [`TextBlock::source_range_for_row`] do.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TextSpanHit {
    range: Range<usize>,
    id: HitId,
    role: HitRole,
    hoverable: bool,
    focusable: bool,
    tab_order: i32,
}

impl TextSpanHit {
    /// A span registering `id` as an [`HitRole::Action`] over the source bytes
    /// in `range`.
    #[must_use]
    pub fn new(range: Range<usize>, id: impl Into<HitId>) -> Self {
        Self {
            range,
            id: id.into(),
            role: HitRole::Action,
            hoverable: false,
            focusable: false,
            tab_order: 0,
        }
    }

    /// Set the role of the registered regions.
    #[must_use]
    pub const fn role(mut self, role: HitRole) -> Self {
        self.role = role;
        self
    }

    /// Mark whether the registered regions accept hover/move events.
    #[must_use]
    pub const fn hoverable(mut self, hoverable: bool) -> Self {
        self.hoverable = hoverable;
        self
    }

    /// Mark whether the registered regions participate in keyboard focus
    /// traversal. A span painted on several rows is one focus target.
    #[must_use]
    pub const fn focusable(mut self, focusable: bool) -> Self {
        self.focusable = focusable;
        self
    }

    /// Set explicit focus ordering relative to sibling regions.
    #[must_use]
    pub const fn tab_order(mut self, tab_order: i32) -> Self {
        self.tab_order = tab_order;
        self
    }

    /// Source byte range covered by the span.
    #[must_use]
    pub const fn source_range(&self) -> &Range<usize> {
        &self.range
    }

    /// Identifier of the registered regions.
    #[must_use]
    pub const fn hit_id(&self) -> &HitId {
        &self.id
    }

    fn region(&self, area: Rect) -> HitRegion {
        HitRegion::new(self.id.clone(), area)
            .role(self.role)
            .hoverable(self.hoverable)
            .focusable(self.focusable)
            .tab_order(self.tab_order)
    }
}

/// A measurable rich-text component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextBlock {
    id: LayoutId,
    text: Text,
    /// Byte offsets into the immutable newline-separated source text.
    source_line_offsets: Vec<usize>,
    /// Byte length of the newline-separated source text.
    source_len: usize,
    text_revision: ComponentRevision,
    intrinsic_width: usize,
    style: Style,
    alignment: Alignment,
    wrap: TextWrap,
    trim: bool,
    vertical_scroll: usize,
    /// Clickable source ranges, ordered by start.
    span_hits: Vec<TextSpanHit>,
    /// Running maximum of `span_hits` ends, for locating the first span that
    /// can intersect a row by binary search even when spans overlap.
    span_hit_ends: Vec<usize>,
}

impl TextBlock {
    /// Create rich text content.
    #[must_use]
    pub fn new(text: impl Into<Text>) -> Self {
        let mut text = text.into();
        for line in &mut text.lines {
            line.normalize_grapheme_styles();
        }
        let intrinsic_width = text.width();
        let mut offset = 0usize;
        let source_line_offsets = text
            .lines
            .iter()
            .map(|line| {
                let start = offset;
                offset = line
                    .spans
                    .iter()
                    .fold(offset, |base, span| base.saturating_add(span.content.len()));
                offset = offset.saturating_add(1);
                start
            })
            .collect();
        let source_len = offset.saturating_sub(1);
        let text_revision = ComponentRevision::new(
            stable_revision(|state| {
                text.lines.len().hash(state);
                for line in &text.lines {
                    line.spans.len().hash(state);
                    for span in &line.spans {
                        span.content.hash(state);
                    }
                }
            }),
            stable_revision(|state| {
                for line in &text.lines {
                    for span in &line.spans {
                        span.style.hash(state);
                    }
                }
            }),
        );
        Self {
            id: LayoutId::new("text"),
            text,
            source_line_offsets,
            source_len,
            text_revision,
            intrinsic_width,
            style: Style::new(),
            alignment: Alignment::Left,
            wrap: TextWrap::Word,
            trim: false,
            vertical_scroll: 0,
            span_hits: Vec::new(),
            span_hit_ends: Vec::new(),
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }

    /// Set base text and row style.
    #[must_use]
    pub const fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }

    /// Set text wrapping.
    #[must_use]
    pub const fn wrap(mut self, wrap: TextWrap) -> Self {
        self.wrap = wrap;
        self
    }

    /// Set horizontal alignment.
    #[must_use]
    pub const fn alignment(mut self, alignment: Alignment) -> Self {
        self.alignment = alignment;
        self
    }

    /// Set whether trailing whitespace is removed from each projected row.
    #[must_use]
    pub const fn trim(mut self, trim: bool) -> Self {
        self.trim = trim;
        self
    }

    /// Skip logical projected rows before painting.
    #[must_use]
    pub const fn vertical_scroll(mut self, vertical_scroll: usize) -> Self {
        self.vertical_scroll = vertical_scroll;
        self
    }

    /// Register clickable source ranges, replacing any set before.
    ///
    /// When painted, every visible row registers one [`HitRegion`] per span
    /// intersecting the row's source range, over exactly the cells painted for
    /// the span's bytes on that row (the same units as
    /// [`painted_text_cells`]). Rows come from the retained layout geometry, so
    /// a span that wraps registers one region per row with the same id, and
    /// bytes painted on no row (line separators, whitespace consumed by word
    /// wrapping or trimming) register nothing. Rows outside the paint clip
    /// register nothing, and the cost per painted row is logarithmic in the
    /// span count plus the spans on that row. Spans may overlap (each
    /// registers its own regions, in source order), but a span enclosing others
    /// makes each row it covers also visit the enclosed spans starting before
    /// the row. Empty ranges are ignored.
    #[must_use]
    pub fn span_hits(mut self, hits: impl IntoIterator<Item = TextSpanHit>) -> Self {
        let mut hits = hits
            .into_iter()
            .filter(|hit| hit.range.start < hit.range.end)
            .collect::<Vec<_>>();
        hits.sort_by_key(|hit| hit.range.start);
        let mut end = 0usize;
        self.span_hit_ends = hits
            .iter()
            .map(|hit| {
                end = end.max(hit.range.end);
                end
            })
            .collect();
        self.span_hits = hits;
        self
    }

    /// Return this component's canonical rich text.
    #[must_use]
    pub const fn text(&self) -> &Text {
        &self.text
    }

    fn own_revision(&self) -> ComponentRevision {
        let layout = stable_revision(|state| {
            self.id.as_str().hash(state);
            self.text_revision.layout.hash(state);
            (match self.wrap {
                TextWrap::None => 0u8,
                TextWrap::Character => 1,
                TextWrap::Word => 2,
            })
            .hash(state);
            self.trim.hash(state);
        });
        let paint = stable_revision(|state| {
            self.style.hash(state);
            self.text_revision.paint.hash(state);
            (match self.alignment {
                Alignment::Left => 0u8,
                Alignment::Center => 1,
                Alignment::Right => 2,
            })
            .hash(state);
            self.vertical_scroll.hash(state);
            if !self.span_hits.is_empty() {
                self.span_hits.hash(state);
            }
        });
        ComponentRevision::new(layout, paint)
    }

    /// Project measured rows back to UTF-8 byte ranges in the logical text.
    ///
    /// Pass this component's resolved layout, with a matching layout revision.
    /// Paint-only style changes may reuse it. Source lines are newline-separated;
    /// ranges exclude separators and whitespace consumed by word wrapping.
    /// This returns the complete measured content, before viewport scrolling.
    /// Prefer [`Self::projection_window`] when only some rows are needed.
    #[must_use]
    pub fn projection(&self, layout: &LayoutNode) -> Vec<TextProjectionRow> {
        self.measured_rows(layout, 0).collect()
    }

    /// Project only the measured rows in `rows`, with their source ranges.
    ///
    /// Pass this component's resolved layout, as for [`Self::projection`].
    /// Rows are measured-content rows before viewport scrolling; the range is
    /// clamped to the measured height. Locating the first row reads retained
    /// row geometry in constant time, and only rows inside the range are
    /// materialized, so the cost is bounded by the window rather than by the
    /// block. A layout without retained text geometry projects no rows.
    #[must_use]
    pub fn projection_window(&self, layout: &LayoutNode, rows: Range<u64>) -> TextProjectionWindow {
        let retained = Self::retained_rows(layout);
        let total = retained.len();
        let start = usize::try_from(rows.start).unwrap_or(usize::MAX).min(total);
        let end = usize::try_from(rows.end)
            .unwrap_or(usize::MAX)
            .clamp(start, total);
        TextProjectionWindow {
            first_row: u64::try_from(start).unwrap_or(u64::MAX),
            total_rows: u64::try_from(total).unwrap_or(u64::MAX),
            rows: retained[start..end]
                .iter()
                .map(|row| self.materialize_row(row))
                .collect(),
        }
    }

    /// Measured row where the source byte `offset` is rendered.
    ///
    /// Offsets inside a row's source range map to that row. Offsets consumed
    /// without being rendered (line separators, whitespace removed by word
    /// wrapping or trimming) map to the preceding row; when several rows begin
    /// at the same offset, the first of them is returned. Returns `None` when
    /// the layout retains no text geometry or `offset` is past the end of the
    /// source text. Lookup is logarithmic in the measured row count.
    #[must_use]
    pub fn row_for_source_offset(&self, layout: &LayoutNode, offset: usize) -> Option<u64> {
        self.source_rows(layout).row_for_source(&offset)
    }

    /// UTF-8 source byte range rendered on measured `row`, or `None` when the
    /// row is outside the measured height.
    #[must_use]
    pub fn source_range_for_row(&self, layout: &LayoutNode, row: u64) -> Option<Range<usize>> {
        let row = usize::try_from(row).ok()?;
        Self::retained_rows(layout)
            .get(row)
            .map(|row| row.source_range.clone())
    }

    /// Source-offset mapping over this block's retained layout.
    ///
    /// The returned value implements
    /// [`SourceMapped<usize>`](crate::source_map::SourceMapped) with UTF-8 byte
    /// offsets into the newline-separated source text, for anchoring a reading
    /// position across reflow.
    #[must_use]
    pub fn source_rows<'a>(&self, layout: &'a LayoutNode) -> TextSourceRows<'a> {
        TextSourceRows {
            rows: Self::retained_rows(layout),
            source_len: self.source_len,
        }
    }

    fn retained_rows(layout: &LayoutNode) -> &[crate::component::TextRowGeometry] {
        layout.metadata.text_rows.as_deref().unwrap_or(&[])
    }

    fn raw_line_rows<'a>(&'a self, line: &'a Line, width: u64) -> impl Iterator<Item = Line> + 'a {
        let geometry =
            TextWrapGeometry::uniform(usize::try_from(width.max(1)).unwrap_or(usize::MAX));
        let mut character = crate::text::character_rows(line, geometry);
        let mut word =
            (self.wrap == TextWrap::Word).then(|| crate::text::word_rows(line, geometry));
        let mut unwrapped = Some(line);
        std::iter::from_fn(move || match self.wrap {
            TextWrap::Character => character.next(),
            TextWrap::Word => word.as_mut().and_then(Iterator::next),
            TextWrap::None => unwrapped.take().cloned(),
        })
    }

    fn projection_rows(&self, width: u64) -> impl Iterator<Item = TextProjectionRow> + '_ {
        self.projection_rows_from(width, 0)
    }

    fn projection_rows_from(
        &self,
        width: u64,
        first_line: usize,
    ) -> impl Iterator<Item = TextProjectionRow> + '_ {
        self.text
            .lines
            .iter()
            .enumerate()
            .skip(first_line)
            .flat_map(move |(source_line, line)| {
                let mut source = line.spans.iter().flat_map(|span| span.content.bytes());
                let line_base = self.source_line_offsets[source_line];
                let mut search_start = 0usize;
                self.raw_line_rows(line, width).map(move |raw| {
                    let raw_len = raw
                        .spans
                        .iter()
                        .map(|span| span.content.len())
                        .sum::<usize>();
                    let rendered = if self.trim { trim_line_end(raw) } else { raw };
                    let rendered_len = rendered
                        .spans
                        .iter()
                        .map(|span| span.content.len())
                        .sum::<usize>();
                    let mut relative = search_start;
                    if self.wrap == TextWrap::Word && rendered_len > 0 {
                        relative = relative.saturating_add(advance_to_match(
                            &mut source,
                            rendered.spans.iter().flat_map(|span| span.content.bytes()),
                        ));
                    }
                    let start = line_base.saturating_add(relative);
                    if self.wrap == TextWrap::Word {
                        search_start = relative.saturating_add(rendered_len);
                    } else {
                        search_start = search_start.saturating_add(raw_len);
                    }
                    TextProjectionRow {
                        line: rendered,
                        source_line,
                        source_range: start..start.saturating_add(rendered_len),
                    }
                })
            })
    }

    /// Register selectable grapheme geometry from the authoritative projection.
    ///
    /// The caller owns scope/content identity and revision. Local rows are
    /// translated and clipped by [`PaintCx`], and partially clipped graphemes
    /// are omitted by its standard selection registration path.
    pub fn register_selection(
        &self,
        layout: &LayoutNode,
        cx: &mut PaintCx<'_, '_>,
        scope_id: impl Into<SelectionScopeId>,
        content_id: impl Into<SelectionContentId>,
        order: u64,
        revision: u64,
    ) {
        let scope_id = scope_id.into();
        let content_id = content_id.into();
        let visible = Self::visible_rows(layout, cx.area());
        if visible.is_empty() {
            return;
        }
        let first = self.vertical_scroll.saturating_add(visible.start);
        for (index, row) in self
            .measured_rows(layout, first)
            .take(visible.len())
            .enumerate()
        {
            let row_index = visible.start.saturating_add(index);
            let text = row.line.plain_text();
            let x = self.row_alignment_offset(&row.line, layout.size.width);
            let y = i64::try_from(row_index).unwrap_or(i64::MAX);
            cx.with_child(
                0,
                y,
                LocalRect::new(
                    0,
                    0,
                    u16::try_from(layout.size.width).unwrap_or(u16::MAX),
                    1,
                ),
                |cx| {
                    for fragment in plain_text_fragments(
                        scope_id.clone(),
                        content_id.clone(),
                        Rect::new(
                            u16::try_from(x).unwrap_or(u16::MAX),
                            0,
                            u16::try_from(layout.size.width.saturating_sub(x)).unwrap_or(u16::MAX),
                            1,
                        ),
                        order.saturating_add(u64::try_from(row_index).unwrap_or(u64::MAX)),
                        &text,
                        row.source_range.start,
                        revision,
                    ) {
                        cx.push_selection_fragment(fragment);
                    }
                },
            );
        }
    }

    /// Spans that may intersect `source`: every span whose range intersects
    /// it, plus (only when spans overlap) spans nested before it.
    fn span_hit_candidates(&self, source: &Range<usize>) -> &[TextSpanHit] {
        let first = self
            .span_hit_ends
            .partition_point(|end| *end <= source.start);
        let last = self
            .span_hits
            .partition_point(|hit| hit.range.start < source.end);
        self.span_hits.get(first..last).unwrap_or(&[])
    }

    /// Register the hit regions of spans painted on one row at local row `y`.
    /// `x` is the row's alignment offset.
    fn push_row_span_hits(
        &self,
        cx: &mut PaintCx<'_, '_>,
        line: &Line,
        source: &Range<usize>,
        x: u64,
        y: i64,
        width: u64,
    ) {
        let candidates = self.span_hit_candidates(source);
        if candidates.is_empty() {
            return;
        }
        let text = line.plain_text();
        let available = u16::try_from(width.saturating_sub(x)).unwrap_or(u16::MAX);
        let cells = painted_text_cells(&text, source.start, available);
        // A row painting no grapheme yields one boundary unit over the row;
        // spans on it are not painted, so they are not clickable.
        if cells.len() == 1
            && !bmux_unicode_segmentation::grapheme_indices(&text)
                .any(|(_, grapheme)| crate::buffer::grapheme_width(grapheme) > 0)
        {
            return;
        }
        let x = u16::try_from(x).unwrap_or(u16::MAX);
        cx.with_child(
            0,
            y,
            LocalRect::new(0, 0, u16::try_from(width).unwrap_or(u16::MAX), 1),
            |cx| {
                for hit in candidates {
                    let first = cells.partition_point(|cell| cell.end <= hit.range.start);
                    let end = cells.partition_point(|cell| cell.start < hit.range.end);
                    // Cells are ordered by source, so the span's cells are
                    // the contiguous run `first..end`.
                    if first >= end {
                        continue;
                    }
                    let left = cells[first].x;
                    let right = cells[end - 1].x.saturating_add(cells[end - 1].width);
                    cx.push_hit(hit.region(Rect::new(
                        x.saturating_add(left),
                        0,
                        right.saturating_sub(left),
                        1,
                    )));
                }
            },
        );
    }

    fn measured_rows<'a>(
        &'a self,
        layout: &'a LayoutNode,
        first: usize,
    ) -> impl Iterator<Item = TextProjectionRow> + 'a {
        Self::retained_rows(layout)
            .get(first..)
            .unwrap_or(&[])
            .iter()
            .map(|row| self.materialize_row(row))
    }

    fn materialize_row(&self, row: &crate::component::TextRowGeometry) -> TextProjectionRow {
        let base = self.source_line_offsets[row.source_line];
        let range =
            row.source_range.start.saturating_sub(base)..row.source_range.end.saturating_sub(base);
        let mut offset = 0usize;
        let spans = self.text.lines[row.source_line]
            .spans
            .iter()
            .filter_map(|span| {
                let start = range.start.saturating_sub(offset).min(span.content.len());
                let end = range.end.saturating_sub(offset).min(span.content.len());
                offset = offset.saturating_add(span.content.len());
                (start < end)
                    .then(|| crate::text::Span::styled(&span.content[start..end], span.style))
            })
            .collect::<Vec<_>>();
        TextProjectionRow {
            source_line: row.source_line,
            source_range: row.source_range.clone(),
            line: Line::from_spans(spans),
        }
    }

    fn row_alignment_offset(&self, line: &Line, width: u64) -> u64 {
        let line_width = u64::try_from(line.width()).expect("line width fits u64");
        let remaining = width.saturating_sub(line_width);
        match self.alignment {
            Alignment::Left => 0,
            Alignment::Center => remaining / 2,
            Alignment::Right => remaining,
        }
    }

    fn visible_rows(layout: &LayoutNode, visible: LocalRect) -> std::ops::Range<usize> {
        if visible.width == 0
            || visible.height == 0
            || visible.x >= i32::try_from(layout.size.width).unwrap_or(i32::MAX)
            || visible.x.saturating_add(i32::from(visible.width)) <= 0
        {
            return 0..0;
        }
        let first = usize::try_from(visible.y.max(0))
            .unwrap_or(usize::MAX)
            .min(usize::try_from(layout.size.height).unwrap_or(usize::MAX));
        let end = usize::try_from(visible.y.saturating_add(i64::from(visible.height)).max(0))
            .unwrap_or(usize::MAX)
            .min(usize::try_from(layout.size.height).unwrap_or(usize::MAX));
        first..end
    }

    #[cfg(test)]
    fn line_row_count(&self, line: &Line, width: u64) -> usize {
        let geometry =
            TextWrapGeometry::uniform(usize::try_from(width.max(1)).unwrap_or(usize::MAX));
        match self.wrap {
            TextWrap::Character => crate::text::character_row_count(line, geometry),
            TextWrap::Word => crate::text::word_row_count(line, geometry),
            TextWrap::None => 1,
        }
    }

    /// Locate a display row without constructing preceding rendered lines.
    /// The returned offset is relative to the first retained source line.
    #[cfg(test)]
    fn source_start(&self, width: u64, mut row: usize) -> (usize, usize) {
        if self.wrap == TextWrap::None {
            return (row.min(self.text.lines.len()), 0);
        }
        for (index, line) in self.text.lines.iter().enumerate() {
            // Every source line produces at least one row, including empty lines.
            // At a line boundary no measurement of the retained line is needed.
            if row == 0 {
                return (index, 0);
            }
            let geometry =
                TextWrapGeometry::uniform(usize::try_from(width.max(1)).unwrap_or(usize::MAX));
            let limit = row.saturating_add(1);
            let count = match self.wrap {
                TextWrap::Character => {
                    crate::text::character_row_count_up_to(line, geometry, limit)
                }
                TextWrap::Word => crate::text::word_row_count_up_to(line, geometry, limit),
                TextWrap::None => 1,
            };
            if row < count {
                return (index, row);
            }
            row = row.saturating_sub(count);
        }
        (self.text.lines.len(), 0)
    }

    #[cfg(test)]
    fn row_count(&self, width: u64) -> usize {
        if self.wrap == TextWrap::None {
            return self.text.lines.len();
        }
        self.text.lines.iter().fold(0usize, |count, line| {
            count.saturating_add(self.line_row_count(line, width))
        })
    }
}

/// Advance past a matching row, returning the number of skipped source bytes.
fn advance_to_match(
    source: &mut (impl Iterator<Item = u8> + Clone),
    mut needle: impl Iterator<Item = u8> + Clone,
) -> usize {
    let Some(first) = needle.next() else {
        return 0;
    };
    let mut candidate = source.clone();
    let mut skipped = 0usize;
    while let Some(byte) = candidate.next() {
        if byte == first {
            let mut comparison = candidate.clone();
            if needle
                .clone()
                .all(|expected| comparison.next() == Some(expected))
            {
                *source = comparison;
                return skipped;
            }
        }
        skipped = skipped.saturating_add(1);
    }
    // Preserve the existing fallback if a projected row cannot be located.
    for _ in std::iter::once(first).chain(needle) {
        if source.next().is_none() {
            break;
        }
    }
    0
}

fn trim_line_end(mut line: Line) -> Line {
    while let Some(last) = line.spans.last_mut() {
        let trimmed_len = last.content.trim_end().len();
        if trimmed_len == last.content.len() {
            break;
        }
        last.content.truncate(trimmed_len);
        if !last.content.is_empty() {
            break;
        }
        line.spans.pop();
    }
    line
}

impl Component for TextBlock {
    fn revision(&self) -> ComponentRevision {
        self.own_revision()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let width = if constraints.min_width() == constraints.max_width() {
            constraints.max_width()
        } else {
            u64::try_from(self.intrinsic_width)
                .expect("intrinsic width fits u64")
                .clamp(constraints.min_width(), constraints.max_width())
        };
        let rows = self
            .projection_rows(width)
            .map(|row| crate::component::TextRowGeometry {
                source_line: row.source_line,
                source_range: row.source_range,
            })
            .collect::<Vec<_>>();
        let size = constraints.constrain(LogicalSize::new(
            width,
            u64::try_from(rows.len()).expect("row count fits u64"),
        ));
        let mut node = LayoutNode::leaf(self.id.clone(), size);
        node.metadata.text_rows = Some(rows.into());
        node
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let visible = Self::visible_rows(layout, cx.area());
        if visible.is_empty() {
            return;
        }
        let first = self.vertical_scroll.saturating_add(visible.start);
        for (index, row) in self
            .measured_rows(layout, first)
            .take(visible.len())
            .enumerate()
        {
            let TextProjectionRow {
                mut line,
                source_range,
                ..
            } = row;
            let x = self.row_alignment_offset(&line, layout.size.width);
            if !self.span_hits.is_empty() {
                let y = i64::try_from(visible.start.saturating_add(index)).unwrap_or(i64::MAX);
                self.push_row_span_hits(cx, &line, &source_range, x, y, layout.size.width);
            }
            if x > 0 {
                line.spans.insert(
                    0,
                    crate::text::Span::raw(" ".repeat(usize::try_from(x).unwrap_or(usize::MAX))),
                );
            }
            let row = i64::try_from(visible.start.saturating_add(index)).unwrap_or(i64::MAX);
            cx.write_line_with_fallback_style(
                LocalRect::new(
                    0,
                    row,
                    u16::try_from(layout.size.width).unwrap_or(u16::MAX),
                    1,
                ),
                &line,
                self.style,
            );
        }
    }
}

/// A child-owning rectangular style, border, and padding container.
pub struct Surface<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    child: Element<'a, C>,
    background: Style,
    content_style: Style,
    border: Option<Border>,
    paint_border: bool,
    padding: LogicalInsets,
}

impl<'a> Surface<'a> {
    /// Create a surface containing one child.
    #[must_use]
    pub fn new(child: impl Component + 'a) -> Self {
        Self::from_element(Element::new(child))
    }
}

impl<'a, C: ?Sized + ElementObject> Surface<'a, C> {
    /// Create a surface containing one already erased child.
    #[must_use]
    pub fn from_element(child: Element<'a, C>) -> Self {
        Self {
            id: LayoutId::new("surface"),
            child,
            background: Style::new(),
            content_style: Style::new(),
            border: None,
            paint_border: true,
            padding: LogicalInsets::all(0),
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }

    /// Set complete rectangular background style.
    ///
    /// The child inherits it beneath [`Self::content_style`], so content that
    /// paints with unset colors (a plain text block, a padding fill) shows the
    /// surface rather than resetting its cells to the terminal's defaults.
    #[must_use]
    pub const fn background(mut self, style: Style) -> Self {
        self.background = style;
        self
    }

    /// Set inherited child content style, over the inherited background.
    #[must_use]
    pub const fn content_style(mut self, style: Style) -> Self {
        self.content_style = style;
        self
    }

    /// Set border.
    #[must_use]
    pub const fn border(mut self, border: Border) -> Self {
        self.border = Some(border);
        self
    }

    /// Control whether the configured border is painted while retaining its layout insets.
    #[must_use]
    pub const fn paint_border(mut self, paint_border: bool) -> Self {
        self.paint_border = paint_border;
        self
    }

    /// Set child padding.
    #[must_use]
    pub fn padding(mut self, padding: impl Into<LogicalInsets>) -> Self {
        self.padding = padding.into();
        self
    }

    fn insets(&self) -> LogicalInsets {
        let border = self.border.as_ref().map_or_else(
            || LogicalInsets::all(0),
            |border| LogicalInsets::from(border.sides.insets()),
        );
        LogicalInsets::new(
            border.top.saturating_add(self.padding.top),
            border.right.saturating_add(self.padding.right),
            border.bottom.saturating_add(self.padding.bottom),
            border.left.saturating_add(self.padding.left),
        )
    }

    fn own_revision(&self) -> ComponentRevision {
        let layout = stable_revision(|state| {
            self.id.as_str().hash(state);
            hash_insets(self.insets(), state);
        });
        let paint = stable_revision(|state| {
            self.background.hash(state);
            self.content_style.hash(state);
            self.paint_border.hash(state);
            hash_border(self.border.as_ref(), state);
        });
        ComponentRevision::new(layout, paint)
    }
}

impl<C: ?Sized + ElementObject> Component for Surface<'_, C> {
    fn revision(&self) -> ComponentRevision {
        self.own_revision().combine(self.child.revision())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let insets = self.insets();
        let child = self.child.layout(
            constraints.inset(insets.horizontal(), insets.vertical()),
            cx,
        );
        let size = constraints.constrain(LogicalSize::new(
            child.size.width.saturating_add(insets.horizontal()),
            child.size.height.saturating_add(insets.vertical()),
        ));
        LayoutNode::with_children(
            self.id.clone(),
            size,
            vec![ChildLayout::new(insets.left, insets.top, child)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.with_child_size(0, 0, layout.size, |cx| {
            cx.fill(cx.area(), " ", self.background);
            if self.paint_border
                && let Some(border) = &self.border
            {
                paint_border(
                    layout.size.width,
                    layout.size.height,
                    border,
                    self.background,
                    cx,
                );
            }
            let Some(child_layout) = layout.children.first() else {
                return;
            };
            cx.with_style(self.background.patch(self.content_style), |cx| {
                paint_child(&self.child, child_layout, cx);
            });
        });
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        event_single_child(&self.child, event, layout, cx)
    }
}

fn paint_border(
    width: u64,
    height: u64,
    border: &Border,
    background: Style,
    cx: &mut PaintCx<'_, '_>,
) {
    if width == 0 || height == 0 {
        return;
    }
    let side_style = |side: BorderSide| background.patch(border.side_style(side));
    let diagonal = width
        .saturating_sub(1)
        .saturating_add(height.saturating_sub(1));
    let style_at = |style: Style, x: i32, y: i64| {
        border.gradient.map_or(style, |gradient| {
            let position = u64::try_from(x)
                .unwrap_or(0)
                .saturating_add(u64::try_from(y).unwrap_or(0));
            gradient.style_at(style, position, diagonal)
        })
    };
    let top_style = side_style(BorderSide::Top);
    let right_style = side_style(BorderSide::Right);
    let bottom_style = side_style(BorderSide::Bottom);
    let left_style = side_style(BorderSide::Left);
    let right = i32::try_from(width.saturating_sub(1)).unwrap_or(i32::MAX);
    let bottom = i64::try_from(height.saturating_sub(1)).unwrap_or(i64::MAX);
    let visible = cx.area();
    let first_row = visible.y.max(0);
    let end_row = visible
        .y
        .saturating_add(i64::from(visible.height))
        .min(bottom.saturating_add(1));
    let sides = border.sides;
    let first_column = visible.x.max(0);
    let end_column = visible
        .x
        .saturating_add(i32::from(visible.width))
        .min(i32::try_from(width).unwrap_or(i32::MAX));
    let horizontal = border.set.horizontal.to_string();
    let vertical = border.set.vertical.to_string();
    if sides.top {
        for x in first_column..end_column {
            cx.set_cell(x, 0, &horizontal, style_at(top_style, x, 0));
        }
    }
    if sides.bottom && bottom != 0 {
        for x in first_column..end_column {
            cx.set_cell(x, bottom, &horizontal, style_at(bottom_style, x, bottom));
        }
    }
    if sides.left {
        for y in first_row..end_row {
            cx.set_cell(0, y, &vertical, style_at(left_style, 0, y));
        }
    }
    if sides.right && right != 0 {
        for y in first_row..end_row {
            cx.set_cell(right, y, &vertical, style_at(right_style, right, y));
        }
    }
    for (x, y, glyph, side) in border_end_cells(width, height, sides, border.set)
        .into_iter()
        .flatten()
    {
        let style = if side == BorderSide::Left {
            left_style
        } else {
            right_style
        };
        cx.set_cell(x, y, &glyph.to_string(), style_at(style, x, y));
    }
}

/// Cells that end a border's edges: corners, or the ends of a frame one row
/// tall or one column wide, which has no corners. Each carries the vertical
/// side whose style it takes.
fn border_end_cells(
    width: u64,
    height: u64,
    sides: BorderSides,
    set: BorderSet,
) -> [Option<(i32, i64, char, BorderSide)>; 4] {
    let right = i32::try_from(width.saturating_sub(1)).unwrap_or(i32::MAX);
    let bottom = i64::try_from(height.saturating_sub(1)).unwrap_or(i64::MAX);
    if height == 1 && width > 1 && sides.top {
        // One row is both the top and bottom edge.
        let (start, end) = set.single_row_ends();
        [
            sides.left.then_some((0, 0, start, BorderSide::Left)),
            sides.right.then_some((right, 0, end, BorderSide::Right)),
            None,
            None,
        ]
    } else if width == 1 && height > 1 && (sides.left || sides.right) {
        // One column is both the left and right edge.
        let (start, end) = set.single_column_ends();
        let side = if sides.left {
            BorderSide::Left
        } else {
            BorderSide::Right
        };
        [
            sides.top.then_some((0, 0, start, side)),
            sides.bottom.then_some((0, bottom, end, side)),
            None,
            None,
        ]
    } else if width > 1 && height > 1 {
        [
            (sides.top && sides.left).then_some((0, 0, set.top_left, BorderSide::Left)),
            (sides.top && sides.right).then_some((right, 0, set.top_right, BorderSide::Right)),
            (sides.bottom && sides.left).then_some((0, bottom, set.bottom_left, BorderSide::Left)),
            (sides.bottom && sides.right).then_some((
                right,
                bottom,
                set.bottom_right,
                BorderSide::Right,
            )),
        ]
    } else {
        [None; 4]
    }
}

/// Assign stable keyed identity to one child without changing its geometry.
pub struct Keyed<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    child: Element<'a, C>,
}

impl<'a> Keyed<'a> {
    /// Create a keyed identity wrapper.
    #[must_use]
    pub fn new(id: impl Into<LayoutId>, child: impl Component + 'a) -> Self {
        Self::from_element(id, Element::new(child))
    }
}

impl<'a, C: ?Sized + ElementObject> Keyed<'a, C> {
    /// Create a keyed identity wrapper around an already erased child.
    #[must_use]
    pub fn from_element(id: impl Into<LayoutId>, child: Element<'a, C>) -> Self {
        Self {
            id: id.into(),
            child,
        }
    }
}

impl<C: ?Sized + ElementObject> Component for Keyed<'_, C> {
    fn revision(&self) -> ComponentRevision {
        let own = ComponentRevision::new(stable_revision(|state| self.id.as_str().hash(state)), 0);
        own.combine(self.child.revision())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let child = self.child.layout(constraints, cx);
        LayoutNode::with_children(
            self.id.clone(),
            child.size,
            vec![ChildLayout::new(0, 0, child)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        paint_single_child(&self.child, layout, cx);
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        let Some(child) = layout.children.first() else {
            return crate::event::EventOutcome::Ignored;
        };
        self.child.event(event, &child.node, cx)
    }
}

/// Make one child clickable: registers a pointer hit region with `id` over the area the child
/// is laid out in, without changing its geometry or painting.
pub struct HitArea<'a, C: ?Sized = dyn Component + 'a> {
    id: crate::hit::HitId,
    role: crate::hit::HitRole,
    child: Element<'a, C>,
}

impl<'a> HitArea<'a> {
    /// A clickable wrapper registering `id` as an action.
    #[must_use]
    pub fn new(id: impl Into<crate::hit::HitId>, child: impl Component + 'a) -> Self {
        Self::from_element(id, Element::new(child))
    }
}

impl<'a, C: ?Sized + ElementObject> HitArea<'a, C> {
    /// A clickable wrapper registering `id` as an action around an already erased child.
    #[must_use]
    pub fn from_element(id: impl Into<crate::hit::HitId>, child: Element<'a, C>) -> Self {
        Self {
            id: id.into(),
            role: crate::hit::HitRole::Action,
            child,
        }
    }

    /// Set the region's role.
    #[must_use]
    pub const fn role(mut self, role: crate::hit::HitRole) -> Self {
        self.role = role;
        self
    }
}

impl<C: ?Sized + ElementObject> Component for HitArea<'_, C> {
    fn revision(&self) -> ComponentRevision {
        let own = ComponentRevision::new(stable_revision(|state| self.id.as_str().hash(state)), 0);
        own.combine(self.child.revision())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let child = self.child.layout(constraints, cx);
        LayoutNode::with_children(
            LayoutId::new(self.id.as_str().to_owned()),
            child.size,
            vec![ChildLayout::new(0, 0, child)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        paint_single_child(&self.child, layout, cx);
        let width = u16::try_from(layout.size.width).unwrap_or(u16::MAX);
        let height = u16::try_from(layout.size.height).unwrap_or(u16::MAX);
        if width > 0 && height > 0 {
            cx.push_hit(
                crate::hit::HitRegion::new(self.id.clone(), Rect::new(0, 0, width, height))
                    .role(self.role),
            );
        }
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        let Some(child) = layout.children.first() else {
            return crate::event::EventOutcome::Ignored;
        };
        self.child.event(event, &child.node, cx)
    }
}

/// Add measurable insets around one child without introducing visual chrome.
pub struct Padding<'a, C: ?Sized = dyn Component + 'a> {
    surface: Surface<'a, C>,
}

impl<'a> Padding<'a> {
    /// Create a padding wrapper.
    #[must_use]
    pub fn new(insets: impl Into<LogicalInsets>, child: impl Component + 'a) -> Self {
        Self::from_element(insets, Element::new(child))
    }
}

impl<'a, C: ?Sized + ElementObject> Padding<'a, C> {
    /// Create a padding wrapper around an already erased child.
    #[must_use]
    pub fn from_element(insets: impl Into<LogicalInsets>, child: Element<'a, C>) -> Self {
        Self {
            surface: Surface::from_element(child).id("padding").padding(insets),
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.surface = self.surface.id(id);
        self
    }
}

impl<C: ?Sized + ElementObject> Component for Padding<'_, C> {
    fn revision(&self) -> ComponentRevision {
        self.surface.revision()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.surface.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.surface.paint(layout, cx);
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        self.surface.event(event, layout, cx)
    }
}

/// Fill one complete measured rectangle behind a child.
pub struct Fill<'a, C: ?Sized = dyn Component + 'a> {
    surface: Surface<'a, C>,
}

impl<'a> Fill<'a> {
    /// Create a complete rectangular fill wrapper.
    #[must_use]
    pub fn new(style: Style, child: impl Component + 'a) -> Self {
        Self::from_element(style, Element::new(child))
    }
}

impl<'a, C: ?Sized + ElementObject> Fill<'a, C> {
    /// Create a complete rectangular fill wrapper around an already erased child.
    #[must_use]
    pub fn from_element(style: Style, child: Element<'a, C>) -> Self {
        Self {
            surface: Surface::from_element(child).id("fill").background(style),
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.surface = self.surface.id(id);
        self
    }
}

impl<C: ?Sized + ElementObject> Component for Fill<'_, C> {
    fn revision(&self) -> ComponentRevision {
        self.surface.revision()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.surface.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.surface.paint(layout, cx);
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        self.surface.event(event, layout, cx)
    }
}

/// Constrain one child with optional fixed/minimum/maximum dimensions.
pub struct SizeBox<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    child: Element<'a, C>,
    width: Option<u64>,
    height: Option<u64>,
    min_width: u64,
    max_width: Option<u64>,
    min_height: u64,
    max_height: Option<u64>,
}

impl<'a> SizeBox<'a> {
    /// Create a size-constraining wrapper.
    #[must_use]
    pub fn new(child: impl Component + 'a) -> Self {
        Self::from_element(Element::new(child))
    }
}

impl<'a, C: ?Sized + ElementObject> SizeBox<'a, C> {
    /// Create a size-constraining wrapper around an already erased child.
    #[must_use]
    pub fn from_element(child: Element<'a, C>) -> Self {
        Self {
            id: LayoutId::new("size"),
            child,
            width: None,
            height: None,
            min_width: 0,
            max_width: None,
            min_height: 0,
            max_height: None,
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }

    /// Require an exact width, clamped by parent constraints.
    #[must_use]
    pub const fn width(mut self, width: u64) -> Self {
        self.width = Some(width);
        self
    }

    /// Require an exact logical height, clamped by parent constraints.
    #[must_use]
    pub const fn height(mut self, height: u64) -> Self {
        self.height = Some(height);
        self
    }

    /// Set a minimum width.
    #[must_use]
    pub const fn min_width(mut self, width: u64) -> Self {
        self.min_width = width;
        self
    }

    /// Set a maximum width.
    #[must_use]
    pub const fn max_width(mut self, width: u64) -> Self {
        self.max_width = Some(width);
        self
    }

    /// Set a minimum logical height.
    #[must_use]
    pub const fn min_height(mut self, height: u64) -> Self {
        self.min_height = height;
        self
    }

    /// Set a maximum logical height.
    #[must_use]
    pub const fn max_height(mut self, height: u64) -> Self {
        self.max_height = Some(height);
        self
    }
}

impl<C: ?Sized + ElementObject> Component for SizeBox<'_, C> {
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(
            stable_revision(|state| {
                self.id.as_str().hash(state);
                self.width.hash(state);
                self.height.hash(state);
                self.min_width.hash(state);
                self.max_width.hash(state);
                self.min_height.hash(state);
                self.max_height.hash(state);
            }),
            0,
        )
        .combine(self.child.revision())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let parent_min_width = constraints.min_width();
        let parent_max_width = constraints.max_width();
        let parent_min_height = constraints.min_height();
        let parent_max_height = constraints.max_height();
        let max_width = self
            .max_width
            .unwrap_or(parent_max_width)
            .min(parent_max_width);
        let min_width = self.min_width.max(parent_min_width).min(max_width);
        let max_height = match (self.max_height, parent_max_height) {
            (Some(own), Some(parent)) => Some(own.min(parent)),
            (Some(own), None) => Some(own),
            (None, parent) => parent,
        };
        let min_height = self.min_height.max(parent_min_height);
        let child_constraints = match (self.width, self.height) {
            (Some(width), Some(height)) => {
                let width = width.clamp(min_width, max_width);
                let height = max_height
                    .map_or(height, |maximum| height.min(maximum))
                    .max(min_height);
                Constraints::new(width, width, height, Some(height))
            }
            (Some(width), None) => {
                let width = width.clamp(min_width, max_width);
                Constraints::new(width, width, min_height, max_height)
            }
            (None, Some(height)) => {
                let height = max_height
                    .map_or(height, |maximum| height.min(maximum))
                    .max(min_height);
                Constraints::new(min_width, max_width, height, Some(height))
            }
            (None, None) => Constraints::new(min_width, max_width, min_height, max_height),
        };
        let child = self.child.layout(child_constraints, cx);
        LayoutNode::with_children(
            self.id.clone(),
            child.size,
            vec![ChildLayout::new(0, 0, child)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        paint_single_child(&self.child, layout, cx);
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        event_single_child(&self.child, event, layout, cx)
    }
}

/// Align one intrinsically measured child inside the parent-assigned rectangle.
pub struct Align<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    child: Element<'a, C>,
    horizontal: HorizontalAlignment,
    vertical: VerticalAlignment,
}

impl<'a> Align<'a> {
    /// Create an alignment wrapper.
    #[must_use]
    pub fn new(child: impl Component + 'a) -> Self {
        Self::from_element(Element::new(child))
    }
}

impl<'a, C: ?Sized + ElementObject> Align<'a, C> {
    /// Create an alignment wrapper around an already erased child.
    #[must_use]
    pub fn from_element(child: Element<'a, C>) -> Self {
        Self {
            id: LayoutId::new("align"),
            child,
            horizontal: HorizontalAlignment::Start,
            vertical: VerticalAlignment::Start,
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }

    /// Set horizontal alignment.
    #[must_use]
    pub const fn horizontal(mut self, alignment: HorizontalAlignment) -> Self {
        self.horizontal = alignment;
        self
    }

    /// Set vertical alignment.
    #[must_use]
    pub const fn vertical(mut self, alignment: VerticalAlignment) -> Self {
        self.vertical = alignment;
        self
    }
}

impl<C: ?Sized + ElementObject> Component for Align<'_, C> {
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(
            stable_revision(|state| {
                self.id.as_str().hash(state);
                (match self.horizontal {
                    HorizontalAlignment::Start => 0u8,
                    HorizontalAlignment::Center => 1,
                    HorizontalAlignment::End => 2,
                    HorizontalAlignment::Stretch => 3,
                })
                .hash(state);
                (match self.vertical {
                    VerticalAlignment::Start => 0u8,
                    VerticalAlignment::Center => 1,
                    VerticalAlignment::End => 2,
                    VerticalAlignment::Stretch => 3,
                })
                .hash(state);
            }),
            0,
        )
        .combine(self.child.revision())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let child_constraints = Constraints::new(
            if self.horizontal == HorizontalAlignment::Stretch {
                constraints.max_width()
            } else {
                0
            },
            constraints.max_width(),
            if self.vertical == VerticalAlignment::Stretch {
                constraints
                    .max_height()
                    .unwrap_or_else(|| constraints.min_height())
            } else {
                0
            },
            constraints.max_height(),
        );
        let child = self.child.layout(child_constraints, cx);
        let size = constraints.constrain(LogicalSize::new(
            constraints.max_width(),
            constraints.max_height().unwrap_or(child.size.height),
        ));
        let x = match self.horizontal {
            HorizontalAlignment::Start | HorizontalAlignment::Stretch => 0,
            HorizontalAlignment::Center => size.width.saturating_sub(child.size.width) / 2,
            HorizontalAlignment::End => size.width.saturating_sub(child.size.width),
        };
        let y = match self.vertical {
            VerticalAlignment::Start | VerticalAlignment::Stretch => 0,
            VerticalAlignment::Center => size.height.saturating_sub(child.size.height) / 2,
            VerticalAlignment::End => size.height.saturating_sub(child.size.height),
        };
        LayoutNode::with_children(self.id.clone(), size, vec![ChildLayout::new(x, y, child)])
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        paint_single_child(&self.child, layout, cx);
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        event_single_child(&self.child, event, layout, cx)
    }
}

/// Paint one child through an explicit local clip.
pub struct Clip<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    child: Element<'a, C>,
}

impl<'a> Clip<'a> {
    /// Create a clipping wrapper.
    #[must_use]
    pub fn new(child: impl Component + 'a) -> Self {
        Self::from_element(Element::new(child))
    }
}

impl<'a, C: ?Sized + ElementObject> Clip<'a, C> {
    /// Create a clipping wrapper around an already erased child.
    #[must_use]
    pub fn from_element(child: Element<'a, C>) -> Self {
        Self {
            id: LayoutId::new("clip"),
            child,
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }
}

impl<C: ?Sized + ElementObject> Component for Clip<'_, C> {
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(stable_revision(|state| self.id.as_str().hash(state)), 0)
            .combine(self.child.revision())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let child = self.child.layout(constraints, cx);
        LayoutNode::with_children(
            self.id.clone(),
            constraints.constrain(child.size),
            vec![ChildLayout::new(0, 0, child)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        paint_single_child(&self.child, layout, cx);
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        event_single_child(&self.child, event, layout, cx)
    }
}

/// Apply inherited style to one child without changing geometry.
pub struct StyleScope<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    child: Element<'a, C>,
    style: Style,
}

impl<'a> StyleScope<'a> {
    /// Create an inherited-style wrapper.
    #[must_use]
    pub fn new(child: impl Component + 'a, style: Style) -> Self {
        Self::from_element(Element::new(child), style)
    }
}

impl<'a, C: ?Sized + ElementObject> StyleScope<'a, C> {
    /// Create an inherited-style wrapper around an already erased child.
    #[must_use]
    pub fn from_element(child: Element<'a, C>, style: Style) -> Self {
        Self {
            id: LayoutId::new("style"),
            child,
            style,
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }
}

impl<C: ?Sized + ElementObject> Component for StyleScope<'_, C> {
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(
            stable_revision(|state| self.id.as_str().hash(state)),
            stable_revision(|state| self.style.hash(state)),
        )
        .combine(self.child.revision())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let child = self.child.layout(constraints, cx);
        LayoutNode::with_children(
            self.id.clone(),
            child.size,
            vec![ChildLayout::new(0, 0, child)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.with_style(self.style, |cx| paint_single_child(&self.child, layout, cx));
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        event_single_child(&self.child, event, layout, cx)
    }
}

/// Include or omit a child while retaining ordinary composition semantics.
pub struct Visibility<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    child: Element<'a, C>,
    visible: bool,
}

impl<'a> Visibility<'a> {
    /// Create a visibility wrapper.
    #[must_use]
    pub fn new(child: impl Component + 'a, visible: bool) -> Self {
        Self::from_element(Element::new(child), visible)
    }
}

impl<'a, C: ?Sized + ElementObject> Visibility<'a, C> {
    /// Create a visibility wrapper around an already erased child.
    #[must_use]
    pub fn from_element(child: Element<'a, C>, visible: bool) -> Self {
        Self {
            id: LayoutId::new("visibility"),
            child,
            visible,
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }
}

impl<C: ?Sized + ElementObject> Component for Visibility<'_, C> {
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(
            stable_revision(|state| {
                self.id.as_str().hash(state);
                self.visible.hash(state);
            }),
            0,
        )
        .combine(self.child.revision())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        if !self.visible {
            return LayoutNode::leaf(
                self.id.clone(),
                constraints.constrain(LogicalSize::default()),
            );
        }
        let child = self.child.layout(constraints, cx);
        LayoutNode::with_children(
            self.id.clone(),
            child.size,
            vec![ChildLayout::new(0, 0, child)],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        if self.visible {
            paint_single_child(&self.child, layout, cx);
        }
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        if self.visible {
            event_single_child(&self.child, event, layout, cx)
        } else {
            crate::event::EventOutcome::Ignored
        }
    }
}

/// Overlay children in deterministic insertion/paint order.
pub struct Stack<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    children: Vec<Element<'a, C>>,
}

impl Stack<'_> {
    /// Create an empty overlay stack.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl<'a, C: ?Sized + ElementObject> Stack<'a, C> {
    /// Create an empty overlay stack for any child object type.
    ///
    /// Unlike `new`/`Default`, which use the default object type, the object
    /// type is chosen by annotation or inference, for example
    /// `Stack::<dyn Component + Send>::empty()`.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            id: LayoutId::new("stack"),
            children: Vec::new(),
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }

    /// Append one overlay child.
    #[must_use]
    pub fn child(self, child: impl IntoElementObject<C>) -> Self {
        self.child_element(Element::erase(child))
    }

    /// Append one already erased overlay child.
    #[must_use]
    pub fn child_element(mut self, child: Element<'a, C>) -> Self {
        self.children.push(child);
        self
    }
}

impl Default for Stack<'_> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<C: ?Sized + ElementObject> Component for Stack<'_, C> {
    fn revision(&self) -> ComponentRevision {
        combine_child_revisions(
            ComponentRevision::new(stable_revision(|state| self.id.as_str().hash(state)), 0),
            self.children.iter().map(Element::revision),
        )
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let mut width = constraints.min_width();
        let mut height = constraints.min_height();
        let children = self
            .children
            .iter()
            .map(|child| {
                let node = child.layout(constraints, cx);
                width = width.max(node.size.width);
                height = height.max(node.size.height);
                ChildLayout::new(0, 0, node)
            })
            .collect();
        LayoutNode::with_children(
            self.id.clone(),
            constraints.constrain(LogicalSize::new(width, height)),
            children,
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.with_child_size(0, 0, layout.size, |cx| {
            for (child, resolved) in self.children.iter().zip(&layout.children) {
                paint_child(child, resolved, cx);
            }
        });
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        event_children(&self.children, event, layout, cx)
    }
}

/// Opaque, centered foreground over a background using one resolved layout.
///
/// Occluded background cells and metadata are clipped through `PaintCx`, including
/// image placements. Visibility never starts, suspends, or stops owned resources.
/// Applications stage modal scope lifecycles on `PreparedPresentation` and route
/// input against the last successfully presented tree, not a proposed tree.
///
/// The pointer goes to whichever lies under it. The foreground also gets the drags and
/// releases beside it, as one of its components may hold the press they belong to; a
/// background that is not excluded gets those too.
pub struct Overlay<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    background: Element<'a, C>,
    foreground: Element<'a, C>,
    scope: Option<crate::focus::FocusScopeId>,
}

impl<'a> Overlay<'a> {
    /// Compose a background and an opaque foreground, centered in its allocation.
    #[must_use]
    pub fn new(background: impl Component + 'a, foreground: impl Component + 'a) -> Self {
        Self::from_element(Element::new(background), Element::new(foreground))
    }
}

impl<'a, C: ?Sized + ElementObject> Overlay<'a, C> {
    /// Compose already erased background and foreground elements.
    #[must_use]
    pub fn from_element(background: Element<'a, C>, foreground: Element<'a, C>) -> Self {
        Self {
            id: LayoutId::new("overlay"),
            background,
            foreground,
            scope: None,
        }
    }

    /// Set stable caller-owned layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }

    /// Exclude background keyboard, paste, and pointer input.
    ///
    /// Stage the same outer-to-inner scope chain with
    /// `PreparedPresentation::set_modal_scopes` before delivering output.
    #[must_use]
    pub fn modal(mut self, scope: crate::focus::FocusScopeId) -> Self {
        self.scope = Some(scope);
        self
    }
}

impl<C: ?Sized + ElementObject> Component for Overlay<'_, C> {
    fn revision(&self) -> ComponentRevision {
        combine_child_revisions(
            ComponentRevision::new(
                stable_revision(|state| self.id.as_str().hash(state)),
                stable_revision(|state| self.scope.hash(state)),
            ),
            [self.background.revision(), self.foreground.revision()],
        )
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let background = self.background.layout(constraints, cx);
        let foreground = self.foreground.layout(
            Constraints::new(0, constraints.max_width(), 0, constraints.max_height()),
            cx,
        );
        let size = constraints.constrain(LogicalSize::new(
            background.size.width.max(foreground.size.width),
            background.size.height.max(foreground.size.height),
        ));
        let x = size.width.saturating_sub(foreground.size.width) / 2;
        let y = size.height.saturating_sub(foreground.size.height) / 2;
        LayoutNode::with_children(
            self.id.clone(),
            size,
            vec![
                ChildLayout::new(0, 0, background),
                ChildLayout::new(x, y, foreground),
            ],
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let [background, foreground] = layout.children.as_slice() else {
            return;
        };
        paint_child(&self.background, background, cx);
        cx.occlude(LocalRect::new(
            i32::try_from(foreground.x).unwrap_or(i32::MAX),
            i64::try_from(foreground.y).unwrap_or(i64::MAX),
            u16::try_from(foreground.node.size.width).unwrap_or(u16::MAX),
            u16::try_from(foreground.node.size.height).unwrap_or(u16::MAX),
        ));
        if let Some(scope) = &self.scope {
            cx.set_focus_scope(Some(scope.clone()));
            cx.hide_cursor();
        }
        // Blank cells under the foreground: it paints over nothing of the background, so it
        // keeps a picture of its own.
        cx.with_child_size(
            i32::try_from(foreground.x).unwrap_or(i32::MAX),
            i64::try_from(foreground.y).unwrap_or(i64::MAX),
            foreground.node.size,
            |cx| cx.fill(cx.area(), " ", Style::new()),
        );
        paint_child(&self.foreground, foreground, cx);
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        let [background, foreground] = layout.children.as_slice() else {
            return crate::event::EventOutcome::Ignored;
        };
        let inside = if let crate::event::Event::Mouse(mouse) = event {
            let (x, y) = cx.local_point(mouse.position);
            x >= 0
                && y >= 0
                && u64::try_from(x).is_ok_and(|x| {
                    x >= foreground.x && x < foreground.x.saturating_add(foreground.node.size.width)
                })
                && u64::try_from(y).is_ok_and(|y| {
                    y >= foreground.y
                        && y < foreground.y.saturating_add(foreground.node.size.height)
                })
        } else {
            true
        };
        let mut beside = crate::event::EventOutcome::Ignored;
        let may_be_held = matches!(
            event,
            crate::event::Event::Mouse(crate::event::MouseEvent {
                kind: crate::event::MouseEventKind::Drag(_) | crate::event::MouseEventKind::Up(_),
                ..
            })
        );
        if !inside && may_be_held {
            beside = cx.with_child(foreground, |cx| {
                self.foreground.event(event, &foreground.node, cx)
            });
        }
        if inside {
            let outcome = cx.with_child(foreground, |cx| {
                self.foreground.event(event, &foreground.node, cx)
            });
            if outcome.is_handled()
                || matches!(
                    event,
                    crate::event::Event::Key(_)
                        | crate::event::Event::Paste(_)
                        | crate::event::Event::Mouse(_)
                )
            {
                return outcome;
            }
        }
        if self.scope.is_some()
            && matches!(
                event,
                crate::event::Event::Key(_)
                    | crate::event::Event::Paste(_)
                    | crate::event::Event::Mouse(_)
            )
        {
            return beside;
        }
        let behind = cx.with_child(background, |cx| {
            self.background.event(event, &background.node, cx)
        });
        beside.merge(behind)
    }
}

fn paint_single_child(
    child: &(impl Component + ?Sized),
    layout: &LayoutNode,
    cx: &mut PaintCx<'_, '_>,
) {
    if let Some(resolved) = layout.children.first() {
        cx.with_child_size(0, 0, layout.size, |cx| paint_child(child, resolved, cx));
    }
}

fn paint_child(
    child: &(impl Component + ?Sized),
    resolved: &ChildLayout,
    cx: &mut PaintCx<'_, '_>,
) {
    cx.paint_retained(child, resolved);
}

/// One child in a horizontal row.
struct RowChild<'a, C: ?Sized> {
    component: Element<'a, C>,
    flex: u16,
}

/// A child requesting a weighted share of a [`Row`]'s remaining width.
///
/// `Flex` is a composition descriptor rather than an independent layout node,
/// so it does not introduce identity or geometry between the row and child.
pub struct Flex<'a, C: ?Sized = dyn Component + 'a> {
    component: Element<'a, C>,
    weight: u16,
}

impl<'a> Flex<'a> {
    /// Wrap a child with a positive flex weight. Zero is normalized to one.
    #[must_use]
    pub fn new(weight: u16, child: impl Component + 'a) -> Self {
        Self::from_element(weight, Element::new(child))
    }
}

impl<'a, C: ?Sized + ElementObject> Flex<'a, C> {
    /// Wrap an already erased child with a positive flex weight. Zero is normalized to one.
    #[must_use]
    pub fn from_element(weight: u16, child: Element<'a, C>) -> Self {
        Self {
            component: child,
            weight: weight.max(1),
        }
    }

    /// Return the normalized allocation weight.
    #[must_use]
    pub const fn weight(&self) -> u16 {
        self.weight
    }
}

/// Horizontal composition supporting intrinsic and proportionally flexible children.
pub struct Row<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    children: Vec<RowChild<'a, C>>,
    gap: u64,
    alignment: VerticalAlignment,
}

impl Row<'_> {
    /// Create an empty row.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl<'a, C: ?Sized + ElementObject> Row<'a, C> {
    /// Create an empty row for any child object type.
    ///
    /// Unlike `new`/`Default`, which use the default object type, the object
    /// type is chosen by annotation or inference, for example
    /// `Row::<dyn Component + Send>::empty()`.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            id: LayoutId::new("row"),
            children: Vec::new(),
            gap: 0,
            alignment: VerticalAlignment::Start,
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }

    /// Set cells between children.
    #[must_use]
    pub const fn gap(mut self, gap: u64) -> Self {
        self.gap = gap;
        self
    }

    /// Set cross-axis child alignment.
    #[must_use]
    pub const fn alignment(mut self, alignment: VerticalAlignment) -> Self {
        self.alignment = alignment;
        self
    }

    /// Append an intrinsically sized child.
    #[must_use]
    pub fn child(self, child: impl IntoElementObject<C>) -> Self {
        self.child_element(Element::erase(child))
    }

    /// Append an already erased intrinsically sized child.
    #[must_use]
    pub fn child_element(mut self, child: Element<'a, C>) -> Self {
        self.children.push(RowChild {
            component: child,
            flex: 0,
        });
        self
    }

    /// Append a child receiving a proportional share of remaining width.
    #[must_use]
    pub fn flex(mut self, child: Flex<'a, C>) -> Self {
        self.children.push(RowChild {
            component: child.component,
            flex: child.weight,
        });
        self
    }

    /// Append a child receiving a proportional share of remaining width.
    #[must_use]
    pub fn flex_child(self, weight: u16, child: impl IntoElementObject<C>) -> Self {
        self.flex(Flex::from_element(weight, Element::erase(child)))
    }
}

impl Default for Row<'_> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<C: ?Sized + ElementObject> Component for Row<'_, C> {
    fn revision(&self) -> ComponentRevision {
        let own = ComponentRevision::new(
            stable_revision(|state| {
                self.id.as_str().hash(state);
                self.gap.hash(state);
                (match self.alignment {
                    VerticalAlignment::Start => 0u8,
                    VerticalAlignment::Center => 1,
                    VerticalAlignment::End => 2,
                    VerticalAlignment::Stretch => 3,
                })
                .hash(state);
                for child in &self.children {
                    child.flex.hash(state);
                }
            }),
            0,
        );
        combine_child_revisions(
            own,
            self.children.iter().map(|child| child.component.revision()),
        )
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let gaps = self.gap.saturating_mul(
            u64::try_from(self.children.len().saturating_sub(1)).expect("child count fits u64"),
        );
        let available = constraints.max_width().saturating_sub(gaps);
        let mut resolved: Vec<Option<LayoutNode>> = vec![None; self.children.len()];
        let mut intrinsic_width = 0u64;
        let mut flex_weight = 0u128;
        for (index, child) in self.children.iter().enumerate() {
            if child.flex == 0 {
                let node = child.component.layout(
                    Constraints::new(0, available, 0, constraints.max_height()),
                    cx,
                );
                intrinsic_width = intrinsic_width.saturating_add(node.size.width);
                resolved[index] = Some(node);
            } else {
                flex_weight = flex_weight.saturating_add(u128::from(child.flex));
            }
        }
        let remaining = available.saturating_sub(intrinsic_width);
        let mut assigned_flex = 0u64;
        let mut seen_weight = 0u128;
        for (index, child) in self.children.iter().enumerate() {
            if child.flex == 0 {
                continue;
            }
            seen_weight = seen_weight.saturating_add(u128::from(child.flex));
            let cumulative = u128::from(remaining)
                .saturating_mul(seen_weight)
                .checked_div(flex_weight.max(1))
                .unwrap_or(0);
            let cumulative =
                u64::try_from(cumulative).expect("allocated share is bounded by remaining width");
            let width = cumulative.saturating_sub(assigned_flex);
            assigned_flex = cumulative;
            resolved[index] = Some(child.component.layout(
                Constraints::new(width, width, 0, constraints.max_height()),
                cx,
            ));
        }
        let mut x = 0u64;
        let mut height = 0u64;
        let mut children = Vec::with_capacity(self.children.len());
        for node in resolved.into_iter().flatten() {
            height = height.max(node.size.height);
            let width = node.size.width;
            children.push(ChildLayout::new(x, 0, node));
            x = x.saturating_add(width).saturating_add(self.gap);
        }
        if !children.is_empty() {
            x = x.saturating_sub(self.gap);
        }
        let size = constraints.constrain(LogicalSize::new(x, height));
        for (index, child) in children.iter_mut().enumerate() {
            child.y = match self.alignment {
                VerticalAlignment::Start => 0,
                VerticalAlignment::Center => size.height.saturating_sub(child.node.size.height) / 2,
                VerticalAlignment::End => size.height.saturating_sub(child.node.size.height),
                VerticalAlignment::Stretch => {
                    let width = child.node.size.width;
                    child.node = self.children[index].component.layout(
                        Constraints::new(width, width, size.height, Some(size.height)),
                        cx,
                    );
                    0
                }
            };
        }
        LayoutNode::with_children(self.id.clone(), size, children)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.with_child_size(0, 0, layout.size, |cx| {
            for (child, resolved) in self.children.iter().zip(&layout.children) {
                paint_child(&child.component, resolved, cx);
            }
        });
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        cx.with_bounds(layout.size, |cx| {
            self.children
                .iter()
                .rev()
                .zip(layout.children.iter().rev())
                .find_map(|(child, resolved)| {
                    let outcome = cx.with_child(resolved, |cx| {
                        child.component.event(event, &resolved.node, cx)
                    });
                    outcome.is_handled().then_some(outcome)
                })
                .unwrap_or(crate::event::EventOutcome::Ignored)
        })
    }
}

/// Vertical composition of variable-height children.
pub struct Column<'a, C: ?Sized = dyn Component + 'a> {
    id: LayoutId,
    children: Vec<Element<'a, C>>,
    weights: Vec<u16>,
    gap: u64,
    alignment: HorizontalAlignment,
}

impl Column<'_> {
    /// Create an empty column.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl<'a, C: ?Sized + ElementObject> Column<'a, C> {
    /// Create an empty column for any child object type.
    ///
    /// Unlike `new`/`Default`, which use the default object type, the object
    /// type is chosen by annotation or inference, for example
    /// `Column::<dyn Component + Send>::empty()`.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            id: LayoutId::new("column"),
            children: Vec::new(),
            weights: Vec::new(),
            gap: 0,
            alignment: HorizontalAlignment::Stretch,
        }
    }

    /// Set stable layout identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<LayoutId>) -> Self {
        self.id = id.into();
        self
    }

    /// Set logical rows between children.
    #[must_use]
    pub const fn gap(mut self, gap: u64) -> Self {
        self.gap = gap;
        self
    }

    /// Set cross-axis child alignment. Columns stretch children by default.
    #[must_use]
    pub const fn alignment(mut self, alignment: HorizontalAlignment) -> Self {
        self.alignment = alignment;
        self
    }

    /// Append a child.
    #[must_use]
    pub fn child(self, child: impl IntoElementObject<C>) -> Self {
        self.child_element(Element::erase(child))
    }

    /// Append an already erased child.
    #[must_use]
    pub fn child_element(mut self, child: Element<'a, C>) -> Self {
        self.children.push(child);
        self.weights.push(0);
        self
    }

    /// Append a child receiving a weighted share of remaining bounded height.
    /// With unbounded height, flexible children retain their intrinsic height.
    #[must_use]
    pub fn flex(mut self, child: Flex<'a, C>) -> Self {
        self.children.push(child.component);
        self.weights.push(child.weight);
        self
    }
}

impl Default for Column<'_> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<C: ?Sized + ElementObject> Component for Column<'_, C> {
    fn revision(&self) -> ComponentRevision {
        let own = ComponentRevision::new(
            stable_revision(|state| {
                self.id.as_str().hash(state);
                self.gap.hash(state);
                self.weights.hash(state);
                (match self.alignment {
                    HorizontalAlignment::Start => 0u8,
                    HorizontalAlignment::Center => 1,
                    HorizontalAlignment::End => 2,
                    HorizontalAlignment::Stretch => 3,
                })
                .hash(state);
            }),
            0,
        );
        combine_child_revisions(own, self.children.iter().map(Element::revision))
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let mut y = 0u64;
        let width = constraints.max_width();
        let mut children = Vec::with_capacity(self.children.len());
        let total_weight = self
            .weights
            .iter()
            .map(|weight| u64::from(*weight))
            .sum::<u64>();
        let flex_height = constraints
            .max_height()
            .filter(|_| total_weight > 0)
            .map(|height| {
                let fixed = self
                    .children
                    .iter()
                    .zip(&self.weights)
                    .filter(|(_, weight)| **weight == 0)
                    .map(|(child, _)| {
                        child
                            .layout(Constraints::new(width, width, 0, None), cx)
                            .size
                            .height
                    })
                    .sum::<u64>();
                height.saturating_sub(fixed).saturating_sub(
                    self.gap.saturating_mul(
                        u64::try_from(self.children.len().saturating_sub(1))
                            .expect("child count fits logical coordinates"),
                    ),
                )
            });
        let mut allocated = 0u64;
        let mut consumed_weight = 0u64;
        for (child, weight) in self.children.iter().zip(&self.weights) {
            let child_min_width = if self.alignment == HorizontalAlignment::Stretch {
                width
            } else {
                0
            };
            let child_constraints = flex_height.filter(|_| *weight > 0).map_or_else(
                || Constraints::new(child_min_width, width, 0, constraints.max_height()),
                |height| {
                    consumed_weight += u64::from(*weight);
                    let end = height.saturating_mul(consumed_weight) / total_weight;
                    let share = end.saturating_sub(allocated);
                    allocated = end;
                    Constraints::new(child_min_width, width, share, Some(share))
                },
            );
            let node = child.layout(child_constraints, cx);
            let x = match self.alignment {
                HorizontalAlignment::Start | HorizontalAlignment::Stretch => 0,
                HorizontalAlignment::Center => width.saturating_sub(node.size.width) / 2,
                HorizontalAlignment::End => width.saturating_sub(node.size.width),
            };
            children.push(ChildLayout::new(x, y, node));
            y = y
                .saturating_add(children.last().map_or(0, |child| child.node.size.height))
                .saturating_add(self.gap);
        }
        if !children.is_empty() {
            y = y.saturating_sub(self.gap);
        }
        let size = constraints.constrain(LogicalSize::new(width, y));
        LayoutNode::with_children(self.id.clone(), size, children)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.with_child_size(0, 0, layout.size, |cx| {
            for (component, child) in self.children.iter().zip(&layout.children) {
                paint_child(component, child, cx);
            }
        });
    }

    fn event(
        &self,
        event: &crate::event::Event,
        layout: &LayoutNode,
        cx: &mut crate::component::EventCx<'_>,
    ) -> crate::event::EventOutcome {
        event_children(&self.children, event, layout, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Align, Clip, Column, Fill, Flex, HitArea, HorizontalAlignment, Keyed, Padding, Row,
        SizeBox, Stack, StyleScope, Surface, TextBlock, TextSpanHit, VerticalAlignment, Visibility,
    };
    use crate::buffer::Buffer;
    use crate::chrome::Border;
    use crate::component::{
        Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode,
        LogicalSize,
    };
    use crate::event::{Event, EventOutcome};
    use crate::frame::Frame;
    use crate::geometry::{Insets, Point, Rect};
    use crate::paint::PaintCx;
    use crate::style::{Color, Style};

    #[test]
    fn gradient_border_runs_corner_to_corner_and_keeps_background() {
        use crate::gradient::ColorGradient;
        use bmux_color::Rgb;

        let from = Rgb::new(0xff, 0x00, 0xaa);
        let to = Rgb::new(0x00, 0xff, 0xff);
        let card = Surface::new(TextBlock::new("hi"))
            .background(Style::new().bg(Color::Blue))
            .border(Border::rounded().gradient(ColorGradient::new(from, to)));
        let layout = card.layout(Constraints::for_width(10), &mut LayoutCx::new());
        let width = u16::try_from(layout.size.width).unwrap();
        let height = u16::try_from(layout.size.height).unwrap();
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        let mut frame = Frame::new(&mut buffer);
        card.paint(&layout, &mut PaintCx::new(&mut frame));

        let cell = |x, y| frame.buffer().get(Point::new(x, y)).unwrap();
        assert_eq!(cell(0, 0).symbol, "╭");
        assert_eq!(cell(0, 0).style.fg, Some(Color::from(from)));
        assert_eq!(cell(width - 1, height - 1).style.fg, Some(Color::from(to)));
        assert_ne!(cell(width - 1, 0).style.fg, cell(0, 0).style.fg);
        assert_eq!(cell(width - 1, 0).style.bg, Some(Color::Blue));
    }

    /// Paint a bordered surface tightly sized to `width` by `height`.
    fn bordered(border: Border, width: u16, height: u16) -> Vec<String> {
        let card = Surface::new(TextBlock::new("")).border(border);
        let size = crate::geometry::Size::new(width, height);
        let layout = card.layout(Constraints::tight(size), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        let mut frame = Frame::new(&mut buffer);
        card.paint(&layout, &mut PaintCx::new(&mut frame));
        drop(frame);
        (0..height)
            .map(|y| buffer.row_symbols(y).unwrap())
            .collect()
    }

    #[test]
    fn one_row_borders_end_without_corners_for_every_set() {
        use crate::chrome::BorderSet;

        for (set, row) in [
            (BorderSet::SINGLE, "╶────╴"),
            (BorderSet::ROUNDED, "╶────╴"),
            (BorderSet::THICK, "╺━━━━╸"),
            (BorderSet::DOUBLE, "══════"),
            (BorderSet::ASCII, "+----+"),
        ] {
            let border = Border::new(set, Style::new());
            assert_eq!(bordered(border.clone(), 6, 1), [row], "{set:?}");
            // Taller frames keep their corners.
            let rows = bordered(border, 6, 2);
            assert!(rows[0].starts_with(set.top_left), "{set:?}: {rows:?}");
            assert!(rows[1].ends_with(set.bottom_right), "{set:?}: {rows:?}");
        }
        // A one-row border without the top edge is just its sides.
        let sides = Border::single().sides(crate::chrome::BorderSides::vertical());
        assert_eq!(bordered(sides, 4, 1), ["│  │"]);
    }

    #[test]
    fn one_column_borders_end_without_corners_for_every_set() {
        use crate::chrome::BorderSet;

        for (set, column) in [
            (BorderSet::SINGLE, ["╷", "│", "╵"]),
            (BorderSet::ROUNDED, ["╷", "│", "╵"]),
            (BorderSet::THICK, ["╻", "┃", "╹"]),
            (BorderSet::DOUBLE, ["║", "║", "║"]),
            (BorderSet::ASCII, ["+", "|", "+"]),
        ] {
            assert_eq!(
                bordered(Border::new(set, Style::new()), 1, 3),
                column,
                "{set:?}"
            );
        }
    }

    #[test]
    fn per_side_border_styles_color_edges_and_corners_by_vertical_side() {
        use crate::chrome::{BorderSideStyles, BorderSides};

        let card = Surface::new(TextBlock::new("hi")).border(
            Border::single()
                .style(Style::new().fg(Color::White))
                .sides(BorderSides::new(true, false, true, true))
                .side_styles(BorderSideStyles {
                    left: Some(Style::new().fg(Color::Green)),
                    top: Some(Style::new().fg(Color::Blue)),
                    ..BorderSideStyles::NONE
                }),
        );
        let layout = card.layout(Constraints::for_width(10), &mut LayoutCx::new());
        let width = u16::try_from(layout.size.width).unwrap();
        let height = u16::try_from(layout.size.height).unwrap();
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        let mut frame = Frame::new(&mut buffer);
        card.paint(&layout, &mut PaintCx::new(&mut frame));

        let cell = |x, y| frame.buffer().get(Point::new(x, y)).unwrap();
        assert_eq!(cell(0, 0).symbol, "┌");
        assert_eq!(cell(0, 0).style.fg, Some(Color::Green));
        assert_eq!(cell(0, 1).style.fg, Some(Color::Green));
        assert_eq!(cell(1, 0).symbol, "─");
        assert_eq!(cell(1, 0).style.fg, Some(Color::Blue));
        assert_eq!(cell(1, height - 1).style.fg, Some(Color::White));
    }

    #[test]
    fn overlay_clips_wide_cells_images_and_invisible_modal_targets() {
        use super::Overlay;
        use crate::damage::Damage;
        use crate::hit::HitRegion;
        use crate::image::{
            ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePlacement,
        };
        use crate::presentation::PresentationState;
        struct Background;
        impl Component for Background {
            fn layout(&self, constraints: Constraints, _: &mut LayoutCx) -> LayoutNode {
                LayoutNode::leaf(
                    LayoutId::new("background"),
                    constraints.constrain(LogicalSize::new(8, 4)),
                )
            }
            fn paint(&self, _: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
                cx.write_line(
                    crate::paint::LocalRect::new(0, 1, 8, 1),
                    &crate::text::Line::raw("ab界界yz"),
                );
                cx.push_hit(HitRegion::new("background", Rect::new(0, 0, 8, 4)).focusable(true));
                cx.push_image(ImageContribution::Present(ImagePlacement {
                    key: ImageKey::new("source"),
                    payload: ImagePayload::Pixels {
                        bytes: vec![255, 0, 0].into(),
                        width: 1,
                        height: 1,
                        format: crate::image::ImagePixelFormat::Rgb8,
                    },
                    destination: Rect::new(0, 0, 8, 4),
                    clip: Rect::new(0, 0, 8, 4),
                    fit: ImageFit::Stretch,
                    allocation: None,
                    lifecycle: ImageLifecycle::Frame,
                    z: 0,
                }));
            }
        }
        struct InvisibleForeground;
        impl Component for InvisibleForeground {
            fn layout(&self, constraints: Constraints, _: &mut LayoutCx) -> LayoutNode {
                LayoutNode::leaf(
                    LayoutId::new("foreground"),
                    constraints.constrain(LogicalSize::new(2, 2)),
                )
            }
            fn paint(&self, _: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
                cx.push_hit(
                    HitRegion::new("invisible", Rect::new(0, 0, 2, 2))
                        .visible(false)
                        .focusable(true),
                );
            }
        }
        let scope = crate::focus::FocusScopeId::new("modal");
        let overlay = Overlay::new(Background, InvisibleForeground).modal(scope.clone());
        let layout = overlay.layout(Constraints::new(8, 8, 4, Some(4)), &mut LayoutCx::new());
        assert_eq!((layout.children[1].x, layout.children[1].y), (3, 1));
        let mut state = PresentationState::new(Rect::new(0, 0, 8, 4));
        let mut prepared = state
            .prepare(Damage::Full, |cx| overlay.paint(&layout, cx))
            .unwrap();
        assert!(prepared.set_modal_scopes(&[scope]));
        let popup = Rect::new(3, 1, 2, 2);
        assert_eq!(prepared.image_scene().placements().len(), 4);
        for image in prepared.image_scene().placements() {
            assert!(image.clip.intersection(popup).is_empty());
            assert_eq!(image.destination, Rect::new(0, 0, 8, 4));
            assert_eq!(
                image.payload,
                ImagePayload::Pixels {
                    bytes: vec![255, 0, 0].into(),
                    width: 1,
                    height: 1,
                    format: crate::image::ImagePixelFormat::Rgb8,
                }
            );
        }
        // Wide graphemes touching an opaque boundary are omitted as complete
        // spans, never represented by half a glyph on either visible side.
        let row = prepared.buffer().cells();
        assert_eq!(row.at(8 + 2).symbol, " ");
        assert_eq!(row.at(8 + 3).symbol, " ");
        assert_eq!(row.at(8 + 4).symbol, " ");
        assert_eq!(row.at(8 + 5).symbol, " ");
        state
            .present_prepared(Some(prepared), |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert!(state.focus().active().is_none());
        for point in [Point::new(0, 0), Point::new(3, 1), Point::new(7, 3)] {
            assert!(state.hits().hit_test(point).is_none());
        }
        state
            .present(Damage::Full, |_| {}, |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(state.image_scene().placements().len(), 0);
    }

    #[test]
    fn rich_text_ingestion_preserves_cross_span_graphemes_for_all_wrap_policies() {
        use crate::text::{Line, Span, Text, TextWrap};
        for wrap in [TextWrap::Character, TextWrap::Word, TextWrap::None] {
            let text = TextBlock::new(Text::from_lines([Line::from_spans(vec![
                Span::styled("👩", Style::new().fg(Color::Red)),
                Span::raw("\u{200d}💻x"),
            ])]))
            .wrap(wrap);
            let layout = text.layout(Constraints::for_width(2), &mut LayoutCx::new());
            let rows = text.projection(&layout);
            assert!(rows[0].line.plain_text().starts_with("👩\u{200d}💻"));
            assert_eq!(rows[0].line.spans[0].style.fg, Some(Color::Red));
            if wrap != TextWrap::None {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].source_range, 0..11);
                assert_eq!(rows[1].source_range, 11..12);
                assert_eq!(layout.size.height, 2);
            }
        }
    }

    struct EventLeaf {
        id: &'static str,
        outcome: EventOutcome,
    }

    impl Component for EventLeaf {
        fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
            cx.record_measurement();
            LayoutNode::leaf(
                LayoutId::new(self.id),
                constraints.constrain(LogicalSize::new(1, 1)),
            )
        }

        fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}

        fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
            if matches!(event, Event::User(value) if value == self.id)
                && cx.find(&layout.id).is_some()
            {
                self.outcome
            } else {
                EventOutcome::Ignored
            }
        }
    }

    #[test]
    fn full_width_message_card_composes_without_precomputed_height() {
        let card = Surface::new(
            Column::new()
                .gap(1)
                .child(
                    Row::new()
                        .gap(1)
                        .child(TextBlock::new("Alice"))
                        .flex_child(1, TextBlock::new("10:42")),
                )
                .child(TextBlock::new(
                    "A long message wraps naturally from constraints without a caller-owned height.",
                )),
        )
        .id("message-card")
        .background(Style::new().bg(Color::Blue))
        .border(Border::single())
        .padding(Insets::all(1));
        let mut cx = LayoutCx::new();
        let layout = card.layout(Constraints::for_width(24), &mut cx);
        let area = Rect::new(
            0,
            0,
            u16::try_from(layout.size.width).unwrap(),
            u16::try_from(layout.size.height).unwrap(),
        );
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);

        card.paint(&layout, &mut PaintCx::new(&mut frame));

        assert_eq!(layout.size.width, 24);
        assert!(layout.size.height > 5);
        for y in 0..area.height {
            assert_eq!(
                frame.buffer().get(Point::new(0, y)).unwrap().style.bg,
                Some(Color::Blue)
            );
            assert_eq!(
                frame
                    .buffer()
                    .get(Point::new(area.width - 1, y))
                    .unwrap()
                    .style
                    .bg,
                Some(Color::Blue)
            );
        }
    }

    #[test]
    fn nested_composition_routes_events_through_authoritative_layout() {
        let component = Surface::new(
            Padding::new(
                Insets::all(1),
                Column::new().child(StyleScope::new(
                    Keyed::new(
                        "action-key",
                        EventLeaf {
                            id: "action",
                            outcome: EventOutcome::Redraw,
                        },
                    ),
                    Style::new().fg(Color::Green),
                )),
            )
            .id("padding"),
        )
        .id("surface");
        let layout = component.layout(Constraints::for_width(8), &mut LayoutCx::new());
        let mut event_cx = EventCx::new(&layout);

        assert_eq!(
            component.event(&Event::User("action".into()), &layout, &mut event_cx),
            EventOutcome::Redraw
        );
    }

    #[test]
    fn overlay_event_routing_prefers_topmost_handled_child() {
        let component = Stack::new()
            .child(EventLeaf {
                id: "action",
                outcome: EventOutcome::Handled,
            })
            .child(EventLeaf {
                id: "action",
                outcome: EventOutcome::Redraw,
            });
        let layout = component.layout(Constraints::for_width(8), &mut LayoutCx::new());
        let mut event_cx = EventCx::new(&layout);

        assert_eq!(
            component.event(&Event::User("action".into()), &layout, &mut event_cx),
            EventOutcome::Redraw
        );
    }

    #[test]
    fn hidden_children_do_not_receive_events() {
        let component = Visibility::new(
            EventLeaf {
                id: "action",
                outcome: EventOutcome::Handled,
            },
            false,
        );
        let layout = component.layout(Constraints::for_width(8), &mut LayoutCx::new());
        let mut event_cx = EventCx::new(&layout);

        assert_eq!(
            component.event(&Event::User("action".into()), &layout, &mut event_cx),
            EventOutcome::Ignored
        );
    }

    #[test]
    fn cached_text_geometry_survives_all_paint_only_channels() {
        use crate::component::LayoutCache;
        use crate::text::{Line, Span, Text, TextWrap};
        use crate::text_block::Alignment;

        let original = TextBlock::new("ab cd\n界ef").wrap(TextWrap::Word);
        let changed = TextBlock::new(Text::from_lines([
            Line::from_spans([Span::styled("ab cd", Style::new().fg(Color::Green))]),
            Line::raw("界ef"),
        ]))
        .wrap(TextWrap::Word);
        let mut cache = LayoutCache::new();
        let mut cx = LayoutCx::new();
        let constraints = Constraints::for_width(4);
        let original_layout = cache.layout(LayoutId::new("text"), &original, constraints, &mut cx);
        let measured = cx.measured_nodes();
        for alignment in [Alignment::Left, Alignment::Center, Alignment::Right] {
            for scroll in [0, 1, usize::MAX] {
                let component = changed
                    .clone()
                    .alignment(alignment)
                    .vertical_scroll(scroll)
                    .style(Style::new().fg(Color::Blue).bg(Color::Red));
                assert_eq!(original.revision().layout, component.revision().layout);
                let cached = cache.layout(LayoutId::new("text"), &component, constraints, &mut cx);
                assert_eq!(cx.measured_nodes(), measured);
                assert!(std::sync::Arc::ptr_eq(
                    original_layout.metadata.text_rows.as_ref().unwrap(),
                    cached.metadata.text_rows.as_ref().unwrap(),
                ));
                let fresh = component.layout(constraints, &mut LayoutCx::new());
                let render = |layout: &LayoutNode| {
                    let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 3));
                    let mut frame = Frame::new(&mut buffer);
                    component.paint(layout, &mut PaintCx::new(&mut frame));
                    component.register_selection(
                        layout,
                        &mut PaintCx::new(&mut frame),
                        "scope",
                        "text",
                        0,
                        1,
                    );
                    let fragments = frame.selection().fragments().to_vec();
                    (buffer, fragments)
                };
                assert_eq!(render(&cached), render(&fresh));
                assert_eq!(component.projection(&cached), component.projection(&fresh));
            }
        }
    }

    #[test]
    fn retained_text_rows_use_current_paint_styles_without_rewrapping() {
        use crate::text::{Line, Span, Text};
        let original = TextBlock::new(Text::from_lines([Line::from_spans([
            Span::styled("ab", Style::new().fg(Color::Red)),
            Span::raw("cd"),
        ])]));
        let changed = TextBlock::new(Text::from_lines([Line::from_spans([
            Span::styled("a", Style::new().fg(Color::Blue)),
            Span::styled("bcd", Style::new().fg(Color::Green)),
        ])]));
        let layout = original.layout(Constraints::for_width(2), &mut LayoutCx::new());
        let rows = changed.measured_rows(&layout, 1).collect::<Vec<_>>();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].line.plain_text(), "cd");
        assert_eq!(rows[0].source_range, 2..4);
        assert_eq!(rows[0].line.spans[0].style.fg, Some(Color::Green));
    }

    #[test]
    fn incremental_projection_preserves_offsets_across_source_lines() {
        let component = TextBlock::new("abcd\né🙂\nz").wrap(crate::text::TextWrap::Character);
        let mut rows = component.projection_rows(2);
        for (text, source_line, range) in [
            ("ab", 0, 0..2),
            ("cd", 0, 2..4),
            ("é", 1, 5..7),
            ("🙂", 1, 7..11),
            ("z", 2, 12..13),
        ] {
            let row = rows.next().unwrap();
            assert_eq!(row.line.plain_text(), text);
            assert_eq!(row.source_line, source_line);
            assert_eq!(row.source_range, range);
        }
        assert!(rows.next().is_none());
    }

    #[test]
    fn measured_height_matches_projection_for_text_policies() {
        for text in [
            "",
            "\n",
            "a\n\n",
            "one two  three",
            "é🙂中 a",
            "a\t b\nlast  ",
        ] {
            for wrap in [
                crate::text::TextWrap::None,
                crate::text::TextWrap::Word,
                crate::text::TextWrap::Character,
            ] {
                for trim in [false, true] {
                    for width in [0, 1, 2, 5, 20] {
                        let component = TextBlock::new(text).wrap(wrap).trim(trim);
                        let layout =
                            component.layout(Constraints::for_width(width), &mut LayoutCx::new());
                        assert_eq!(
                            usize::try_from(layout.size.height).unwrap(),
                            component
                                .projection(
                                    &component.layout(
                                        Constraints::for_width(width),
                                        &mut LayoutCx::new()
                                    )
                                )
                                .len(),
                            "text={text:?}, wrap={wrap:?}, trim={trim}, width={width}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn source_start_preserves_projection_suffixes() {
        use crate::text::TextWrap;

        for text in ["", "\n", "a\n\n", "one two   three\n界🙂 abcdef\n  last  "] {
            for wrap in [TextWrap::None, TextWrap::Character, TextWrap::Word] {
                for trim in [false, true] {
                    for width in [0, 1, 2, 5, 20] {
                        let block = TextBlock::new(text).wrap(wrap).trim(trim);
                        let all = block.projection(
                            &block.layout(Constraints::for_width(width), &mut LayoutCx::new()),
                        );
                        for first in (0..=all.len()).chain([usize::MAX]) {
                            let (source, offset) = block.source_start(width, first);
                            let suffix: Vec<_> = block
                                .projection_rows_from(width, source)
                                .skip(offset)
                                .collect();
                            let expected = &all[first.min(all.len())..];
                            assert_eq!(suffix.len(), expected.len());
                            for (actual, expected) in suffix.iter().zip(expected) {
                                assert_eq!(actual.line.plain_text(), expected.line.plain_text());
                                assert_eq!(actual.source_line, expected.source_line);
                                assert_eq!(actual.source_range, expected.source_range);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn text_visible_rows_intersect_layout_and_parent_clip() {
        let component = TextBlock::new("a\nb\nc\nd");
        let layout = component.layout(Constraints::for_width(2), &mut LayoutCx::new());
        for (clip, expected) in [
            (crate::paint::LocalRect::new(0, 2, 2, 1), 2..3),
            (crate::paint::LocalRect::new(0, -2, 2, 3), 0..1),
            (crate::paint::LocalRect::new(0, 3, 2, 8), 3..4),
            (crate::paint::LocalRect::new(2, 0, 1, 4), 0..0),
            (crate::paint::LocalRect::new(-2, 0, 2, 4), 0..0),
            (crate::paint::LocalRect::new(0, 0, 2, 0), 0..0),
        ] {
            assert_eq!(TextBlock::visible_rows(&layout, clip), expected);
        }
    }

    #[test]
    fn unwrapped_text_scroll_at_usize_limit_paints_nothing() {
        let component = TextBlock::new("a\nb")
            .wrap(crate::text::TextWrap::None)
            .vertical_scroll(usize::MAX);
        let layout = component.layout(Constraints::for_width(1), &mut LayoutCx::new());
        assert_eq!(layout.size.height, 2);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).with_child(
            0,
            -1,
            crate::paint::LocalRect::new(0, 1, 1, 1),
            |cx| component.paint(&layout, cx),
        );
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some(" "));
    }

    #[test]
    fn selection_matches_scrolled_text_beyond_terminal_row_limit() {
        let component = TextBlock::new(format!("{}z", "a\n".repeat(70_000))).vertical_scroll(1);
        let layout = component.layout(Constraints::for_width(1), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).with_child(
            0,
            -69_999,
            crate::paint::LocalRect::new(0, 69_999, 1, 1),
            |cx| {
                component.paint(&layout, cx);
                component.register_selection(&layout, cx, "scope", "content", 0, 1);
            },
        );
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("z"));
        let fragments = frame.selection().fragments();
        assert_eq!(fragments.len(), 1);
        assert_eq!(fragments[0].area, Rect::new(0, 0, 1, 1));
        assert_eq!(fragments[0].source_range, 140_000..140_001);
    }

    #[test]
    fn scrolled_text_matches_full_paint_and_selection_for_all_policies() {
        use crate::text::TextWrap;
        use crate::text_block::Alignment;

        for wrap in [TextWrap::None, TextWrap::Character, TextWrap::Word] {
            for trim in [false, true] {
                for alignment in [Alignment::Left, Alignment::Center, Alignment::Right] {
                    let component = TextBlock::new("head\n界ab cd  \n\ne\u{301}fg hi\ntail")
                        .wrap(wrap)
                        .trim(trim)
                        .alignment(alignment);
                    let layout = component.layout(Constraints::for_width(5), &mut LayoutCx::new());
                    let height = u16::try_from(layout.size.height).unwrap();
                    let mut full_buffer = Buffer::empty(Rect::new(0, 0, 5, height));
                    let mut full = Frame::new(&mut full_buffer);
                    component.paint(&layout, &mut PaintCx::new(&mut full));
                    component.register_selection(
                        &layout,
                        &mut PaintCx::new(&mut full),
                        "scope",
                        "content",
                        0,
                        1,
                    );
                    for first in 1..height {
                        let scrolled = component.clone().vertical_scroll(1);
                        let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 1));
                        let mut frame = Frame::new(&mut buffer);
                        let local_row = i64::from(first - 1);
                        PaintCx::new(&mut frame).with_child(
                            0,
                            -local_row,
                            crate::paint::LocalRect::new(0, local_row, 5, 1),
                            |cx| {
                                scrolled.paint(&layout, cx);
                                scrolled.register_selection(&layout, cx, "scope", "content", 0, 1);
                            },
                        );
                        assert_eq!(
                            frame.buffer().row_symbols(0),
                            full.buffer().row_symbols(first)
                        );
                        let expected: Vec<_> = full
                            .selection()
                            .fragments()
                            .iter()
                            .filter(|fragment| fragment.area.y == first)
                            .map(|fragment| {
                                (
                                    fragment.area.x,
                                    fragment.area.width,
                                    fragment.source_range.clone(),
                                )
                            })
                            .collect();
                        let actual: Vec<_> = frame
                            .selection()
                            .fragments()
                            .iter()
                            .map(|fragment| {
                                assert_eq!(fragment.area.y, 0);
                                (
                                    fragment.area.x,
                                    fragment.area.width,
                                    fragment.source_range.clone(),
                                )
                            })
                            .collect();
                        assert_eq!(actual, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn text_selection_uses_authoritative_projection_and_alignment() {
        let component = TextBlock::new("one two").alignment(crate::text_block::Alignment::Right);
        let layout = component.layout(Constraints::for_width(6), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 2));
        let mut frame = Frame::new(&mut buffer);
        component.register_selection(
            &layout,
            &mut PaintCx::new(&mut frame),
            "messages",
            "message:1",
            10,
            3,
        );
        let fragments = frame.selection().fragments();
        assert_eq!(fragments.len(), 7);
        assert_eq!(fragments[0].area, Rect::new(2, 0, 1, 1));
        assert_eq!(fragments[0].source_range, 0..1);
        assert_eq!(fragments[4].area, Rect::new(3, 1, 1, 1));
        assert_eq!(fragments[4].source_range, 4..5);
        assert!(fragments.iter().all(|fragment| fragment.revision == 3));
    }

    #[test]
    fn wrapped_utf8_selection_survives_nested_scroll_clipping() {
        let component = TextBlock::new("aé🙂b");
        let layout = component.layout(Constraints::for_width(2), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(4, 7, 2, 1));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);
        paint.with_child(4, 6, crate::paint::LocalRect::new(0, 1, 2, 1), |cx| {
            component.register_selection(&layout, cx, "messages", "message:1", 10, 3);
        });

        let fragments = frame.selection().fragments();
        assert_eq!(fragments.len(), 1);
        assert_eq!(fragments[0].scope_id.as_str(), "messages");
        assert_eq!(fragments[0].content_id.as_str(), "message:1");
        assert_eq!(fragments[0].area, Rect::new(4, 7, 2, 1));
        assert_eq!(fragments[0].source_range, 3..7);
        assert_eq!(fragments[0].revision, 3);
    }

    #[test]
    fn trimmed_character_rows_advance_over_consumed_whitespace() {
        let component = TextBlock::new("a   b")
            .wrap(crate::text::TextWrap::Character)
            .trim(true);
        let rows = component
            .projection(&component.layout(Constraints::for_width(2), &mut LayoutCx::new()));
        assert_eq!(
            rows.iter()
                .map(|row| row.line.plain_text())
                .collect::<Vec<_>>(),
            ["a", "", "b"]
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.source_range.clone())
                .collect::<Vec<_>>(),
            [0..1, 2..2, 4..5]
        );
    }

    #[test]
    fn character_measurement_preserves_large_logical_height() {
        let component = TextBlock::new("界".repeat(70_000)).wrap(crate::text::TextWrap::Character);
        for (width, expected) in [(1, 70_000), (2, 70_000), (4, 35_000), (3, 70_000)] {
            let layout = component.layout(Constraints::for_width(width), &mut LayoutCx::new());
            assert_eq!(layout.size.height, expected);
            assert_eq!(layout.size.width, width);
        }
        let empty = TextBlock::new(crate::text::Text::from_lines(vec![]))
            .wrap(crate::text::TextWrap::Character);
        assert_eq!(empty.row_count(0), 0);
        assert_eq!(
            TextBlock::new("")
                .wrap(crate::text::TextWrap::Character)
                .row_count(0),
            1
        );
    }

    #[test]
    fn intrinsic_text_width_respects_changing_constraints() {
        let component = TextBlock::new("界ab\nx").wrap(crate::text::TextWrap::None);
        for (min, max, expected) in [(0, 10, 4), (0, 2, 2), (6, 10, 6), (0, 10, 4)] {
            let layout =
                component.layout(Constraints::new(min, max, 0, None), &mut LayoutCx::new());
            assert_eq!(layout.size.width, expected);
            assert_eq!(layout.size.height, 2);
        }
        let wide = TextBlock::new("x".repeat(70_000)).wrap(crate::text::TextWrap::None);
        assert_eq!(
            wide.layout(
                Constraints::new(0, u64::from(u16::MAX), 0, None),
                &mut LayoutCx::new()
            )
            .size
            .width,
            u64::from(u16::MAX)
        );
    }

    #[test]
    fn logical_spacing_exceeds_terminal_coordinates() {
        let gap = u64::from(u32::MAX) + 1;
        let row = Row::new()
            .gap(gap)
            .child(SizeBox::new(TextBlock::new("a")).width(1))
            .child(SizeBox::new(TextBlock::new("b")).width(1));
        let layout = row.layout(Constraints::for_width(gap + 2), &mut LayoutCx::new());
        assert_eq!(layout.children[1].x, gap + 1);

        let padded = Padding::new(
            crate::component::LogicalInsets::new(gap, gap, gap, gap),
            TextBlock::new("x"),
        );
        let layout = padded.layout(Constraints::for_width(gap * 2 + 1), &mut LayoutCx::new());
        assert_eq!(layout.children[0].x, gap);
        assert_eq!(layout.children[0].y, gap);
        assert_eq!(layout.size, LogicalSize::new(gap * 2 + 1, gap * 2 + 1));
    }

    #[test]
    fn immutable_text_fingerprints_preserve_revision_channels() {
        let plain = TextBlock::new("hello");
        let changed = TextBlock::new("world");
        let styled = TextBlock::new(crate::text::Text::from_lines(vec![
            crate::text::Line::from_spans(vec![crate::text::Span::styled(
                "hello",
                Style::new().fg(Color::Green),
            )]),
        ]));
        let restyled = plain.clone().style(Style::new().fg(Color::Blue));
        assert_eq!(plain.revision().layout, restyled.revision().layout);
        assert_ne!(plain.revision().paint, restyled.revision().paint);
        assert_eq!(plain.revision(), TextBlock::new("hello").revision());
        assert_ne!(plain.revision().layout, changed.revision().layout);
        assert_eq!(plain.revision().paint, changed.revision().paint);
        assert_eq!(plain.revision().layout, styled.revision().layout);
        assert_ne!(plain.revision().paint, styled.revision().paint);
    }

    #[test]
    fn source_line_index_handles_empty_and_trailing_lines() {
        for source in ["", "\n", "界\n\n", "a\ne\u{301}\nlast"] {
            let component = TextBlock::new(source).wrap(crate::text::TextWrap::None);
            let rows = component
                .projection(&component.layout(Constraints::for_width(10), &mut LayoutCx::new()));
            let mut expected_offset = 0;
            for (index, line) in component.text().lines.iter().enumerate() {
                assert_eq!(rows[index].source_range.start, expected_offset);
                assert_eq!(
                    component
                        .projection_rows_from(10, index)
                        .next()
                        .unwrap()
                        .source_range,
                    rows[index].source_range
                );
                expected_offset += line.plain_text().len() + 1;
            }
            assert!(
                component
                    .projection_rows_from(10, rows.len())
                    .next()
                    .is_none()
            );
        }
    }

    #[test]
    fn projection_suffix_preserves_styled_unicode_source_offsets() {
        let component = TextBlock::new(crate::text::Text::from_lines(vec![
            crate::text::Line::from_spans(vec![
                crate::text::Span::raw("界"),
                crate::text::Span::styled("e\u{301}", Style::new().fg(Color::Green)),
            ]),
            crate::text::Line::raw(""),
            crate::text::Line::raw("hello  "),
            crate::text::Line::raw("end"),
        ]))
        .wrap(crate::text::TextWrap::None)
        .trim(true);
        let all = component
            .projection(&component.layout(Constraints::for_width(3), &mut LayoutCx::new()));
        for first in 0..=5 {
            let suffix: Vec<_> = component.projection_rows_from(3, first).collect();
            let expected: Vec<_> = all.iter().skip(first).collect();
            assert_eq!(suffix.len(), expected.len());
            for (actual, expected) in suffix.iter().zip(expected) {
                if actual.line.plain_text().is_empty() {
                    assert_eq!(expected.line.plain_text(), "");
                } else {
                    assert_eq!(actual.line, expected.line);
                }
                assert_eq!(actual.source_line, expected.source_line);
                assert_eq!(actual.source_range, expected.source_range);
            }
        }
        assert_eq!(all[2].source_range, 8..13);
        assert!(
            component
                .projection_rows_from(3, usize::MAX)
                .next()
                .is_none()
        );
    }

    #[test]
    fn text_trim_preserves_styles_and_projects_trimmed_source_ranges() {
        let component = TextBlock::new(crate::text::Text::from_lines(vec![
            crate::text::Line::from_spans(vec![
                crate::text::Span::styled("ab", Style::new().fg(Color::Green)),
                crate::text::Span::styled("  ", Style::new().fg(Color::Blue)),
            ]),
            crate::text::Line::raw("cd  ef"),
        ]))
        .wrap(crate::text::TextWrap::Character)
        .trim(true);
        let rows = component
            .projection(&component.layout(Constraints::for_width(4), &mut LayoutCx::new()));

        assert_eq!(
            component
                .text()
                .lines
                .iter()
                .map(crate::text::Line::plain_text)
                .collect::<Vec<_>>(),
            ["ab  ", "cd  ef"]
        );
        assert_eq!(rows[0].line.plain_text(), "ab");
        assert_eq!(rows[0].line.spans.len(), 1);
        assert_eq!(rows[0].line.spans[0].style.fg, Some(Color::Green));
        assert_eq!(rows[0].source_range, 0..2);
        assert_eq!(rows[1].line.plain_text(), "cd");
        assert_eq!(rows[1].source_range, 5..7);
        assert_eq!(rows[2].line.plain_text(), "ef");
        assert_eq!(rows[2].source_range, 9..11);
    }

    #[test]
    fn word_projection_matches_across_spans_and_skipped_whitespace() {
        let component = TextBlock::new(crate::text::Text::from_lines(vec![
            crate::text::Line::from_spans(vec![
                crate::text::Span::raw("ab  "),
                crate::text::Span::styled("界", Style::new().fg(Color::Green)),
                crate::text::Span::raw("xy  ab"),
            ]),
        ]))
        .wrap(crate::text::TextWrap::Word)
        .trim(true);
        let rows = component
            .projection(&component.layout(Constraints::for_width(4), &mut LayoutCx::new()));
        assert_eq!(
            rows.iter()
                .map(|row| row.line.plain_text())
                .collect::<Vec<_>>(),
            ["ab", "界xy", "ab"]
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.source_range.clone())
                .collect::<Vec<_>>(),
            [0..2, 4..9, 11..13]
        );
    }

    #[test]
    fn projection_match_preserves_overlapping_candidates_and_fallback() {
        let mut source = b"aaaab tail".iter().copied();
        assert_eq!(
            super::advance_to_match(&mut source, b"aaab".iter().copied()),
            1
        );
        assert_eq!(source.collect::<Vec<_>>(), b" tail");

        let mut source = b"abcdef".iter().copied();
        assert_eq!(
            super::advance_to_match(&mut source, b"xyz".iter().copied()),
            0
        );
        assert_eq!(source.collect::<Vec<_>>(), b"def");

        let mut source = b"ab".iter().copied();
        assert_eq!(
            super::advance_to_match(&mut source, b"abc".iter().copied()),
            0
        );
        assert_eq!(source.next(), None);
        assert_eq!(
            super::advance_to_match(&mut source, b"a".iter().copied()),
            0
        );
        assert_eq!(source.next(), None);
    }

    #[test]
    fn projection_match_consumes_successful_bytes_once() {
        let reads = std::cell::Cell::new(0usize);
        let mut source = b"   hello tail"
            .iter()
            .copied()
            .inspect(|_| reads.set(reads.get() + 1));
        assert_eq!(
            super::advance_to_match(&mut source, b"hello".iter().copied()),
            3
        );
        assert_eq!(reads.get(), 8);
        assert_eq!(source.next(), Some(b' '));
        assert_eq!(reads.get(), 9);
        assert_eq!(super::advance_to_match(&mut source, std::iter::empty()), 0);
        assert_eq!(reads.get(), 9);
        assert_eq!(source.collect::<Vec<_>>(), b"tail");
    }

    #[test]
    fn borrowed_projection_search_matches_contiguous_reference() {
        use crate::text::{Line, Span, Text, TextWrap};
        for input in [
            "",
            "   ",
            "  ab ab   ab",
            "界界 xy 界",
            "e\u{301}  e\u{301}x",
            "a\u{2003}\u{2003}b",
            // EM SPACE and EURO SIGN share their first two UTF-8 bytes.
            "a\u{2003}\u{2003}€ €",
            "       a        a",
            "a\u{2003}\u{2003}\u{2003}",
            "abcdefgh ij",
        ] {
            let spans: Vec<Span> = input
                .chars()
                .enumerate()
                .flat_map(|(index, ch)| {
                    [
                        Span::raw(""),
                        Span::styled(
                            ch.to_string(),
                            Style::new().fg(if index % 2 == 0 {
                                Color::Green
                            } else {
                                Color::Blue
                            }),
                        ),
                    ]
                })
                .collect();
            let text = Text::from_lines(vec![Line::from_spans(spans)]);
            for trim in [false, true] {
                for width in 1..=8 {
                    let block = TextBlock::new(text.clone()).wrap(TextWrap::Word).trim(trim);
                    let mut cursor = 0;
                    for row in block.projection(
                        &block.layout(Constraints::for_width(width), &mut LayoutCx::new()),
                    ) {
                        let rendered = row.line.plain_text();
                        let start = if rendered.is_empty() {
                            cursor
                        } else {
                            cursor
                                + input[cursor..]
                                    .find(&rendered)
                                    .expect("wrapped row must occur in source")
                        };
                        let end = start + rendered.len();
                        assert_eq!(
                            row.source_range,
                            start..end,
                            "input={input:?}, width={width}, trim={trim}"
                        );
                        cursor = end;
                    }
                }
            }
        }
    }

    #[test]
    fn text_projection_preserves_utf8_source_ranges_across_wraps_and_lines() {
        let component = TextBlock::new(crate::text::Text::from_lines(vec![
            crate::text::Line::raw("one  two"),
            crate::text::Line::raw("éx"),
        ]));
        let rows = component
            .projection(&component.layout(Constraints::for_width(5), &mut LayoutCx::new()));
        assert_eq!(
            rows.iter()
                .map(|row| (
                    row.line.plain_text(),
                    row.source_line,
                    row.source_range.clone()
                ))
                .collect::<Vec<_>>(),
            vec![
                ("one  ".to_owned(), 0, 0..5),
                ("two".to_owned(), 0, 5..8),
                ("éx".to_owned(), 1, 9..12),
            ]
        );
        assert!(rows.iter().all(|row| {
            component.text.lines[row.source_line]
                .plain_text()
                .is_char_boundary(
                    row.source_range.start.saturating_sub(
                        component.text.lines[..row.source_line]
                            .iter()
                            .map(|line| line.plain_text().len() + 1)
                            .sum(),
                    ),
                )
        }));
    }

    #[test]
    fn flex_descriptor_allocates_remaining_width_without_extra_layout_node() {
        let component = Row::new()
            .child(TextBlock::new("ab"))
            .flex(Flex::new(2, TextBlock::new("flexible").id("body")));
        let layout = component.layout(Constraints::for_width(10), &mut LayoutCx::new());
        assert_eq!(layout.children.len(), 2);
        assert_eq!(layout.children[1].node.id.as_str(), "body");
        assert_eq!(layout.children[1].node.size.width, 8);
        assert_eq!(Flex::new(0, TextBlock::new("x")).weight(), 1);
    }

    #[test]
    fn keyed_wrapper_replaces_only_parent_identity() {
        let component = Keyed::new("message:42", TextBlock::new("hello").id("body"));
        let layout = component.layout(Constraints::new(0, 20, 0, None), &mut LayoutCx::new());
        assert_eq!(layout.id.as_str(), "message:42");
        assert_eq!(layout.children[0].node.id.as_str(), "body");
        assert_eq!(layout.size, layout.children[0].node.size);
        assert_ne!(
            component.revision().layout,
            Keyed::new("message:43", TextBlock::new("hello").id("body"))
                .revision()
                .layout
        );
    }

    #[test]
    fn padding_wrapper_measures_without_visual_chrome() {
        let component = Padding::new(Insets::new(1, 2, 1, 2), TextBlock::new("hello"));
        let layout = component.layout(Constraints::new(0, 20, 0, None), &mut LayoutCx::new());
        assert_eq!(layout.size.width, 9);
        assert_eq!(layout.size.height, 3);
        assert_eq!(layout.children[0].x, 2);
        assert_eq!(layout.children[0].y, 1);
    }

    #[test]
    fn fill_wrapper_paints_complete_measured_rectangle() {
        let component = Fill::new(
            Style::new().bg(Color::Blue),
            SizeBox::new(TextBlock::new("x")).width(6).height(2),
        );
        let layout = component.layout(Constraints::new(0, 10, 0, None), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 2));
        let mut frame = Frame::new(&mut buffer);
        component.paint(&layout, &mut PaintCx::new(&mut frame));
        assert_eq!(
            frame
                .buffer()
                .get(Point::new(5, 1))
                .map(|cell| cell.style.bg),
            Some(Some(Color::Blue))
        );
    }

    #[test]
    fn hit_area_registers_its_childs_area_without_changing_it() {
        let component = Padding::new(
            Insets::new(0, 0, 0, 2),
            HitArea::new("status.activity", TextBlock::new("busy")),
        );
        let layout = component.layout(Constraints::new(0, 10, 0, None), &mut LayoutCx::new());
        assert_eq!(layout.size.width, 6);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 1));
        let mut frame = Frame::new(&mut buffer);
        component.paint(&layout, &mut PaintCx::new(&mut frame));
        let hit = frame.hits().hit_test(Point::new(3, 0)).unwrap();
        assert_eq!(hit.region.id.as_str(), "status.activity");
        assert_eq!(hit.region.area, Rect::new(2, 0, 4, 1));
        assert!(frame.hits().hit_test(Point::new(1, 0)).is_none());
    }

    /// Lay out `block` at `width`, paint it into a `width` x `height` buffer
    /// and return the registered hit regions as `(id, area)`.
    fn span_hit_regions(block: &TextBlock, width: u16, height: u16) -> Vec<(String, Rect)> {
        let layout = block.layout(
            Constraints::for_width(u64::from(width)),
            &mut LayoutCx::new(),
        );
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        let mut frame = Frame::new(&mut buffer);
        block.paint(&layout, &mut PaintCx::new(&mut frame));
        frame
            .hits()
            .regions()
            .iter()
            .map(|region| (region.id.as_str().to_owned(), region.area))
            .collect()
    }

    #[test]
    fn span_hit_registers_its_painted_cells_on_one_row() {
        let block =
            TextBlock::new("see the docs here")
                .span_hits([TextSpanHit::new(8..12, "docs").focusable(true).tab_order(3)]);
        let layout = block.layout(Constraints::for_width(20), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 1));
        let mut frame = Frame::new(&mut buffer);
        block.paint(&layout, &mut PaintCx::new(&mut frame));
        let regions = frame.hits().regions();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].id.as_str(), "docs");
        assert_eq!(regions[0].area, Rect::new(8, 0, 4, 1));
        assert_eq!(regions[0].role, crate::hit::HitRole::Action);
        assert!(regions[0].focusable);
        assert_eq!(regions[0].tab_order, 3);
        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("see the docs here   ")
        );
    }

    #[test]
    fn wrapped_span_hit_registers_one_region_per_row_with_one_id() {
        let untrimmed =
            TextBlock::new("read more about it")
                .span_hits([TextSpanHit::new(5..15, "link").role(crate::hit::HitRole::ListItem)]);
        // Untrimmed, the wrap point's space is painted at the end of row 0.
        assert_eq!(
            span_hit_regions(&untrimmed, 10, 2),
            vec![
                ("link".to_owned(), Rect::new(5, 0, 5, 1)),
                ("link".to_owned(), Rect::new(0, 1, 5, 1)),
            ]
        );
        let block = untrimmed.trim(true);
        let layout = block.layout(Constraints::for_width(10), &mut LayoutCx::new());
        // Trimmed, the space at byte 9 belongs to no row.
        assert_eq!(block.source_range_for_row(&layout, 0), Some(0..9));
        assert_eq!(block.source_range_for_row(&layout, 1), Some(10..18));
        assert_eq!(
            span_hit_regions(&block, 10, 2),
            vec![
                ("link".to_owned(), Rect::new(5, 0, 4, 1)),
                ("link".to_owned(), Rect::new(0, 1, 5, 1)),
            ]
        );
    }

    #[test]
    fn span_hits_follow_alignment_and_overlapping_unsorted_spans() {
        let block = TextBlock::new("ab cd")
            .alignment(crate::text_block::Alignment::Right)
            .span_hits([
                TextSpanHit::new(3..5, "inner"),
                TextSpanHit::new(0..5, "outer"),
                TextSpanHit::new(2..2, "empty"),
            ]);
        let layout = block.layout(
            Constraints::tight(crate::geometry::Size::new(8, 1)),
            &mut LayoutCx::new(),
        );
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
        let mut frame = Frame::new(&mut buffer);
        block.paint(&layout, &mut PaintCx::new(&mut frame));
        let regions = frame
            .hits()
            .regions()
            .iter()
            .map(|region| (region.id.as_str(), region.area))
            .collect::<Vec<_>>();
        assert_eq!(
            regions,
            vec![
                ("outer", Rect::new(3, 0, 5, 1)),
                ("inner", Rect::new(6, 0, 2, 1)),
            ]
        );
    }

    #[test]
    fn span_hits_register_only_rows_inside_the_viewport() {
        let hits = || {
            [
                TextSpanHit::new(2..6, "l0"),
                TextSpanHit::new(9..13, "l1"),
                TextSpanHit::new(16..20, "l2"),
            ]
        };
        let block = TextBlock::new("a link\nb link\nc link").span_hits(hits());
        let layout = block.layout(Constraints::for_width(6), &mut LayoutCx::new());
        assert_eq!(layout.size.height, 3);
        // A clip exposing only the middle row of the content.
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).with_child(
            0,
            -1,
            crate::paint::LocalRect::new(0, 1, 6, 1),
            |cx| block.paint(&layout, cx),
        );
        let regions = frame
            .hits()
            .regions()
            .iter()
            .map(|region| (region.id.as_str().to_owned(), region.area))
            .collect::<Vec<_>>();
        assert_eq!(regions, vec![("l1".to_owned(), Rect::new(2, 0, 4, 1))]);

        // A scrolled block painting its last row only.
        let scrolled = TextBlock::new("a link\nb link\nc link")
            .vertical_scroll(2)
            .span_hits(hits());
        assert_eq!(
            span_hit_regions(&scrolled, 6, 1),
            vec![("l2".to_owned(), Rect::new(2, 0, 4, 1))]
        );
    }

    #[test]
    fn span_hits_beyond_the_terminal_row_limit_use_logical_rows() {
        let source = format!("{}z link", "a\n".repeat(70_000));
        let start = source.len() - 4;
        let block = TextBlock::new(source).span_hits([TextSpanHit::new(start..start + 4, "deep")]);
        let layout = block.layout(Constraints::for_width(6), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).with_child(
            0,
            -70_000,
            crate::paint::LocalRect::new(0, 70_000, 6, 1),
            |cx| block.paint(&layout, cx),
        );
        let regions = frame.hits().regions();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].area, Rect::new(2, 0, 4, 1));
    }

    #[test]
    fn span_hits_after_wide_graphemes_use_painted_columns() {
        // "日本" is six bytes painted in four cells; a zero-width space
        // paints nothing and joins the preceding cell.
        let source = "日本\u{200b} link";
        let start = source.find("link").unwrap();
        let block = TextBlock::new(source).span_hits([
            TextSpanHit::new(start..start + 4, "link"),
            TextSpanHit::new(3..6, "wide"),
        ]);
        assert_eq!(
            span_hit_regions(&block, 12, 1),
            vec![
                ("wide".to_owned(), Rect::new(2, 0, 2, 1)),
                ("link".to_owned(), Rect::new(5, 0, 4, 1)),
            ]
        );
    }

    #[test]
    fn span_hits_on_unpainted_rows_register_nothing() {
        let block = TextBlock::new("x\n\u{200b}").span_hits([TextSpanHit::new(2..5, "invisible")]);
        assert_eq!(span_hit_regions(&block, 4, 2), Vec::new());
    }

    #[test]
    fn text_block_without_span_hits_is_unchanged() {
        let plain = TextBlock::new("read more about it");
        let empty = TextBlock::new("read more about it").span_hits([]);
        assert_eq!(plain.revision(), empty.revision());
        assert_eq!(plain, empty);
        let with_hits =
            TextBlock::new("read more about it").span_hits([TextSpanHit::new(5..9, "more")]);
        assert_eq!(plain.revision().layout, with_hits.revision().layout);
        assert_ne!(plain.revision().paint, with_hits.revision().paint);

        let paint = |block: &TextBlock| {
            let layout = block.layout(Constraints::for_width(10), &mut LayoutCx::new());
            let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 2));
            let mut frame = Frame::new(&mut buffer);
            block.paint(&layout, &mut PaintCx::new(&mut frame));
            let hits = frame.hits().regions().len();
            drop(frame);
            (buffer, hits)
        };
        let (plain_buffer, plain_hits) = paint(&plain);
        let (hit_buffer, _) = paint(&with_hits);
        assert_eq!(plain_hits, 0);
        assert_eq!(plain_buffer, hit_buffer);
    }

    #[test]
    fn surface_measures_padding_and_paints_complete_rectangle() {
        let component = Surface::new(TextBlock::new("hello"))
            .background(Style::new().bg(Color::Blue))
            .padding(Insets::new(1, 1, 1, 1));
        let mut layout_cx = LayoutCx::new();
        let layout = component.layout(Constraints::for_width(10), &mut layout_cx);
        assert_eq!(layout.size.height, 3);

        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 3));
        let mut frame = Frame::new(&mut buffer);
        component.paint(&layout, &mut PaintCx::new(&mut frame));

        assert_eq!(
            frame
                .buffer()
                .get(Point::new(9, 1))
                .map(|cell| cell.style.bg),
            Some(Some(Color::Blue))
        );
        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some(" hello    "));
    }

    #[test]
    fn row_large_flex_weights_distribute_all_available_width() {
        let component = Row::new()
            .flex_child(u16::MAX, TextBlock::new("a"))
            .flex_child(u16::MAX, TextBlock::new("b"))
            .flex_child(u16::MAX, TextBlock::new("c"));
        let layout = component.layout(
            Constraints::for_width(u64::from(u16::MAX)),
            &mut LayoutCx::new(),
        );
        assert_eq!(
            layout
                .children
                .iter()
                .map(|child| child.node.size.width)
                .collect::<Vec<_>>(),
            [21_845, 21_845, 21_845]
        );
        assert_eq!(layout.children[2].x, 43_690);
    }

    #[test]
    fn row_preserves_overflowing_child_positions() {
        let component = Row::new()
            .gap(1)
            .child(SizeBox::new(TextBlock::new("a")).width(40_000))
            .child(SizeBox::new(TextBlock::new("b")).width(40_000))
            .child(SizeBox::new(TextBlock::new("c")).width(40_000))
            .child(TextBlock::new("d"));
        let layout = component.layout(
            Constraints::for_width(u64::from(u16::MAX)),
            &mut LayoutCx::new(),
        );
        assert_eq!(
            layout
                .children
                .iter()
                .map(|child| child.x)
                .collect::<Vec<_>>(),
            [0, 40_001, 80_002, 120_003]
        );
    }

    #[test]
    fn row_assigns_remaining_width_to_flexible_child() {
        let component = Row::new()
            .gap(1)
            .child(TextBlock::new("tag"))
            .flex_child(1, TextBlock::new("flexible"));
        let mut cx = LayoutCx::new();
        let layout = component.layout(Constraints::for_width(12), &mut cx);

        assert_eq!(layout.children[0].node.size.width, 3);
        assert_eq!(layout.children[1].x, 4);
        assert_eq!(layout.children[1].node.size.width, 8);
        assert_eq!(layout.size.width, 12);
    }

    #[test]
    fn wrappers_constrain_align_style_clip_and_hide_children() {
        let component = Align::new(SizeBox::new(TextBlock::new("x")).width(1).height(1))
            .horizontal(HorizontalAlignment::End)
            .vertical(VerticalAlignment::End);
        let layout = component.layout(Constraints::new(5, 5, 3, Some(3)), &mut LayoutCx::new());
        assert_eq!(layout.size, crate::component::LogicalSize::new(5, 3));
        assert_eq!((layout.children[0].x, layout.children[0].y), (4, 2));

        let styled = Clip::new(StyleScope::new(
            TextBlock::new("x"),
            Style::new().bg(Color::Blue),
        ));
        let styled_layout = styled.layout(Constraints::for_width(3), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        let mut frame = Frame::new(&mut buffer);
        styled.paint(&styled_layout, &mut PaintCx::new(&mut frame));
        assert_eq!(
            frame.buffer().get(Point::new(0, 0)).unwrap().style.bg,
            Some(Color::Blue)
        );

        let hidden = Visibility::new(TextBlock::new("hidden"), false);
        let hidden_layout = hidden.layout(Constraints::new(0, 8, 0, None), &mut LayoutCx::new());
        assert_eq!(hidden_layout.size.height, 0);
        assert_eq!(
            hidden_layout.children,
            [] as [crate::component::ChildLayout; 0]
        );
    }

    #[test]
    fn stack_paints_children_in_insertion_order() {
        let component = Stack::new()
            .child(Surface::new(TextBlock::new(" ")).background(Style::new().bg(Color::Blue)))
            .child(TextBlock::new("top").style(Style::new().fg(Color::White).bg(Color::Red)));
        let layout = component.layout(Constraints::for_width(4), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        let mut frame = Frame::new(&mut buffer);
        component.paint(&layout, &mut PaintCx::new(&mut frame));

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("top "));
        assert_eq!(
            frame.buffer().get(Point::new(0, 0)).unwrap().style.bg,
            Some(Color::Red)
        );
    }

    #[test]
    fn border_visuals_are_paint_only_while_border_sides_change_layout() {
        let plain = Surface::new(TextBlock::new("x"));
        let single = Surface::new(TextBlock::new("x")).border(crate::chrome::Border::single());
        assert_ne!(plain.revision().layout, single.revision().layout);

        let blue = Surface::new(TextBlock::new("x"))
            .border(crate::chrome::Border::single().style(Style::new().fg(Color::Blue)));
        let red = Surface::new(TextBlock::new("x"))
            .border(crate::chrome::Border::single().style(Style::new().fg(Color::Red)));
        assert_eq!(blue.revision().layout, red.revision().layout);
        assert_ne!(blue.revision().paint, red.revision().paint);

        let top_only = Surface::new(TextBlock::new("x"))
            .border(crate::chrome::Border::single().sides(crate::chrome::BorderSides::TOP));
        assert_ne!(single.revision().layout, top_only.revision().layout);
    }

    #[test]
    fn text_and_surface_configuration_revisions_separate_layout_from_paint() {
        let text_a = TextBlock::new("a");
        let text_b = TextBlock::new("b");
        assert_ne!(text_a.revision().layout, text_b.revision().layout);

        let text_plain = TextBlock::new("same");
        let text_painted = TextBlock::new(crate::text::Text::from_lines(vec![
            crate::text::Line::from_spans(vec![crate::text::Span::styled(
                "same",
                Style::new().fg(Color::Blue),
            )]),
        ]))
        .style(Style::new().bg(Color::Blue))
        .alignment(crate::text_block::Alignment::Right);
        assert_eq!(text_plain.revision().layout, text_painted.revision().layout);
        assert_ne!(text_plain.revision().paint, text_painted.revision().paint);

        let plain = Surface::new(TextBlock::new("x"));
        let painted = Surface::new(TextBlock::new("x")).background(Style::new().bg(Color::Blue));
        assert_eq!(plain.revision().layout, painted.revision().layout);
        assert_ne!(plain.revision().paint, painted.revision().paint);

        let padded = Surface::new(TextBlock::new("x")).padding(Insets::all(1));
        assert_ne!(plain.revision().layout, padded.revision().layout);
    }

    #[test]
    fn moving_spans_between_lines_invalidates_cached_layout() {
        use crate::component::LayoutId;
        use crate::text::{Line, Text};
        let first = TextBlock::new(Text::from_lines(vec![
            Line::from_spans(vec![
                crate::text::Span::raw("ab"),
                crate::text::Span::raw("cd"),
            ]),
            Line::from_spans(vec![]),
        ]));
        let second = TextBlock::new(Text::from_lines(vec![Line::raw("ab"), Line::raw("cd")]));
        let constraints = Constraints::for_width(2);
        let mut cache = crate::component::LayoutCache::new();
        let mut cx = LayoutCx::new();
        let id = LayoutId::new("text");
        assert_eq!(
            cache
                .layout(id.clone(), &first, constraints, &mut cx)
                .size
                .height,
            3
        );
        assert_eq!(
            cache.layout(id, &second, constraints, &mut cx).size.height,
            2
        );
        assert_eq!(cache.stats().misses, 2);
        assert_ne!(first.revision().layout, second.revision().layout);
    }

    #[test]
    fn descendant_layout_revision_invalidates_cached_parent() {
        let constraints = Constraints::for_width(8);
        let mut cache = crate::component::LayoutCache::new();
        let mut cx = LayoutCx::new();
        for child_revision in [1, 1, 2] {
            let component = Surface::new(RevisedLeaf(child_revision));
            cache.layout(
                crate::component::LayoutId::new("parent"),
                &component,
                constraints,
                &mut cx,
            );
        }

        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 2);
    }

    struct RevisedLeaf(u64);

    impl Component for RevisedLeaf {
        fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
            cx.record_measurement();
            LayoutNode::leaf(
                crate::component::LayoutId::new("child"),
                constraints.constrain(crate::component::LogicalSize::new(1, 1)),
            )
        }

        fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}

        fn revision(&self) -> ComponentRevision {
            ComponentRevision::new(self.0, 0)
        }
    }

    #[test]
    fn row_and_column_apply_cross_axis_alignment() {
        let row = Row::new()
            .alignment(VerticalAlignment::End)
            .child(SizeBox::new(TextBlock::new("one")).height(1))
            .child(SizeBox::new(TextBlock::new("two")).height(2));
        let row_layout = row.layout(Constraints::new(0, 8, 3, Some(3)), &mut LayoutCx::new());
        assert_eq!(row_layout.children[0].y, 2);
        assert_eq!(row_layout.children[1].y, 1);

        let column = Column::new()
            .alignment(HorizontalAlignment::End)
            .child(TextBlock::new("x"));
        let column_layout = column.layout(Constraints::for_width(5), &mut LayoutCx::new());
        assert_eq!(column_layout.children[0].x, 4);
        assert_eq!(column_layout.children[0].node.size.width, 1);
    }

    #[test]
    fn wrapper_options_use_the_correct_revision_channel() {
        let child = || TextBlock::new("x");

        assert_ne!(
            SizeBox::new(child()).width(2).revision().layout,
            SizeBox::new(child()).width(3).revision().layout
        );
        assert_ne!(
            Align::new(child())
                .horizontal(HorizontalAlignment::Start)
                .revision()
                .layout,
            Align::new(child())
                .horizontal(HorizontalAlignment::End)
                .revision()
                .layout
        );
        assert_ne!(
            Visibility::new(child(), true).revision().layout,
            Visibility::new(child(), false).revision().layout
        );
        assert_ne!(
            Clip::new(child()).id("first").revision().layout,
            Clip::new(child()).id("second").revision().layout
        );
        assert_ne!(
            Stack::new().id("first").child(child()).revision().layout,
            Stack::new().id("second").child(child()).revision().layout
        );

        let plain = StyleScope::new(child(), Style::new()).revision();
        let styled = StyleScope::new(child(), Style::new().fg(Color::Red)).revision();
        assert_eq!(plain.layout, styled.layout);
        assert_ne!(plain.paint, styled.paint);
    }

    #[test]
    fn row_and_column_geometry_options_change_layout_revisions() {
        let row_revision = Row::new()
            .gap(1)
            .alignment(VerticalAlignment::Center)
            .flex_child(2, TextBlock::new("x"))
            .revision();
        assert_ne!(
            row_revision,
            Row::new().child(TextBlock::new("x")).revision()
        );
        assert_ne!(
            Row::new().id("first").child(TextBlock::new("x")).revision(),
            Row::new()
                .id("second")
                .child(TextBlock::new("x"))
                .revision()
        );

        let column_revision = Column::new()
            .gap(2)
            .alignment(HorizontalAlignment::Center)
            .child(TextBlock::new("x"))
            .revision();
        assert_ne!(
            column_revision,
            Column::new().child(TextBlock::new("x")).revision()
        );
        assert_ne!(
            Column::new()
                .id("first")
                .child(TextBlock::new("x"))
                .revision(),
            Column::new()
                .id("second")
                .child(TextBlock::new("x"))
                .revision()
        );
    }

    #[test]
    fn column_places_variable_height_children_with_gap() {
        let component = Column::new()
            .gap(1)
            .child(TextBlock::new("one"))
            .child(TextBlock::new("two words wrapping"));
        let mut cx = LayoutCx::new();
        let layout = component.layout(Constraints::for_width(8), &mut cx);

        assert_eq!(layout.children[0].y, 0);
        assert_eq!(layout.children[1].y, 2);
        assert_eq!(layout.size.height, 5);
    }
}

#[cfg(test)]
mod send_element_tests {
    use super::{
        Align, Clip, Column, Fill, Flex, HitArea, HorizontalAlignment, Keyed, Overlay, Padding,
        Row, SizeBox, Stack, StyleScope, Surface, TextBlock, VerticalAlignment, Visibility,
    };
    use crate::buffer::Buffer;
    use crate::chrome::Border;
    use crate::component::{
        Component, Constraints, Element, LayoutCx, LayoutNode, SendElement, SyncElement,
    };
    use crate::frame::Frame;
    use crate::geometry::{Insets, Point, Rect};
    use crate::hit::HitMap;
    use crate::paint::PaintCx;
    use crate::style::{Color, Style};

    type SendObject = dyn Component + Send;
    type SyncObject = dyn Component + Send + Sync;

    const fn assert_send<T: Send + ?Sized>() {}
    const fn assert_send_sync<T: Send + Sync + ?Sized>() {}

    #[test]
    fn send_element_trees_are_send_by_construction() {
        assert_send::<SendElement<'static>>();
        assert_send::<Surface<'static, SendObject>>();
        assert_send::<Keyed<'static, SendObject>>();
        assert_send::<HitArea<'static, SendObject>>();
        assert_send::<Padding<'static, SendObject>>();
        assert_send::<Fill<'static, SendObject>>();
        assert_send::<SizeBox<'static, SendObject>>();
        assert_send::<Align<'static, SendObject>>();
        assert_send::<Clip<'static, SendObject>>();
        assert_send::<StyleScope<'static, SendObject>>();
        assert_send::<Visibility<'static, SendObject>>();
        assert_send::<Stack<'static, SendObject>>();
        assert_send::<Overlay<'static, SendObject>>();
        assert_send::<Flex<'static, SendObject>>();
        assert_send::<Row<'static, SendObject>>();
        assert_send::<Column<'static, SendObject>>();
    }

    #[test]
    fn sync_element_trees_are_send_and_sync_by_construction() {
        assert_send_sync::<SyncElement<'static>>();
        assert_send_sync::<Surface<'static, SyncObject>>();
        assert_send_sync::<Keyed<'static, SyncObject>>();
        assert_send_sync::<HitArea<'static, SyncObject>>();
        assert_send_sync::<Padding<'static, SyncObject>>();
        assert_send_sync::<Fill<'static, SyncObject>>();
        assert_send_sync::<SizeBox<'static, SyncObject>>();
        assert_send_sync::<Align<'static, SyncObject>>();
        assert_send_sync::<Clip<'static, SyncObject>>();
        assert_send_sync::<StyleScope<'static, SyncObject>>();
        assert_send_sync::<Visibility<'static, SyncObject>>();
        assert_send_sync::<Stack<'static, SyncObject>>();
        assert_send_sync::<Overlay<'static, SyncObject>>();
        assert_send_sync::<Flex<'static, SyncObject>>();
        assert_send_sync::<Row<'static, SyncObject>>();
        assert_send_sync::<Column<'static, SyncObject>>();
    }

    fn card_style() -> Style {
        Style::new().bg(Color::Blue)
    }

    /// The reference tree, built through the default `Element` constructors.
    fn default_tree() -> Column<'static> {
        Column::new()
            .id("root")
            .gap(1)
            .child(
                Surface::new(TextBlock::new("framed text that wraps across rows"))
                    .id("card")
                    .background(card_style())
                    .border(Border::single())
                    .padding(Insets::all(1)),
            )
            .child(
                Row::new()
                    .id("row")
                    .gap(1)
                    .alignment(VerticalAlignment::Center)
                    .child(Keyed::new("key", TextBlock::new("k")))
                    .flex_child(2, Fill::new(card_style(), TextBlock::new("fill")))
                    .flex(Flex::new(
                        1,
                        Padding::new(Insets::all(1), TextBlock::new("pad")),
                    )),
            )
            .child(
                Stack::new()
                    .child(SizeBox::new(TextBlock::new("sized")).width(8).height(2))
                    .child(
                        Align::new(TextBlock::new("end"))
                            .horizontal(HorizontalAlignment::End)
                            .vertical(VerticalAlignment::End),
                    ),
            )
            .child(Overlay::new(
                Clip::new(TextBlock::new("background row")),
                StyleScope::new(
                    HitArea::new("fg", TextBlock::new("fg")),
                    Style::new().fg(Color::Red),
                ),
            ))
            .child(Visibility::new(TextBlock::new("hidden"), false))
            .flex(Flex::new(1, TextBlock::new("tail")))
    }

    /// The reference tree built entirely from `$element` parts over `$object`.
    macro_rules! erased_tree {
        ($element:ident, $object:ty) => {
            Column::<$object>::empty()
                .id("root")
                .gap(1)
                .child(
                    Surface::from_element($element::erase(TextBlock::new(
                        "framed text that wraps across rows",
                    )))
                    .id("card")
                    .background(card_style())
                    .border(Border::single())
                    .padding(Insets::all(1)),
                )
                .child(
                    Row::<$object>::empty()
                        .id("row")
                        .gap(1)
                        .alignment(VerticalAlignment::Center)
                        .child_element($element::erase(Keyed::from_element(
                            "key",
                            $element::erase(TextBlock::new("k")),
                        )))
                        .flex_child(
                            2,
                            Fill::from_element(
                                card_style(),
                                $element::erase(TextBlock::new("fill")),
                            ),
                        )
                        .flex(Flex::from_element(
                            1,
                            $element::erase(Padding::from_element(
                                Insets::all(1),
                                $element::erase(TextBlock::new("pad")),
                            )),
                        )),
                )
                .child(
                    Stack::<$object>::empty()
                        .child(
                            SizeBox::from_element($element::erase(TextBlock::new("sized")))
                                .width(8)
                                .height(2),
                        )
                        .child(
                            Align::from_element($element::erase(TextBlock::new("end")))
                                .horizontal(HorizontalAlignment::End)
                                .vertical(VerticalAlignment::End),
                        ),
                )
                .child(Overlay::from_element(
                    $element::erase(Clip::from_element($element::erase(TextBlock::new(
                        "background row",
                    )))),
                    $element::erase(StyleScope::from_element(
                        $element::erase(HitArea::from_element(
                            "fg",
                            $element::erase(TextBlock::new("fg")),
                        )),
                        Style::new().fg(Color::Red),
                    )),
                ))
                .child(Visibility::from_element(
                    $element::erase(TextBlock::new("hidden")),
                    false,
                ))
                .flex(Flex::from_element(
                    1,
                    $element::erase(TextBlock::new("tail")),
                ))
        };
    }

    /// The same tree built entirely from `Send` elements.
    fn send_tree() -> Column<'static, SendObject> {
        erased_tree!(SendElement, SendObject)
    }

    /// The same tree built entirely from `Send + Sync` elements.
    fn sync_tree() -> Column<'static, SyncObject> {
        erased_tree!(SyncElement, SyncObject)
    }

    fn render(component: &dyn Component, width: u16) -> (LayoutNode, Buffer, HitMap) {
        let layout = component.layout(
            Constraints::for_width(u64::from(width)),
            &mut LayoutCx::new(),
        );
        let height = u16::try_from(layout.size.height).unwrap();
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        let mut frame = Frame::new(&mut buffer);
        component.paint(&layout, &mut PaintCx::new(&mut frame));
        let hits = frame.hits().clone();
        drop(frame);
        (layout, buffer, hits)
    }

    #[test]
    fn send_element_trees_lay_out_and_paint_identically() {
        let reference = default_tree();
        let send = send_tree();
        assert_eq!(send.revision(), reference.revision());
        for width in [0, 1, 3, 12, 40] {
            let (reference_layout, reference_buffer, reference_hits) = render(&reference, width);
            let (send_layout, send_buffer, send_hits) = render(&send, width);
            assert_eq!(send_layout, reference_layout, "layout at width {width}");
            assert_eq!(send_buffer, reference_buffer, "paint at width {width}");
            assert_eq!(send_hits, reference_hits, "hits at width {width}");
        }
        let (_, _, hits) = render(&send, 40);
        assert!(
            hits.regions()
                .iter()
                .any(|region| region.id.as_str() == "fg")
        );
    }

    #[test]
    fn send_element_tree_moves_to_another_thread() {
        let tree = send_tree();
        let (layout, buffer, _) = std::thread::spawn(move || render(&tree, 20))
            .join()
            .unwrap();
        let (reference_layout, reference_buffer, _) = render(&default_tree(), 20);
        assert_eq!(layout, reference_layout);
        assert_eq!(buffer, reference_buffer);
        assert_eq!(
            buffer.get(Point::new(0, 0)).unwrap().style.bg,
            Some(Color::Blue)
        );
    }

    #[test]
    fn sync_element_trees_lay_out_and_paint_identically() {
        let reference = default_tree();
        let sync = sync_tree();
        assert_eq!(sync.revision(), reference.revision());
        for width in [0, 1, 3, 12, 40] {
            let (reference_layout, reference_buffer, reference_hits) = render(&reference, width);
            let (sync_layout, sync_buffer, sync_hits) = render(&sync, width);
            assert_eq!(sync_layout, reference_layout, "layout at width {width}");
            assert_eq!(sync_buffer, reference_buffer, "paint at width {width}");
            assert_eq!(sync_hits, reference_hits, "hits at width {width}");
        }
    }

    #[test]
    fn sync_element_tree_is_shared_across_threads() {
        let tree = std::sync::Arc::new(sync_tree());
        let shared = std::sync::Arc::clone(&tree);
        let (layout, buffer, hits) = std::thread::spawn(move || render(&*shared, 20))
            .join()
            .unwrap();
        let (reference_layout, reference_buffer, reference_hits) = render(&*tree, 20);
        assert_eq!(layout, reference_layout);
        assert_eq!(buffer, reference_buffer);
        assert_eq!(hits, reference_hits);
    }

    #[test]
    fn sync_element_converts_into_send_and_default_elements() {
        let revision = SyncElement::erase(TextBlock::new("converted")).revision();
        let send: SendElement<'static> = SyncElement::erase(TextBlock::new("converted")).into();
        let element: Element<'static> = SyncElement::erase(TextBlock::new("more")).into();
        assert_eq!(send.revision(), revision);
        let column = Column::<SendObject>::empty()
            .child_element(send)
            .child_element(SendElement::from(SyncElement::erase(TextBlock::new("x"))));
        let (layout, buffer, _) = render(&column, 12);
        assert_eq!(layout.size.height, 2);
        assert_eq!(buffer.get(Point::new(0, 0)).unwrap().symbol, "c");
        let column = Column::new().child_element(element);
        let (_, buffer, _) = render(&column, 12);
        assert_eq!(buffer.get(Point::new(0, 0)).unwrap().symbol, "m");
    }

    #[test]
    fn unannotated_default_containers_use_the_default_object_type() {
        // `Default` infers the default object type without annotations,
        // matching `new()` exactly.
        let defaulted = Column::default()
            .child(
                Row::default()
                    .child(TextBlock::new("ab"))
                    .child(TextBlock::new("cd")),
            )
            .child(Stack::default().child(TextBlock::new("stack")));
        let constructed = Column::new()
            .child(
                Row::new()
                    .child(TextBlock::new("ab"))
                    .child(TextBlock::new("cd")),
            )
            .child(Stack::new().child(TextBlock::new("stack")));
        assert_eq!(defaulted.revision(), constructed.revision());
        for width in [0, 1, 4, 12] {
            assert_eq!(render(&defaulted, width), render(&constructed, width));
        }
        let (_, buffer, _) = render(&defaulted, 12);
        assert_eq!(buffer.get(Point::new(2, 0)).unwrap().symbol, "c");
        assert_eq!(buffer.get(Point::new(0, 1)).unwrap().symbol, "s");
    }

    #[test]
    fn empty_containers_match_default_for_any_object_type() {
        let send = Column::<SendObject>::empty()
            .child(Row::<SendObject>::empty().child(TextBlock::new("ab")))
            .child(Stack::<SendObject>::empty().child(TextBlock::new("stack")));
        let reference = Column::default()
            .child(Row::default().child(TextBlock::new("ab")))
            .child(Stack::default().child(TextBlock::new("stack")));
        assert_eq!(send.revision(), reference.revision());
        for width in [0, 1, 4, 12] {
            assert_eq!(render(&send, width), render(&reference, width));
        }
    }

    #[test]
    fn send_element_converts_into_default_element() {
        let send = SendElement::erase(TextBlock::new("converted"));
        let revision = send.revision();
        let element: Element<'static> = send.into();
        assert_eq!(element.revision(), revision);
        let column = Column::new()
            .child_element(element)
            .child_element(Element::from(SendElement::erase(TextBlock::new("more"))));
        let (layout, buffer, _) = render(&column, 12);
        assert_eq!(layout.size.height, 2);
        assert_eq!(buffer.get(Point::new(0, 1)).unwrap().symbol, "m");
    }
}
