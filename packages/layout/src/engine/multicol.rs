//! Multi-column layout (CSS Multi-column Layout 1): column count and width resolution (§3),
//! balanced and sequential column filling (§7), `column-span: all` spanners (§6) and column
//! rule geometry (§4).
//!
//! Content is laid out once in a column-wide formatting context, then fragmented over the
//! columns (`crate::fragmentation`): columns break between line boxes and block-level boxes
//! at any depth, slicing the boxes that straddle a break; monolithic content taller than a
//! column overflows it.

use bmux_css::properties::keywords::{ColumnFill, ColumnSpan};
use bmux_css::properties::values::Gap;

use super::block::{Bfc, FlowCb, FlowOut, layout_flow_child};
use super::{Engine, inline};
use crate::boxtree::BoxId;
use crate::fragmentation;
use crate::geom::{Point, Rect};
use crate::style::{StyleExt, resolve_lp};

/// The content of a multi-column container, positioned in its content box.
pub struct MulticolOut {
    pub inner: FlowOut,
    /// The content height.
    pub end: f32,
    /// Column rule rectangles in content-box coordinates.
    pub rules: Vec<Rect>,
}

/// The used column count and width (§3.4) for an available width `u` and gap `gap`.
#[must_use]
pub fn column_geometry(count: Option<u32>, width: Option<f32>, u: f32, gap: f32) -> (usize, f32) {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    // Column counts are small.
    let fit = |w: f32| ((u + gap) / (w + gap)).floor().max(1.0) as usize;
    let n = match (count, width) {
        (Some(n), None) => n.max(1) as usize,
        (None, Some(w)) => fit(w.max(0.0)),
        (Some(n), Some(w)) => (n.max(1) as usize).min(fit(w.max(0.0))),
        (None, None) => 1,
    };
    #[allow(clippy::cast_precision_loss)]
    // Column counts are small.
    let w = ((u + gap) / n as f32 - gap).max(0.0);
    (n, w)
}

/// A run of column content, or a spanner (a direct block-level child with
/// `column-span: all`).
enum Segment {
    Columns(Vec<BoxId>),
    Spanner(BoxId),
}

