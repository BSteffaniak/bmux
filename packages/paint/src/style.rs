//! Computed values mapped to the painted style subset: colours, borders, text attributes.

use bmux_css::properties::keywords::{
    BorderStyle, Overflow as CssOverflow, Visibility as CssVisibility,
};
use bmux_css::properties::values::{
    FontStyle, GradientItem, GradientKind, Image, TextDecorationLine, TextOverflow, ZIndex,
};
use bmux_css::properties::{ComputedColor, ComputedValues};
use bmux_css::values::color::AbsoluteColor;
use bmux_css::values::length::ComputedLengthPercentage;
use bmux_html_models::{
    BorderEdge, Borders, ComputedStyle, LineStyle, Overflow, Rgba, TextStyle, Visibility,
};

/// The root colour a host's user-agent sheet gives unstyled text to stand for its default
/// foreground: painted as "no colour", serialized as the initial `CanvasText`.
pub const HOST_FOREGROUND: [u8; 3] = [1, 2, 3];

/// An sRGB colour, or `None` when transparent or the host's default.
#[must_use]
pub fn rgba(color: &AbsoluteColor) -> Option<Rgba> {
    let [r, g, b, a] = color.to_rgba8();
    (a > 0 && [r, g, b] != HOST_FOREGROUND).then(|| Rgba::new(r, g, b, a))
}

fn resolve(style: &ComputedValues, color: &ComputedColor) -> Option<Rgba> {
    rgba(&style.resolve_color(color))
}

/// The painted line style of a CSS border style.
#[must_use]
pub const fn line_style(style: BorderStyle) -> LineStyle {
    match style {
        BorderStyle::None | BorderStyle::Hidden => LineStyle::None,
        BorderStyle::Double => LineStyle::Double,
        BorderStyle::Dashed => LineStyle::Dashed,
        BorderStyle::Dotted => LineStyle::Dotted,
        _ => LineStyle::Solid,
    }
}

const fn overflow(value: CssOverflow) -> Overflow {
    match value {
        CssOverflow::Visible => Overflow::Visible,
        CssOverflow::Hidden => Overflow::Hidden,
        CssOverflow::Clip => Overflow::Clip,
        CssOverflow::Scroll => Overflow::Scroll,
        CssOverflow::Auto => Overflow::Auto,
    }
}

/// The text attributes of one element (decorations are its own, not propagated ones).
#[must_use]
pub fn own_text_style(style: &ComputedValues) -> TextStyle {
    let decoration = style.reset.text_decoration_line;
    let has = |line: TextDecorationLine| decoration.0 & line.0 != 0;
    TextStyle {
        color: rgba(&style.inherited.color),
        bold: style.inherited.font_weight >= 600.0,
        italic: !matches!(style.inherited.font_style, FontStyle::Normal),
        underline: has(TextDecorationLine::UNDERLINE),
        strikethrough: has(TextDecorationLine::LINE_THROUGH),
        overline: has(TextDecorationLine::OVERLINE),
        monospace: false,
    }
}

/// An element's background colour. Without one, a gradient in the top image layer stands
/// in as the average of its colour stops: a cell takes one colour.
#[must_use]
pub fn background(style: &ComputedValues) -> Option<Rgba> {
    resolve(style, &style.reset.background_color).or_else(|| gradient_average(style))
}

fn gradient_average(style: &ComputedValues) -> Option<Rgba> {
    let Some(Image::Gradient(gradient)) = style.reset.background_image.last() else {
        return None;
    };
    if matches!(gradient.kind, GradientKind::Conic { .. }) {
        return None;
    }
    let mut sum = [0u32; 4];
    let mut count = 0u32;
    for item in &gradient.items {
        let GradientItem::Stop { color, .. } = item else {
            continue;
        };
        let rgba = style.resolve_color(color).to_rgba8();
        for (total, value) in sum.iter_mut().zip(rgba) {
            *total += u32::from(value);
        }
        count += 1;
    }
    if count == 0 {
        return None;
    }
    let channel = |total: u32| u8::try_from(total / count).unwrap_or(u8::MAX);
    let alpha = channel(sum[3]);
    (alpha > 0).then(|| Rgba::new(channel(sum[0]), channel(sum[1]), channel(sum[2]), alpha))
}

