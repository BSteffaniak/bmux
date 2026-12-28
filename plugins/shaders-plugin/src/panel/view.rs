//! How the panel is drawn.

use bmux_color::Rgb;
use bmux_plugin::surface::PluginSurfaceCursor;
use bmux_plugin::{
    AttachPointerButton, AttachPointerPhase, ExtensionRect as Rect, RenderOp, RenderStyle,
};
use bmux_plugin_ui::{Element, ViewCx};
use bmux_presentation_scene::{RenderStylePatch, StateStyle};
use bmux_shaders_plugin_api::shaders_types::{AnimationMode, Entry, ParameterKind};

use super::knob::{self, Part};
use super::look::{Palette, fit, on, paint, width};
use super::screen::{MotionRow, Msg, Overlay, Pane, Row, Screen};

/// Cells of a parameter's name.
const NAME: u16 = 16;
/// Cells of its value.
const VALUE: u16 = 8;

/// Where the parts of the panel are, in its own cells.
pub struct Frame {
    w: u16,
    h: u16,
    /// Each pane, its title in the first row.
    panes: Vec<(Pane, Rect)>,
}

impl Frame {
    pub fn of(screen: &Screen, cx: &ViewCx) -> Self {
        let (w, h) = (cx.width, cx.height);
        // The heading above, a line of keys below.
        let area = bmux_tui::geometry::Rect::new(0, 2, w, h.saturating_sub(3));
        let mut layout = screen.layout.borrow_mut();
        let panes = layout
            .arrange_in(area)
            .panels
            .iter()
            .map(|placed| {
                let at = placed.rect;
                (placed.key, Rect::new(at.x, at.y, at.width, at.height))
            })
            .collect();
        drop(layout);
        Self { w, h, panes }
    }

    /// The rows below a pane's title.
    pub fn body(&self, pane: Pane) -> Option<Rect> {
        let (_, at) = self.panes.iter().find(|(one, _)| *one == pane)?;
        (at.h > 1).then(|| Rect::new(at.x, at.y + 1, at.w, at.h - 1))
    }
}

type Placed = Vec<(Rect, Element<Msg>)>;

/// Text painted along one row.
struct Line {
    ops: Vec<RenderOp>,
    x: u16,
    w: u16,
}

impl Line {
    const fn new(w: u16) -> Self {
        Self {
            ops: Vec::new(),
            x: 0,
            w,
        }
    }

    fn text(&mut self, text: &str, style: RenderStyle) {
        let text = fit(text, self.w.saturating_sub(self.x));
        let end = self.x + width(&text);
        if !text.is_empty() {
            self.ops.push(RenderOp::text_run(self.x, 0, text, style));
        }
        self.x = end;
    }

    const fn at(&mut self, x: u16) {
        self.x = x;
    }

    /// Text that ends where the row does.
    fn right(&mut self, text: &str, style: RenderStyle) {
        let start = self.w.saturating_sub(width(text));
        if start > self.x {
            self.x = start;
            self.text(text, style);
        }
    }

    fn done(self) -> Element<Msg> {
        Element::canvas(self.ops).fill()
    }
}

fn hover(element: Element<Msg>, color: Rgb) -> Element<Msg> {
    element.hover(StateStyle::all(RenderStylePatch {
        bg: Some(paint(color)),
        ..RenderStylePatch::default()
    }))
}

fn button(text: &str, key: &str, msg: Msg, look: &Palette) -> Element<Msg> {
    let mut line = Line::new(width(text));
    line.text(text, on(look.muted, look.bg));
    hover(line.done(), look.hover)
        .key(key.to_owned())
        .on_activate(msg)
        .role("button")
}

pub fn draw(screen: &Screen, cx: &ViewCx) -> Element<Msg> {
    let frame = Frame::of(screen, cx);
    let look = &screen.look;
    if !screen.open || frame.w < 12 || frame.h < 5 {
        return Element::empty();
    }
    let mut parts = Placed::new();
    heading(screen, &frame, &mut parts);
    if screen.window().is_none() {
        nobody(screen, &frame, &mut parts);
    } else if let Some(overlay) = &screen.overlay {
        draw_overlay(screen, overlay, &frame, &mut parts);
    } else {
        for (pane, at) in &frame.panes {
            title(screen, *pane, *at, &mut parts);
        }
        stack(screen, &frame, &mut parts);
        parameters(screen, &frame, &mut parts);
        motion(screen, &frame, &mut parts);
    }
    footer(screen, &frame, &mut parts);
    Element::place(parts)
        .fill()
        .key("shaders")
        .id("shaders")
        .background(on(look.fg, look.bg))
        .role("dialog")
        .focusable()
}

