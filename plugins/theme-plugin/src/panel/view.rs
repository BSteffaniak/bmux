//! How the panel is drawn: a quiet frame in the theme's tones around cards in their own colors.

use bmux_color::{Rgb, mix};
use bmux_plugin::{BorderGlyphs, ExtensionRect as Rect};
use bmux_plugin_ui::{Element, Layer, ViewCx};
use bmux_plugin_ui_kit::card::{Grid, ring};
use bmux_plugin_ui_kit::control::{
    Button, arrange_block, buttons, choice, field, place_buttons, scrollbar, switch,
};
use bmux_plugin_ui_kit::picker::readability;
use bmux_plugin_ui_kit::text::{fit, width, wrap};
use bmux_plugin_ui_kit::{Paint, Palette, Placed, hover, kept_hover, on};
use bmux_presentation_scene::{StateStyle, scene::Anchor, scene::Insets, scene::OverlayArea};

use super::mini::{Mini, Over, STYLES, frame, readable};
use super::screen::{
    AXES, Command, Dialog, Editor, Filter, Msg, Pane, Picking, Question, Role, Row, SETTINGS,
    Screen, Section, Spot, title, window,
};
use super::server::OLDER;
use crate::control_contract::appearance_v1::{Colors, Line};
use crate::control_contract::appearance_v2::Entry;

/// The length of a short list.
#[allow(clippy::cast_possible_truncation)] // Settings, styles and colors: a handful of each.
const fn few(count: usize) -> u16 {
    count as u16
}

/// The cells of a card's ring.
const RING: u16 = 2;
/// Fewer cells say nothing about the package that something came in.
const LEAST_PACKAGE: u16 = 6;
/// Cells of a setting's name.
const LABEL: u16 = 12;

mod effects;
mod touch;

type Parts = Placed<Msg>;

/// How much room there is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Size {
    /// Sections beside the gallery, and the look on show beside it.
    Wide,
    /// Sections above it.
    Medium,
    /// One thing at a time.
    Small,
}

/// Where the parts of the panel are, in its own cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    size: Size,
    pub w: u16,
    pub h: u16,
    /// What is inside the outline, if there is one.
    inner: Rect,
    rail: Option<Rect>,
    /// The sections, when they are above.
    head: Rect,
    search: Rect,
    filters: Rect,
    /// Below the search: cards or settings.
    body: Rect,
    stage: Option<Rect>,
    footer: Rect,
    /// A card without its ring.
    card: (u16, u16),
    /// Free rows below a card's name.
    gap: u16,
}

impl Frame {
    pub fn of(cx: &ViewCx) -> Self {
        let size = if cx.width >= 140 && cx.height >= 34 {
            Size::Wide
        } else if cx.width >= 84 && cx.height >= 24 {
            Size::Medium
        } else {
            Size::Small
        };
        let (w, h, inner) = if size == Size::Wide {
            // Up to the frame of the panes, or well inside it: a thin strip of them beside the
            // panel would show cut words.
            let w = if cx.width < 184 { cx.width - 2 } else { 172 };
            let h = (cx.height - 2).min(52);
            (w, h, Rect::new(1, 1, w - 2, h - 2))
        } else {
            (cx.width, cx.height, Rect::new(0, 0, cx.width, cx.height))
        };
        let (rail, stage) = match size {
            Size::Wide => (21, 44),
            Size::Medium => (0, 38),
            Size::Small => (0, 0),
        };
        let small = size == Size::Small;
        let beside = if small { 1 } else { 2 };
        let x = inner.x + rail + beside;
        let cells = inner.w.saturating_sub(rail + stage + 2 * beside);
        let bottom = inner.y + inner.h;
        // Rows: the sections, the search, the body, the keys.
        let (head, search, field, body) = match size {
            Size::Wide => (0, 1, 3, 5),
            Size::Medium => (1, 2, 3, 5),
            Size::Small => (0, 1, 1, 3),
        };
        let y = inner.y;
        let foot = bottom.saturating_sub(if small { 1 } else { 2 });
        let filters = 24.min(cells / 2);
        let above = u16::from(!small);
        let (least, high) = match size {
            Size::Wide => (26, 8),
            Size::Medium => (24, 6),
            Size::Small => (25, 4),
        };
        let gap = u16::from(size == Size::Wide);
        let body = Rect::new(x, y + body, cells, foot.saturating_sub(y + body + above));
        // Whole rows of cards, a bit lower or higher than usual to end where the body does.
        let lower = u16::from(size == Size::Wide);
        let rows = ((body.h + gap) / (high - lower + RING + gap)).max(1);
        let high = ((body.h + gap) / rows)
            .saturating_sub(RING + gap)
            .clamp(high - lower, high + 4);
        // As many cards as fit, which then share what is left.
        let columns = (cells.saturating_sub(1) / (least + RING)).max(1);
        let wide = (cells.saturating_sub(1) / columns)
            .saturating_sub(RING)
            .clamp(least, least + 12);
        Self {
            size,
            w,
            h,
            inner,
            rail: (rail > 0).then(|| Rect::new(inner.x, y, rail, inner.h)),
            head: Rect::new(x, y + head, cells, 1),
            search: Rect::new(x, y + search, cells.saturating_sub(filters + 2), field),
            filters: Rect::new(x + cells - filters, y + search + field / 2, filters, 1),
            body,
            stage: (stage > 0).then(|| Rect::new(inner.x + inner.w - stage, y, stage, inner.h)),
            footer: Rect::new(x, foot, cells, 1),
            card: (wide, high),
            gap,
        }
    }

    const fn fits(&self) -> bool {
        self.w >= 40 && self.h >= 12
    }

    /// The rows the found settings take above the cards.
    const fn found(settings: usize) -> u16 {
        if settings == 0 { 0 } else { few(settings) + 1 }
    }

    /// The cards of `themes`, below `settings` that the search found.
    pub fn grid(&self, settings: usize, themes: usize) -> Grid {
        let found = Self::found(settings).min(self.body.h);
        let area = Rect::new(
            self.body.x,
            self.body.y + found,
            // The last column is the scrollbar's.
            self.body.w.saturating_sub(1),
            // The gap below the last row needs no room.
            self.body.h - found + self.gap,
        );
        let card = (self.card.0 + RING, self.card.1 + RING + self.gap);
        Grid::new(area, card, themes)
    }
}

/// The first row of cards in sight. Until it is scrolled, the chosen card is.
pub fn top(screen: &Screen, grid: &Grid) -> usize {
    if screen.top == usize::MAX {
        match screen.spot() {
            Some(Spot::Theme(at)) => grid.follow(0, at),
            _ => 0,
        }
    } else {
        screen.top.min(grid.last_top())
    }
}

