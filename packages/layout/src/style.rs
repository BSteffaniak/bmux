//! Box-model helpers over [`ComputedValues`].
//!
//! Sizes returned here are border-box sizes unless noted: `box-sizing: content-box` values
//! are converted by adding padding and border, so algorithms work in one box.

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::{BoxSizing, Direction, Float, Overflow, Position};
use bmux_css::properties::values::{
    ComputedLengthPercentageOrAuto, ComputedSize, Contain, Display, DisplayInside, DisplayOutside,
    Size as CssSize,
};
use bmux_css::values::length::ComputedLengthPercentage;

use crate::geom::{Axis, Point, Sides, Size};

/// Resolves a computed length-percentage against an optional basis.
#[must_use]
pub fn resolve_lp(value: &ComputedLengthPercentage, basis: Option<f32>) -> Option<f32> {
    match (value.as_length(), basis) {
        (Some(px), _) => Some(px),
        (None, Some(basis)) => Some(value.resolve(basis)),
        (None, None) => None,
    }
}

/// Resolves a computed length-percentage, treating unresolvable percentages as zero.
#[must_use]
pub fn resolve_lp_or_zero(value: &ComputedLengthPercentage, basis: Option<f32>) -> f32 {
    resolve_lp(value, basis).unwrap_or_else(|| value.resolve(0.0))
}

/// Resolves `<length-percentage> | auto`; `None` for `auto` or an unresolvable percentage.
#[must_use]
pub fn resolve_lpa(value: &ComputedLengthPercentageOrAuto, basis: Option<f32>) -> Option<f32> {
    match value {
        ComputedLengthPercentageOrAuto::Auto => None,
        ComputedLengthPercentageOrAuto::LengthPercentage(lp) => resolve_lp(lp, basis),
    }
}

/// Style accessors used by every layout algorithm.
pub trait StyleExt {
    /// The style.
    fn css(&self) -> &ComputedValues;

    /// Padding, with percentages against the containing block's inline size.
    fn padding(&self, cb_width: Option<f32>) -> Sides {
        let r = &self.css().reset;
        Sides::new(
            resolve_lp_or_zero(&r.padding_top, cb_width),
            resolve_lp_or_zero(&r.padding_right, cb_width),
            resolve_lp_or_zero(&r.padding_bottom, cb_width),
            resolve_lp_or_zero(&r.padding_left, cb_width),
        )
    }

    /// Border widths.
    fn border(&self) -> Sides {
        let r = &self.css().reset;
        let width = |style: bmux_css::properties::keywords::BorderStyle, width: f32| {
            if style.is_none_or_hidden() {
                0.0
            } else {
                width
            }
        };
        Sides::new(
            width(r.border_top_style, r.border_top_width),
            width(r.border_right_style, r.border_right_width),
            width(r.border_bottom_style, r.border_bottom_width),
            width(r.border_left_style, r.border_left_width),
        )
    }

    /// Padding plus border.
    fn padding_border(&self, cb_width: Option<f32>) -> Sides {
        self.padding(cb_width) + self.border()
    }

    /// Margins; `None` for `auto`. Percentages resolve against the containing block's inline
    /// size (zero when it is indefinite).
    fn margin(&self, cb_width: Option<f32>) -> Sides<Option<f32>> {
        let r = &self.css().reset;
        let resolve = |value: &ComputedLengthPercentageOrAuto| match value {
            ComputedLengthPercentageOrAuto::Auto => None,
            ComputedLengthPercentageOrAuto::LengthPercentage(lp) => {
                Some(resolve_lp_or_zero(lp, cb_width))
            }
        };
        Sides::new(
            resolve(&r.margin_top),
            resolve(&r.margin_right),
            resolve(&r.margin_bottom),
            resolve(&r.margin_left),
        )
    }

    /// Margins with `auto` as zero.
    fn margin_or_zero(&self, cb_width: Option<f32>) -> Sides {
        self.margin(cb_width).map(|m| m.unwrap_or(0.0))
    }

    /// Insets (`top` / `right` / `bottom` / `left`); `None` for `auto`.
    fn inset(&self, cb: Size<Option<f32>>) -> Sides<Option<f32>> {
        let r = &self.css().reset;
        Sides::new(
            resolve_lpa(&r.top, cb.height),
            resolve_lpa(&r.right, cb.width),
            resolve_lpa(&r.bottom, cb.height),
            resolve_lpa(&r.left, cb.width),
        )
    }

    /// `box-sizing: border-box`.
    fn is_border_box(&self) -> bool {
        self.css().reset.box_sizing == BoxSizing::BorderBox
    }

    /// Converts a specified size value into a border-box size; `None` when it is not a
    /// definite length (auto, intrinsic keywords, percentages of an indefinite basis).
    fn size_to_border_box(
        &self,
        value: &ComputedSize,
        basis: Option<f32>,
        pb_sum: f32,
    ) -> Option<f32> {
        match value {
            CssSize::LengthPercentage(lp) => resolve_lp(lp, basis).map(|v| {
                if self.is_border_box() {
                    v.max(pb_sum)
                } else {
                    v + pb_sum
                }
            }),
            _ => None,
        }
    }

    /// The preferred border-box size from `width` / `height`.
    fn preferred_size(&self, cb: Size<Option<f32>>) -> Size<Option<f32>> {
        let pb = self.padding_border(cb.width).sums();
        let r = &self.css().reset;
        Size::new(
            self.size_to_border_box(&r.width, cb.width, pb.width),
            self.size_to_border_box(&r.height, cb.height, pb.height),
        )
    }