fn heading(screen: &Screen, frame: &Frame, parts: &mut Placed) {
    let look = &screen.look;
    let mut line = Line::new(frame.w.saturating_sub(4));
    line.text(" ◆ ", on(look.accent, look.bg));
    line.text("Shaders", on(look.fg, look.bg).bold());
    if let Some(report) = screen.report() {
        let us: u32 = report
            .entries
            .iter()
            .flat_map(|entry| &entry.passes)
            .map(|pass| pass.gpu_us)
            .sum();
        if us > 0 {
            let cost = format!("  {:.2} ms", f64::from(us) / 1_000.0);
            line.text(&cost, on(look.muted, look.bg));
        }
        let (text, color) = if report.on {
            ("on ", look.good)
        } else {
            ("off ", look.bad)
        };
        line.right(text, on(color, look.bg));
    }
    parts.push((
        Rect::new(0, 0, frame.w.saturating_sub(4), 1),
        hover(line.done(), look.hover)
            .key("all")
            .on_activate(Msg::All)
            .tooltip("switch all shaders on or off"),
    ));
    parts.push((
        Rect::new(frame.w.saturating_sub(4), 0, 3, 1),
        button(" ✕ ", "close", Msg::Close, look),
    ));
    if let Some(window) = screen.window() {
        let mut line = Line::new(frame.w);
        let count = screen.windows.len();
        if count > 1 {
            let at = screen
                .windows
                .iter()
                .position(|one| one.client == window.client)
                .map_or(0, |at| at + 1);
            line.text(
                &format!("   window {at} of {count} ›  "),
                on(look.accent, look.bg),
            );
        } else {
            line.text("   ", on(look.muted, look.bg));
        }
        line.text(&window.report.adapter, on(look.muted, look.bg));
        let element = line.done();
        parts.push((
            Rect::new(0, 1, frame.w, 1),
            if count > 1 {
                hover(element, look.hover)
                    .key("window")
                    .on_activate(Msg::NextWindow)
            } else {
                element
            },
        ));
    }
}

fn nobody(screen: &Screen, frame: &Frame, parts: &mut Placed) {
    let look = &screen.look;
    let lines = if screen.known {
        [
            "No attached window draws shaders.",
            "Attach one with bterm: this panel then",
            "changes what it draws, from any client.",
        ]
    } else {
        ["Looking for windows…", "", ""]
    };
    for (y, text) in (3..).zip(lines) {
        if y < frame.h {
            let mut line = Line::new(frame.w.saturating_sub(4));
            line.text(text, on(look.muted, look.bg));
            parts.push((Rect::new(3, y, frame.w.saturating_sub(4), 1), line.done()));
        }
    }
}

/// A pane's title, which is also the handle that sizes it.
fn title(screen: &Screen, pane: Pane, at: Rect, parts: &mut Placed) {
    let look = &screen.look;
    let folded = at.h <= 1 || screen.layout.borrow().is_minimized(&pane);
    let focused = screen.pane == pane;
    let color = if focused { look.accent } else { look.muted };
    let mut line = Line::new(at.w);
    line.text(if folded { " ▸ " } else { " ▾ " }, on(color, look.bg));
    line.text(pane.title(), on(color, look.bg).bold());
    if pane == Pane::Parameters
        && let Some(entry) = screen.entry()
    {
        line.text(&format!(" · {}", entry.shader), on(look.muted, look.bg));
    }
    line.text(" ", on(look.line, look.bg));
    let rule = "─".repeat(usize::from(at.w.saturating_sub(line.x + 1)));
    line.text(&rule, on(look.line, look.bg));
    parts.push((
        Rect::new(at.x, at.y, at.w, 1),
        hover(line.done(), look.hover)
            .key(format!("title-{}", pane.title()))
            .cursor(PluginSurfaceCursor::Pointer)
            .on_pointer(move |pointer| match pointer.phase {
                AttachPointerPhase::Down
                    if pointer.button == Some(AttachPointerButton::Left) && pointer.x < 3 =>
                {
                    Some(Msg::Fold(pane))
                }
                AttachPointerPhase::Down if pointer.button == Some(AttachPointerButton::Left) => {
                    Some(Msg::Focus(pane))
                }
                AttachPointerPhase::Drag => Some(Msg::Resize(pane, pointer.row)),
                _ => None,
            }),
    ));
}

