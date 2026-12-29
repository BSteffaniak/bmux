//! How the screen is drawn.

use std::hash::{Hash as _, Hasher as _};

use bmux_color::{Rgb, lighten};
use bmux_marketplace_plugin_api::marketplace_types::{InstalledPlugin, Listing, Repository};
use bmux_plugin::{BorderGlyphs, ExtensionRect as Rect, RenderOp, RenderStyle};
use bmux_plugin_ui::{Element, Layer, ViewCx};
use bmux_presentation_scene::{RenderStylePatch, StateStyle, scene::Anchor, scene::OverlayArea};

use super::look::{Palette, fit, monogram, on, paint, width, wrap};
use super::screen::{Dialog, Item, Line, Msg, Row, Screen, Tab, can_get};
use crate::show;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Where text starts beside a tile in the list.
const TEXT: u16 = 8;

type Span = (String, RenderStyle);
type Spans = Vec<Span>;

/// A plugin's name without the part all of bmux's own share.
pub fn name(name: &str) -> &str {
    name.strip_prefix("bmux ").unwrap_or(name)
}

/// Where the parts of the screen are, in its own cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub w: u16,
    pub h: u16,
    roomy: bool,
    tabs: u16,
    search: Rect,
    pub list: Rect,
    /// Beside the list, when there is room.
    pub details: Option<Rect>,
    /// Where the details go when they cover the list.
    body: Rect,
    /// The rows an item takes.
    pub item: u16,
}

impl Frame {
    pub fn of(cx: &ViewCx) -> Self {
        let (w, h) = if cx.width >= 104 && cx.height >= 30 {
            ((cx.width - 8).min(144), (cx.height - 4).min(48))
        } else {
            (cx.width, cx.height)
        };
        let roomy = h >= 26;
        let tabs = if roomy { 3 } else { 2 };
        let top = tabs + 2;
        let bottom = h.saturating_sub(3);
        let inner = w.saturating_sub(4);
        let body = Rect::new(2, top, inner, bottom.saturating_sub(top));
        let wide = w >= 88;
        let column = if wide { inner * 9 / 20 } else { inner };
        let field = if roomy { 3 } else { 1 };
        // The last column is the scrollbar's.
        let list = Rect::new(
            2,
            top + field,
            column.saturating_sub(1),
            bottom.saturating_sub(top + field),
        );
        let details = wide.then(|| {
            let x = 2 + column + 2;
            let gap = u16::from(roomy);
            Rect::new(
                x,
                top + gap,
                w.saturating_sub(x + 2),
                body.h.saturating_sub(gap),
            )
        });
        Self {
            w,
            h,
            roomy,
            tabs,
            search: Rect::new(2, top, column.saturating_sub(1), field),
            list,
            details,
            body,
            item: if roomy { 3 } else { 2 },
        }
    }

    pub const fn height(&self, row: &Row) -> u16 {
        match row {
            Row::Heading(_) if self.roomy => 2,
            Row::Heading(_) => 1,
            Row::Item(_) => self.item,
        }
    }

    const fn details_of(&self, screen: &Screen) -> Option<Rect> {
        match self.details {
            None if screen.reading => Some(self.body),
            details => details,
        }
    }
}

/// Ops painted at cells of one element.
#[derive(Default)]
struct Paint(Vec<RenderOp>);

impl Paint {
    fn fill(&mut self, rect: Rect, color: Rgb) {
        self.0.push(RenderOp::clear_rect(rect, on(color, color)));
    }

    /// Returns the column after the text.
    fn text(&mut self, x: u16, y: u16, text: impl Into<String>, style: RenderStyle) -> u16 {
        let text = text.into();
        let end = x + width(&text);
        if !text.is_empty() {
            self.0.push(RenderOp::text_run(x, y, text, style));
        }
        end
    }

    /// `spans` in at most `cells`.
    fn spans(&mut self, mut x: u16, y: u16, spans: &[Span], cells: u16) -> u16 {
        let end = x + cells;
        for (text, style) in spans {
            x = self.text(x, y, fit(text, end - x), *style);
            if x >= end {
                break;
            }
        }
        x
    }

    fn done(self) -> Element<Msg> {
        Element::canvas(self.0).fill()
    }
}

/// Everything under the pointer turns to `color`, except what is painted in
/// the styles `kept`.
fn hover(mut element: Element<Msg>, color: Rgb, kept: &[RenderStyle]) -> Element<Msg> {
    for style in kept {
        element = element.hover(StateStyle::swap(*style, *style));
    }
    element.hover(StateStyle::all(RenderStylePatch {
        bg: Some(paint(color)),
        ..RenderStylePatch::default()
    }))
}

type Placed = Vec<(Rect, Element<Msg>)>;

/// The screen for the space `cx`; nothing while it is closed.
pub fn draw(screen: &Screen, cx: &ViewCx) -> Element<Msg> {
    let frame = Frame::of(cx);
    if !screen.open || frame.w < 24 || frame.h < 10 {
        return Element::empty();
    }
    let look = if screen.dialog.is_some() {
        screen.look.faded()
    } else {
        screen.look
    };
    let mut parts = Placed::new();
    let mut back = Paint::default();
    back.0.push(RenderOp::border(
        Rect::new(0, 0, frame.w, frame.h),
        BorderGlyphs::rounded(),
        on(look.line, look.bg),
    ));
    parts.push((Rect::new(0, 0, frame.w, frame.h), back.done()));
    title(screen, &look, &frame, &mut parts);
    tabs(screen, &look, &frame, &mut parts);
    let details = frame.details_of(screen);
    let mut caret = None;
    if details != Some(frame.body) {
        caret = search(screen, &look, &frame, &mut parts);
        list(screen, &look, &frame, &mut parts);
    }
    if let Some(at) = details {
        draw_details(screen, &look, &frame, at, &mut parts);
    }
    footer(screen, &look, &frame, &mut parts);
    if let Some(dialog) = &screen.dialog {
        // What is under it is out of reach.
        parts.push((
            Rect::new(0, 0, frame.w, frame.h),
            Element::empty().fill().on_scroll(Msg::ScrollDialog),
        ));
        caret = draw_dialog(dialog, &screen.look, &frame, &mut parts);
    }
    let mut panel = Element::place(parts)
        .fill()
        .key("marketplace")
        .id("marketplace")
        .background(on(look.fg, look.bg))
        .role("dialog")
        .focusable();
    if let Some((x, y)) = caret {
        panel = panel.caret(x, y);
    }
    Element::layer(
        Layer::anchored("screen", Anchor::Center)
            // Over the bars too, where a small terminal has no room to spare.
            .area(OverlayArea::Viewport)
            .size(frame.w, frame.h)
            .layer(40)
            .modal(true)
            .opaque(true),
        panel,
    )
}

