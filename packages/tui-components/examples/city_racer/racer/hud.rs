//! The HUD and the menus, painted with bmux components over the 3D view: the race panel (lap,
//! timers, position, checkpoints), the speed and damage gauges (progress bars), transient
//! messages, the key help, the start and pause menus (a menu in a modal frame) and the race
//! results (a dialog with actions).

use std::cell::Cell;

use bmux_tui::geometry::{Insets, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::action_row::{ActionButton, ActionRowState};
use bmux_tui_components::dialog::{Dialog, DialogComponent};
use bmux_tui_components::menu::{MenuComponent, MenuItem, MenuState, MenuStyles};
use bmux_tui_components::modal_frame::{ModalFrame, ModalFrameComponent, ModalSizing, ModalTheme};
use bmux_tui_components::progress_bar::{
    ProgressBarComponent, ProgressBarPolicy, ProgressBarStyles, ProgressBarValue,
};
use bmux_tui_components::theme::ComponentTheme;

use crate::game::STEP_HZ;

/// The HUD's colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudColors {
    /// The panels' background.
    pub panel: Color,
    /// Panel text.
    pub text: Color,
    /// Labels.
    pub muted: Color,
    /// Highlights.
    pub accent: Color,
    /// Good news.
    pub good: Color,
    /// Trouble.
    pub bad: Color,
    /// The empty part of a gauge.
    pub empty: Color,
}

impl HudColors {
    /// The normal palette.
    pub const NORMAL: Self = Self {
        panel: Color::Rgb(14, 16, 24),
        text: Color::Rgb(226, 228, 236),
        muted: Color::Rgb(140, 146, 164),
        accent: Color::Rgb(255, 190, 40),
        good: Color::Rgb(110, 230, 140),
        bad: Color::Rgb(255, 90, 80),
        empty: Color::Rgb(52, 56, 70),
    };

    /// The high-contrast palette: black panels, white text, yellow highlights, and good and
    /// bad news told apart by more than red and green.
    pub const HIGH_CONTRAST: Self = Self {
        panel: Color::Rgb(0, 0, 0),
        text: Color::Rgb(255, 255, 255),
        muted: Color::Rgb(230, 230, 230),
        accent: Color::Rgb(255, 230, 0),
        good: Color::Rgb(80, 200, 255),
        bad: Color::Rgb(255, 120, 0),
        empty: Color::Rgb(90, 90, 90),
    };

    /// The palette for `high_contrast`.
    #[must_use]
    pub const fn of(high_contrast: bool) -> Self {
        if high_contrast {
            Self::HIGH_CONTRAST
        } else {
            Self::NORMAL
        }
    }
}

/// How a message is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Good news (checkpoints, laps).
    Good,
    /// Information.
    Info,
    /// Trouble (crashes, wrong gates).
    Bad,
}

/// The race part of the HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RaceHud {
    /// The lap under way (1-based; `laps` once finished).
    pub lap: u32,
    /// Laps to finish.
    pub laps: u32,
    /// Ticks into the current lap.
    pub lap_ticks: u64,
    /// The best lap.
    pub best: Option<u64>,
    /// The last lap.
    pub last: Option<u64>,
    /// The player's position.
    pub position: u32,
    /// Racers.
    pub racers: u32,
    /// Gates passed this lap.
    pub gate: u32,
    /// Gates per lap.
    pub gates: u32,
}

/// Everything the HUD shows.
#[derive(Debug, Clone, PartialEq)]
pub struct HudInfo<'a> {
    /// Speed (km/h).
    pub speed: f64,
    /// The speedometer's full scale (km/h).
    pub top_speed: f64,
    /// Damage, 0 to 1.
    pub damage: f64,
    /// The camera's name.
    pub camera: &'a str,
    /// The race, in race mode.
    pub race: Option<RaceHud>,
    /// Ticks driven (free roam's clock).
    pub driven: u64,
    /// Traffic cars.
    pub traffic: usize,
    /// A transient message.
    pub message: Option<(&'a str, Tone)>,
    /// Key help, most important first.
    pub help: &'a [(String, &'static str)],
    /// Timing and counters (with `--stats`).
    pub stats: Option<&'a str>,
    /// The colours.
    pub colors: HudColors,
}

