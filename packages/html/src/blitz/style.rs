//! Conversion from Stylo computed values to the facade's style subset.

use blitz_dom::{BaseDocument, CopyStyleGetters, Node, NodeId};
use style::color::{AbsoluteColor, ColorSpace};
use style::properties::ComputedValues;
use style::values::computed::{BorderStyle, Overflow as StyloOverflow, TextDecorationLine};

use crate::models::{
    BorderEdge, Borders, ComputedStyle, LineStyle, Overflow, Rgba, TextStyle, Visibility,
};

/// The user-agent root color standing for the host's default foreground.
const HOST_FOREGROUND: [u8; 3] = [1, 2, 3];

/// An sRGB color, or `None` when transparent or the host's default.
pub fn rgba(color: &AbsoluteColor) -> Option<Rgba> {
    let srgb = color.to_color_space(ColorSpace::Srgb);
    let [r, g, b, a] = *srgb.raw_components();
    let channel = |value: f32| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped to 0..=255 before the conversion.
        let byte = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
        byte
    };
    let alpha = channel(a);
    let rgb = [channel(r), channel(g), channel(b)];
    (alpha > 0 && rgb != HOST_FOREGROUND).then(|| Rgba::new(rgb[0], rgb[1], rgb[2], alpha))
}

const fn line_style(style: BorderStyle) -> LineStyle {
    match style {
        BorderStyle::None | BorderStyle::Hidden => LineStyle::None,
        BorderStyle::Double => LineStyle::Double,
        BorderStyle::Dashed => LineStyle::Dashed,
        BorderStyle::Dotted => LineStyle::Dotted,
        _ => LineStyle::Solid,
    }
}

const fn overflow(value: StyloOverflow) -> Overflow {
    match value {
        StyloOverflow::Visible => Overflow::Visible,
        StyloOverflow::Hidden => Overflow::Hidden,
        StyloOverflow::Clip => Overflow::Clip,
        StyloOverflow::Scroll => Overflow::Scroll,
        StyloOverflow::Auto => Overflow::Auto,
    }
}

/// The text attributes of one element (decorations are its own, not
/// propagated ones).
pub fn own_text_style(styles: &ComputedValues) -> TextStyle {
    let decoration = styles.get_text().text_decoration_line;
    TextStyle {
        color: rgba(&styles.clone_color()),
        bold: styles.get_font().font_weight.value() >= 600.0,
        italic: styles.get_font().font_style != style::values::computed::FontStyle::NORMAL,
        underline: decoration.contains(TextDecorationLine::UNDERLINE),
        strikethrough: decoration.contains(TextDecorationLine::LINE_THROUGH),
        overline: decoration.contains(TextDecorationLine::OVERLINE),
        monospace: false,
    }
}

/// An element's background color. Without one, a gradient in the top image
/// layer stands in as the average of its color stops: a cell takes one color.
pub fn background(styles: &ComputedValues) -> Option<Rgba> {
    let current = styles.clone_color();
    rgba(
        &styles
            .get_background()
            .background_color
            .resolve_to_absolute(&current),
    )
    .or_else(|| gradient_average(styles))
}