pub fn draw(screen: &Screen, cx: &ViewCx) -> Element<Msg> {
    let frame = Frame::of(cx);
    if !screen.open || !frame.fits() {
        return Element::empty();
    }
    if screen.hidden {
        return pill(screen, cx);
    }
    let look = if screen.dialog.is_some() {
        screen.look.faded()
    } else {
        screen.look
    };
    let mut parts = Parts::new();
    ground(&look, &frame, &mut parts);
    if let Some(at) = frame.rail {
        rail(screen, &look, at, &mut parts);
    } else {
        head(screen, &look, &frame, &mut parts);
    }
    let mut caret = if let Some(editor) = &screen.editor {
        draw_editor(screen, editor, &look, &frame, &mut parts)
    } else if screen.section == Section::Effects {
        effects::body(screen, &look, &frame, &mut parts)
    } else if screen.section == Section::Borders {
        borders(screen, &look, &frame, &mut parts)
    } else {
        gallery(screen, &look, &frame, &mut parts)
    };
    if let Some(at) = frame.stage {
        stage(screen, &look, at, frame.size, &mut parts);
    }
    footer(screen, &look, &frame, &mut parts);
    if let Some(dialog) = &screen.dialog {
        caret = draw_dialog(dialog, screen, &frame, &mut parts);
    }
    layer(
        parts,
        &screen.look,
        (frame.w, frame.h),
        // Over the bars too, where a small terminal has no room to spare.
        Layer::anchored("panel", Anchor::Center).area(OverlayArea::Viewport),
        caret,
    )
}

fn layer(
    parts: Parts,
    look: &Palette,
    (w, h): (u16, u16),
    placed: Layer,
    caret: Option<(u16, u16)>,
) -> Element<Msg> {
    let mut panel = Element::place(parts)
        .fill()
        .key("appearance")
        .id("appearance")
        .background(on(look.fg, look.bg))
        .role("dialog")
        .focusable();
    if let Some((x, y)) = caret {
        panel = panel.caret(x, y);
    }
    Element::layer(
        placed
            .size(w, h)
            .layer(40)
            .modal(true)
            // The panes are what is being chosen: they stay as they will look.
            .passive_focus(true)
            .opaque(true),
        panel,
    )
}

/// What is left of the panel while the window is looked at.
fn pill(screen: &Screen, cx: &ViewCx) -> Element<Msg> {
    let look = &screen.look;
    let name = screen.chosen().map_or_default(title);
    let hints: [(&str, &str, Msg); 3] = [
        ("⏎", "keep", Msg::Do(Command::Keep)),
        ("esc", "restore", Msg::Do(Command::Close)),
        ("any key", "back", Msg::Nothing),
    ];
    let name = fit(&name, 24);
    let cells = width(&name)
        + 6
        + hints
            .iter()
            .map(|(key, label, _)| width(key) + width(label) + 4)
            .sum::<u16>();
    let cells = cells.min(cx.width);
    let mut back = Paint::new();
    back.fill(Rect::new(0, 0, cells, 1), look.raised);
    let x = back.text(1, 0, "◆", on(look.accent, look.raised));
    let x = back.text(x + 1, 0, name, on(look.fg, look.raised).bold());
    let mut parts = vec![(
        Rect::new(0, 0, cells, 1),
        back.done().key("pill").on_click(Msg::Nothing),
    )];
    let row = Rect::new(x + 3, 0, cells.saturating_sub(x + 3), 1);
    hint_row(&hints, look, look.raised, row, &mut parts);
    // Within the pane at the bottom: its border and the bar are part of what is looked at.
    let placed = Layer::anchored("panel", Anchor::Bottom)
        .area(OverlayArea::Remaining)
        .margin(Insets {
            bottom: 1,
            ..Insets::default()
        });
    layer(parts, look, (cells, 1), placed, None)
}

fn ground(look: &Palette, frame: &Frame, parts: &mut Parts) {
    let mut back = Paint::new();
    let all = Rect::new(0, 0, frame.w, frame.h);
    back.fill(all, look.bg);
    if frame.size == Size::Wide {
        back.border(all, BorderGlyphs::rounded(), on(look.line, look.bg));
    }
    if let Some(at) = frame.rail {
        back.fill(at, look.shade);
    }
    if let Some(at) = frame.stage {
        back.fill(at, look.raised);
    }
    // Clicks beside a control belong to the panel, not to the panes under it.
    parts.push((all, back.done().key("ground").on_click(Msg::Nothing)));
}

fn section_note(screen: &Screen, section: Section) -> Option<usize> {
    match (section, &screen.gallery) {
        (Section::Themes, Some(gallery)) => Some(gallery.themes.len()),
        (Section::Effects, _) => screen.effects.count(),
        _ => None,
    }
}

fn rail(screen: &Screen, look: &Palette, at: Rect, parts: &mut Parts) {
    let bg = look.shade;
    let mut out = Paint::new();
    let x = out.text(2, 1, "◆", on(look.accent, bg));
    out.text(x + 1, 1, "Appearance", on(look.fg, bg).bold());
    for (row, section) in (0..).zip(Section::ALL) {
        let chosen = section == screen.section;
        let under = if chosen { look.selected } else { bg };
        let mut out = Paint::new();
        out.fill(Rect::new(0, 0, at.w, 1), under);
        if chosen {
            out.text(0, 0, "▌", on(look.accent, under));
        }
        let color = if chosen { look.fg } else { look.muted };
        let style = on(color, under);
        out.text(
            2,
            0,
            section.name(),
            if chosen { style.bold() } else { style },
        );
        if let Some(count) = section_note(screen, section) {
            out.text_before(at.w - 2, 0, &count.to_string(), on(look.faint, under));
        }
        parts.push((
            Rect::new(at.x, at.y + 3 + row * 2, at.w, 1),
            hover(out.done(), if chosen { under } else { look.hover })
                .key(format!("section-{}", section.name()))
                .on_click(Msg::Section(section))
                .role("tab"),
        ));
    }
    let y = at.h.saturating_sub(5);
    out.text(2, y, "Applies to", on(look.faint, bg));
    parts.push((at, out.done()));
    for (row, only) in [(1, false), (2, true)] {
        let chosen = screen.now.window_only == only;
        let mut out = Paint::new();
        let (mark, color) = if chosen {
            ("●", look.accent)
        } else {
            ("○", look.faint)
        };
        out.text(2, 0, mark, on(color, bg));
        let label = if only { "This window" } else { "All windows" };
        out.text(
            4,
            0,
            label,
            on(if chosen { look.fg } else { look.muted }, bg),
        );
        if only != screen.now.window_only {
            out.text_before(at.w - 1, 0, "^T", on(look.faint, bg));
        }
        parts.push((
            Rect::new(at.x, at.y + y + row, at.w, 1),
            hover(out.done(), look.hover)
                .key(format!("window-only-{only}"))
                .on_click(Msg::WindowOnly(only))
                .role("radio"),
        ));
    }
}