/// Where the HUD's parts go in `area`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudLayout {
    /// The race (or free roam) panel.
    pub status: Rect,
    /// The speed and damage panel.
    pub gauges: Rect,
    /// The minimap.
    pub map: Rect,
    /// The key help row.
    pub help: Rect,
}

impl HudLayout {
    /// The layout for `area`.
    #[must_use]
    pub fn of(area: Rect) -> Self {
        let help_rows = u16::from(area.height >= 16);
        let help = Rect::new(area.x, area.bottom() - help_rows, area.width, help_rows);
        let panel_width = if area.width >= 100 { 28 } else { 24 }.min(area.width);
        let status = Rect::new(area.x + 1, area.y + 1, panel_width, 3).intersection(area);
        let gauges_y = help.y.saturating_sub(4).max(area.y);
        let gauges = Rect::new(area.x + 1, gauges_y, panel_width, 3).intersection(area);
        let map_width = (area.width * 2 / 7)
            .clamp(16, 40)
            .min(area.width.saturating_sub(2));
        let map_height = (map_width * 2 / 5).clamp(6, 16);
        let map = Rect::new(
            area.right().saturating_sub(map_width + 1),
            area.y + 1,
            map_width,
            map_height,
        )
        .intersection(area);
        Self {
            status,
            gauges,
            map,
            help,
        }
    }
}

/// A duration of `ticks` as `m:ss.cc`.
#[must_use]
pub fn lap_time(ticks: u64) -> String {
    let hz = u64::from(STEP_HZ);
    let centis = ticks * 100 / hz;
    format!(
        "{}:{:02}.{:02}",
        centis / 6000,
        centis / 100 % 60,
        centis % 100
    )
}

fn panel(cx: &mut PaintCx<'_, '_>, c: HudColors, rect: Rect) {
    cx.fill(LocalRect::terminal(rect), " ", Style::new().bg(c.panel));
}

const fn row(rect: Rect, index: u16) -> Rect {
    Rect::new(rect.x, rect.y.saturating_add(index), rect.width, 1).intersection(rect)
}

fn label(c: HudColors, text: impl Into<String>) -> Span {
    Span::styled(text.into(), Style::new().fg(c.muted).bg(c.panel))
}

fn value(c: HudColors, text: impl Into<String>) -> Span {
    Span::styled(
        text.into(),
        Style::new()
            .fg(c.text)
            .bg(c.panel)
            .add_modifier(Modifier::BOLD),
    )
}

fn write(cx: &mut PaintCx<'_, '_>, rect: Rect, spans: Vec<Span>) {
    cx.write_line(LocalRect::terminal(rect), &Line::from_spans(spans));
}

/// Paint the HUD (everything but the minimap) over `area`, adding the rectangles it covers to
/// `over`.
pub fn paint(cx: &mut PaintCx<'_, '_>, area: Rect, info: &HudInfo<'_>, over: &mut Vec<Rect>) {
    let c = info.colors;
    let layout = HudLayout::of(area);
    paint_status(cx, layout.status, info);
    paint_gauges(cx, layout.gauges, info);
    over.extend([layout.status, layout.gauges]);
    if let Some((text, tone)) = info.message {
        over.push(paint_message(cx, c, area, text, tone));
    }
    if let Some(stats) = info.stats {
        let rect = Rect::new(
            layout.gauges.right() + 1,
            layout.gauges.bottom().saturating_sub(1),
            area.width.saturating_sub(layout.gauges.right() + 2),
            1,
        )
        .intersection(area);
        write(cx, rect, vec![label(c, stats)]);
        let width = u16::try_from(stats.chars().count()).unwrap_or(u16::MAX);
        over.push(Rect::new(
            rect.x,
            rect.y,
            width.min(rect.width),
            rect.height,
        ));
    }
    if !layout.help.is_empty() {
        let entries: Vec<(&str, &str)> = info
            .help
            .iter()
            .map(|(keys, action)| (keys.as_str(), *action))
            .collect();
        keys(cx, c, layout.help, &entries);
        over.push(layout.help);
    }
}