fn title(screen: &Screen, look: &Palette, frame: &Frame, parts: &mut Placed) {
    if screen.reading && frame.details.is_none() {
        let mut back = Paint::default();
        back.text(0, 0, " ‹ Back ", on(look.accent, look.bg).bold());
        parts.push((
            Rect::new(1, 1, 8, 1),
            hover(back.done(), look.hover, &[])
                .key("back")
                .on_activate(Msg::Back)
                .role("button"),
        ));
    }
    let mut out = Paint::default();
    let end = frame.w.saturating_sub(4);
    let start = if screen.reading && frame.details.is_none() {
        10
    } else {
        1
    };
    let mut x = out.text(start, 0, "◆ ", on(look.accent, look.bg));
    x = out.text(x, 0, "Plugins", on(look.fg, look.bg).bold());
    let machine = screen.data.as_ref().map_or("", |data| &data.machine);
    if !machine.is_empty() && end > x + 12 {
        let machine = fit(&format!("  on {machine}"), end.saturating_sub(x + 4));
        x = out.text(x, 0, machine, on(look.faint, look.bg));
    }
    if screen.checking {
        let text = format!("{} Reading repositories", spinner(screen.beat));
        let at = end.saturating_sub(width(&text) + 1);
        if at > x + 2 {
            out.text(at, 0, text, on(look.muted, look.bg));
        }
    }
    parts.push((Rect::new(1, 1, frame.w - 2, 1), out.done()));
    let mut close = Paint::default();
    close.text(0, 0, " ✕ ", on(look.muted, look.bg));
    parts.push((
        Rect::new(frame.w - 5, 1, 3, 1),
        hover(close.done(), look.hover, &[])
            .key("close")
            .on_activate(Msg::Close)
            .role("button"),
    ));
}

fn tabs(screen: &Screen, look: &Palette, frame: &Frame, parts: &mut Placed) {
    let rule = "─".repeat(usize::from(frame.w - 4));
    let mut line = Paint::default();
    line.text(0, 0, rule, on(look.line, look.bg));
    parts.push((Rect::new(2, frame.tabs + 1, frame.w - 4, 1), line.done()));
    let short = frame.w < 60;
    // Below that, only the title of the tab that is shown fits whole.
    let letters = if frame.w < 42 { 4 } else { usize::MAX };
    let mut x = 2;
    for tab in Tab::ALL {
        let (count, attention) = screen.count(tab);
        let shown = tab == screen.tab;
        let mut title = match tab {
            Tab::Repositories if short => "Repos",
            tab => tab.title(),
        };
        if !shown {
            title = title.get(..letters).unwrap_or(title);
        }
        let label = if shown {
            on(look.fg, look.bg).bold()
        } else {
            on(look.muted, look.bg)
        };
        let number = if attention {
            on(look.warn, look.bg).bold()
        } else {
            on(look.faint, look.bg)
        };
        let counted = count > 0 && (shown || attention || !short);
        let count = if counted {
            format!(" {count}")
        } else {
            String::new()
        };
        let cells = width(title) + width(&count) + 2;
        let mut out = Paint::default();
        let end = out.text(1, 0, title, label);
        out.text(end, 0, count, number);
        if shown {
            let bar = "━".repeat(usize::from(cells));
            out.text(0, 1, bar, on(look.accent, look.bg));
        }
        parts.push((
            Rect::new(x, frame.tabs, cells, 2),
            hover(out.done(), if shown { look.bg } else { look.hover }, &[])
                .key(format!("tab-{}", tab.title()))
                .on_click(Msg::Tab(tab))
                .role("tab"),
        ));
        x += cells + if short { 0 } else { 2 };
    }
}

/// A one-line field; returns the caret's cell.
fn field(
    text: &bmux_text_edit::TextEditBuffer,
    hint: &str,
    icon: &str,
    look: &Palette,
    (at, bg, under): (Rect, Rgb, Rgb),
    parts: &mut Placed,
) -> (u16, u16) {
    let mut out = Paint::default();
    let y = at.h / 2;
    out.fill(Rect::new(0, y, at.w, 1), bg);
    if at.h == 3 {
        let edge = on(bg, under);
        out.text(0, 0, "▄".repeat(usize::from(at.w)), edge);
        out.text(0, 2, "▀".repeat(usize::from(at.w)), edge);
    }
    let start = out.text(2, y, icon, on(look.accent, bg));
    let cells = at.w.saturating_sub(start + 2);
    let shown = text.line_viewport(usize::from(cells));
    if text.is_empty() {
        out.text(start, y, fit(hint, cells), on(look.faint, bg));
    } else {
        out.text(start, y, shown.text, on(look.fg, bg));
    }
    parts.push((at, out.done()));
    let column = u16::try_from(shown.cursor_col).unwrap_or(cells).min(cells);
    (at.x + start + column, at.y + y)
}

