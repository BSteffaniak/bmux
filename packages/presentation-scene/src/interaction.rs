//! Interaction states a host paints for a producer: how an area looks while
//! the pointer is over it, while it is pressed, or while it has keyboard focus.
//!
//! A producer declares the styles once with its presentation; the host applies
//! them as the state changes, so showing hover never costs the producer a
//! round trip or a new publication.

use crate::paint::{
    ExtensionRect, RenderColor, RenderOp, RenderStyle, RenderTextSpan, RenderUnderline,
    clip_render_text_run_to_rect, render_text_width_u16,
};

/// Changes to a [`RenderStyle`]: each field set replaces the style's.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(default)]
pub struct RenderStylePatch {
    pub fg: Option<RenderColor>,
    pub bg: Option<RenderColor>,
    pub bold: Option<bool>,
    pub underline: Option<bool>,
    pub italic: Option<bool>,
    pub reverse: Option<bool>,
    pub dim: Option<bool>,
    pub strikethrough: Option<bool>,
    /// With `underline`: how it is drawn. A patch that sets `underline` sets the whole
    /// underline, so `None` here is then a single line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underline_style: Option<RenderUnderline>,
    /// With `underline`: its color. `None` is then the foreground's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underline_color: Option<RenderColor>,
}

impl RenderStylePatch {
    /// A patch that turns any style into `style`.
    #[must_use]
    pub const fn to(style: RenderStyle) -> Self {
        Self {
            fg: Some(match style.fg {
                Some(color) => color,
                None => RenderColor::Default,
            }),
            bg: Some(match style.bg {
                Some(color) => color,
                None => RenderColor::Default,
            }),
            bold: Some(style.bold),
            underline: Some(style.underline),
            italic: Some(style.italic),
            reverse: Some(style.reverse),
            dim: Some(style.dim),
            strikethrough: Some(style.strikethrough),
            underline_style: style.underline_style,
            underline_color: style.underline_color,
        }
    }

    #[must_use]
    pub fn apply(&self, mut style: RenderStyle) -> RenderStyle {
        let color = |color: RenderColor| match color {
            RenderColor::Default => None,
            color => Some(color),
        };
        if let Some(fg) = self.fg {
            style.fg = color(fg);
        }
        if let Some(bg) = self.bg {
            style.bg = color(bg);
        }
        let flag = |patch: Option<bool>, current: bool| patch.unwrap_or(current);
        style.bold = flag(self.bold, style.bold);
        if let Some(underline) = self.underline {
            style.underline = underline;
            style.underline_style = self.underline_style;
            style.underline_color = self.underline_color;
        }
        style.italic = flag(self.italic, style.italic);
        style.reverse = flag(self.reverse, style.reverse);
        style.dim = flag(self.dim, style.dim);
        style.strikethrough = flag(self.strikethrough, style.strikethrough);
        style
    }
}

/// How painting in an area changes in one interaction state: text and fills
/// styled `only` (or any style, without it) take `patch`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct StateStyle {
    #[serde(default)]
    pub only: Option<RenderStyle>,
    pub patch: RenderStylePatch,
}

impl StateStyle {
    /// Every style in the area takes `patch`.
    #[must_use]
    pub const fn all(patch: RenderStylePatch) -> Self {
        Self { only: None, patch }
    }

    /// Painting styled exactly `from` becomes `to`; anything else is left as it is.
    #[must_use]
    pub const fn swap(from: RenderStyle, to: RenderStyle) -> Self {
        Self {
            only: Some(from),
            patch: RenderStylePatch::to(to),
        }
    }
}

/// The style `style` takes under `rules`: the first rule that matches it, whatever it links to
/// (a restyled link stays the link it is).
fn restyle(rules: &[StateStyle], style: RenderStyle) -> Option<RenderStyle> {
    rules
        .iter()
        .find(|rule| {
            rule.only
                .is_none_or(|only| only.linked(None) == style.linked(None))
        })
        .map(|rule| rule.patch.apply(style))
}

fn intersect(a: ExtensionRect, b: ExtensionRect) -> Option<ExtensionRect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    (x < right && y < bottom).then(|| ExtensionRect::new(x, y, right - x, bottom - y))
}