/// `color` over `under` (source-over), opaque when `under` is.
#[must_use]
pub fn composite(color: Rgba, under: Rgba) -> Rgba {
    if color.a == u8::MAX {
        return color;
    }
    let alpha = u32::from(color.a);
    let under_alpha = u32::from(under.a) * (255 - alpha) / 255;
    let out_alpha = alpha + under_alpha;
    if out_alpha == 0 {
        return under;
    }
    let mix = |top: u8, bottom: u8| {
        let value = (u32::from(top) * alpha + u32::from(bottom) * under_alpha) / out_alpha;
        u8::try_from(value).unwrap_or(u8::MAX)
    };
    Rgba::new(
        mix(color.r, under.r),
        mix(color.g, under.g),
        mix(color.b, under.b),
        u8::try_from(out_alpha).unwrap_or(u8::MAX),
    )
}

fn corner_radius(
    radius: &bmux_css::properties::values::CornerRadius<ComputedLengthPercentage>,
    basis: f32,
) -> f32 {
    radius
        .horizontal
        .resolve(basis)
        .min(radius.vertical.resolve(basis))
        .max(0.0)
}

/// Corner radii in px (top-left, top-right, bottom-right, bottom-left) for a box `width`
/// px wide (percentages resolve against it).
#[must_use]
pub fn radii(style: &ComputedValues, width: f32) -> [f32; 4] {
    let r = &style.reset;
    [
        corner_radius(&r.border_top_left_radius, width),
        corner_radius(&r.border_top_right_radius, width),
        corner_radius(&r.border_bottom_right_radius, width),
        corner_radius(&r.border_bottom_left_radius, width),
    ]
}

fn corner_rounded(
    radius: &bmux_css::properties::values::CornerRadius<ComputedLengthPercentage>,
) -> bool {
    let positive = |value: &ComputedLengthPercentage| value.resolve(100.0) > 0.0;
    positive(&radius.horizontal) || positive(&radius.vertical)
}

/// The painted border edges of a style.
#[must_use]
pub fn borders(style: &ComputedValues) -> Borders {
    let r = &style.reset;
    let edge = |line: BorderStyle, color: &ComputedColor| BorderEdge {
        line: line_style(line),
        color: resolve(style, color),
    };
    Borders {
        top: edge(r.border_top_style, &r.border_top_color),
        right: edge(r.border_right_style, &r.border_right_color),
        bottom: edge(r.border_bottom_style, &r.border_bottom_color),
        left: edge(r.border_left_style, &r.border_left_color),
        rounded: [
            corner_rounded(&r.border_top_left_radius),
            corner_rounded(&r.border_top_right_radius),
            corner_rounded(&r.border_bottom_right_radius),
            corner_rounded(&r.border_bottom_left_radius),
        ],
    }
}

/// The painted style subset of a computed style.
#[must_use]
pub fn computed(style: &ComputedValues) -> ComputedStyle {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Opacity is clamped to 0..=1 before scaling to thousandths.
    let opacity_milli = (style.reset.opacity.clamp(0.0, 1.0) * 1000.0).round() as u16;
    ComputedStyle {
        text: own_text_style(style),
        background: background(style),
        borders: borders(style),
        visibility: if style.inherited.visibility == CssVisibility::Visible {
            Visibility::Visible
        } else {
            Visibility::Hidden
        },
        overflow_x: overflow(style.reset.overflow_x),
        overflow_y: overflow(style.reset.overflow_y),
        z_index: match style.reset.z_index {
            ZIndex::Auto => 0,
            ZIndex::Integer(z) => z,
        },
        opacity_milli,
    }
}

/// Whether clipped inline content ends in an ellipsis.
#[must_use]
pub fn ellipsis(style: &ComputedValues) -> bool {
    !matches!(style.reset.text_overflow, TextOverflow::Clip)
}

/// Solid edges drawn thick become heavy lines.
pub fn weigh(heavy: [bool; 4], borders: &mut Borders) {
    let [top, right, bottom, left] = heavy;
    for (edge, heavy) in [
        (&mut borders.top, top),
        (&mut borders.right, right),
        (&mut borders.bottom, bottom),
        (&mut borders.left, left),
    ] {
        if heavy && edge.line == LineStyle::Solid {
            edge.line = LineStyle::Heavy;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_blends_over_opaque() {
        let out = composite(Rgba::new(255, 0, 0, 128), Rgba::new(0, 0, 255, 255));
        assert_eq!(out.a, 255);
        assert!(out.r > 120 && out.b > 120);
        assert_eq!(
            composite(Rgba::new(1, 2, 3, 255), out),
            Rgba::new(1, 2, 3, 255)
        );
    }

    #[test]
    fn host_foreground_is_no_colour() {
        assert_eq!(rgba(&AbsoluteColor::from_rgba8(1, 2, 3, 1.0)), None);
        assert_eq!(
            rgba(&AbsoluteColor::from_rgba8(9, 8, 7, 1.0)),
            Some(Rgba::new(9, 8, 7, 255))
        );
    }
}
