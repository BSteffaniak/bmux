//! Theme tokens: colors named by their role in the host's theme.
//!
//! A producer paints with [`RenderColor::Token`]; the host resolves every token
//! from its current theme ([`ThemeColors`]) when it lowers the producer's
//! surfaces, so a theme change repaints without the producer republishing and
//! no producer parses theme colors. Token names are part of the versioned
//! presentation contract: new tokens are added, never renamed.

use crate::paint::{RenderColor, RenderNamedColor, RenderOp, RenderStyle, RenderTextSpan};

/// A color's role in the theme.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ThemeToken {
    /// Body text.
    Foreground,
    /// What everything is painted on.
    Background,
    /// The theme's accent (its cursor color).
    Accent,
    /// Secondary text.
    Muted,
    /// Tertiary text: separators, hints.
    Faint,
    /// A raised surface: cards, bands.
    Surface,
    /// A raised surface under the pointer.
    SurfaceHover,
    /// A surface tinted with the accent: the active item.
    SurfaceAccent,
    /// Selected text's background.
    Selection,
    /// Borders and rules.
    Border,
    Info,
    Success,
    Warning,
    Danger,
}

impl ThemeToken {
    pub const ALL: [Self; 14] = [
        Self::Foreground,
        Self::Background,
        Self::Accent,
        Self::Muted,
        Self::Faint,
        Self::Surface,
        Self::SurfaceHover,
        Self::SurfaceAccent,
        Self::Selection,
        Self::Border,
        Self::Info,
        Self::Success,
        Self::Warning,
        Self::Danger,
    ];

    const fn index(self) -> usize {
        self as usize
    }
}

/// The color of every [`ThemeToken`] in one theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ThemeColors {
    colors: [RenderColor; ThemeToken::ALL.len()],
}

impl Default for ThemeColors {
    /// The terminal's own colors: no theme is known, so nothing is blended.
    fn default() -> Self {
        let mut colors = [RenderColor::Default; ThemeToken::ALL.len()];
        for (token, color) in [
            (
                ThemeToken::Muted,
                RenderColor::Named(RenderNamedColor::BrightBlack),
            ),
            (
                ThemeToken::Faint,
                RenderColor::Named(RenderNamedColor::BrightBlack),
            ),
            (
                ThemeToken::Accent,
                RenderColor::Named(RenderNamedColor::Cyan),
            ),
            (
                ThemeToken::Border,
                RenderColor::Named(RenderNamedColor::BrightBlack),
            ),
            (
                ThemeToken::Info,
                RenderColor::Named(RenderNamedColor::BrightCyan),
            ),
            (
                ThemeToken::Success,
                RenderColor::Named(RenderNamedColor::BrightGreen),
            ),
            (
                ThemeToken::Warning,
                RenderColor::Named(RenderNamedColor::BrightYellow),
            ),
            (
                ThemeToken::Danger,
                RenderColor::Named(RenderNamedColor::BrightRed),
            ),
        ] {
            colors[token.index()] = color;
        }
        Self { colors }
    }
}

impl ThemeColors {
    #[must_use]
    pub const fn with(mut self, token: ThemeToken, color: RenderColor) -> Self {
        // A token never resolves to another token.
        self.colors[token.index()] = match color {
            RenderColor::Token(_) => RenderColor::Default,
            color => color,
        };
        self
    }

    #[must_use]
    pub const fn get(&self, token: ThemeToken) -> RenderColor {
        self.colors[token.index()]
    }

    #[must_use]
    pub const fn color(&self, color: RenderColor) -> RenderColor {
        match color {
            RenderColor::Token(token) => self.get(token),
            color => color,
        }
    }

    #[must_use]
    pub const fn style(&self, mut style: RenderStyle) -> RenderStyle {
        if let Some(fg) = style.fg {
            style.fg = Some(self.color(fg));
        }
        if let Some(bg) = style.bg {
            style.bg = Some(self.color(bg));
        }
        style
    }

    /// `op` with every token resolved.
    #[must_use]
    pub fn op(&self, op: &RenderOp) -> RenderOp {
        let mut op = op.clone();
        self.resolve(&mut op);
        op
    }

    /// Resolve every token in `op`, in place.
    pub fn resolve(&self, op: &mut RenderOp) {
        match op {
            RenderOp::TextRun { style, .. }
            | RenderOp::ClearRect { style, .. }
            | RenderOp::EraseRowSegment { style, .. }
            | RenderOp::FillRect { style, .. }
            | RenderOp::Border { style, .. } => *style = self.style(*style),
            RenderOp::StyledText { spans, .. } => {
                for RenderTextSpan { style, .. } in spans {
                    *style = self.style(*style);
                }
            }
            RenderOp::CellGrid { rows, .. } => {
                for cell in rows.iter_mut().flatten() {
                    cell.style = self.style(cell.style);
                }
            }
            RenderOp::Cells(block) => {
                for cell in &mut block.cells {
                    cell.style = self.style(cell.style);
                }
            }
        }
    }

    /// Whether `op` paints with any token.
    #[must_use]
    pub fn uses_tokens(op: &RenderOp) -> bool {
        let tokenized = |style: &RenderStyle| {
            matches!(style.fg, Some(RenderColor::Token(_)))
                || matches!(style.bg, Some(RenderColor::Token(_)))
        };
        match op {
            RenderOp::TextRun { style, .. }
            | RenderOp::ClearRect { style, .. }
            | RenderOp::EraseRowSegment { style, .. }
            | RenderOp::FillRect { style, .. }
            | RenderOp::Border { style, .. } => tokenized(style),
            RenderOp::StyledText { spans, .. } => spans.iter().any(|span| tokenized(&span.style)),
            RenderOp::CellGrid { rows, .. } => {
                rows.iter().flatten().any(|cell| tokenized(&cell.style))
            }
            RenderOp::Cells(block) => block.cells.iter().any(|cell| tokenized(&cell.style)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_resolve_from_the_theme_and_unresolved_ones_stay_default() {
        let theme = ThemeColors::default()
            .with(ThemeToken::Accent, RenderColor::Rgb { r: 1, g: 2, b: 3 })
            .with(ThemeToken::Muted, RenderColor::Token(ThemeToken::Accent));
        let op = RenderOp::text_run(
            0,
            0,
            "x",
            RenderStyle::new()
                .foreground(RenderColor::Token(ThemeToken::Accent))
                .background(RenderColor::Token(ThemeToken::Muted)),
        );
        assert!(ThemeColors::uses_tokens(&op));
        assert_eq!(
            theme.op(&op),
            RenderOp::text_run(
                0,
                0,
                "x",
                RenderStyle::new()
                    .foreground(RenderColor::Rgb { r: 1, g: 2, b: 3 })
                    .background(RenderColor::Default),
            )
        );
        assert!(!ThemeColors::uses_tokens(&theme.op(&op)));
    }
}
