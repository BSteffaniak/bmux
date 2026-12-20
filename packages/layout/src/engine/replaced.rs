//! Replaced element sizing (CSS 2.1 §10.3.2, §10.4, §10.6.2; CSS Sizing 4 `aspect-ratio`).

use std::sync::Arc;

use super::{Constraint, Engine, Input, Mode, Output};
use crate::boxtree::{BoxId, BoxKind};
use crate::fragment::{Fragment, FragmentKind};
use crate::geom::{AvailableSpace, Size, clamp_opt};
use crate::style::StyleExt;

const DEFAULT_WIDTH: f32 = 300.0;
const DEFAULT_HEIGHT: f32 = 150.0;

/// The used border-box size of a replaced element.
pub fn replaced_size(e: &mut Engine<'_>, id: BoxId, input: &Input) -> Size {
    let tree = e.tree;
    let b = tree.get(id);
    let style = &b.style;
    let BoxKind::Replaced(content) = &b.kind else {
        return Size::ZERO;
    };
    let pb = style.padding_border(input.parent.width).sums();
    let ratio = match (style.ratio(), style.aspect_ratio_auto(), content.ratio()) {
        (_, true, Some(natural)) => Some(natural),
        (Some(ratio), _, _) => Some(ratio),
        (None, _, natural) => natural,
    };
    let to_content = |v: f32, p: f32| (v - p).max(0.0);
    let own = e.own_sizes(id, input);
    // own_sizes returns border-box values; convert to content sizes.
    let preferred = own
        .preferred
        .zip_map(pb, |v, p| v.map(|v| to_content(v, p)));
    let min = own.min.zip_map(pb, |v, p| v.map(|v| to_content(v, p)));
    let max = own.max.zip_map(pb, |v, p| v.map(|v| to_content(v, p)));
    let natural_w = content.natural_width;
    let natural_h = content.natural_height;
    let (w, h) = match (preferred.width, preferred.height) {
        (Some(w), Some(h)) => (w, h),
        // CSS 2.1 §10.4: the specified size is clamped first, and the auto size follows the
        // ratio from the used (clamped) size, then its own min / max.
        (Some(w), None) => {
            let w = clamp_opt(w, min.width, max.width);
            let h = ratio.map_or_else(|| natural_h.unwrap_or(DEFAULT_HEIGHT), |r| w / r);
            (w, clamp_opt(h, min.height, max.height))
        }
        (None, Some(h)) => {
            let h = clamp_opt(h, min.height, max.height);
            let w = ratio.map_or_else(|| natural_w.unwrap_or(DEFAULT_WIDTH), |r| h * r);
            (clamp_opt(w, min.width, max.width), h)
        }
        (None, None) => {
            let (w, h) = match (natural_w, natural_h, ratio) {
                (Some(w), Some(h), _) => (w, h),
                (Some(w), None, Some(r)) => (w, w / r),
                (None, Some(h), Some(r)) => (h * r, h),
                (Some(w), None, None) => (w, DEFAULT_HEIGHT),
                (None, Some(h), None) => (DEFAULT_WIDTH, h),
                (None, None, Some(r)) => {
                    let w = input
                        .available
                        .width
                        .definite()
                        .map_or(DEFAULT_WIDTH, |a| (a - pb.width).max(0.0));
                    (w, w / r)
                }
                (None, None, None) => (DEFAULT_WIDTH, DEFAULT_HEIGHT),
            };
            match ratio {
                Some(_) => constrain_with_ratio(w, h, min, max),
                None => (
                    clamp_opt(w, min.width, max.width),
                    clamp_opt(h, min.height, max.height),
                ),
            }
        }
    };
    let w = clamp_opt(w, min.width, max.width);
    let h = clamp_opt(h, min.height, max.height);
    Size::new(w + pb.width, h + pb.height)
}

/// The CSS 2.1 §10.4 table for replaced elements with an intrinsic ratio.
fn constrain_with_ratio(
    w: f32,
    h: f32,
    min: Size<Option<f32>>,
    max: Size<Option<f32>>,
) -> (f32, f32) {
    let min_w = min.width.unwrap_or(0.0);
    let min_h = min.height.unwrap_or(0.0);
    let max_w = max.width.unwrap_or(f32::INFINITY).max(min_w);
    let max_h = max.height.unwrap_or(f32::INFINITY).max(min_h);
    if w <= 0.0 || h <= 0.0 {
        return (
            clamp_opt(w, Some(min_w), Some(max_w)),
            clamp_opt(h, Some(min_h), Some(max_h)),
        );
    }
    if w > max_w && h > max_h {
        if max_w / w <= max_h / h {
            (max_w, (max_w * h / w).max(min_h))
        } else {
            ((max_h * w / h).max(min_w), max_h)
        }
    } else if w < min_w && h < min_h {
        if min_w / w <= min_h / h {
            ((min_h * w / h).min(max_w), min_h)
        } else {
            (min_w, (min_w * h / w).min(max_h))
        }
    } else if w < min_w && h > max_h {
        (min_w, max_h)
    } else if w > max_w && h < min_h {
        (max_w, min_h)
    } else if w > max_w {
        (max_w, (max_w * h / w).max(min_h))
    } else if w < min_w {
        (min_w, (min_w * h / w).min(max_h))
    } else if h > max_h {
        ((max_h * w / h).max(min_w), max_h)
    } else if h < min_h {
        ((min_h * w / h).min(max_w), min_h)
    } else {
        (w, h)
    }
}

/// Lays out a replaced element.
pub fn layout_replaced(e: &mut Engine<'_>, id: BoxId, input: Input) -> Output {
    let size = replaced_size(e, id, &input);
    let size = Size::new(
        input.known.width.unwrap_or(size.width),
        input.known.height.unwrap_or(size.height),
    );
    if input.mode == Mode::Size {
        return Output::sized(size);
    }
    let tree = e.tree;
    let b = tree.get(id);
    let mut fragment = Fragment::new(FragmentKind::Box, size);
    fragment.box_id = Some(id);
    fragment.node = b.node;
    fragment.padding = b.style.padding(input.parent.width);
    fragment.border = b.style.border();
    fragment.margin = b.style.margin_or_zero(input.parent.width);
    Output {
        size,
        first_baseline: None,
        last_baseline: None,
        fragment: Some(Arc::new(fragment)),
        hoisted: Vec::new(),
    }
}

/// The intrinsic inline size of a replaced element's border box.
pub fn intrinsic_replaced(e: &mut Engine<'_>, id: BoxId, _constraint: Constraint) -> f32 {
    let input = Input::size(
        Size::NONE,
        Size::NONE,
        Size::new(AvailableSpace::MaxContent, AvailableSpace::MaxContent),
    );
    replaced_size(e, id, &input).width
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_table_scales_down_to_max() {
        let (w, h) = constrain_with_ratio(200.0, 100.0, Size::NONE, Size::new(Some(100.0), None));
        assert!((w - 100.0).abs() < 0.01 && (h - 50.0).abs() < 0.01);
    }

    #[test]
    fn ratio_table_scales_up_to_min() {
        let (w, h) = constrain_with_ratio(10.0, 20.0, Size::new(None, Some(40.0)), Size::NONE);
        assert!((w - 20.0).abs() < 0.01 && (h - 40.0).abs() < 0.01);
    }
}