fn head(screen: &Screen, look: &Palette, frame: &Frame, parts: &mut Parts) {
    let at = frame.head;
    let mut out = Paint::new();
    let x = out.text(0, 0, "◆", on(look.accent, look.bg));
    let x = out.text(x + 1, 0, "Appearance", on(look.fg, look.bg).bold());
    parts.push((at, out.done()));
    let options = Section::ALL.map(|section| (section.name(), Msg::Section(section)));
    let chosen = Section::ALL
        .iter()
        .position(|section| *section == screen.section)
        .unwrap_or(0);
    let row = Rect::new(at.x + x + 3, at.y, at.w.saturating_sub(x + 3), 1);
    choice(&options, chosen, false, look, (row, look.bg), parts);
    if frame.size == Size::Small {
        let label = if screen.now.window_only {
            "This window"
        } else {
            "All windows"
        };
        let cells = width(label) + 2;
        let mut out = Paint::new();
        out.text(1, 0, label, on(look.muted, look.bg));
        parts.push((
            Rect::new((at.x + at.w).saturating_sub(cells), at.y, cells, 1),
            hover(out.done(), look.hover)
                .key("window-only")
                .on_click(Msg::WindowOnly(!screen.now.window_only))
                .role("switch"),
        ));
    }
}

fn gallery(
    screen: &Screen,
    look: &Palette,
    frame: &Frame,
    parts: &mut Parts,
) -> Option<(u16, u16)> {
    let bg = look.bg;
    let caret = field(
        &screen.search,
        "Search themes and settings",
        "❯ ",
        look,
        (frame.search, look.raised, bg),
        parts,
    );
    let filters = Filter::ALL.map(|filter| (filter.name(), Msg::Filter(filter)));
    let chosen = Filter::ALL
        .iter()
        .position(|filter| *filter == screen.filter)
        .unwrap_or(0);
    choice(&filters, chosen, false, look, (frame.filters, bg), parts);
    let caret = screen.dialog.is_none().then_some(caret);
    if screen.gallery.is_none() {
        return caret;
    }
    let settings = screen.settings();
    let themes = screen.themes();
    let spot = screen.spot();
    found_settings(&settings, spot.as_ref(), look, frame.body, parts);
    if frame.stage.is_none() {
        let cells = frame.body.w.saturating_sub(2).min(36);
        let row = Rect::new(frame.body.x + 2, frame.search.y + 1, cells, 1);
        panes_switch(screen, look, bg, row, parts);
    }
    let grid = frame.grid(settings.len(), themes.len());
    if themes.is_empty() {
        if screen.search.is_empty() && !screen.server.has_borders() {
            say(OLDER, screen.restart, look, frame.body, parts);
        } else if settings.is_empty() {
            let y = frame.body.y + frame.body.h / 3;
            let (what, how) = if screen.search.is_empty() {
                ("No favorites yet", "^F on a theme makes it one")
            } else {
                ("Nothing found", "Esc clears the search")
            };
            let mut out = Paint::new();
            let center = |text: &str| frame.body.w.saturating_sub(width(text)) / 2;
            out.text(center(what), 0, what, on(look.muted, bg).bold());
            out.text(center(how), 1, how, on(look.faint, bg));
            parts.push((Rect::new(frame.body.x, y, frame.body.w, 2), out.done()));
        }
        return caret;
    }
    let first = top(screen, &grid);
    for (at, cells) in grid.visible(first) {
        // No cut rows, but for one that would be the only one.
        if cells.h < frame.card.1 + RING && cells.y > frame.body.y + Frame::found(settings.len()) {
            break;
        }
        let entry = themes[at];
        let chosen = spot == Some(Spot::Theme(at));
        let mini = Mini::of(entry, &screen.now.changes);
        let card = draw_card(screen, look, frame, (at, entry, &mini), chosen);
        parts.push((cells, card));
        let brought = screen.brings(&entry.name);
        let over = (!brought.is_empty()).then_some(Over {
            stack: brought,
            whole: true,
        });
        sharp_card(screen, &mini, (cells, frame.card), over, parts);
    }
    let area = Rect::new(
        frame.body.x + frame.body.w - 1,
        frame.body.y,
        1,
        frame.body.h,
    );
    scrollbar(
        grid.rows(),
        first,
        grid.shown_rows(),
        (look.line, bg),
        area,
        parts,
    );
    caret
}

fn found_settings(
    settings: &[usize],
    spot: Option<&Spot>,
    look: &Palette,
    at: Rect,
    parts: &mut Parts,
) {
    for (row, setting) in (0..at.h).zip(settings) {
        let chosen = spot == Some(&Spot::Setting(usize::from(row)));
        let bg = if chosen { look.selected } else { look.bg };
        let mut out = Paint::new();
        out.fill(Rect::new(0, 0, at.w - 1, 1), bg);
        if chosen {
            out.text(0, 0, "▌", on(look.accent, bg));
        }
        let x = out.text(2, 0, "Borders", on(look.muted, bg));
        let x = out.text(x + 1, 0, "›", on(look.faint, bg));
        out.text(x + 1, 0, SETTINGS[*setting].0, on(look.fg, bg));
        parts.push((
            Rect::new(at.x, at.y + row, at.w - 1, 1),
            hover(out.done(), if chosen { bg } else { look.hover })
                .key(format!("setting-{setting}"))
                .on_click(Msg::Setting(usize::from(row)))
                .role("option"),
        ));
    }
}

/// `mini` in pixels over the cells it is painted at, where the window draws pictures itself.
fn sharp(screen: &Screen, mini: &Mini, at: Rect, parts: &mut Parts) {
    if let Some(draw) = screen.pictures.of(mini, (at.w, at.h), None) {
        parts.push((at, Element::picture(draw)));
    }
}

/// The same over the card with its ring at `cells`, which may be cut below, as `look` leaves it.
fn sharp_card(
    screen: &Screen,
    mini: &Mini,
    (cells, size): (Rect, (u16, u16)),
    look: Option<Over<'_>>,
    parts: &mut Parts,
) {
    let high = size.1.min(cells.h.saturating_sub(1));
    if let Some(draw) = screen.pictures.of(mini, size, look) {
        let at = Rect::new(cells.x + 1, cells.y + 1, size.0, high);
        parts.push((at, Element::picture(draw)));
    }
}

/// The package that a card's theme or effect came in, from `x` to `end` behind its name:
/// several may each have an "Evening".
fn came_with(out: &mut Paint, (x, end, y): (u16, u16, u16), package: Option<&str>, look: &Palette) {
    if let Some(package) = package
        && x + LEAST_PACKAGE < end
    {
        out.text_to(x, y, end, &format!("{package} "), on(look.faint, look.bg));
    }
}