/// The rows of `pane` in sight: their places in the list, and in the panel.
fn rows_of(screen: &Screen, frame: &Frame, pane: Pane, count: usize) -> Vec<(usize, Rect)> {
    let Some(body) = frame.body(pane) else {
        return Vec::new();
    };
    let shown = usize::from(body.h);
    let top = screen.tops.get(&pane).copied().unwrap_or(0);
    let top = top.min(count.saturating_sub(shown));
    (top..count)
        .zip(body.y..body.y + body.h)
        .map(|(index, y)| (index, Rect::new(body.x, y, body.w, 1)))
        .collect()
}

const fn ground(look: &Palette, selected: bool) -> Rgb {
    if selected { look.selected } else { look.bg }
}

fn stack(screen: &Screen, frame: &Frame, parts: &mut Placed) {
    let look = &screen.look;
    let entries: &[Entry] = screen.report().map_or(&[], |report| &report.entries);
    if entries.is_empty()
        && let Some(body) = frame.body(Pane::Stack)
    {
        let mut line = Line::new(body.w);
        line.text("   nothing yet: a adds a shader", on(look.muted, look.bg));
        parts.push((
            Rect::new(body.x, body.y, body.w, 1),
            hover(line.done(), look.hover)
                .key("add-first")
                .on_activate(Msg::Open(Overlay::Add)),
        ));
    }
    for (index, at) in rows_of(screen, frame, Pane::Stack, entries.len()) {
        let entry = &entries[index];
        let selected = index == screen.entry_index();
        let bg = ground(look, selected);
        let (mark, color) = match (entry.active, entry.enabled) {
            (true, _) => (" ● ", look.good),
            (false, true) => (" ! ", look.bad),
            (false, false) => (" ○ ", look.muted),
        };
        let mut switch = Line::new(3);
        switch.text(mark, on(color, bg));
        let mut line = Line::new(at.w.saturating_sub(3));
        line.text(&entry.shader, on(look.fg, bg));
        line.text(&format!("  {}", entry.target), on(look.muted, bg));
        let us: u32 = entry.passes.iter().map(|pass| pass.gpu_us).sum();
        if us > 0 {
            line.right(
                &format!(" {:.2} ms ", f64::from(us) / 1_000.0),
                on(look.muted, bg),
            );
        }
        let costs = entry
            .passes
            .iter()
            .map(|pass| format!("{} {:.2} ms", pass.name, f64::from(pass.gpu_us) / 1_000.0));
        let about: Vec<String> = entry.problems.iter().cloned().chain(costs).collect();
        let mut name = line
            .done()
            .background(on(look.fg, bg))
            .key(format!("entry-{index}"))
            .on_click(Msg::PickEntry(index))
            .on_double_click(Msg::ToggleEntry(index))
            .on_scroll(|up| Msg::Scroll(Pane::Stack, up));
        if !about.is_empty() {
            name = name.tooltip(about.join("\n"));
        }
        parts.push((
            Rect::new(at.x, at.y, 3, 1),
            switch
                .done()
                .background(on(look.fg, bg))
                .key(format!("switch-{index}"))
                .on_activate(Msg::ToggleEntry(index))
                .role("checkbox"),
        ));
        parts.push((
            Rect::new(at.x + 3, at.y, at.w.saturating_sub(3), 1),
            hover(name, look.hover),
        ));
    }
}

fn parameters(screen: &Screen, frame: &Frame, parts: &mut Placed) {
    let look = &screen.look;
    let Some(entry) = screen.entry() else { return };
    let rows = screen.rows();
    for (row, at) in rows_of(screen, frame, Pane::Parameters, rows.len()) {
        let selected = row == screen.row && screen.pane == Pane::Parameters;
        match rows[row] {
            Row::Group(index) => {
                let mut line = Line::new(at.w);
                line.text("   ", on(look.muted, look.bg));
                line.text(
                    &entry.parameters[index].group,
                    on(look.muted, look.bg).bold(),
                );
                parts.push((
                    at,
                    line.done()
                        .on_scroll(|up| Msg::Scroll(Pane::Parameters, up)),
                ));
            }
            Row::Preset => {
                let preset = entry.preset.as_deref().unwrap_or("none");
                choice(
                    look,
                    ("Preset", preset),
                    selected,
                    at,
                    (row, Msg::Step),
                    parts,
                );
            }
            Row::Knob(index, part) => knob_row(screen, entry, (row, index, part), at, parts),
        }
    }
}

type Stepping = (usize, fn(usize, i32) -> Msg);