fn search(
    screen: &Screen,
    look: &Palette,
    frame: &Frame,
    parts: &mut Placed,
) -> Option<(u16, u16)> {
    let hint = match screen.tab {
        Tab::Repositories => "Type to search repositories",
        _ => "Type to search, or paste a link",
    };
    let place = (frame.search, look.raised, look.bg);
    let caret = field(&screen.search, hint, "❯ ", look, place, parts);
    screen.dialog.is_none().then_some(caret)
}

fn list(screen: &Screen, look: &Palette, frame: &Frame, parts: &mut Placed) {
    let rows = screen.rows();
    let area = frame.list;
    parts.push((
        Rect::new(area.x, area.y, area.w + 1, area.h),
        Element::empty().fill().key("list").on_scroll(Msg::Scroll),
    ));
    if rows.is_empty() {
        return nothing(screen, look, area, parts);
    }
    let cursor = screen.cursor(&rows);
    let top = screen.top(&rows, frame);
    let mut y = 0;
    for (index, row) in rows.iter().enumerate().skip(top) {
        let left = area.h.saturating_sub(y);
        if left == 0 {
            break;
        }
        let tall = frame.height(row);
        // Half a row at the end is still a hint that there is more.
        let at = Rect::new(area.x, area.y + y, area.w, tall.min(left));
        let element = match row {
            Row::Heading(text) => {
                let mut out = Paint::default();
                let style = on(look.accent, look.bg).bold();
                out.text(2, tall - 1, text.to_uppercase(), style);
                out.done().key(format!("heading-{text}"))
            }
            Row::Item(item) => draw_item(screen, look, frame, item, cursor == Some(index)),
        };
        parts.push((at, element));
        y += tall;
    }
    scrollbar(
        (rows.len(), top, frame),
        &rows,
        look,
        Rect::new(area.x + area.w, area.y, 1, area.h),
        parts,
    );
}

fn scrollbar(
    (count, top, frame): (usize, usize, &Frame),
    rows: &[Row],
    look: &Palette,
    at: Rect,
    parts: &mut Placed,
) {
    let cells = |rows: &[Row]| -> u32 { rows.iter().map(|row| u32::from(frame.height(row))).sum() };
    let (all, before) = (cells(rows), cells(&rows[..top.min(count)]));
    thumb(all, before, on(look.line, look.bg), at, parts);
}

/// Where a part of `all` lines starting at `before` is, along `at`.
fn thumb(all: u32, before: u32, style: RenderStyle, at: Rect, parts: &mut Placed) {
    let view = u32::from(at.h);
    if all <= view || view == 0 {
        return;
    }
    let size = (view * view / all).max(1);
    let start = (before * (view - size))
        .div_ceil(all - view)
        .min(view - size);
    let mut out = Paint::default();
    for y in start..start + size {
        out.text(0, u16::try_from(y).unwrap_or(0), "▐", style);
    }
    parts.push((at, out.done()));
}

fn nothing(screen: &Screen, look: &Palette, area: Rect, parts: &mut Placed) {
    let mut out = Paint::default();
    let (mark, mark_color, text) = match &screen.problem {
        Some(problem) => ("!", look.bad, problem.clone()),
        None if screen.data.is_none() => (
            spinner(screen.beat),
            look.accent,
            "Reading the plugins".to_owned(),
        ),
        None if !screen.search.is_empty() => {
            let text = format!("Nothing matches \"{}\"", screen.search.text().trim());
            ("○", look.faint, text)
        }
        None if screen.tab == Tab::Updates => {
            ("✓", look.good, "Everything is up to date".to_owned())
        }
        None => {
            let text = "Paste a link to a plugin, or add a repository in the Repositories tab.";
            ("○", look.faint, text.to_owned())
        }
    };
    let y = area.h / 3;
    let center = |text: &str| (area.w.saturating_sub(width(text))) / 2;
    out.text(center(mark), y, mark, on(mark_color, look.bg).bold());
    for (line, y) in wrap(&text, area.w.saturating_sub(4)).iter().zip(y + 2..) {
        out.text(center(line), y, line, on(look.muted, look.bg));
    }
    parts.push((area, out.done()));
}

/// What an item's row says.
struct Entry {
    tile: (String, Rgb, Rgb),
    name: Span,
    about: String,
    status: (String, Rgb),
}

fn status(screen: &Screen, look: &Palette, plugin: &Listing) -> (String, Rgb) {
    if plugin.bundled {
        return ("built in".to_owned(), look.faint);
    }
    let here = screen.installed_from(plugin);
    if here.is_some_and(|here| here.problem.is_some()) {
        return ("! needs a look".to_owned(), look.bad);
    }
    match (&plugin.installed, &plugin.unavailable) {
        _ if plugin.update_available => (format!("↑ {}", plugin.version), look.warn),
        (Some(_), _) if here.is_some() => ("✓ installed".to_owned(), look.good),
        (Some(_), _) => ("installed from elsewhere".to_owned(), look.muted),
        (None, Some(_)) => ("not available".to_owned(), look.faint),
        (None, None) if screen.offered_twice(plugin) => {
            (format!("from {}", plugin.repository_name), look.faint)
        }
        (None, None) => (plugin.download_bytes.map_or_default(show::size), look.faint),
    }
}

fn repository_name(repository: &Repository) -> &str {
    repository.name.as_deref().unwrap_or(&repository.location)
}

fn repository_status(look: &Palette, repository: &Repository) -> (String, Rgb) {
    if repository.key_change.is_some() {
        ("! new key".to_owned(), look.warn)
    } else if repository.problem.is_some() {
        ("! needs a look".to_owned(), look.bad)
    } else if repository.fingerprint.is_none() {
        ("not signed".to_owned(), look.warn)
    } else {
        ("signed".to_owned(), look.good)
    }
}