/// What `ops` paint inside `area`, restyled by `rules`, as ops to paint over
/// them. Text runs, styled text and fills are restyled; borders and cell blocks
/// keep their styles.
#[must_use]
pub fn restyled_within(
    ops: &[RenderOp],
    area: ExtensionRect,
    rules: &[StateStyle],
) -> Vec<RenderOp> {
    if rules.is_empty() || area.is_empty() {
        return Vec::new();
    }
    let row = |y: u16| y >= area.y && y < area.bottom();
    let text = |x: u16, y: u16, text: &str, style: RenderStyle| {
        let style = restyle(rules, style)?;
        let (x, text) = clip_render_text_run_to_rect(x, text, area)?;
        Some(RenderOp::text_run(x, y, text, style))
    };
    let mut restyled = Vec::new();
    for op in ops {
        match op {
            RenderOp::TextRun {
                x,
                y,
                text: run,
                style,
            } if row(*y) => restyled.extend(text(*x, *y, run, *style)),
            RenderOp::StyledText { x, y, spans } if row(*y) => {
                let mut column = *x;
                for RenderTextSpan { text: run, style } in spans {
                    restyled.extend(text(column, *y, run, *style));
                    column = column.saturating_add(render_text_width_u16(run));
                }
            }
            RenderOp::ClearRect { rect, style } => {
                if let (Some(rect), Some(style)) = (intersect(*rect, area), restyle(rules, *style))
                {
                    restyled.push(RenderOp::ClearRect { rect, style });
                }
            }
            RenderOp::FillRect { rect, ch, style } => {
                if let (Some(rect), Some(style)) = (intersect(*rect, area), restyle(rules, *style))
                {
                    restyled.push(RenderOp::FillRect {
                        rect,
                        ch: *ch,
                        style,
                    });
                }
            }
            RenderOp::EraseRowSegment { x, y, width, style } if row(*y) => {
                let segment = ExtensionRect::new(*x, *y, *width, 1);
                if let (Some(rect), Some(style)) =
                    (intersect(segment, area), restyle(rules, *style))
                {
                    restyled.push(RenderOp::EraseRowSegment {
                        x: rect.x,
                        y: rect.y,
                        width: rect.w,
                        style,
                    });
                }
            }
            _ => {}
        }
    }
    restyled
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paint::RenderNamedColor;

    #[test]
    fn only_painting_inside_the_area_in_a_matching_style_is_restyled() {
        let plain = RenderStyle::new();
        let badge = RenderStyle::new().named_foreground(RenderNamedColor::Red);
        let hovered = RenderStyle::new().named_background(RenderNamedColor::Blue);
        let ops = [
            RenderOp::text_run(0, 0, "abcdef", plain),
            RenderOp::text_run(6, 0, "!", badge),
            RenderOp::text_run(0, 1, "next row", plain),
            RenderOp::FillRect {
                rect: ExtensionRect::new(0, 0, 10, 2),
                ch: ' ',
                style: plain,
            },
        ];
        let restyled = restyled_within(
            &ops,
            ExtensionRect::new(2, 0, 6, 1),
            &[StateStyle::swap(plain, hovered)],
        );
        assert_eq!(
            restyled,
            [
                RenderOp::text_run(2, 0, "cdef", hovered),
                RenderOp::FillRect {
                    rect: ExtensionRect::new(2, 0, 6, 1),
                    ch: ' ',
                    style: hovered,
                },
            ]
        );
    }

    #[test]
    fn a_patch_changes_only_what_it_sets() {
        let style = RenderStyle::new()
            .named_foreground(RenderNamedColor::Green)
            .dim();
        let patch = RenderStylePatch {
            dim: Some(false),
            underline: Some(true),
            ..RenderStylePatch::default()
        };
        assert_eq!(
            patch.apply(style),
            RenderStyle::new()
                .named_foreground(RenderNamedColor::Green)
                .underline()
        );
        assert_eq!(
            RenderStylePatch::to(RenderStyle::new()).apply(style),
            RenderStyle::new()
        );
    }
}