fn paint_status(cx: &mut PaintCx<'_, '_>, rect: Rect, info: &HudInfo<'_>) {
    let c = info.colors;
    if rect.is_empty() {
        return;
    }
    panel(cx, c, rect);
    if let Some(race) = info.race {
        write(
            cx,
            row(rect, 0),
            vec![
                label(c, " LAP "),
                value(c, format!("{}/{}", race.lap, race.laps)),
                label(c, "  "),
                value(c, lap_time(race.lap_ticks)),
            ],
        );
        let best = race.best.map_or_else(|| "-".to_owned(), lap_time);
        let last = race.last.map_or_else(|| "-".to_owned(), lap_time);
        write(
            cx,
            row(rect, 1),
            vec![
                label(c, " BEST "),
                value(c, best),
                label(c, " LAST "),
                value(c, last),
            ],
        );
        write(
            cx,
            row(rect, 2),
            vec![
                label(c, " POS "),
                Span::styled(
                    format!("{}/{}", race.position, race.racers),
                    Style::new()
                        .fg(c.accent)
                        .bg(c.panel)
                        .add_modifier(Modifier::BOLD),
                ),
                label(c, "  GATE "),
                value(c, format!("{}/{}", race.gate, race.gates)),
            ],
        );
    } else {
        write(
            cx,
            row(rect, 0),
            vec![label(c, " FREE ROAM  "), value(c, lap_time(info.driven))],
        );
        write(
            cx,
            row(rect, 1),
            vec![label(c, " traffic "), value(c, info.traffic.to_string())],
        );
    }
}

fn paint_gauges(cx: &mut PaintCx<'_, '_>, rect: Rect, info: &HudInfo<'_>) {
    let c = info.colors;
    if rect.is_empty() {
        return;
    }
    panel(cx, c, rect);
    write(
        cx,
        row(rect, 0),
        vec![
            value(c, format!(" {:>3.0}", info.speed)),
            label(c, " km/h"),
            label(c, format!("  cam {}", info.camera)),
        ],
    );
    let bar = |row_rect: Rect| {
        Rect::new(
            row_rect.x + 5,
            row_rect.y,
            row_rect.width.saturating_sub(6),
            1,
        )
    };
    write(cx, row(rect, 1), vec![label(c, " SPD")]);
    write(cx, row(rect, 2), vec![label(c, " DMG")]);
    // Whole km/h and whole per mille: the bars are drawn from integers.
    let speed = to_u64(info.speed.clamp(0.0, info.top_speed));
    let speed_bar = ProgressBarComponent::new(
        "hud.speed",
        ProgressBarValue::ratio(speed, to_u64(info.top_speed).max(1)),
    )
    .policy(ProgressBarPolicy::bare())
    .styles(bar_styles(
        c,
        if c == HudColors::NORMAL {
            Color::Rgb(90, 200, 250)
        } else {
            c.good
        },
    ));
    cx.paint_component(&speed_bar, bar(row(rect, 1)));
    let damage = info.damage.clamp(0.0, 1.0);
    let tone = if c != HudColors::NORMAL {
        if damage > 0.6 { c.bad } else { c.accent }
    } else if damage > 0.6 {
        Color::Rgb(240, 70, 60)
    } else if damage > 0.25 {
        Color::Rgb(240, 180, 50)
    } else {
        Color::Rgb(90, 210, 110)
    };
    let damage_bar = ProgressBarComponent::new(
        "hud.damage",
        ProgressBarValue::ratio(to_u64(damage * 1000.0), 1000),
    )
    .policy(ProgressBarPolicy::bare())
    .styles(bar_styles(c, tone));
    cx.paint_component(&damage_bar, bar(row(rect, 2)));
}

// The values are clamped to small non-negative ranges first.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
const fn to_u64(value: f64) -> u64 {
    value.round().max(0.0) as u64
}

const fn bar_styles(c: HudColors, tone: Color) -> ProgressBarStyles {
    let filled = Style::new().fg(tone).bg(c.panel);
    ProgressBarStyles {
        filled,
        empty: Style::new().fg(c.empty).bg(c.panel),
        label: Style::new().fg(c.text).bg(c.panel),
        complete: filled,
        indeterminate: filled,
        background: Style::new().bg(c.panel),
    }
}