fn gradient_average(styles: &ComputedValues) -> Option<Rgba> {
    use style::values::generics::image::{GenericGradient, GenericImage, GradientItem};
    let current = styles.clone_color();
    let layers = &styles.get_background().background_image.0;
    let GenericImage::Gradient(gradient) = layers.last()? else {
        return None;
    };
    let items = match &**gradient {
        GenericGradient::Linear { items, .. } | GenericGradient::Radial { items, .. } => items,
        GenericGradient::Conic { .. } => return None,
    };
    let mut sum = [0u32; 4];
    let mut count = 0u32;
    for item in items.iter() {
        let color = match item {
            GradientItem::SimpleColorStop(color) | GradientItem::ComplexColorStop { color, .. } => {
                color
            }
            GradientItem::InterpolationHint(_) => continue,
        };
        let srgb = color
            .resolve_to_absolute(&current)
            .to_color_space(ColorSpace::Srgb);
        for (total, value) in sum.iter_mut().zip(srgb.raw_components()) {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // Clamped to 0..=255 before the conversion.
            let byte = (value.clamp(0.0, 1.0) * 255.0).round() as u32;
            *total += byte;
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

/// The color painted behind `node`'s content by the backgrounds of its
/// ancestors (and its own, when `inclusive`), composited down to the first
/// opaque one; `None` when none paints one (the host's background shows
/// through).
pub fn backdrop(doc: &BaseDocument, node: NodeId, inclusive: bool) -> Option<Rgba> {
    let mut layers = Vec::new();
    let mut at = if inclusive {
        Some(node)
    } else {
        doc.get_node(node)?.parent
    };
    while let Some(id) = at {
        let element = doc.get_node(id)?;
        if let Some(color) = element
            .primary_styles()
            .and_then(|styles| background(&styles))
        {
            layers.push(color);
            if color.a == u8::MAX {
                break;
            }
        }
        at = element.parent;
    }
    let mut layers = layers.into_iter().rev();
    let first = layers.next()?;
    Some(layers.fold(first, |under, color| composite(color, under)))
}

fn edge(
    styles: &ComputedValues,
    line: BorderStyle,
    color: &style::values::computed::Color,
) -> BorderEdge {
    let current = styles.clone_color();
    BorderEdge {
        line: line_style(line),
        color: rgba(&color.resolve_to_absolute(&current)),
    }
}

pub fn borders(styles: &ComputedValues) -> Borders {
    let border = styles.get_border();
    let rounded = |radius: &style::values::computed::BorderCornerRadius| {
        let probe = style::values::computed::Length::new(100.0);
        radius.0.width.0.resolve(probe).px() > 0.0 || radius.0.height.0.resolve(probe).px() > 0.0
    };
    Borders {
        top: edge(styles, border.border_top_style, &border.border_top_color),
        right: edge(
            styles,
            border.border_right_style,
            &border.border_right_color,
        ),
        bottom: edge(
            styles,
            border.border_bottom_style,
            &border.border_bottom_color,
        ),
        left: edge(styles, border.border_left_style, &border.border_left_color),
        rounded: [
            rounded(&border.border_top_left_radius),
            rounded(&border.border_top_right_radius),
            rounded(&border.border_bottom_right_radius),
            rounded(&border.border_bottom_left_radius),
        ],
    }
}

pub fn computed(styles: &ComputedValues) -> ComputedStyle {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Opacity is clamped to 0..=1 before scaling to thousandths.
    let opacity_milli = (styles.clone_opacity().clamp(0.0, 1.0) * 1000.0).round() as u16;
    ComputedStyle {
        text: own_text_style(styles),
        background: background(styles),
        borders: borders(styles),
        visibility: if styles.clone_visibility() == style::computed_values::visibility::T::Visible {
            Visibility::Visible
        } else {
            Visibility::Hidden
        },
        overflow_x: overflow(styles.clone_overflow_x()),
        overflow_y: overflow(styles.clone_overflow_y()),
        z_index: styles.clone_z_index().integer_or(0),
        opacity_milli,
    }
}

/// Text attributes for text styled by `node` inside the block `context`:
/// the node's own attributes, decorations propagated from ancestors up to the
/// block, and monospace from code-like ancestors.
pub fn text_style(doc: &BaseDocument, node: NodeId, context: NodeId) -> TextStyle {
    let Some(element) = doc.get_node(node) else {
        return TextStyle::default();
    };
    let mut style = element
        .primary_styles()
        .map(|styles| own_text_style(&styles))
        .unwrap_or_default();
    let mut current = element.parent;
    let mut at = Some(node);
    while let Some(id) = at {
        if let Some(ancestor) = doc.get_node(id) {
            if id != node
                && let Some(styles) = ancestor.primary_styles()
            {
                let decoration = styles.get_text().text_decoration_line;
                style.underline |= decoration.contains(TextDecorationLine::UNDERLINE);
                style.strikethrough |= decoration.contains(TextDecorationLine::LINE_THROUGH);
                style.overline |= decoration.contains(TextDecorationLine::OVERLINE);
            }
            if matches!(tag(ancestor), Some("code" | "pre" | "kbd" | "samp" | "tt")) {
                style.monospace = true;
            }
        }
        if id == context {
            break;
        }
        at = current;
        current = current
            .and_then(|id| doc.get_node(id))
            .and_then(|n| n.parent);
    }
    style
}

/// The background painted behind inline text styled by `node`: the nearest
/// inline ancestor (below the block `context`) with a background.
pub fn inline_background(doc: &BaseDocument, node: NodeId, context: NodeId) -> Option<Rgba> {
    let mut at = Some(node);
    while let Some(id) = at {
        if id == context {
            return None;
        }
        let element = doc.get_node(id)?;
        if let Some(styles) = element.primary_styles()
            && let Some(color) = background(&styles)
        {
            return Some(color);
        }
        at = element.parent;
    }
    None
}

pub fn tag(node: &Node) -> Option<&str> {
    node.element_data().map(|data| data.name.local.as_ref())
}

fn length_px(value: &style::values::computed::LengthPercentage) -> Option<f32> {
    value
        .to_length()
        .map(style::values::computed::CSSPixelLength::px)
}

/// Padding, margin, and gap lengths given as absolute lengths, with whether
/// each runs horizontally. Percentages, `auto`, and `normal` are left alone.
pub fn author_lengths(styles: &ComputedValues) -> Vec<(&'static str, f32, bool)> {
    use style::values::generics::length::{GenericLengthPercentageOrNormal, GenericMargin};
    let padding = styles.get_padding();
    let margin = styles.get_margin();
    let position = styles.get_position();
    let mut out = Vec::new();
    for (name, value, horizontal) in [
        ("padding-top", &padding.padding_top.0, false),
        ("padding-right", &padding.padding_right.0, true),
        ("padding-bottom", &padding.padding_bottom.0, false),
        ("padding-left", &padding.padding_left.0, true),
    ] {
        if let Some(px) = length_px(value) {
            out.push((name, px, horizontal));
        }
    }
    for (name, value, horizontal) in [
        ("margin-top", &margin.margin_top, false),
        ("margin-right", &margin.margin_right, true),
        ("margin-bottom", &margin.margin_bottom, false),
        ("margin-left", &margin.margin_left, true),
    ] {
        if let GenericMargin::LengthPercentage(value) = value
            && let Some(px) = length_px(value)
        {
            out.push((name, px, horizontal));
        }
    }
    for (name, value, horizontal) in [
        ("column-gap", &position.column_gap, true),
        ("row-gap", &position.row_gap, false),
    ] {
        if let GenericLengthPercentageOrNormal::LengthPercentage(value) = value
            && let Some(px) = length_px(&value.0)
        {
            out.push((name, px, horizontal));
        }
    }
    out
}

/// Whether clipped inline content ends in an ellipsis (`text-overflow` at the
/// line end).
pub fn ellipsis(styles: &ComputedValues) -> bool {
    use style::values::specified::text::TextOverflowSide;
    // A single value is stored as the end side (`second`).
    !matches!(
        styles.get_text().text_overflow.second,
        TextOverflowSide::Clip
    )
}

/// The name of an element's `list-style-type` counter style (`decimal`,
/// `lower-roman`, ...), when it is a named style.
pub fn counter_style_name(styles: &ComputedValues) -> Option<String> {
    match &styles.get_list().list_style_type.0 {
        style::counter_style::CounterStyle::Name(name) => Some(name.0.to_string()),
        _ => None,
    }
}

/// Whether an element's computed `display` is a list item.
pub fn is_list_item(styles: &ComputedValues) -> bool {
    styles.get_box().display.is_list_item()
}

/// Whether an element's computed `display` is `none`.
pub fn display_none(styles: &ComputedValues) -> bool {
    styles.get_box().display.is_none()
}

/// The height of a borderless filled box given as an absolute length (a
/// divider or bar), in pixels.
pub fn bar_height(styles: &ComputedValues) -> Option<f32> {
    use style::values::generics::length::GenericSize;
    if background(styles).is_none() || border_widths(styles).iter().any(Option::is_some) {
        return None;
    }
    match &styles.get_position().height {
        GenericSize::LengthPercentage(value) => length_px(&value.0).filter(|px| *px > 0.0),
        _ => None,
    }
}

/// Each border edge's computed width in pixels (top, right, bottom, left),
/// `None` where the edge has no line.
pub fn border_widths(styles: &ComputedValues) -> [Option<f32>; 4] {
    let border = styles.get_border();
    let edge = |style: BorderStyle, width: &style::values::computed::BorderSideWidth| {
        let px = width.0.to_f32_px();
        (!matches!(style, BorderStyle::None | BorderStyle::Hidden) && px > 0.0).then_some(px)
    };
    [
        edge(border.border_top_style, &border.border_top_width),
        edge(border.border_right_style, &border.border_right_width),
        edge(border.border_bottom_style, &border.border_bottom_width),
        edge(border.border_left_style, &border.border_left_width),
    ]
}

/// The computed value of a longhand property serialized as CSS, or `None`
/// for unknown and shorthand properties.
pub fn serialize_property(styles: &ComputedValues, property: &str) -> Option<String> {
    use style::properties::{PropertyDeclarationId, PropertyId};
    let id = PropertyId::parse_enabled_for_all_content(property).ok()?;
    let longhand = id.longhand_id()?;
    // Serialization asserts internally for a few exotic properties; a failed
    // query answers "unknown" rather than stopping the document.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        styles.computed_value_to_string(PropertyDeclarationId::Longhand(longhand))
    }))
    .ok()
}
