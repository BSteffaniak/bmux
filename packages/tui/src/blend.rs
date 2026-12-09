//! Color shifts of already painted cells.
//!
//! A [`CellBlend`] is applied with [`PaintCx::blend`](crate::paint::PaintCx::blend) after content
//! is painted: a tint moves each background toward a color (raising or sinking a surface while it
//! keeps its own hue, such as a diff row's added or removed tint), then a fade moves each
//! foreground toward its background (text that recedes yet stays readable). Neither changes a
//! symbol, so geometry, selection and hit regions painted with the content stay as they are.

use crate::style::{Color, Modifier, Style};

/// A shift of painted cells' colors.
///
/// Blends work on known colors ([`Color::approximate_rgb`]). An unset or [`Color::Default`]
/// background stands for [`Self::base`] and an unset or default foreground for [`Self::ink`].
/// When a fade's colors stay unknown, the cell gets [`Self::fallback`] instead (typically
/// [`Modifier::DIM`]), so terminal-color themes still show the cue; a tint of an unknown
/// background is skipped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellBlend {
    /// Share (0 to 1) each foreground moves toward its cell's background.
    pub fade: f64,
    /// Color each background moves toward, and the share (0 to 1).
    pub tint: Option<(Color, f64)>,
    /// The color an unset or default background stands for.
    pub base: Option<Color>,
    /// The color an unset or default foreground stands for.
    pub ink: Option<Color>,
    /// Modifiers added to a cell whose fade cannot be blended from known colors.
    pub fallback: Modifier,
}

impl Default for CellBlend {
    fn default() -> Self {
        Self::new()
    }
}

impl CellBlend {
    /// A blend that changes nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            fade: 0.0,
            tint: None,
            base: None,
            ink: None,
            fallback: Modifier::EMPTY,
        }
    }

    /// Move foregrounds toward their backgrounds by `share`.
    #[must_use]
    pub const fn fade(mut self, share: f64) -> Self {
        self.fade = share;
        self
    }

    /// Move backgrounds toward `color` by `share`.
    #[must_use]
    pub const fn tint(mut self, color: Color, share: f64) -> Self {
        self.tint = Some((color, share));
        self
    }

    /// The colors unset or default backgrounds (`base`) and foregrounds (`ink`) stand for.
    #[must_use]
    pub const fn over(mut self, base: Option<Color>, ink: Option<Color>) -> Self {
        self.base = base;
        self.ink = ink;
        self
    }

    /// Modifiers for cells whose fade cannot be blended.
    #[must_use]
    pub const fn fallback(mut self, modifiers: Modifier) -> Self {
        self.fallback = modifiers;
        self
    }

    /// Whether applying this blend leaves every style as it is.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        !positive(self.fade) && self.tint.is_none_or(|(_, share)| !positive(share))
    }

    /// `style` with this blend applied.
    #[must_use]
    pub fn apply(&self, style: Style) -> Style {
        let known = |color: Option<Color>, stand_in: Option<Color>| match color {
            None | Some(Color::Default) => stand_in,
            color => color,
        };
        let mut out = style;
        let mut background = known(style.bg, self.base);
        if let Some((target, share)) = self.tint.filter(|(_, share)| *share > 0.0)
            && let Some(tinted) = background.and_then(|bg| bg.mix(target, share))
        {
            out.bg = Some(tinted);
            background = Some(tinted);
        }
        if self.fade > 0.0 {
            let faded = known(style.fg, self.ink)
                .zip(background)
                .and_then(|(fg, bg)| fg.mix(bg, self.fade));
            match faded {
                Some(faded) => out.fg = Some(faded),
                None => out.modifiers = out.modifiers.union(self.fallback),
            }
        }
        out
    }
}

/// Whether `share` moves anything (NaN does not).
fn positive(share: f64) -> bool {
    share > 0.0
}

#[cfg(test)]
mod tests {
    use super::CellBlend;
    use crate::style::{Color, Modifier, Style};

    fn rgb(color: Option<Color>) -> (u8, u8, u8) {
        match color {
            Some(Color::Rgb(r, g, b)) => (r, g, b),
            other => panic!("expected an RGB color, got {other:?}"),
        }
    }

    #[test]
    fn a_fade_moves_text_toward_its_background_and_keeps_the_background() {
        let style = Style::new()
            .fg(Color::Rgb(240, 240, 240))
            .bg(Color::Rgb(20, 20, 20))
            .add_modifier(Modifier::BOLD);
        let faded = CellBlend::new().fade(0.4).apply(style);
        let (r, _, _) = rgb(faded.fg);
        assert!(r < 240 && r > 20, "{r}");
        assert_eq!(faded.bg, style.bg);
        assert_eq!(faded.modifiers, Modifier::BOLD);
        // A full fade reaches the background.
        assert_eq!(CellBlend::new().fade(1.0).apply(style).fg, style.bg);
    }

    #[test]
    fn a_tint_moves_the_background_and_text_fades_toward_the_tinted_background() {
        let style = Style::new()
            .fg(Color::Rgb(200, 200, 200))
            .bg(Color::Rgb(0, 60, 0));
        let lifted = CellBlend::new()
            .tint(Color::Rgb(255, 255, 255), 0.2)
            .apply(style);
        let (r, g, b) = rgb(lifted.bg);
        // Lighter, still green.
        assert!(g > 60 && g > r && g > b, "{r} {g} {b}");
        assert_eq!(lifted.fg, style.fg);
        let both = CellBlend::new()
            .tint(Color::Rgb(255, 255, 255), 0.2)
            .fade(1.0)
            .apply(style);
        assert_eq!(both.fg, both.bg);
    }

    #[test]
    fn unset_colors_use_their_stand_ins_and_unknown_ones_the_fallback() {
        let canvas = Color::Rgb(30, 30, 40);
        let ink = Color::Rgb(220, 220, 220);
        let unset = Style::new();
        let faded = CellBlend::new()
            .fade(0.5)
            .over(Some(canvas), Some(ink))
            .apply(unset);
        assert!(faded.fg.is_some());
        // The background stays unset: only the fade was asked for.
        assert_eq!(faded.bg, None);
        let terminal = Style::new().fg(Color::Default).bg(Color::Default);
        let dimmed = CellBlend::new()
            .fade(0.5)
            .fallback(Modifier::DIM)
            .apply(terminal);
        assert!(dimmed.modifiers.contains(Modifier::DIM));
        assert_eq!(dimmed.fg, Some(Color::Default));
        // A tint of an unknown background is skipped.
        let tinted = CellBlend::new()
            .tint(Color::Rgb(255, 0, 0), 0.5)
            .apply(terminal);
        assert_eq!(tinted, terminal);
    }

    #[test]
    fn identity_blends_change_nothing() {
        let style = Style::new().fg(Color::Rgb(1, 2, 3)).bg(Color::Rgb(4, 5, 6));
        for blend in [
            CellBlend::new(),
            CellBlend::new().fade(0.0).tint(Color::Rgb(9, 9, 9), 0.0),
        ] {
            assert!(blend.is_identity());
            assert_eq!(blend.apply(style), style);
        }
        assert!(!CellBlend::new().fade(0.1).is_identity());
    }
}