/// A name and one of several values, which a click on either arrow changes.
fn choice(
    look: &Palette,
    (name, value): (&str, &str),
    selected: bool,
    at: Rect,
    (row, step): Stepping,
    parts: &mut Placed,
) {
    let bg = ground(look, selected);
    let mut line = Line::new(NAME.min(at.w));
    line.text("   ", on(look.fg, bg));
    line.text(name, on(look.fg, bg));
    parts.push((
        Rect::new(at.x, at.y, NAME.min(at.w), 1),
        line.done().background(on(look.fg, bg)),
    ));
    let rest = at.w.saturating_sub(NAME);
    if rest < 6 {
        return;
    }
    for (x, w, text, steps) in [
        (0, 3, " ‹ ".to_owned(), -1),
        (3, rest - 6, fit(value, rest - 6), 1),
        (rest - 3, 3, " › ".to_owned(), 1),
    ] {
        let mut line = Line::new(w);
        line.text(&text, on(if w == 3 { look.accent } else { look.fg }, bg));
        parts.push((
            Rect::new(at.x + NAME + x, at.y, w, 1),
            hover(line.done().background(on(look.fg, bg)), look.hover)
                .key(format!("choice-{name}-{x}"))
                .on_activate(step(row, steps)),
        ));
    }
}

fn knob_row(
    screen: &Screen,
    entry: &Entry,
    (row, index, part): (usize, usize, Part),
    at: Rect,
    parts: &mut Placed,
) {
    let look = &screen.look;
    let parameter = &entry.parameters[index];
    let value = screen.value(entry, parameter);
    let selected = row == screen.row && screen.pane == Pane::Parameters;
    let bg = ground(look, selected);
    if part == Part::Whole && matches!(parameter.kind, ParameterKind::Choice | ParameterKind::Bool)
    {
        let shown = match (parameter.kind, value) {
            (ParameterKind::Bool, "true") => "on",
            (ParameterKind::Bool, _) => "off",
            _ => value,
        };
        let row = (row, Msg::Step as fn(usize, i32) -> Msg);
        return choice(look, (&parameter.label, shown), selected, at, row, parts);
    }
    // The name: a double click takes the value back.
    let mut name = Line::new(NAME.min(at.w));
    let changed = value != parameter.default_value;
    if part == Part::Whole {
        name.text(if changed { " • " } else { "   " }, on(look.accent, bg));
        name.text(&parameter.label, on(look.fg, bg));
    } else {
        name.text("     ", on(look.muted, bg));
        name.text(part.name(), on(look.muted, bg));
    }
    let mut label = name
        .done()
        .background(on(look.fg, bg))
        .key(format!("name-{row}"))
        .on_click(Msg::PickRow(row))
        .on_double_click(Msg::ResetRow(row))
        .on_scroll(|up| Msg::Scroll(Pane::Parameters, up));
    if !parameter.about.is_empty() {
        label = label.tooltip(parameter.about.clone());
    }
    parts.push((Rect::new(at.x, at.y, NAME.min(at.w), 1), label));
    let rest = at.w.saturating_sub(NAME);
    let Some(fraction) = knob::fraction(parameter, value, part) else {
        // A color's or a vector's own row says its value.
        let mut line = Line::new(rest);
        if let Some(color) = knob::swatch(value) {
            line.text("████ ", on(color, bg));
        }
        line.text(value, on(look.muted, bg));
        parts.push((
            Rect::new(at.x + NAME, at.y, rest, 1),
            line.done().background(on(look.fg, bg)),
        ));
        return;
    };
    let cells = rest.saturating_sub(VALUE);
    if cells >= 3 {
        parts.push((
            Rect::new(at.x + NAME, at.y, cells, 1),
            slider(look, bg, fraction, cells)
                .background(on(look.fg, bg))
                .key(format!("slider-{row}"))
                .cursor(PluginSurfaceCursor::Pointer)
                .role("slider")
                .on_pointer(move |pointer| {
                    let held = match pointer.phase {
                        AttachPointerPhase::Down => {
                            pointer.button == Some(AttachPointerButton::Left)
                        }
                        AttachPointerPhase::Drag => true,
                        _ => false,
                    };
                    held.then(|| Msg::Turn(row, thousandths(pointer.x, cells)))
                })
                .on_scroll(move |up| Msg::Step(row, i32::from(up.signum()))),
        ));
    }
    let mut line = Line::new(VALUE.min(rest));
    if part == Part::Whole {
        line.at(1);
        line.text(&format!("{value}{}", parameter.unit), on(look.fg, bg));
    }
    parts.push((
        Rect::new(
            at.x + at.w.saturating_sub(VALUE.min(rest)),
            at.y,
            VALUE.min(rest),
            1,
        ),
        line.done().background(on(look.fg, bg)),
    ));
}