/// Paint a banner across the upper middle of `area` and return where.
fn paint_message(
    cx: &mut PaintCx<'_, '_>,
    c: HudColors,
    area: Rect,
    text: &str,
    tone: Tone,
) -> Rect {
    let color = match tone {
        Tone::Good => c.good,
        Tone::Info => c.accent,
        Tone::Bad => c.bad,
    };
    let width = u16::try_from(text.chars().count() + 4)
        .unwrap_or(u16::MAX)
        .min(area.width);
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + area.height / 4,
        width,
        1,
    )
    .intersection(area);
    panel(cx, c, rect);
    write(
        cx,
        rect,
        vec![Span::styled(
            format!("  {text}  "),
            Style::new()
                .fg(color)
                .bg(c.panel)
                .add_modifier(Modifier::BOLD),
        )],
    );
    rect
}

/// The dark theme's modal styles without its scrim: the scene stays visible around menus.
fn modal_theme() -> ModalTheme {
    ModalTheme {
        scrim: None,
        ..ModalTheme::from(ComponentTheme::opaque_dark())
    }
}

/// A menu titled `title` in a modal frame centred in `area`: `items`, the `selected` one
/// highlighted. Returns the frame's rectangle.
pub fn paint_menu(
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
    id: &str,
    title: &str,
    items: &[MenuItem],
    selected: usize,
) -> Rect {
    let mut state = MenuState::new(Some(selected));
    state.set_focused(Some(selected));
    let state = Cell::new(state);
    let menu = MenuComponent::new(format!("{id}.menu"), items, &state)
        .styles(MenuStyles::from(ComponentTheme::opaque_dark()));
    let width = items
        .iter()
        .flat_map(|item| item.lines.iter().map(Line::width))
        .max()
        .unwrap_or(10);
    let width = u16::try_from(width + 8).unwrap_or(u16::MAX).max(28);
    let height = u16::try_from(items.len() + 4).unwrap_or(u16::MAX);
    let frame = ModalFrame::new(
        ModalSizing::fixed(Size::new(width, height), Insets::all(1)),
        modal_theme(),
    )
    .title(Line::from(format!(" {title} ")));
    let panel = frame.panel_area(area);
    let modal = ModalFrameComponent::new(id.to_owned(), frame, menu);
    cx.paint_component(&modal, area);
    panel
}

/// The results dialog centred in `area`: `body` lines and `actions`, the `focused` one
/// highlighted. Returns the dialog's rectangle.
pub fn paint_results(
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
    body: &[Line],
    actions: &[ActionButton],
    focused: usize,
) -> Rect {
    let mut state = ActionRowState::new();
    state.set_focused(Some(focused));
    let state = Cell::new(state);
    let width = body.iter().map(Line::width).max().unwrap_or(20);
    let width = u16::try_from(width + 6).unwrap_or(u16::MAX).max(36);
    let height = u16::try_from(body.len() + 6).unwrap_or(u16::MAX);
    let sizing = ModalSizing::new(
        Size::new(width, height),
        Size::new(width, height),
        Insets::all(1),
    );
    let dialog = Dialog::new(body, actions, modal_theme())
        .title(Line::from(" Race results "))
        .sizing(sizing);
    cx.paint_component(&DialogComponent::new("results", dialog, &state), area);
    ModalFrame::new(sizing, modal_theme()).panel_area(area)
}

/// The key help on one row: `(keys, what they do)` pairs, the last dropped when they do not
/// fit.
pub fn keys(cx: &mut PaintCx<'_, '_>, c: HudColors, rect: Rect, entries: &[(&str, &str)]) {
    let base = Style::new().fg(c.muted).bg(c.panel);
    cx.fill(LocalRect::terminal(rect), " ", base);
    let mut spans = vec![Span::styled(" ", base)];
    let mut used = 1;
    for (keys, action) in entries {
        let width = keys.chars().count() + 1 + action.chars().count() + 2;
        if used + width > usize::from(rect.width) {
            break;
        }
        used += width;
        spans.push(Span::styled(
            (*keys).to_owned(),
            base.fg(c.accent).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {action}  "), base));
    }
    write(cx, rect, spans);
}
