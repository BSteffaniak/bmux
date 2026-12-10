//! Caller-supplied styles of a plane: the palette its items, labels and zones are drawn with,
//! and the styles of the overview and the zoom control.

use bmux_color::Rgb;
use bmux_tui::chrome::BorderSet;
use bmux_tui::style::{Color, Modifier, Style};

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

/// Modifiers that carry what a palette's colours cannot: the cues a plane keeps on a canvas
/// whose colours do not blend (a terminal-default theme, whose canvas and surface are
/// [`Color::Default`]).
///
/// With an RGB (or terminal palette) canvas and surface, only [`Self::muted`] and
/// [`Self::border`] apply, and [`Self::DEFAULT`] leaves those empty, so the colours alone
/// decide what is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlaneCues {
    /// Added to muted text: labels of ordinary points and inner zone labels (a theme's muted
    /// modifiers, such as `DIM`).
    pub muted: Modifier,
    /// Added to ordinary card borders (a theme's border modifiers, such as `DIM`).
    pub border: Modifier,
    /// Added to a faded item's style when one of its colours cannot blend toward the canvas
    /// (see [`PlanePalette::fade_style`]).
    pub faded: Modifier,
    /// Added to an emphasised item whose background cannot be tinted toward its role's
    /// colour: to a card's border, and to a pill's name.
    pub untinted: Modifier,
}

impl PlaneCues {
    /// No muted or border modifiers; faded items are `DIM` and untinted emphasis is `BOLD`
    /// where colours cannot blend.
    pub const DEFAULT: Self = Self {
        muted: Modifier::EMPTY,
        border: Modifier::EMPTY,
        faded: Modifier::DIM,
        untinted: Modifier::BOLD,
    };
}

impl Default for PlaneCues {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The colours a plane draws its items, labels and zones with.
///
/// Items, labels and zones tint these colours by fixed amounts (a selected card's background
/// is `surface` blended a tenth of the way toward `selected`, for example; the item and zone
/// docs list every blend). Blends are exact for [`Color::Rgb`] colours; terminal palette
/// colours blend through their approximate xterm values (so the result is RGB), and a blend
/// involving [`Color::Default`] keeps its first colour, as does a blend of amount 0.
///
/// Where a blend cannot happen (a [`Color::Default`] canvas or surface), the plane keeps its
/// cues without colour, through [`Self::cues`]: faded items are drawn with
/// [`PlaneCues::faded`], emphasised items whose background cannot be tinted with
/// [`PlaneCues::untinted`] (the item docs list where), and zone bands as a stipple of `·` in
/// the zone's hue (see the zone docs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanePalette {
    /// The plane's background: what faded items and zone bands blend toward.
    pub canvas: Color,
    /// Background of cards, pills and the hovered item's label.
    pub surface: Color,
    /// Names and the hovered item's highlights.
    pub text: Color,
    /// Labels of ordinary items at the point level, and inner zone labels' blend.
    pub muted: Color,
    /// Borders of ordinary cards.
    pub border: Color,
    /// Text drawn on the `selected` colour (the selected pill and label).
    pub on_selected: Color,
    /// The selected item.
    pub selected: Color,
    /// Marked items (a multi-selection).
    pub marked: Color,
    /// Items upstream of the selection.
    pub upstream: Color,
    /// Items downstream of the selection.
    pub downstream: Color,
    /// Zone hues, by outermost zone index (cycling): bands and zone labels tint toward them.
    pub zone_hues: [Color; 6],
    /// How far faded items blend toward `canvas` (bdag uses 0.7).
    pub fade: f64,
    /// Modifiers for what the colours cannot show.
    pub cues: PlaneCues,
}