/// Lays out the content of the multi-column container `id` in its content box `cb`.
/// `fill_height` is the content height when it is definite, `max_height` its `max-height`
/// (content box) when it has one.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
// Segments, packing and rules share the column geometry.
pub fn layout_multicol(
    e: &mut Engine<'_>,
    id: BoxId,
    cb: FlowCb,
    fill_height: Option<f32>,
    max_height: Option<f32>,
) -> MulticolOut {
    let tree = e.tree;
    let b = tree.get(id);
    let style = &b.style;
    let gap = match &style.reset.column_gap {
        Gap::Normal => style.inherited.font_size,
        Gap::LengthPercentage(lp) => resolve_lp(lp, Some(cb.width)).unwrap_or(0.0),
    };
    let (n, w) = column_geometry(
        style.reset.column_count,
        style.reset.column_width,
        cb.width,
        gap,
    );
    let rtl = style.is_rtl();
    let rule_width = if style.reset.column_rule_style.is_none_or_hidden() {
        0.0
    } else {
        style.reset.column_rule_width
    };
    let column_cb = FlowCb {
        x: 0.0,
        width: w,
        // Percentages of the block size resolve against the columns' (the container's height).
        height: fill_height,
        mode: cb.mode,
    };
    let mut segments: Vec<Segment> = Vec::new();
    if b.inline_content {
        segments.push(Segment::Columns(Vec::new()));
    } else {
        let mut current = Vec::new();
        for &child in &b.children {
            let cs = &tree.get(child).style;
            if cs.reset.column_span == ColumnSpan::All
                && !cs.is_floated()
                && !cs.is_absolutely_positioned()
            {
                if !current.is_empty() {
                    segments.push(Segment::Columns(std::mem::take(&mut current)));
                }
                segments.push(Segment::Spanner(child));
            } else {
                current.push(child);
            }
        }
        if !current.is_empty() || segments.is_empty() {
            segments.push(Segment::Columns(current));
        }
    }
    let single_segment = segments.len() == 1;
    let mut out = FlowOut::default();
    let mut rules = Vec::new();
    let mut top = 0.0;
    for segment in segments {
        match segment {
            Segment::Spanner(child) => {
                let mut bfc = Bfc::default();
                let span_cb = FlowCb {
                    x: 0.0,
                    width: cb.width,
                    height: None,
                    mode: cb.mode,
                };
                let mut part = FlowOut::default();
                layout_flow_child(e, child, &mut bfc, span_cb, &mut part);
                let end = bfc.commit().max(bfc.floats.bottom().unwrap_or(0.0));
                merge(&mut out, part, Point::new(0.0, top));
                top += end;
            }
            Segment::Columns(children) => {
                let mut bfc = Bfc::default();
                let mut part = FlowOut::default();
                // Column content is fragmented: multi-column containers inside it keep their
                // own column content for this one's fragmentation.
                let outer = std::mem::replace(&mut e.fragmenting, true);
                if b.inline_content {
                    inline::layout_inline_content(e, id, &mut bfc, column_cb, &mut part);
                } else {
                    for child in children {
                        layout_flow_child(e, child, &mut bfc, column_cb, &mut part);
                    }
                }
                e.fragmenting = outer;
                let total = bfc.commit().max(bfc.floats.bottom().unwrap_or(0.0));
                let items = std::mem::take(&mut part.children);
                let fragmenting = crate::probe::stage(crate::probe::Stage::Fragmentation);
                let info = super::Kept {
                    tree,
                    cache: &*e.cache,
                };
                let end = total.max(fragmentation::content_end(&items));
                let points = fragmentation::break_points(
                    &items,
                    &info,
                    fragmentation::Fragmentainer::Column,
                );
                let index = fragmentation::FlowIndex::new(&items, &info, &points);
                let content = fragmentation::Content {
                    items: &items,
                    info: &info,
                    points: &points,
                    end,
                    index: &index,
                };
                // Columns are no taller than the container's height, or its `max-height`
                // (the rest overflows into more columns).
                let cap = max_height.unwrap_or(f32::INFINITY);
                let limit = match (style.reset.column_fill, fill_height) {
                    (ColumnFill::Auto, Some(h)) if single_segment => h,
                    (ColumnFill::Auto, None) if single_segment && max_height.is_some() => cap,
                    _ if n <= 1 => cap,
                    _ => {
                        fragmentation::balanced(&content, &fragmentation::Resume::default(), n, cap)
                    }
                };
                let slices = fragmentation::plan(&content, limit);
                let height = if items.is_empty() {
                    total
                } else {
                    slices
                        .iter()
                        .map(fragmentation::Slice::height)
                        .fold(0.0, f32::max)
                };
                let stride = w + gap;
                #[allow(clippy::cast_precision_loss)]
                // Column counts are small.
                let column_x = |c: usize| {
                    if rtl {
                        (c as f32).mul_add(-stride, cb.width - w)
                    } else {
                        c as f32 * stride
                    }
                };
                for (column, slice) in slices.iter().enumerate() {
                    let offset = Point::new(column_x(column), top);
                    out.children.extend(
                        fragmentation::cut(&items, &info, slice)
                            .into_iter()
                            .map(|(origin, fragment)| (origin + offset, fragment)),
                    );
                }
                drop(fragmenting);
                // Inside an outer fragmentation, keep the column content for it (CSS
                // Multi-column 1 §8): it fills rows of columns per outer fragmentainer.
                if outer && single_segment && cb.mode == super::Mode::Layout {
                    e.cache[id.index()].columns =
                        Some(std::sync::Arc::new(fragmentation::ColumnFlow {
                            items,
                            points,
                            end,
                            index,
                            count: n,
                            width: w,
                            gap,
                            content_width: cb.width,
                            rtl,
                            rule: rule_width,
                            balance: style.reset.column_fill != ColumnFill::Auto,
                        }));
                }
                // Baselines and static positions stay in the first column.
                if out.first_baseline.is_none() {
                    out.first_baseline = part.first_baseline.map(|v| v + top);
                }
                if let Some(last) = part.last_baseline {
                    out.last_baseline = Some(last + top);
                }
                out.hoisted.extend(
                    part.hoisted
                        .into_iter()
                        .map(|h| h.translated(Point::new(0.0, top))),
                );
                let used = slices.len().max(1);
                if rule_width > 0.0 && used > 1 {
                    for c in 0..used - 1 {
                        let left_edge = if rtl {
                            column_x(c + 1) + w
                        } else {
                            column_x(c) + w
                        };
                        rules.push(Rect::new(
                            left_edge + (gap - rule_width) / 2.0,
                            top,
                            rule_width,
                            height,
                        ));
                    }
                }
                top += height;
            }
        }
    }
    MulticolOut {
        inner: out,
        end: top,
        rules,
    }
}

fn merge(out: &mut FlowOut, part: FlowOut, offset: Point) {
    out.children
        .extend(part.children.into_iter().map(|(p, f)| (p + offset, f)));
    out.hoisted
        .extend(part.hoisted.into_iter().map(|h| h.translated(offset)));
    if out.first_baseline.is_none() {
        out.first_baseline = part.first_baseline.map(|v| v + offset.y);
    }
    if let Some(last) = part.last_baseline {
        out.last_baseline = Some(last + offset.y);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_geometry_follows_the_pseudo_algorithm() {
        assert_eq!(column_geometry(Some(3), None, 320.0, 10.0), (3, 100.0));
        assert_eq!(column_geometry(None, Some(150.0), 320.0, 10.0), (2, 155.0));
        assert_eq!(
            column_geometry(Some(5), Some(150.0), 320.0, 10.0),
            (2, 155.0)
        );
        assert_eq!(column_geometry(None, Some(100.0), 320.0, 10.0), (3, 100.0));
    }
}
