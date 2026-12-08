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

pub fn background(styles: &ComputedValues) -> Option<Rgba> {
    let current = styles.clone_color();
    rgba(
        &styles
            .get_background()
            .background_color
            .resolve_to_absolute(&current),
    )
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