fn entry(screen: &Screen, look: &Palette, item: &Item) -> Entry {
    let fg = on(look.fg, look.bg).bold();
    let action = |mark: &str, name: String, about: String| Entry {
        tile: (mark.to_owned(), look.raised, look.accent),
        name: (name, on(look.accent, look.bg).bold()),
        about,
        status: (String::new(), look.faint),
    };
    let tile = |id: &str, name: &str| {
        let (bg, text) = look.tile(id);
        (monogram(name), bg, text)
    };
    let plugins = screen.data.iter().flat_map(|data| &data.plugins);
    match item {
        Item::UpdateAll => action(
            "↑",
            "Update everything".to_owned(),
            format!("{} plugins have a newer version", screen.updates()),
        ),
        Item::Featured => {
            let missing = plugins
                .filter(|plugin| plugin.featured && can_get(plugin) && plugin.installed.is_none())
                .map(|plugin| name(&plugin.name))
                .collect::<Vec<_>>();
            action(
                "★",
                match missing.len() {
                    1 => "Install the featured plugin".to_owned(),
                    count => format!("Install all {count}"),
                },
                missing.join(", "),
            )
        }
        Item::AddRepository => action(
            "+",
            "Add a repository".to_owned(),
            "Get plugins from somebody else".to_owned(),
        ),
        Item::Link(Some(link)) => action("↓", "Install from this link".to_owned(), link.clone()),
        Item::Link(None) => action(
            "↓",
            "Install from a link".to_owned(),
            "A GitHub project, an address or a file".to_owned(),
        ),
        Item::Unlisted(id) => Entry {
            tile: tile(id, id.rsplit('.').next().unwrap_or(id)),
            name: (id.clone(), fg),
            about: "No repository offers it, so it gets no updates".to_owned(),
            status: ("✓ installed".to_owned(), look.good),
        },
        Item::Repository(id) => {
            let Some(repository) = screen.repository(id) else {
                return action("", String::new(), String::new());
            };
            let shown = repository_name(repository);
            Entry {
                tile: tile(id, shown),
                name: (shown.to_owned(), fg),
                about: repository.location.clone(),
                status: repository_status(look, repository),
            }
        }
        Item::Plugin { .. } => {
            let Some(plugin) = screen.plugin(item) else {
                return action("", String::new(), String::new());
            };
            let shown = name(&plugin.name);
            let quiet = plugin.unavailable.is_some() && plugin.installed.is_none();
            Entry {
                tile: tile(&plugin.plugin_id, shown),
                name: (
                    shown.to_owned(),
                    if quiet {
                        on(look.muted, look.bg).bold()
                    } else {
                        fg
                    },
                ),
                about: plugin.description.clone(),
                status: status(screen, look, plugin),
            }
        }
    }
}

fn draw_item(
    screen: &Screen,
    look: &Palette,
    frame: &Frame,
    item: &Item,
    chosen: bool,
) -> Element<Msg> {
    let entry = entry(screen, look, item);
    let bg = if chosen { look.selected } else { look.bg };
    let cells = frame.list.w;
    let mut out = Paint::default();
    out.fill(Rect::new(0, 0, cells, frame.item), bg);
    if chosen {
        for y in 0..frame.item {
            out.text(0, y, "▌", on(look.accent, bg));
        }
    }
    let (letters, tile, text) = if screen.marked.contains(item) {
        ("✓".to_owned(), look.accent, look.on_accent)
    } else {
        entry.tile
    };
    let row = frame.item - 2;
    let face = on(text, tile).bold();
    if frame.item == 3 {
        out.text(2, 0, "▄▄▄▄", on(tile, bg));
        out.text(2, 2, "▀▀▀▀", on(tile, bg));
    }
    out.text(2, row, centered(&letters, 4), face);
    let (state, color) = entry.status;
    let end = cells.saturating_sub(2);
    let at = end.saturating_sub(width(&state));
    let (shown, style) = entry.name;
    out.text(
        TEXT,
        row,
        fit(&shown, at.saturating_sub(TEXT + 2)),
        style.background(paint(bg)),
    );
    out.text(at, row, state, on(color, bg));
    let about = fit(&entry.about, end.saturating_sub(TEXT));
    out.text(TEXT, row + 1, about, on(look.muted, bg));
    let mut hash = std::hash::DefaultHasher::new();
    format!("{item:?}").hash(&mut hash);
    hover(out.done(), if chosen { bg } else { look.hover }, &[face])
        .key(format!("item-{:x}", hash.finish()))
        .on_click(Msg::Go(item.clone()))
        .on_double_click(Msg::Open(item.clone()))
        .on_right_click(Msg::Mark(item.clone()))
        .on_scroll(Msg::Scroll)
        .role("option")
}

fn centered(text: &str, cells: u16) -> String {
    let left = cells.saturating_sub(width(text)) / 2;
    let right = cells.saturating_sub(width(text) + left);
    let space = |cells| " ".repeat(usize::from(cells));
    format!("{}{text}{}", space(left), space(right))
}

struct Details {
    tile: (String, Rgb, Rgb),
    title: String,
    under: String,
    status: (String, Rgb),
    buttons: Vec<Button>,
    body: Vec<Spans>,
}

struct Button {
    label: String,
    key: &'static str,
    primary: bool,
    msg: Msg,
}

/// Paragraphs and facts, wrapped to `cells`.
struct Prose<'a> {
    look: &'a Palette,
    bg: Rgb,
    cells: u16,
    lines: Vec<Spans>,
}