fn draw_card(
    screen: &Screen,
    look: &Palette,
    frame: &Frame,
    (at, entry, mini): (usize, &Entry, &Mini),
    chosen: bool,
) -> Element<Msg> {
    let bg = look.bg;
    let (w, h) = frame.card;
    let mut out = Paint::new();
    // Without the focus the ring is there in the ground's color, for the pointer to show.
    let still = on(bg, bg);
    ring(
        &mut out,
        Rect::new(0, 0, w + RING, h + RING),
        if chosen { look.accent } else { bg },
        bg,
    );
    mini.draw(&mut out, Rect::new(1, 1, w, h));
    // The name is in the ring's lower side, right below the card.
    let y = h + 1;
    let mut end = w;
    for (is, mark, color) in [
        (entry.animated || entry.effects, "✦", look.muted),
        (screen.is_favorite(&entry.name), "★", look.warn),
    ] {
        if is {
            end = out.text_before(end, y, &format!(" {mark} "), on(color, bg));
        }
    }
    let mut x = 1;
    if screen.is_kept(entry) {
        x = out.text(x, y, " ●", on(look.accent, bg));
    }
    let name = on(if chosen { look.fg } else { look.muted }, bg);
    let x = out.text_to(
        x,
        y,
        end,
        &format!(" {} ", title(entry)),
        if chosen { name.bold() } else { name },
    );
    came_with(&mut out, (x, end, y), screen.package(&entry.name), look);
    out.done()
        .hover(StateStyle::swap(still, on(look.line, bg)))
        .key(format!("theme-{}", entry.name))
        .on_click(Msg::Theme(at))
        .on_double_click(Msg::Use(at))
        .on_scroll(Msg::Scroll)
        .role("option")
}

/// Say why a section has nothing to show.
fn say(what: &str, how: &str, look: &Palette, body: Rect, parts: &mut Parts) {
    let bg = look.bg;
    let cells = body.w.saturating_sub(4);
    let title = wrap(what, cells);
    let below = few(title.len()) + 1;
    let more = wrap(how, cells.min(60));
    let high = below + few(more.len());
    let y = body.y + body.h.saturating_sub(high) / 3;
    let mut out = Paint::new();
    let center = |text: &str| body.w.saturating_sub(width(text)) / 2;
    for (row, line) in (0..).zip(title) {
        out.text(center(&line), row, line, on(look.fg, bg).bold());
    }
    for (row, line) in (below..).zip(more) {
        out.text(center(&line), row, line, on(look.muted, bg));
    }
    parts.push((Rect::new(body.x, y, body.w, high), out.done()));
}

/// The switch of whether panes use the theme's colors, in one row.
fn panes_switch(screen: &Screen, look: &Palette, under: Rgb, at: Rect, parts: &mut Parts) {
    if !screen.server.is_whole() {
        return;
    }
    let is_on = screen.panes();
    let mut out = Paint::new();
    let x = switch(&mut out, 0, 0, is_on, look, under);
    let color = if is_on { look.fg } else { look.muted };
    out.text_to(
        x + 1,
        0,
        at.w,
        "Panes use the theme's colors",
        on(color, under),
    );
    out.text_before(at.w, 0, "^B", on(look.faint, under));
    parts.push((
        at,
        hover(out.done(), look.hover)
            .key("panes")
            .on_click(Msg::Panes(!is_on))
            .role("switch"),
    ));
}

/// The look on show, large, with what there is to say about it and to do with it.
fn stage(screen: &Screen, look: &Palette, at: Rect, size: Size, parts: &mut Parts) {
    let bg = look.raised;
    let inside = Rect::new(at.x + 2, at.y + 1, at.w - 4, at.h.saturating_sub(2));
    let (Some(mini), Some(entry)) = (screen.mini(), screen.chosen()) else {
        return;
    };
    let mut some = actions(screen, entry);
    let places = arrange_block(&some, inside.w);
    let below = places.last().map_or(0, |(_, y, _)| y + 1);
    // Below it: the name, what there is to say, and the colors.
    let room = inside.h.saturating_sub(below + few(SHOWN.len()) + 8);
    let high = if size == Size::Wide {
        room.clamp(15, 17)
    } else {
        let more = u16::from(entry.animated || entry.effects);
        inside.h.saturating_sub(below + 9 + more).clamp(6, 10)
    };
    let mut out = Paint::new();
    mini.draw(&mut out, Rect::new(0, 0, inside.w, high));
    let window = Rect::new(inside.x, inside.y, inside.w, high);
    let colors = screen
        .editor
        .as_ref()
        .map_or(&entry.colors, |editor| &editor.colors);
    // Among the borders it is a row of theirs.
    let switched = screen.section == Section::Themes;
    let mut y = high + 2;
    if screen.section == Section::Effects {
        parts.push((inside, out.done()));
        sharp(screen, &mini, window, parts);
        let room = inside.h.saturating_sub(y + below + 1);
        let at = Rect::new(inside.x, inside.y + y, inside.w, room);
        effects::about(screen, look, at, parts);
        let row = Rect::new(inside.x, inside.y + inside.h - below, inside.w, below);
        place_buttons(&some, &places, look, row, parts);
        return;
    }
    name_line(&mut out, y, inside.w, (screen, entry), look);
    y += 1;
    let about = if entry.name.is_empty() {
        "What your configuration file names"
    } else {
        entry.description.as_str()
    };
    if !about.is_empty() {
        out.text_to(0, y, inside.w, about, on(look.muted, bg));
        y += 1;
    }
    if let Some(what) = specials(screen, entry) {
        out.text_to(0, y, inside.w, &what, on(look.accent, bg));
        y += 1;
    }
    y += 1;
    let last = inside.h.saturating_sub(below + 1);
    // Without the list of sections the choice of windows is here.
    let windows = if size == Size::Medium { 2 } else { 0 };
    if screen.editor.is_some() {
        // They are all beside it.
    } else if y + few(SHOWN.len()) + windows <= last {
        for role in SHOWN {
            role_line(&mut out, y, inside.w, role, colors, look);
            y += 1;
        }
    } else if y < last {
        swatches(&mut out, y, inside.w, colors, bg);
        y += 1;
    }
    parts.push((inside, out.done()));
    sharp(screen, &mini, window, parts);
    if switched {
        let row = Rect::new(inside.x, inside.y + high, inside.w, 1);
        panes_switch(screen, look, bg, row, parts);
    }
    if size == Size::Medium && y + 2 <= last {
        let options = [
            ("All windows", Msg::WindowOnly(false)),
            ("This window", Msg::WindowOnly(true)),
        ];
        let row = Rect::new(inside.x, inside.y + y + 1, inside.w, 1);
        let only = usize::from(screen.now.window_only);
        choice(&options, only, false, look, (row, bg), parts);
    }
    if screen.busy {
        some.truncate(1);
    }
    let row = Rect::new(
        inside.x,
        inside.y + inside.h.saturating_sub(below),
        inside.w,
        below,
    );
    place_buttons(&some, &places, look, row, parts);
}

/// The name of a theme, marked when it is the kept one, and whose it is.
fn name_line(out: &mut Paint, y: u16, w: u16, (screen, entry): (&Screen, &Entry), look: &Palette) {
    let bg = look.raised;
    let x = if screen.is_kept(entry) {
        out.text(0, y, "● ", on(look.accent, bg))
    } else {
        0
    };
    let kind = if entry.name.is_empty() {
        ""
    } else if entry.own {
        "yours"
    } else if let Some(package) = screen.package(&entry.name) {
        titled(out, y, (x, w), (&title(entry), Some(package)), look);
        return;
    } else {
        "built in"
    };
    let end = out.text_before(w, y, kind, on(look.faint, bg));
    out.text_to(
        x,
        y,
        end.saturating_sub(1),
        &title(entry),
        on(look.fg, bg).bold(),
    );
}