impl PlanePalette {
    /// `color` faded toward the canvas when `faded`: what faded items (outside a traced
    /// lineage, say) are drawn with. A colour that cannot blend (see the [type docs](Self)) is
    /// returned unchanged; [`Self::fade_style`] adds [`PlaneCues::faded`] then, so card content
    /// painted by the caller should fade its styles with that.
    #[must_use]
    pub fn fade(&self, color: Color, faded: bool) -> Color {
        if faded {
            blend(color, self.canvas, self.fade)
        } else {
            color
        }
    }

    /// `style` faded toward the canvas when `faded`: its foreground and background faded as
    /// [`Self::fade`] does, plus [`PlaneCues::faded`] when either cannot blend (so trace fading
    /// still shows on a terminal-default canvas). Unchanged when not `faded`.
    #[must_use]
    pub fn fade_style(&self, style: Style, faded: bool) -> Style {
        if !faded {
            return style;
        }
        let mut out = style;
        let mut lost = false;
        for slot in [&mut out.fg, &mut out.bg] {
            if let Some(color) = *slot {
                match tint(color, self.canvas, self.fade) {
                    Some(faded) => *slot = Some(faded),
                    None => lost = true,
                }
            }
        }
        if lost {
            out = out.add_modifier(self.cues.faded);
        }
        out
    }

    /// The hue of outermost zone `outer` (cycling through [`Self::zone_hues`]).
    #[must_use]
    pub const fn zone_hue(&self, outer: usize) -> Color {
        self.zone_hues[outer % self.zone_hues.len()]
    }
}

/// Blend `a` toward `b` by `t` (0 = `a`, 1 = `b`), per channel, rounded; see [`PlanePalette`]
/// for colours that are not RGB.
#[must_use]
pub fn blend(a: Color, b: Color, t: f64) -> Color {
    tint(a, b, t).unwrap_or(a)
}

/// [`blend`] `a` toward `b` by `t`, or `None` when the blend cannot happen (either colour is
/// [`Color::Default`] and `t` is not 0), so the caller can fall back to a cue without colour.
#[must_use]
pub fn tint(a: Color, b: Color, t: f64) -> Option<Color> {
    if t == 0.0 {
        return Some(a);
    }
    let (from, to) = (a.approximate_rgb()?, b.approximate_rgb()?);
    let blended = mix(from, to, t);
    Some(Color::Rgb(blended.r, blended.g, blended.b))
}

/// Blend `a` toward `b` by `t`, per channel, rounded (bdag's `mix`).
pub fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    // Clamped to 0..=255 before converting.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let channel = |x: u8, y: u8| -> u8 {
        (f64::from(y) - f64::from(x))
            .mul_add(t, f64::from(x))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgb::new(channel(a.r, b.r), channel(a.g, b.g), channel(a.b, b.b))
}

/// Styles of a plane: the palette of its items, labels and zones, and its controls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaneStyles {
    /// Items, labels and zones.
    pub palette: PlanePalette,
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
        let fg = |style: Style, fallback: Color| style.fg.unwrap_or(fallback);
        let text = fg(theme.text, Color::Default);
        let canvas_color = canvas.bg.unwrap_or(Color::Default);
        let accent = fg(theme.accent, text);
        Self {
            palette: PlanePalette {
                canvas: canvas_color,
                surface: theme.surfaces.raised.bg.unwrap_or(canvas_color),
                text,
                muted: fg(theme.muted, text),
                border: fg(theme.border, text),
                on_selected: theme.selected.fg.unwrap_or(canvas_color),
                selected: theme.selected.bg.unwrap_or(accent),
                marked: fg(theme.info, accent),
                upstream: accent,
                downstream: fg(theme.success, accent),
                zone_hues: [
                    accent,
                    fg(theme.info, accent),
                    fg(theme.success, accent),
                    fg(theme.warning, accent),
                    fg(theme.error, accent),
                    fg(theme.link, accent),
                ],
                fade: 0.7,
                cues: PlaneCues {
                    muted: theme.muted.modifiers,
                    border: theme.border.modifiers,
                    ..PlaneCues::DEFAULT
                },
            },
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