/// Where the pointer is on a slider of so many cells.
fn thousandths(x: i32, cells: u16) -> u16 {
    let last = i32::from(cells.max(2)) - 1;
    u16::try_from(x.clamp(0, last) * 1_000 / last).unwrap_or(1_000)
}

fn slider(look: &Palette, bg: Rgb, fraction: f64, cells: u16) -> Element<Msg> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the slider.
    let knob = (fraction * f64::from(cells - 1)).round() as u16;
    let mut line = Line::new(cells);
    line.text(&"━".repeat(usize::from(knob)), on(look.accent, bg));
    line.text("●", on(look.accent, bg));
    line.text(
        &"─".repeat(usize::from(cells.saturating_sub(knob + 1))),
        on(look.line, bg),
    );
    line.done()
}

fn motion(screen: &Screen, frame: &Frame, parts: &mut Placed) {
    let Some(entry) = screen.entry() else { return };
    let animation = &entry.animation;
    for (row, at) in rows_of(screen, frame, Pane::Motion, MotionRow::ALL.len()) {
        let (name, value) = match MotionRow::ALL[row] {
            MotionRow::Mode => (
                "Moves",
                match animation.mode.unwrap_or_default() {
                    AnimationMode::Static => "never",
                    AnimationMode::OnChange => "after changes",
                    AnimationMode::Animated => "always",
                }
                .to_owned(),
            ),
            MotionRow::Fps => (
                "Frame rate",
                match animation.fps {
                    Some(fps) if fps > 0.0 => format!("{fps:.0} a second"),
                    _ => "the display's".to_owned(),
                },
            ),
            MotionRow::PauseUnfocused => (
                "Unfocused",
                if animation.pause_unfocused.unwrap_or(true) {
                    "stands still"
                } else {
                    "keeps moving"
                }
                .to_owned(),
            ),
        };
        let selected = screen.pane == Pane::Motion && screen.motion == row;
        let row = (row, Msg::StepMotion as fn(usize, i32) -> Msg);
        choice(&screen.look, (name, &value), selected, at, row, parts);
    }
}

fn draw_overlay(screen: &Screen, overlay: &Overlay, frame: &Frame, parts: &mut Placed) {
    let look = &screen.look;
    let mut line = Line::new(frame.w);
    let room = frame.h.saturating_sub(4);
    match overlay {
        Overlay::Add => {
            line.text("   Add a shader", on(look.accent, look.bg).bold());
            let shaders = screen.shaders();
            let shown = usize::from(room);
            let top = (screen.pick + 1).saturating_sub(shown);
            for ((index, name), y) in shaders.iter().enumerate().skip(top).zip(3..3 + room) {
                let bg = ground(look, index == screen.pick);
                let mut line = Line::new(frame.w);
                line.text("   ", on(look.fg, bg));
                line.text(name, on(look.fg, bg));
                parts.push((
                    Rect::new(0, y, frame.w, 1),
                    hover(line.done().background(on(look.fg, bg)), look.hover)
                        .key(format!("shader-{index}"))
                        .on_activate(Msg::PickShader(index)),
                ));
            }
        }
        Overlay::Save(name) => {
            line.text("   Save the stack as", on(look.accent, look.bg).bold());
            let mut field = Line::new(frame.w);
            field.text("   ", on(look.fg, look.bg));
            field.text(name, on(look.fg, look.bg));
            field.text("▏", on(look.accent, look.bg));
            parts.push((Rect::new(0, 3, frame.w, 1), field.done()));
        }
    }
    parts.push((Rect::new(0, 2, frame.w, 1), line.done()));
}

fn footer(screen: &Screen, frame: &Frame, parts: &mut Placed) {
    let look = &screen.look;
    let at = Rect::new(0, frame.h - 1, frame.w, 1);
    if let Some(notice) = &screen.notice {
        let mut line = Line::new(frame.w);
        line.text(&format!(" {notice}"), on(look.bad, look.bg));
        parts.push((at, line.done().tooltip(notice.clone())));
        return;
    }
    if screen.window().is_none() {
        return;
    }
    let mut x = 1;
    for (text, key, msg) in [
        (" a add ", "add", Msg::Open(Overlay::Add)),
        (" p preset ", "preset", Msg::NextPreset),
        (" s save ", "save", Msg::Open(Overlay::Save(String::new()))),
        (" r reset ", "reset", Msg::Reset),
    ] {
        let w = width(text);
        if x + w <= frame.w {
            parts.push((Rect::new(x, at.y, w, 1), button(text, key, msg, look)));
        }
        x += w;
    }
}