/// A name from `x` to `w`, and behind it the package it came in.
fn titled(
    out: &mut Paint,
    y: u16,
    (x, w): (u16, u16),
    (title, package): (&str, Option<&str>),
    look: &Palette,
) {
    let bg = look.raised;
    let end = out.text_to(x, y, w, title, on(look.fg, bg).bold());
    if let Some(package) = package
        && end + LEAST_PACKAGE < w
    {
        let from = fit(&format!("from {package}"), w - end - 2);
        out.text_before(w, y, &from, on(look.faint, bg));
    }
}

/// What a theme has besides colors.
fn specials(screen: &Screen, entry: &Entry) -> Option<String> {
    let brought: Vec<String> = screen
        .brings(&entry.name)
        .iter()
        .map(|one| super::effects::title_of(&one.shader, one.preset.as_deref()))
        .collect();
    if brought.is_empty() {
        let what = if entry.animated {
            "✦ Borders that move"
        } else {
            "✦ Has effects"
        };
        return (entry.animated || entry.effects).then(|| what.to_owned());
    }
    let brought = brought.join(", ");
    Some(if screen.has_its_effects() {
        let no_shaders = screen.effects.asked && !screen.effects.possible();
        let place = if no_shaders { " in Bterm" } else { "" };
        format!("✦ Effects{place}: {brought}")
    } else {
        format!("✦ Your own effects, not {brought}")
    })
}

/// The colors that say most about a look.
const SHOWN: [Role; 8] = [
    Role::Ground,
    Role::Text,
    Role::Selection,
    Role::Cursor,
    Role::Border,
    Role::QuietBorder,
    Role::BarText,
    Role::Tab,
];

/// A color with its name, and how well it can be read.
fn role_line(out: &mut Paint, y: u16, cells: u16, role: Role, colors: &Colors, look: &Palette) {
    let bg = look.raised;
    if let Ok(color) = Rgb::from_hex(role.of(colors)) {
        tile(out, Rect::new(0, y, 3, 1), color, bg);
    }
    out.text(5, y, role.name(), on(look.muted, bg));
    if let Some((ratio, enough)) = role.contrast(colors) {
        let (word, _) = readability(ratio);
        let color = if enough { look.muted } else { look.bad };
        out.text_before(cells, y, word, on(color, bg));
    }
}

/// `color` as a tile over `under`. One that is almost the same gets edges.
fn tile(out: &mut Paint, at: Rect, color: Rgb, under: Rgb) {
    out.fill(at, color);
    if color.contrast_ratio(under) < 1.15 {
        let edge = on(mix(readable(color), color, 0.3), color);
        for y in at.y..at.y + at.h {
            out.text(at.x, y, "▏", edge);
            out.text(at.x + at.w - 1, y, "▕", edge);
        }
    }
}

fn swatches(out: &mut Paint, y: u16, cells: u16, colors: &Colors, bg: Rgb) {
    let wide = cells / 8;
    for (x, role) in (0..).step_by(usize::from(wide)).zip(SHOWN) {
        if let Ok(color) = Rgb::from_hex(role.of(colors)) {
            tile(out, Rect::new(x, y, wide - 1, 1), color, bg);
        }
    }
}

/// The buttons for the look on show, the one Enter presses first.
fn actions(screen: &Screen, entry: &Entry) -> Vec<Button<Msg>> {
    if screen.busy {
        return vec![Button::new("One moment…", "", Msg::Nothing)];
    }
    if screen.editor.is_some() {
        let mut some = vec![Button::new("Save", "^S", Msg::Do(Command::Save)).primary()];
        if screen.can(Command::Fix) {
            some.push(Button::new("Make readable", "^F", Msg::Do(Command::Fix)));
        }
        some.push(Button::new(
            "Cancel",
            "esc",
            Msg::Key("esc".to_owned(), NONE),
        ));
        return some;
    }
    let mut some = vec![Button::new("Use this look", "⏎", Msg::Do(Command::Keep)).primary()];
    if screen.section == Section::Effects {
        some.extend(effects::actions(screen));
        return some;
    }
    if screen.section == Section::Borders {
        if screen.can(Command::Reset) {
            some.push(Button::new(
                "All as the theme has it",
                "^R",
                Msg::Do(Command::Reset),
            ));
        }
        return some;
    }
    if screen.can(Command::Reset) {
        let label = if screen.has_its_effects() {
            "With my effects"
        } else {
            "With its effects"
        };
        some.push(Button::new(label, "^R", Msg::Do(Command::Reset)));
    }
    if screen.can(Command::Favorite) {
        let label = if screen.is_favorite(&entry.name) {
            "★ Favorite"
        } else {
            "☆ Favorite"
        };
        some.push(Button::new(label, "^F", Msg::Do(Command::Favorite)));
    }
    if screen.can(Command::Edit) {
        let label = if entry.own { "Edit" } else { "Edit a copy" };
        some.push(Button::new(label, "^E", Msg::Do(Command::Edit)));
    }
    if screen.can(Command::Delete) {
        some.push(Button::new("Delete", "^X", Msg::Do(Command::Delete)));
    }
    some
}

const NONE: bmux_plugin::AttachInputModifiers = bmux_plugin::AttachInputModifiers {
    shift: false,
    alt: false,
    control: false,
    super_key: false,
    hyper: false,
    meta: false,
};

