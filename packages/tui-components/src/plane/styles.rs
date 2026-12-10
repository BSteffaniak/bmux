//! Caller-supplied styles of the overview and the zoom control.

use bmux_tui::chrome::BorderSet;
use bmux_tui::style::Style;

use crate::theme::ComponentTheme;

/// Styles of the overview ([`super::OverviewLayout::paint`]).
///
/// Item and outline styles are applied to sub-cell glyphs over the overview's background, so
/// they usually set only a foreground.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverviewStyles {
    /// The overview's area, filled first.
    pub background: Style,
    /// The frame around it.
    pub border: Style,
    /// The frame's glyphs.
    pub border_set: BorderSet,
    /// Items without emphasis.
    pub item: Style,
    /// Items related to the selection.
    pub related: Style,
    /// Marked items.
    pub marked: Style,
    /// The selected item.
    pub selected: Style,
    /// The outline of the visible region.
    pub viewport: Style,
}

/// Styles of the zoom control ([`super::ZoomControl::paint`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoomControlStyles {
    /// The `−` and `+` buttons.
    pub buttons: Style,
    /// The track below the current zoom.
    pub filled: Style,
    /// The knob at the current zoom.
    pub knob: Style,
    /// The marker at the configured detail threshold.
    pub marker: Style,
    /// The track above the current zoom.
    pub track: Style,
    /// The zoom percentage.
    pub label: Style,
}

/// Styles of a plane's paintable controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneStyles {
    /// The overview.
    pub overview: OverviewStyles,
    /// The zoom control.
    pub zoom_control: ZoomControlStyles,
}

/// The foreground of `style` alone.
const fn fg_of(style: Style) -> Style {
    let mut out = Style::new();
    out.fg = style.fg;
    out
}

/// `fg`'s foreground over `bg`'s background.
const fn over(fg: Style, bg: Style) -> Style {
    let mut out = fg_of(fg);
    out.bg = bg.bg;
    out
}

impl From<ComponentTheme> for PlaneStyles {
    fn from(theme: ComponentTheme) -> Self {
        let background = {
            let mut style = Style::new();
            style.bg = theme.surfaces.raised.bg.or(theme.canvas.bg);
            style
        };
        let canvas = theme.canvas;
        Self {
            overview: OverviewStyles {
                background,
                border: over(theme.border, background),
                border_set: theme.chrome.border_set.unwrap_or(BorderSet::ROUNDED),
                item: fg_of(theme.muted),
                related: fg_of(theme.text),
                marked: fg_of(theme.info),
                selected: fg_of(theme.accent),
                viewport: fg_of(theme.border_focused),
            },
            zoom_control: ZoomControlStyles {
                buttons: over(theme.muted, canvas),
                filled: over(theme.accent, canvas),
                knob: over(theme.accent, canvas),
                marker: over(theme.border, canvas),
                track: over(theme.border, canvas),
                label: over(theme.text, canvas),
            },
        }
    }
}

impl Default for PlaneStyles {
    fn default() -> Self {
        ComponentTheme::default().into()
    }
}