impl<'a> Prose<'a> {
    const fn new(look: &'a Palette, bg: Rgb, cells: u16) -> Self {
        Self {
            look,
            bg,
            cells,
            lines: Vec::new(),
        }
    }

    fn gap(&mut self) {
        if self.lines.last().is_some_and(|line| !line.is_empty()) {
            self.lines.push(Vec::new());
        }
    }

    fn text(&mut self, text: &str, color: Rgb) {
        let style = on(color, self.bg);
        let lines = wrap(text, self.cells);
        self.lines
            .extend(lines.into_iter().map(|line| vec![(line, style)]));
    }

    fn heading(&mut self, text: &str) {
        self.gap();
        let style = on(self.look.fg, self.bg).bold();
        self.lines.push(vec![(text.to_owned(), style)]);
    }

    /// `text` after `mark`, and lined up under itself.
    fn marked(&mut self, mark: &str, color: Rgb, text: &str, text_color: Rgb) {
        let indent = width(mark);
        for (index, line) in wrap(text, self.cells.saturating_sub(indent))
            .into_iter()
            .enumerate()
        {
            let mark = if index == 0 {
                mark.to_owned()
            } else {
                " ".repeat(usize::from(indent))
            };
            self.lines.push(vec![
                (mark, on(color, self.bg)),
                (line, on(text_color, self.bg)),
            ]);
        }
    }

    fn fact(&mut self, what: &str, value: &str) {
        let (faint, fg) = (self.look.faint, self.look.fg);
        self.marked(&format!("{what:<11}"), faint, value, fg);
    }
}

fn details(screen: &Screen, look: &Palette, item: &Item, cells: u16) -> Details {
    let entry = entry(screen, look, item);
    let mut prose = Prose::new(look, look.raised, cells);
    let mut title = entry.name.0;
    let mut under = String::new();
    match item {
        Item::Plugin { .. } => {
            if let Some(plugin) = screen.plugin(item) {
                name(&plugin.name).clone_into(&mut title);
                under = format!("{}  by {}", plugin.version, plugin.publisher);
                about_plugin(screen, plugin, &mut prose);
            }
        }
        Item::Unlisted(id) => {
            prose.text(
                "No configured repository offers this plugin, so it gets no updates.",
                look.fg,
            );
            if let Some(here) = screen.installed(id) {
                under = here.version.clone().unwrap_or_default();
                about_installed(here, &mut prose);
            }
        }
        Item::Repository(id) => {
            if let Some(repository) = screen.repository(id) {
                under.clone_from(&repository.location);
                about_repository(repository, &mut prose);
            }
        }
        Item::AddRepository => {
            prose.text(
                "Anyone can publish plugins: on a website, in the releases of a GitHub project, \
                 or in a folder. You see who signs a repository before anything is taken from it.",
                look.fg,
            );
            prose.gap();
            for (what, how) in [
                ("Website", "https://example.org/plugins"),
                ("GitHub", "github:OWNER/REPO"),
                ("Folder", "/path/on/the/server"),
            ] {
                prose.fact(what, how);
            }
        }
        Item::Link(_) => {
            prose.text(
                "A plugin needs no repository: its files are enough. You see what is there \
                 before anything is installed, and its updates come from the same place.",
                look.fg,
            );
            prose.gap();
            for (what, how) in [
                ("GitHub", "github:OWNER/REPO"),
                ("Website", "https://example.org/plugin.so"),
                ("File", "/path/on/the/server"),
            ] {
                prose.fact(what, how);
            }
        }
        Item::Featured | Item::UpdateAll => {
            about_several(screen, *item == Item::UpdateAll, &mut prose);
        }
    }
    Details {
        tile: entry.tile,
        title,
        under,
        status: entry.status,
        buttons: buttons(screen, item),
        body: prose.lines,
    }
}

/// The plugins that are updated or, being featured, installed together.
fn about_several(screen: &Screen, update: bool, prose: &mut Prose<'_>) {
    let (look, cells) = (prose.look, prose.cells);
    let some = screen.data.iter().flat_map(|data| &data.plugins);
    for plugin in some.filter(|plugin| {
        can_get(plugin) && plugin.update_available == update && (update || plugin.featured)
    }) {
        let (bg, text) = look.tile(&plugin.plugin_id);
        let shown = name(&plugin.name);
        let mut line = vec![
            (centered(&monogram(shown), 4), on(text, bg).bold()),
            (format!("  {shown}"), on(look.fg, look.raised).bold()),
        ];
        if let Some(here) = plugin.installed.as_ref().filter(|_| update) {
            let change = format!("  {} → {}", here.version, plugin.version);
            line.push((change, on(look.muted, look.raised)));
        }
        prose.gap();
        prose.lines.push(line);
        if !update {
            let start = prose.lines.len();
            prose.cells = cells.saturating_sub(6);
            prose.text(&plugin.description, look.muted);
            prose.cells = cells;
            for line in &mut prose.lines[start..] {
                line.insert(0, ("      ".to_owned(), on(look.fg, look.raised)));
            }
        }
    }
}

fn buttons(screen: &Screen, item: &Item) -> Vec<Button> {
    let mut buttons = Vec::new();
    if let Some((label, ask)) = screen.primary(item) {
        buttons.push(Button {
            label: label.to_owned(),
            key: if screen.marked.is_empty() { "⏎" } else { "" },
            primary: true,
            msg: Msg::Do(ask),
        });
    }
    if screen.plugin(item).is_some_and(can_get) {
        let marked = screen.marked.contains(item);
        buttons.push(Button {
            label: if marked { "Selected" } else { "Select" }.to_owned(),
            key: "space",
            primary: false,
            msg: Msg::Mark(item.clone()),
        });
    }
    let others = screen.others(item).into_iter();
    buttons.extend(others.map(|(label, key, ask)| Button {
        label,
        key,
        primary: false,
        msg: Msg::Do(ask),
    }));
    buttons
}