/// The settings of the borders, one below the other.
fn borders(
    screen: &Screen,
    look: &Palette,
    frame: &Frame,
    parts: &mut Parts,
) -> Option<(u16, u16)> {
    if !screen.server.has_borders() {
        say(OLDER, screen.restart, look, frame.body, parts);
        return None;
    }
    let bg = look.bg;
    let small = frame.size == Size::Small;
    // There is nothing to search in: the settings begin where the search is.
    let at = Rect::new(
        frame.body.x,
        frame.search.y + u16::from(!small),
        frame.body.w,
        (frame.body.y + frame.body.h).saturating_sub(frame.search.y + u16::from(!small)),
    );
    let bottom = at.y + at.h;
    let values = Rect::new(at.x + LABEL, at.y, at.w.saturating_sub(LABEL), at.h);
    let rows = screen.rows();
    let picker = if screen.picking.is_some() { 7 } else { 0 };
    let across = tile_rows(values.w);
    let plain = u16::try_from(rows.len()).unwrap_or(7);
    let tiled = at.h >= plain * 2 + across * 4 + picker;
    let styles = if at.h >= plain * 2 + across * 5 + picker {
        across * 5 - 1
    } else if tiled {
        across * 4
    } else {
        flow(values.w).last().map_or(1, |(_, y, _)| y + 1)
    };
    let gap = u16::from(at.h >= plain * 2 + styles + picker);
    let mut y = at.y;
    let mut caret = None;
    for row in rows {
        let high = if *row == Row::Style { styles } else { 1 };
        if y + high > bottom {
            break;
        }
        let focused = screen.row == *row && screen.picking.is_none();
        let mut out = Paint::new();
        if focused {
            out.text(0, 0, "▌", on(look.accent, bg));
        }
        let color = if focused { look.fg } else { look.muted };
        let label = on(color, bg);
        out.text(2, 0, row.name(), if focused { label.bold() } else { label });
        parts.push((
            Rect::new(at.x, y, LABEL, 1),
            hover(out.done(), look.hover)
                .key(format!("row-{}", row.name()))
                .on_click(Msg::Row(*row)),
        ));
        let cells = Rect::new(values.x, y, values.w, high);
        draw_row(screen, look, *row, (cells, tiled, focused), parts);
        y += high + gap;
        if screen.picking.is_some() && screen.row == *row {
            let cells = Rect::new(values.x, y, values.w.min(56), picker.min(bottom - y));
            caret = draw_picker(screen, look, (cells, bg), parts);
            y += picker + gap;
        }
    }
    // Where there is no stage, what is left shows the look.
    if frame.stage.is_none()
        && bottom >= y + 4
        && let Some(mini) = screen.mini()
    {
        let mut out = Paint::new();
        let high = (bottom - y).min(8);
        mini.draw(&mut out, Rect::new(0, 0, at.w, high));
        let window = Rect::new(at.x, y, at.w, high);
        parts.push((window, out.done()));
        sharp(screen, &mini, window, parts);
    }
    caret
}

fn draw_row(
    screen: &Screen,
    look: &Palette,
    row: Row,
    (at, tiled, focused): (Rect, bool, bool),
    parts: &mut Parts,
) {
    let bg = look.bg;
    match row {
        Row::Pane => {
            let options = Pane::ALL.map(|pane| (pane.name(), Msg::Pane(pane)));
            let chosen = Pane::ALL.iter().position(|pane| *pane == screen.pane);
            choice(
                &options,
                chosen.unwrap_or(0),
                focused,
                look,
                (at, bg),
                parts,
            );
        }
        Row::Style if tiled => style_tiles(screen, look, at, focused, parts),
        Row::Style => style_names(screen, look, at, focused, parts),
        Row::Color | Row::From | Row::To => color_row(screen, look, row, (at, focused), parts),
        Row::Gradient => {
            let options = [
                ("Theme's own", Msg::Gradient(0)),
                ("None", Msg::Gradient(1)),
                ("My colors", Msg::Gradient(2)),
            ];
            let used = choice(&options, screen.gradient(), focused, look, (at, bg), parts);
            let line = screen.line();
            if let (Ok(from), Ok(to)) = (
                Rgb::from_hex(&line.gradient_from),
                Rgb::from_hex(&line.gradient_to),
            ) {
                let cells = at.w.saturating_sub(used + 2).min(20);
                let mut out = Paint::new();
                out.colored(
                    0,
                    0,
                    '━',
                    (0..cells).map(|x| {
                        let part = f64::from(x) / f64::from(cells.max(2) - 1);
                        on(mix(to, from, part), bg)
                    }),
                );
                parts.push((Rect::new(at.x + used + 2, at.y, cells, 1), out.done()));
            }
        }
        Row::Axis => {
            let axis = screen.line().gradient_axis;
            let options: Vec<_> = AXES
                .iter()
                .enumerate()
                .map(|(at, (_, name))| (*name, Msg::Axis(at)))
                .collect();
            let chosen = AXES.iter().position(|(name, _)| *name == axis);
            choice(
                &options,
                chosen.unwrap_or(0),
                focused,
                look,
                (at, bg),
                parts,
            );
        }
        Row::Inside => {
            let options = [
                ("Theme's colors", Msg::Panes(true)),
                ("Terminal's own", Msg::Panes(false)),
            ];
            let chosen = usize::from(!screen.panes());
            choice(&options, chosen, focused, look, (at, bg), parts);
        }
    }
}

const TILE: u16 = 11;

const fn tile_rows(cells: u16) -> u16 {
    let across = if cells / TILE == 0 { 1 } else { cells / TILE };
    (few(STYLES.len()) + 1).div_ceil(across)
}

/// Every style as a small pane in the color on show.
fn style_tiles(screen: &Screen, look: &Palette, at: Rect, focused: bool, parts: &mut Parts) {
    let grid = Grid::new(
        Rect::new(at.x, at.y, at.w / TILE * TILE, at.h + 1),
        // With a free row between them, if there is one.
        (TILE, (at.h + 1) / tile_rows(at.w)),
        STYLES.len() + 1,
    );
    let line = screen.line();
    let own = screen.chosen().map_or_else(Line::default, |entry| {
        screen.pane.line(&entry.borders).clone()
    });
    for (index, cells) in grid.visible(0) {
        let chosen = index == screen.style();
        let (name, style) = match index.checked_sub(1).and_then(|at| STYLES.get(at)) {
            Some((style, name, _)) => (*name, (*style).to_owned()),
            None => ("Theme", own.style.clone()),
        };
        let sample = Line {
            style,
            ..line.clone()
        };
        let bg = if chosen { look.selected } else { look.bg };
        let mut out = Paint::new();
        out.fill(Rect::new(0, 0, TILE - 1, 4), bg);
        let pane = Rect::new(1, 0, TILE - 3, 3);
        if sample.style == "none" {
            // A pane that only its ground shows.
            out.fill(pane, look.line);
        }
        frame(&mut out, pane, &sample, bg);
        let label = match (chosen, focused) {
            (true, true) => on(look.on_accent, look.accent).bold(),
            (true, false) => on(look.fg, bg).bold(),
            (false, _) => on(look.muted, bg),
        };
        out.text(
            0,
            3,
            bmux_plugin_ui_kit::text::centered(name, TILE - 1),
            label,
        );
        parts.push((
            cells,
            kept_hover(out.done(), if chosen { bg } else { look.hover }, &[label])
                .key(format!("style-{index}"))
                .on_click(Msg::Style(index.checked_sub(1)))
                .role("radio"),
        ));
    }
}

/// Where the names of the styles go in `cells` columns.
fn flow(cells: u16) -> Vec<(u16, u16, u16)> {
    let (mut x, mut y) = (0, 0);
    std::iter::once("Theme")
        .chain(STYLES.iter().map(|(_, name, _)| *name))
        .map(|name| {
            let wide = width(name) + 2;
            if x > 0 && x + wide > cells {
                x = 0;
                y += 1;
            }
            let at = (x, y, wide);
            x += wide;
            at
        })
        .collect()
}