    /// The minimum border-box size (`auto` as `None`).
    fn min_size(&self, cb: Size<Option<f32>>) -> Size<Option<f32>> {
        let pb = self.padding_border(cb.width).sums();
        let r = &self.css().reset;
        Size::new(
            self.size_to_border_box(&r.min_width, cb.width, pb.width),
            self.size_to_border_box(&r.min_height, cb.height, pb.height),
        )
    }

    /// The maximum border-box size (`none` as `None`).
    fn max_size(&self, cb: Size<Option<f32>>) -> Size<Option<f32>> {
        let pb = self.padding_border(cb.width).sums();
        let r = &self.css().reset;
        Size::new(
            self.size_to_border_box(&r.max_width, cb.width, pb.width),
            self.size_to_border_box(&r.max_height, cb.height, pb.height),
        )
    }

    /// The `aspect-ratio` ratio (width / height), if one is set.
    fn ratio(&self) -> Option<f32> {
        let ratio = self.css().reset.aspect_ratio;
        ratio
            .ratio
            .and_then(|(w, h)| (w > 0.0 && h > 0.0).then_some(w / h))
    }

    /// Whether `aspect-ratio` has `auto` (natural ratio preferred).
    fn aspect_ratio_auto(&self) -> bool {
        self.css().reset.aspect_ratio.auto
    }

    /// The `display` value.
    fn display_value(&self) -> Display {
        self.css().reset.display
    }

    /// The `position` value.
    fn position_value(&self) -> Position {
        self.css().reset.position
    }

    /// Absolutely or fixed positioned.
    fn is_absolutely_positioned(&self) -> bool {
        matches!(self.position_value(), Position::Absolute | Position::Fixed)
    }

    /// Any position but static.
    fn is_positioned(&self) -> bool {
        self.position_value() != Position::Static
    }

    /// Floated (and not absolutely positioned).
    fn is_floated(&self) -> bool {
        self.css().reset.float != Float::None && !self.is_absolutely_positioned()
    }

    /// Whether overflow is not visible / clip in either axis (a scroll container).
    fn is_scroll_container(&self) -> bool {
        let r = &self.css().reset;
        matches!(
            r.overflow_x,
            Overflow::Hidden | Overflow::Scroll | Overflow::Auto
        ) || matches!(
            r.overflow_y,
            Overflow::Hidden | Overflow::Scroll | Overflow::Auto
        )
    }

    /// The containment that applies (`Contain` flags): `contain`'s, with layout, style and
    /// paint containment from `content-visibility: auto` / `hidden` (CSS Contain 2 §4;
    /// size containment comes with skipped contents, see `Engine::skipped`).
    fn containment(&self) -> u8 {
        let r = &self.css().reset;
        if r.content_visibility == bmux_css::properties::keywords::ContentVisibility::Visible {
            r.contain.0
        } else {
            r.contain.0 | Contain::LAYOUT | Contain::STYLE | Contain::PAINT
        }
    }

    /// Whether `overflow` clips content in either axis (including `clip`).
    fn clips_overflow(&self) -> bool {
        let r = &self.css().reset;
        r.overflow_x != Overflow::Visible || r.overflow_y != Overflow::Visible
    }

    /// Right-to-left inline direction.
    fn is_rtl(&self) -> bool {
        let inherited = &self.css().inherited;
        // `text-orientation: upright` in a vertical line makes the used direction `ltr`
        // (CSS Writing Modes 4 §5.1).
        inherited.direction == Direction::Rtl
            && !(inherited.text_orientation
                == bmux_css::properties::keywords::TextOrientation::Upright
                && crate::text::upright_orientation(self.css()).is_some())
    }

    /// Space reserved for scrollbars: `(vertical scrollbar width, horizontal scrollbar height)`.
    fn scrollbar_gutter(&self, scrollbar_width: f32) -> Size {
        let r = &self.css().reset;
        Size::new(
            if r.overflow_y == Overflow::Scroll {
                scrollbar_width
            } else {
                0.0
            },
            if r.overflow_x == Overflow::Scroll {
                scrollbar_width
            } else {
                0.0
            },
        )
    }

    /// The relative-positioning offset.
    fn relative_offset(&self, cb: Size<Option<f32>>) -> Point {
        if self.position_value() != Position::Relative {
            return Point::ZERO;
        }
        let inset = self.inset(cb);
        let x = match (inset.left, inset.right) {
            (Some(left), Some(right)) => {
                if self.is_rtl() {
                    -right
                } else {
                    left
                }
            }
            (Some(left), None) => left,
            (None, Some(right)) => -right,
            (None, None) => 0.0,
        };
        let y = match (inset.top, inset.bottom) {
            (Some(top), _) => top,
            (None, Some(bottom)) => -bottom,
            (None, None) => 0.0,
        };
        Point::new(x, y)
    }
}

impl StyleExt for ComputedValues {
    fn css(&self) -> &ComputedValues {
        self
    }
}

/// Whether a display value establishes an independent formatting context for its contents
/// (everything except `flow` block containers and inline boxes).
#[must_use]
pub const fn inside_is_independent(display: Display) -> bool {
    match display {
        Display::Normal { inside, .. } => !matches!(inside, DisplayInside::Flow),
        _ => true,
    }
}

/// Whether the outer display is inline.
#[must_use]
pub const fn outside_is_inline(display: Display) -> bool {
    matches!(
        display,
        Display::Normal {
            outside: DisplayOutside::Inline,
            ..
        }
    )
}

/// The main size along an axis of a size.
#[must_use]
pub const fn axis_value(size: Size<Option<f32>>, axis: Axis) -> Option<f32> {
    size.get(axis)
}

/// Whether a computed size is `auto`.
#[must_use]
pub const fn is_auto(size: &ComputedSize) -> bool {
    matches!(size, CssSize::Auto)
}