fn about_installed(here: &InstalledPlugin, prose: &mut Prose<'_>) {
    let look = prose.look;
    if let Some(problem) = &here.problem {
        prose.gap();
        prose.marked("! ", look.bad, problem, look.bad);
    }
}

fn about_plugin(screen: &Screen, plugin: &Listing, prose: &mut Prose<'_>) {
    let look = prose.look;
    prose.text(&plugin.description, look.fg);
    if let Some(here) = screen.installed_from(plugin) {
        about_installed(here, prose);
    }
    if let Some(reason) = plugin.unavailable.as_ref().filter(|_| !plugin.bundled) {
        prose.gap();
        prose.marked("! ", look.warn, reason, look.warn);
    }
    prose.gap();
    if let Some(here) = &plugin.installed {
        prose.fact("Installed", &here.version);
    }
    prose.fact("Runs", show::parts(&plugin.parts));
    prose.fact(
        "Changes",
        if plugin.live_reload {
            "at once, without restarting bmux"
        } else {
            "when bmux restarts"
        },
    );
    if let Some(bytes) = plugin.download_bytes {
        prose.fact("Download", &show::size(bytes));
    }
    prose.fact("From", &plugin.repository_name);
    if plugin.third_party {
        prose.marked("           ", look.warn, "not run by bmux", look.warn);
    }
    prose.fact("Id", &plugin.plugin_id);
    if plugin.versions.len() > 1 {
        prose.fact("Versions", &plugin.versions.join(", "));
    }
    for (what, list) in [
        ("Asks for", &plugin.capabilities),
        ("May also use", &plugin.optional_capabilities),
    ] {
        if !list.is_empty() {
            prose.heading(what);
            for capability in list {
                prose.marked("• ", look.accent, capability, look.muted);
            }
        }
    }
    for (what, required) in [("Needs", true), ("Works with", false)] {
        let mut some = plugin
            .dependencies
            .iter()
            .filter(|other| other.required == required)
            .peekable();
        if some.peek().is_some() {
            prose.heading(what);
        }
        for other in some {
            let text = format!("{} {}", other.id, other.version_req);
            prose.marked("• ", look.accent, &text, look.muted);
        }
    }
    if !plugin.bundled {
        prose.gap();
        prose.text(show::meaning(&plugin.parts), look.faint);
    }
}

fn about_repository(repository: &Repository, prose: &mut Prose<'_>) {
    let look = prose.look;
    prose.text(
        repository.description.as_deref().unwrap_or_default(),
        look.fg,
    );
    if let Some(change) = &repository.key_change {
        prose.gap();
        let [what, meaning] = show::key_change(repository, change);
        prose.marked("! ", look.warn, &what, look.warn);
        prose.text(&meaning, look.muted);
        prose.text(
            "Nothing is installed from it until you approve the new key.",
            look.muted,
        );
    }
    if let Some(problem) = &repository.problem {
        prose.gap();
        prose.marked("! ", look.bad, problem, look.bad);
    }
    prose.gap();
    prose.fact(
        "Run by",
        if repository.third_party {
            "somebody else, not bmux"
        } else {
            "bmux"
        },
    );
    prose.fact(
        "Signed by",
        repository.fingerprint.as_deref().unwrap_or("nobody"),
    );
    prose.gap();
    prose.text(show::SIGNATURE, look.faint);
}

/// Where each button goes: its column and row.
fn arrange(buttons: &[Button], cells: u16) -> Vec<(u16, u16, u16)> {
    let (mut x, mut y) = (0, 0);
    buttons
        .iter()
        .map(|button| {
            let key = if button.key.is_empty() {
                0
            } else {
                width(button.key) + 2
            };
            let wide = (width(&button.label) + 4 + key).min(cells);
            if x > 0 && x + wide > cells {
                x = 0;
                y += 2;
            }
            let at = (x, y, wide);
            x += wide + 2;
            at
        })
        .collect()
}

fn draw_button(button: &Button, look: &Palette, focused: bool) -> Element<Msg> {
    let (fg, bg, key) = if focused {
        (look.on_accent, look.accent, look.on_accent)
    } else {
        (look.fg, look.line, look.muted)
    };
    let label = on(fg, bg).bold();
    let mut out = Paint::default();
    let mut x = out.text(0, 0, format!("  {}  ", button.label), label);
    if !button.key.is_empty() {
        x = out.text(x, 0, format!("{}  ", button.key), on(key, bg));
    }
    debug_assert!(x > 0);
    hover(out.done(), lighten(bg, 0.14), &[])
        .on_activate(button.msg.clone())
        .role("button")
}

/// The rows of the details' head for `count` rows of buttons.
const fn head(frame: &Frame, buttons: u16) -> u16 {
    let title = if frame.roomy { 7 } else { 2 };
    title + if buttons == 0 { 0 } else { buttons + 1 }
}

const fn padded(frame: &Frame, at: Rect) -> Rect {
    let top = if frame.roomy { 1 } else { 0 };
    Rect::new(
        at.x + 2,
        at.y + top,
        at.w.saturating_sub(4),
        at.h.saturating_sub(top),
    )
}