fn style_names(screen: &Screen, look: &Palette, at: Rect, focused: bool, parts: &mut Parts) {
    let names = std::iter::once("Theme").chain(STYLES.iter().map(|(_, name, _)| *name));
    for (index, (name, (x, y, wide))) in names.zip(flow(at.w)).enumerate() {
        if y < at.h {
            let cells = Rect::new(at.x + x, at.y + y, wide, 1);
            let chosen = index == screen.style();
            // One of one: chosen, or no such place.
            let options = [(name, Msg::Style(index.checked_sub(1)))];
            let place = usize::from(!chosen);
            choice(&options, place, focused, look, (cells, look.bg), parts);
        }
    }
}

/// The colors of the theme, and a way to any other.
fn color_row(
    screen: &Screen,
    look: &Palette,
    row: Row,
    (at, focused): (Rect, bool),
    parts: &mut Parts,
) {
    let bg = look.bg;
    let chosen = screen.color_at(row);
    let mut x = 0;
    let mut lead = 0;
    if row == Row::Color {
        lead = 1;
        let options = [("Theme's own", Msg::Color(row, None))];
        let place = usize::from(chosen != Some(0));
        x = choice(&options, place, focused, look, (at, bg), parts) + 1;
    }
    for (index, color) in screen.suggested().iter().enumerate() {
        let Ok(color) = Rgb::from_hex(color) else {
            continue;
        };
        if x + 4 > at.w {
            break;
        }
        parts.push((
            Rect::new(at.x + x, at.y, 4, 1),
            swatch(color, chosen == Some(index + lead), bg)
                .key(format!("color-{}-{index}", row.name()))
                .on_click(Msg::Color(row, Some(index))),
        ));
        x += 5;
    }
    let own = match (chosen, screen.color_of(row)) {
        (None, Some(color)) => Rgb::from_hex(color).ok(),
        _ => None,
    };
    if let Some(color) = own.filter(|_| x + 4 <= at.w) {
        parts.push((
            Rect::new(at.x + x, at.y, 4, 1),
            swatch(color, true, bg)
                .key(format!("picked-{}", row.name()))
                .on_click(Msg::Pick(row)),
        ));
        x += 5;
    }
    let options = [("Pick…", Msg::Pick(row))];
    let room = Rect::new(at.x + x, at.y, at.w.saturating_sub(x), 1);
    choice(&options, 1, focused, look, (room, bg), parts);
}

fn swatch(color: Rgb, chosen: bool, under: Rgb) -> Element<Msg> {
    let mut out = Paint::new();
    tile(&mut out, Rect::new(0, 0, 4, 1), color, under);
    if chosen {
        out.text(1, 0, "●", on(readable(color), color));
    }
    out.done().role("radio")
}

/// The color being picked: its name and three sliders.
fn draw_picker(
    screen: &Screen,
    look: &Palette,
    (at, under): (Rect, Rgb),
    parts: &mut Parts,
) -> Option<(u16, u16)> {
    let Picking {
        picker,
        part,
        typed,
        ..
    } = screen.picking.as_ref()?;
    if at.h == 0 {
        return None;
    }
    let color = picker.color();
    let mut out = Paint::new();
    out.fill(Rect::new(0, 0, 5, 1), color);
    let hex = if typed.is_empty() {
        color.to_hex()
    } else {
        typed.text().to_owned()
    };
    let style = on(look.fg, under);
    let end = out.text_to(
        7,
        0,
        at.w,
        &hex,
        if typed.is_empty() {
            style
        } else {
            style.bold()
        },
    );
    out.text_to(
        end + 2,
        0,
        at.w,
        "type #rrggbb, or move the sliders",
        on(look.faint, under),
    );
    parts.push((Rect::new(at.x, at.y, at.w, 1), out.done()));
    let above = if at.h >= 7 { 2 } else { 1 };
    let sliders = Rect::new(at.x, at.y + above, at.w, at.h - above);
    picker.draw(
        Some(*part),
        look,
        (sliders, under),
        Msg::PickAt,
        Msg::PickBy,
        parts,
    );
    (!typed.is_empty() && screen.dialog.is_none()).then_some((at.x + end, at.y))
}

/// The colors of the theme being edited.
fn draw_editor(
    screen: &Screen,
    editor: &Editor,
    look: &Palette,
    frame: &Frame,
    parts: &mut Parts,
) -> Option<(u16, u16)> {
    let bg = look.bg;
    let small = frame.size == Size::Small;
    let top = frame.search.y + u16::from(!small);
    let at = Rect::new(
        frame.body.x,
        top,
        frame.body.w,
        (frame.body.y + frame.body.h).saturating_sub(top),
    );
    let mut out = Paint::new();
    let what = if editor.base.own { "Edit" } else { "A copy of" };
    let x = out.text(0, 0, what, on(look.muted, bg));
    out.text_to(x + 1, 0, at.w, &title(&editor.base), on(look.fg, bg).bold());
    parts.push((Rect::new(at.x, at.y, at.w, 1), out.done()));
    let picker = if screen.picking.is_none() {
        0
    } else if at.h >= 24 {
        8
    } else {
        5
    };
    let above = if small { 1 } else { 2 };
    let list = Rect::new(
        at.x,
        at.y + above,
        at.w,
        at.h.saturating_sub(above + picker),
    );
    let count = Role::ALL.len();
    let size = if usize::from(list.h) >= count * 2 {
        2
    } else {
        1
    };
    for (y, index) in
        (0..list.h)
            .step_by(usize::from(size))
            .zip(window(editor.role, count, size, list.h))
    {
        let role = Role::ALL[index];
        let cells = Rect::new(list.x, list.y + y, list.w, 1);
        let chosen = index == editor.role;
        parts.push((cells, draw_role(editor, look, role, index, chosen, cells.w)));
    }
    if picker == 0 {
        return None;
    }
    let cells = Rect::new(
        at.x + 2,
        at.y + at.h - picker + 1,
        at.w.min(66) - 2,
        picker - 1,
    );
    draw_picker(screen, look, (cells, bg), parts)
}

fn draw_role(
    editor: &Editor,
    look: &Palette,
    role: Role,
    index: usize,
    chosen: bool,
    cells: u16,
) -> Element<Msg> {
    let bg = if chosen { look.selected } else { look.bg };
    let mut out = Paint::new();
    out.fill(Rect::new(0, 0, cells, 1), bg);
    if chosen {
        out.text(0, 0, "▌", on(look.accent, bg));
    }
    let value = role.of(&editor.colors);
    let color = Rgb::from_hex(value).ok();
    let square = color.map(|color| on(color, color));
    match color {
        Some(color) => tile(&mut out, Rect::new(2, 0, 4, 1), color, bg),
        None => {
            out.text(2, 0, "none", on(look.faint, bg));
        }
    }
    let name = on(if chosen { look.fg } else { look.muted }, bg);
    out.text(8, 0, role.name(), if chosen { name.bold() } else { name });
    if color.is_some() {
        out.text(23, 0, value.to_lowercase(), on(look.muted, bg));
    }
    if let Some((ratio, enough)) = role.contrast(&editor.colors) {
        let (word, _) = readability(ratio);
        let exact = format!("contrast {ratio:.1}, {word}");
        let said = if chosen && 32 + width(&exact) < cells {
            exact
        } else {
            word.to_owned()
        };
        let color = if enough { look.faint } else { look.bad };
        if 32 + width(&said) < cells {
            out.text_before(cells - 1, 0, &said, on(color, bg));
        } else if !enough {
            out.text_before(cells - 1, 0, "!", on(color, bg).bold());
        }
    }
    kept_hover(
        out.done(),
        if chosen { bg } else { look.hover },
        square.as_slice(),
    )
    .key(format!("role-{}", role.name()))
    .on_click(Msg::Role(index))
    .on_double_click(Msg::PickRole(index))
    .role("option")
}

