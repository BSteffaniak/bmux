//! Shared lowering from component cells to retained plugin render operations.
use std::num::NonZeroU32;

use crate::{
    RenderColor, RenderLinkKey, RenderLinks, RenderNamedColor, RenderOp, RenderStyle,
    RenderUnderline,
};
use bmux_tui::{
    buffer::Buffer,
    geometry::Point,
    link::{LinkKey, LinkTable},
    style::{Color, Modifier, Style, UnderlineKind},
};

/// Convert a TUI buffer into coalesced retained render operations.
///
/// Runs never cross rows or style boundaries. Empty continuation cells are
/// preserved so the terminal cursor advances exactly as the TUI buffer does.
///
/// Linked cells keep naming their links; publish the frame's [`render_links`] with the
/// operations for them to show.
#[must_use]
pub fn buffer_render_ops(buffer: &Buffer) -> Vec<RenderOp> {
    let area = buffer.area();
    let mut ops = Vec::new();
    for y in area.y..area.bottom() {
        let mut x = area.x;
        while x < area.right() {
            let Some(first) = buffer.get(Point::new(x, y)) else {
                break;
            };
            let style = first.style;
            let start = x;
            let mut text = String::new();
            while x < area.right() {
                let Some(cell) = buffer.get(Point::new(x, y)) else {
                    break;
                };
                if cell.style != style {
                    break;
                }
                text.push_str(&cell.symbol);
                x = x.saturating_add(1);
            }
            ops.push(RenderOp::text_run(start, y, text, render_style(style)));
        }
    }
    ops
}

/// The links a frame's cells name, as published with its cells. Links no plugin may publish
/// ([`RenderLink::new`](crate::RenderLink::new)) are left out.
#[must_use]
pub fn render_links(links: &LinkTable) -> RenderLinks {
    let mut published = RenderLinks::new();
    for (_, link) in links.iter() {
        published.insert(&link.uri, link.id.as_deref());
    }
    published
}

#[must_use]
pub const fn render_style(style: Style) -> RenderStyle {
    RenderStyle {
        fg: convert_optional_color(style.fg),
        bg: convert_optional_color(style.bg),
        bold: style.modifiers.contains(Modifier::BOLD),
        underline: style.modifiers.contains(Modifier::UNDERLINE),
        italic: style.modifiers.contains(Modifier::ITALIC),
        reverse: style.modifiers.contains(Modifier::REVERSED),
        dim: style.modifiers.contains(Modifier::DIM),
        blink: style.modifiers.contains(Modifier::SLOW_BLINK),
        strikethrough: style.modifiers.contains(Modifier::CROSSED_OUT),
        hidden: style.modifiers.contains(Modifier::HIDDEN),
        underline_style: match style.modifiers.underline_kind() {
            None | Some(UnderlineKind::Single) => None,
            Some(UnderlineKind::Double) => Some(RenderUnderline::Double),
            Some(UnderlineKind::Curly) => Some(RenderUnderline::Curly),
            Some(UnderlineKind::Dotted) => Some(RenderUnderline::Dotted),
            Some(UnderlineKind::Dashed) => Some(RenderUnderline::Dashed),
        },
        underline_color: convert_optional_color(style.underline_color),
        link: render_link(style.link),
    }
}

/// The same key: both are the link's hash.
const fn render_link(link: Option<LinkKey>) -> Option<RenderLinkKey> {
    let Some(link) = link else {
        return None;
    };
    match NonZeroU32::new(link.get()) {
        Some(key) => Some(RenderLinkKey::from_number(key)),
        None => None,
    }
}

const fn convert_optional_color(color: Option<Color>) -> Option<RenderColor> {
    match color {
        Some(color) => Some(render_color(color)),
        None => None,
    }
}

const fn render_color(color: Color) -> RenderColor {
    match color {
        Color::Default => RenderColor::Default,
        Color::Black => RenderColor::Named(RenderNamedColor::Black),
        Color::Red => RenderColor::Named(RenderNamedColor::Red),
        Color::Green => RenderColor::Named(RenderNamedColor::Green),
        Color::Yellow => RenderColor::Named(RenderNamedColor::Yellow),
        Color::Blue => RenderColor::Named(RenderNamedColor::Blue),
        Color::Magenta => RenderColor::Named(RenderNamedColor::Magenta),
        Color::Cyan => RenderColor::Named(RenderNamedColor::Cyan),
        Color::White => RenderColor::Named(RenderNamedColor::White),
        Color::BrightBlack => RenderColor::Named(RenderNamedColor::BrightBlack),
        Color::BrightRed => RenderColor::Named(RenderNamedColor::BrightRed),
        Color::BrightGreen => RenderColor::Named(RenderNamedColor::BrightGreen),
        Color::BrightYellow => RenderColor::Named(RenderNamedColor::BrightYellow),
        Color::BrightBlue => RenderColor::Named(RenderNamedColor::BrightBlue),
        Color::BrightMagenta => RenderColor::Named(RenderNamedColor::BrightMagenta),
        Color::BrightCyan => RenderColor::Named(RenderNamedColor::BrightCyan),
        Color::BrightWhite => RenderColor::Named(RenderNamedColor::BrightWhite),
        Color::Indexed(index) => RenderColor::Indexed(index),
        Color::Rgb(r, g, b) => RenderColor::Rgb { r, g, b },
    }
}