fn draw_details(screen: &Screen, look: &Palette, frame: &Frame, at: Rect, parts: &mut Placed) {
    let bg = look.raised;
    let mut back = Paint::default();
    back.fill(Rect::new(0, 0, at.w, at.h), bg);
    parts.push((at, back.done().key("details").on_scroll(Msg::ScrollDetails)));
    let Some(item) = screen.at() else { return };
    let inside = padded(frame, at);
    let details = details(screen, look, &item, inside.w);
    let mut out = Paint::default();
    let (state, color) = &details.status;
    let title = on(look.fg, bg).bold();
    if frame.roomy {
        let (letters, square, text) = &details.tile;
        let edge = on(*square, bg);
        out.text(0, 0, "▄".repeat(8), edge);
        out.fill(Rect::new(0, 1, 8, 3), *square);
        out.text(0, 2, centered(letters, 8), on(*text, *square).bold());
        out.text(0, 4, "▀".repeat(8), edge);
        let cells = inside.w.saturating_sub(11);
        out.text(11, 1, fit(&details.title, cells), title);
        out.text(11, 2, fit(&details.under, cells), on(look.muted, bg));
        out.text(11, 3, fit(state, cells), on(*color, bg));
    } else {
        let end = inside.w.saturating_sub(width(state));
        let shown = fit(&details.title, end.saturating_sub(2));
        out.text(0, 0, shown, title);
        out.text(end, 0, state, on(*color, bg));
        out.text(0, 1, fit(&details.under, inside.w), on(look.muted, bg));
    }
    parts.push((inside, out.done()));
    let places = arrange(&details.buttons, inside.w);
    let start = inside.y + head(frame, 0);
    for (button, (x, y, wide)) in details.buttons.iter().zip(&places) {
        if start + y < inside.bottom() {
            parts.push((
                Rect::new(inside.x + x, start + y, *wide, 1),
                draw_button(button, look, button.primary && screen.marked.is_empty()),
            ));
        }
    }
    let taken = head(frame, places.last().map_or(0, |(_, y, _)| y + 1));
    let body = Rect::new(
        inside.x,
        inside.y + taken,
        inside.w,
        inside.h.saturating_sub(taken),
    );
    prose(&details.body, screen.details_top, bg, look, body, parts);
}

/// Lines from `top` on, with a scrollbar beside them.
fn prose(lines: &[Spans], top: usize, bg: Rgb, look: &Palette, at: Rect, parts: &mut Placed) {
    let mut out = Paint::default();
    let top = top.min(lines.len().saturating_sub(usize::from(at.h)));
    for (line, y) in lines.iter().skip(top).zip(0..at.h) {
        out.spans(0, y, line, at.w);
    }
    parts.push((at, out.done()));
    let count = |lines: usize| u32::try_from(lines).unwrap_or(u32::MAX);
    let bar = Rect::new(at.x + at.w + 1, at.y, 1, at.h);
    thumb(
        count(lines.len()),
        count(top),
        on(look.line, bg),
        bar,
        parts,
    );
}

/// How far the details scroll.
pub fn details_last_top(screen: &Screen, cx: &ViewCx) -> usize {
    let frame = Frame::of(cx);
    let (Some(at), Some(item)) = (frame.details_of(screen), screen.at()) else {
        return 0;
    };
    let inside = padded(&frame, at);
    let details = details(screen, &screen.look, &item, inside.w);
    let buttons = arrange(&details.buttons, inside.w);
    let taken = head(&frame, buttons.last().map_or(0, |(_, y, _)| y + 1));
    let shown = usize::from(inside.h.saturating_sub(taken));
    details.body.len().saturating_sub(shown)
}

const fn spinner(beat: usize) -> &'static str {
    SPINNER[beat % SPINNER.len()]
}

fn footer(screen: &Screen, look: &Palette, frame: &Frame, parts: &mut Placed) {
    let cells = frame.w - 4;
    let mut out = Paint::default();
    let rule = |cells: u16, line: &str| line.repeat(usize::from(cells));
    out.text(0, 0, rule(cells, "─"), on(look.line, look.bg));
    let mut end = cells;
    if !screen.marked.is_empty() {
        let pill = format!(" {} selected ", screen.marked.len());
        end = cells.saturating_sub(width(&pill));
        out.text(end, 1, pill, on(look.on_accent, look.accent).bold());
        end = end.saturating_sub(2);
    }
    if let Some(work) = &screen.work {
        let mut text = format!("{} {}", spinner(screen.beat), work.activity);
        if work.download_bytes > 0 {
            let done = work.downloaded.min(work.download_bytes);
            let bar = u64::from(cells) * done / work.download_bytes;
            let bar = u16::try_from(bar).unwrap_or(cells);
            out.text(0, 0, rule(bar, "━"), on(look.accent, look.bg));
            let of = format!(
                "  {} of {}",
                show::size(done),
                show::size(work.download_bytes)
            );
            text = fit(&text, end.saturating_sub(width(&of)));
            text.push_str(&of);
        }
        out.text(0, 1, fit(&text, end), on(look.fg, look.bg));
    } else if let Some(notice) = &screen.notice {
        out.text(0, 1, fit(notice, end), on(look.warn, look.bg));
    } else {
        let mut x = 0;
        for (key, what) in hints(screen, frame) {
            let wide = width(key) + 1 + width(&what);
            if x + wide > end {
                break;
            }
            x = out.text(x, 1, key, on(look.fg, look.bg).bold());
            x = out.text(x + 1, 1, what, on(look.faint, look.bg)) + 3;
        }
    }
    parts.push((Rect::new(2, frame.h - 3, cells, 2), out.done()));
}