/// Keys with what they do, each of which can be clicked, as many as fit.
fn hint_row(hints: &[(&str, &str, Msg)], look: &Palette, under: Rgb, at: Rect, parts: &mut Parts) {
    let mut x = 0;
    for (key, label, msg) in hints {
        let cells = width(key) + width(label) + 1;
        if x + cells > at.w {
            break;
        }
        let mut out = Paint::new();
        let end = out.text(0, 0, *key, on(look.fg, under));
        out.text(end + 1, 0, *label, on(look.faint, under));
        parts.push((
            Rect::new(at.x + x, at.y, cells, 1),
            hover(out.done(), look.hover)
                .key(format!("hint-{key}"))
                .on_click(msg.clone()),
        ));
        x += cells + 3;
    }
}

fn effect_hints(screen: &Screen, frame: &Frame) -> Vec<(&'static str, &'static str, Msg)> {
    let esc = Msg::Key("esc".to_owned(), NONE);
    let keep = ("⏎", "keep", Msg::Do(Command::Keep));
    let peek = ("^P", "peek", Msg::Do(Command::Hide));
    if screen.effects.tuning {
        return vec![
            keep,
            ("esc", "back", esc),
            ("←→", "change", Msg::Nothing),
            ("space", "on/off", Msg::Nothing),
            ("⌫", "take back", Msg::Nothing),
            ("shift ↑↓", "order", Msg::Nothing),
            peek,
        ];
    }
    let mut some = vec![keep, ("esc", "restore", esc)];
    if screen.effects.possible() && frame.stage.is_none() {
        some.extend([
            ("^A", "add", Msg::Effects(super::effects::Msg::Add)),
            ("^E", "adjust", Msg::Effects(super::effects::Msg::Tune)),
        ]);
    }
    some.extend([peek, ("tab", "borders", Msg::Section(Section::Borders))]);
    some
}

fn footer(screen: &Screen, look: &Palette, frame: &Frame, parts: &mut Parts) {
    let bg = look.bg;
    let at = frame.footer;
    if let Some((text, bad)) = &screen.notice {
        let mut out = Paint::new();
        let color = if *bad { look.bad } else { look.good };
        out.text(0, 0, fit(text, at.w), on(color, bg));
        parts.push((at, out.done()));
        return;
    }
    let act = |command| Msg::Do(command);
    let esc = || Msg::Key("esc".to_owned(), NONE);
    let hints: Vec<(&str, &str, Msg)> = if screen.picking.is_some() {
        vec![
            ("⏎", "done", act(Command::PickDone)),
            ("esc", "undo", esc()),
            ("←→", "change", Msg::Nothing),
            ("shift", "faster", Msg::Nothing),
        ]
    } else if screen.editor.is_some() {
        let mut some = vec![
            ("⏎", "pick color", Msg::Key("enter".to_owned(), NONE)),
            ("^S", "save", act(Command::Save)),
        ];
        if screen.can(Command::Fix) {
            some.push(("^F", "make readable", act(Command::Fix)));
        }
        some.extend([("esc", "back", esc()), ("^P", "peek", act(Command::Hide))]);
        some
    } else if screen.section == Section::Borders {
        vec![
            ("⏎", "keep", act(Command::Keep)),
            ("esc", "restore", esc()),
            ("←→", "change", Msg::Nothing),
            ("^P", "peek", act(Command::Hide)),
            ("tab", "themes", Msg::Section(Section::Themes)),
        ]
    } else if screen.section == Section::Effects {
        effect_hints(screen, frame)
    } else {
        let mut some = vec![("⏎", "keep", act(Command::Keep)), ("esc", "restore", esc())];
        if frame.stage.is_none() {
            some.extend([
                ("^F", "★", act(Command::Favorite)),
                ("^E", "edit", act(Command::Edit)),
            ]);
        }
        some.extend([
            ("^P", "peek", act(Command::Hide)),
            ("tab", "effects", Msg::Section(Section::Effects)),
            ("^L", "dark/light", Msg::Nothing),
        ]);
        some
    };
    hint_row(&hints, look, bg, at, parts);
}

fn draw_dialog(
    dialog: &Dialog,
    screen: &Screen,
    frame: &Frame,
    parts: &mut Parts,
) -> Option<(u16, u16)> {
    let look = &screen.look;
    let bg = look.raised;
    // What is under it is out of reach.
    parts.push((
        Rect::new(0, 0, frame.w, frame.h),
        Element::empty().fill().key("behind").on_click(Msg::No),
    ));
    let w = 52.min(frame.w - 2);
    let inside = w - 4;
    let text = wrap(&dialog.text, inside);
    let lines = u16::try_from(text.len()).unwrap_or(1);
    let input = if dialog.input.is_some() { 2 } else { 0 };
    let problem = wrap(dialog.problem.as_deref().unwrap_or_default(), inside);
    let problems = u16::try_from(problem.len()).unwrap_or(0);
    let h = (6 + lines + input + problems + u16::from(problems > 0)).min(frame.h);
    let at = Rect::new((frame.w - w) / 2, (frame.h - h) / 2, w, h);
    let mut out = Paint::new();
    out.fill(Rect::new(0, 0, w, h), bg);
    out.text_to(2, 1, w - 2, &dialog.title, on(look.fg, bg).bold());
    let mut y = 3;
    for line in text {
        out.text(2, y, line, on(look.muted, bg));
        y += 1;
    }
    for line in problem {
        out.text(2, y, line, on(look.bad, bg));
        y += 1;
    }
    parts.push((at, out.done().key("dialog").on_click(Msg::Nothing)));
    let caret = dialog.input.as_ref().map(|input| {
        let cells = Rect::new(at.x + 2, at.y + y + 1, inside, 1);
        field(input, "A name", "", look, (cells, look.hover, bg), parts)
    });
    let yes = Button::new(
        if screen.busy {
            "One moment…"
        } else {
            dialog.yes
        },
        "⏎",
        Msg::Yes,
    )
    .primary();
    let no = Button::new(
        if dialog.question == Question::Discard {
            "Go on"
        } else {
            "Cancel"
        },
        "esc",
        Msg::No,
    );
    let row = Rect::new(at.x + 2, at.y + h - 2, inside, 1);
    buttons(&[yes, no], look, row, parts);
    caret
}