fn hints(screen: &Screen, frame: &Frame) -> Vec<(&'static str, String)> {
    let mut hints = Vec::new();
    let marked = screen.marked.len();
    let item = screen.at();
    if marked > 0 {
        hints.push(("⏎", format!("install {marked} selected")));
        hints.push(("space", "select".to_owned()));
        hints.push(("esc", "select none".to_owned()));
    } else {
        let primary = item.as_ref().and_then(|item| screen.primary(item));
        if frame.details.is_none() && !screen.reading {
            hints.push(("⏎", "open".to_owned()));
        } else if let Some((label, _)) = primary {
            hints.push(("⏎", label.to_lowercase()));
        }
        if item
            .as_ref()
            .and_then(|item| screen.plugin(item))
            .is_some_and(can_get)
        {
            hints.push(("space", "select".to_owned()));
        }
        hints.push(if screen.reading {
            ("esc", "back".to_owned())
        } else if screen.search.is_empty() {
            ("esc", "close".to_owned())
        } else {
            ("esc", "clear search".to_owned())
        });
    }
    hints.push(("↑↓", "move".to_owned()));
    hints.push(("tab", "next tab".to_owned()));
    if frame.details.is_some() {
        hints.push(("shift+↑↓", "scroll details".to_owned()));
    }
    hints.push(("ctrl+l", "install from a link".to_owned()));
    hints.push(("ctrl+r", "refresh".to_owned()));
    hints
}

/// The size of a dialog and the text in it.
struct Card<'a> {
    at: Rect,
    lines: Vec<Spans>,
    shown: u16,
    dialog: &'a Dialog,
}

fn card<'a>(dialog: &'a Dialog, look: &Palette, frame: &Frame) -> Card<'a> {
    let margin = if frame.w >= 60 { 8 } else { 2 };
    let w = frame.w.saturating_sub(margin).min(80);
    let mut prose = Prose::new(look, look.raised, w.saturating_sub(6));
    for line in &dialog.lines {
        dialog_line(line, &mut prose);
    }
    let lines = prose.lines;
    let around = 6 + if dialog.input.is_some() { 2 } else { 0 };
    let all = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let shown = all.min(frame.h.saturating_sub(around + 2));
    let h = shown + around;
    Card {
        at: Rect::new((frame.w - w) / 2, (frame.h.saturating_sub(h)) / 2, w, h),
        lines,
        shown,
        dialog,
    }
}

fn dialog_line(line: &Line, prose: &mut Prose<'_>) {
    let look = prose.look;
    let bg = prose.bg;
    match line {
        Line::Gap => prose.gap(),
        Line::Heading(text) => prose.heading(text),
        Line::Text(text) => prose.text(text, look.fg),
        Line::Muted(text) => prose.text(text, look.muted),
        Line::About(text) => prose.marked("      ", bg, text, look.muted),
        Line::Good(text) => prose.marked("✓ ", look.good, text, look.fg),
        Line::Warn(text) => prose.marked("! ", look.warn, text, look.warn),
        Line::Bad(text) => prose.marked("✕ ", look.bad, text, look.bad),
        Line::Plugin { id, name, what } => {
            let (tile, text) = look.tile(id);
            let room = prose.cells.saturating_sub(width(name) + 8);
            prose.lines.push(vec![
                (centered(&monogram(name), 4), on(text, tile).bold()),
                (format!("  {name}"), on(look.fg, bg).bold()),
                (format!("  {}", fit(what, room)), on(look.muted, bg)),
            ]);
        }
        Line::Shortcut { keys, action } => prose.lines.push(vec![
            ("  ".to_owned(), on(look.fg, bg)),
            (format!(" {keys} "), on(look.fg, look.line).bold()),
            (format!("  {action}"), on(look.muted, bg)),
        ]),
    }
}

/// How far a dialog's text scrolls.
pub fn dialog_last_top(dialog: &Dialog, cx: &ViewCx) -> usize {
    let card = card(dialog, &Palette::default(), &Frame::of(cx));
    card.lines.len().saturating_sub(usize::from(card.shown))
}

fn draw_dialog(
    dialog: &Dialog,
    look: &Palette,
    frame: &Frame,
    parts: &mut Placed,
) -> Option<(u16, u16)> {
    let card = card(dialog, look, frame);
    let (at, bg) = (card.at, look.raised);
    let edge = if dialog.careful {
        look.warn
    } else {
        look.accent
    };
    let mut out = Paint::default();
    out.fill(Rect::new(0, 0, at.w, at.h), bg);
    out.0.push(RenderOp::border(
        Rect::new(0, 0, at.w, at.h),
        BorderGlyphs::rounded(),
        on(edge, bg),
    ));
    let heading = fit(&dialog.title, at.w.saturating_sub(6));
    out.text(3, 1, heading, on(look.fg, bg).bold());
    parts.push((at, out.done().key("card").on_scroll(Msg::ScrollDialog)));
    let text = Rect::new(at.x + 3, at.y + 3, at.w.saturating_sub(6), card.shown);
    prose(&card.lines, card.dialog.top, bg, look, text, parts);
    let caret = dialog.input.as_ref().map(|(input, hint)| {
        let at = Rect::new(text.x, text.bottom() + 1, text.w, 1);
        field(input, hint, "❯ ", look, (at, look.bg, bg), parts)
    });
    let mut buttons = Vec::new();
    let no = if dialog.yes.is_some() { "Cancel" } else { "OK" };
    let on_yes = dialog.on_yes && dialog.yes.is_some();
    buttons.push((
        !on_yes,
        Button {
            label: no.to_owned(),
            key: if dialog.yes.is_some() { "esc" } else { "⏎" },
            primary: false,
            msg: Msg::No,
        },
    ));
    if let Some(yes) = &dialog.yes {
        buttons.push((
            on_yes,
            Button {
                label: yes.clone(),
                key: if on_yes { "⏎" } else { "y" },
                primary: true,
                msg: Msg::Yes,
            },
        ));
    }
    let mut x = at.right().saturating_sub(3);
    for (focused, button) in buttons.iter().rev() {
        let wide = width(&button.label) + 6 + width(button.key);
        x = x.saturating_sub(wide).max(at.x + 1);
        parts.push((
            Rect::new(x, at.bottom() - 2, wide.min(at.w - 2), 1),
            draw_button(button, look, *focused),
        ));
        x = x.saturating_sub(2);
    }
    caret
}
