//! How the effects are drawn: cards to choose from, the stack, and its values.

use bmux_color::Rgb;
use bmux_plugin::ExtensionRect as Rect;
use bmux_plugin_ui::Element;
use bmux_plugin_ui_kit::card::ring;
use bmux_plugin_ui_kit::control::{Button, choice, field, scrollbar, switch};
use bmux_plugin_ui_kit::slider;
use bmux_plugin_ui_kit::text::{fit, width, wrap};
use bmux_plugin_ui_kit::{Paint, Palette, hover, kept_hover, on};
use bmux_presentation_scene::StateStyle;
use bmux_shaders_plugin_api::shaders_theme_v1::ThemeShader;
use bmux_shaders_plugin_api::shaders_types::ParameterKind;
use bmux_shaders_plugin_api::shaders_watch_v1::Look;

use super::super::effects::knob::{self, Part};
use super::super::effects::{self, Effects, LATE, MOVES, Msg as Act, Row};
use super::super::mini::{Mini, Over};
use super::super::screen::{Command, Msg, Screen};
use super::{Frame, OLDER, Parts, RING, Size, came_with, say, sharp_card, titled};

const LABEL: u16 = 20;

/// The cards, or the stack with its values. Returns the caret's cell.
pub fn body(
    screen: &Screen,
    look: &Palette,
    frame: &Frame,
    parts: &mut Parts,
) -> Option<(u16, u16)> {
    if screen.effects.tuning {
        tuning(screen, look, frame, parts);
        return None;
    }
    cards(screen, look, frame, parts)
}

fn cards(screen: &Screen, look: &Palette, frame: &Frame, parts: &mut Parts) -> Option<(u16, u16)> {
    let bg = look.bg;
    let effects = &screen.effects;
    if !screen.server.is_whole() {
        say(OLDER, screen.restart, look, frame.body, parts);
        return None;
    }
    if !effects.possible() || !effects.ready() {
        let (what, how) = if effects.asked && !effects.possible() {
            (
                "This terminal cannot draw effects",
                "They need a window that draws with your graphics card, and Bterm is one. Open this \
                 session there with `bterm`, and they are here. All else in this panel works in \
                 every terminal.",
            )
        } else {
            ("Looking for effects…", "")
        };
        say(what, how, look, frame.body, parts);
        return None;
    }
    let search = Rect::new(
        frame.search.x,
        frame.search.y,
        frame.body.w.saturating_sub(1),
        frame.search.h,
    );
    let caret = field(
        &screen.search,
        "Search effects",
        "❯ ",
        look,
        (search, look.raised, bg),
        parts,
    );
    let shown = screen.effect_cards();
    let grid = frame.grid(0, shown.len());
    if shown.is_empty() {
        let mut out = Paint::new();
        let what = "Nothing found";
        out.text(
            frame.body.w.saturating_sub(width(what)) / 2,
            0,
            what,
            on(look.muted, bg).bold(),
        );
        let y = frame.body.y + frame.body.h / 3;
        parts.push((Rect::new(frame.body.x, y, frame.body.w, 1), out.done()));
        return Some(caret);
    }
    let first = screen.effect_top(&grid);
    for (place, cells) in grid.visible(first) {
        if cells.h < frame.card.1 + RING && cells.y > frame.body.y {
            break;
        }
        let at = shown[place];
        let mini = screen.mini();
        parts.push((cells, card(screen, look, frame, (at, mini.as_ref()))));
        if let Some(mut mini) = mini {
            let shown = screen.effects.look(at);
            let stack = shown.map(|shown| {
                [ThemeShader {
                    shader: shown.shader.clone(),
                    preset: shown.preset.clone(),
                    ..ThemeShader::default()
                }]
            });
            if let Some(shown) = shown {
                // Two effects make two pictures.
                named(shown).clone_into(&mut mini.name);
            }
            let over = stack.as_ref().map(|stack| Over {
                stack,
                whole: false,
            });
            sharp_card(screen, &mini, (cells, frame.card), over, parts);
        }
    }
    let bar = Rect::new(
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
        bar,
        parts,
    );
    Some(caret)
}

/// What sets an effect apart from its neighbours, in a word.
fn named(look: &Look) -> &str {
    look.preset.as_deref().unwrap_or(&look.shader)
}

/// A small window as the effect leaves it, with its name below.
fn card(
    screen: &Screen,
    look: &Palette,
    frame: &Frame,
    (at, mini): (usize, Option<&Mini>),
) -> Element<Msg> {
    let bg = look.bg;
    let (w, h) = frame.card;
    let effects = &screen.effects;
    let shown = effects.look(at);
    let chosen = effects.at() == at;
    let mut out = Paint::new();
    ring(
        &mut out,
        Rect::new(0, 0, w + RING, h + RING),
        if chosen { look.accent } else { bg },
        bg,
    );
    let area = Rect::new(1, 1, w, h);
    if let Some(mini) = mini {
        // In the one color that some give everything.
        let tint = shown.and_then(|shown| Rgb::from_hex(&shown.tint).ok());
        let mini = tint.map_or_else(|| mini.clone(), |tint| mini.clone().tinted(tint));
        mini.draw(&mut out, area);
        if let Some(shown) = shown {
            super::touch::touch(&mut out, area, shown);
        }
    }
    let y = h + 1;
    let mut end = w;
    if shown.is_some_and(|shown| shown.moving) {
        end = out.text_before(end, y, " ✦ ", on(look.muted, bg));
    }
    let used = shown.is_some_and(|shown| effects.is_used(shown));
    let x = if used {
        out.text(1, y, " ●", on(look.accent, bg))
    } else {
        1
    };
    let title = shown.map_or_else(|| "No effects".to_owned(), effects::title);
    let name = on(if chosen { look.fg } else { look.muted }, bg);
    let x = out.text_to(
        x,
        y,
        end,
        &format!(" {title} "),
        if chosen { name.bold() } else { name },
    );
    let package = shown.and_then(|shown| screen.package(&shown.shader));
    came_with(&mut out, (x, end, y), package, look);
    out.done()
        .hover(StateStyle::swap(on(bg, bg), on(look.line, bg)))
        .key(shown.map_or_else(
            || "effect-none".to_owned(),
            |shown| {
                let preset = shown.preset.as_deref().unwrap_or_default();
                format!("effect-{}-{preset}", shown.shader)
            },
        ))
        .on_click(Msg::Effects(Act::Card(at)))
        .on_double_click(Msg::Effects(Act::Use(at)))
        .on_scroll(|up| Msg::Effects(Act::Scroll(up)))
        .role("option")
}

/// The stack, and below it the values of its chosen shader.
fn tuning(screen: &Screen, look: &Palette, frame: &Frame, parts: &mut Parts) {
    let bg = look.bg;
    let effects = &screen.effects;
    let small = frame.size == Size::Small;
    let top = frame.search.y + u16::from(!small);
    let at = Rect::new(
        frame.body.x,
        top,
        frame.body.w,
        (frame.body.y + frame.body.h).saturating_sub(top),
    );
    let mut out = Paint::new();
    out.text(0, 0, "Your effects", on(look.fg, bg).bold());
    let note = "drawn from top to bottom";
    if at.w > 42 {
        out.text_before(at.w - 1, 0, note, on(look.faint, bg));
    }
    parts.push((Rect::new(at.x, at.y, at.w, 1), out.done()));
    let above = if small { 1 } else { 2 };
    let list = Rect::new(at.x, at.y + above, at.w, at.h.saturating_sub(above));
    let rows = effects.rows();
    let sight = effects.window(rows.len(), list.h);
    let first = sight.start;
    for (y, index) in (0..list.h).zip(sight) {
        let cells = Rect::new(list.x, list.y + y, list.w.saturating_sub(2), 1);
        row(screen, look, (index, rows[index]), cells, parts);
    }
    let bar = Rect::new(list.x + list.w - 1, list.y, 1, list.h);
    scrollbar(
        rows.len(),
        first,
        usize::from(list.h),
        (look.line, bg),
        bar,
        parts,
    );
}

fn row(screen: &Screen, look: &Palette, (index, row): (usize, Row), at: Rect, parts: &mut Parts) {
    let effects = &screen.effects;
    let focused = effects.row() == index;
    match row {
        Row::Shader(place) => {
            parts.push((
                at,
                shader(effects, look, (place, at.w, look.bg), effects.shader()),
            ));
            // Its switch takes its own clicks.
            parts.push((
                Rect::new(at.x + 2, at.y, 3, 1),
                Element::empty()
                    .fill()
                    .key(format!("effect-switch-{place}"))
                    .on_click(Msg::Effects(Act::Toggle(place)))
                    .role("switch"),
            ));
        }
        Row::Group(index) => {
            let Some((parameter, _)) = effects.value(index) else {
                return;
            };
            let mut out = Paint::new();
            let x = out.text(2, 0, &parameter.group, on(look.accent, look.bg).bold());
            let line = "─".repeat(usize::from(at.w.saturating_sub(x + 1)));
            out.text(x + 1, 0, line, on(look.line, look.bg));
            parts.push((at, out.done()));
        }
        Row::Preset => {
            let (presets, now) = effects.presets();
            let names: Vec<String> = presets.iter().map(|preset| effects::name(preset)).collect();
            let options: Vec<_> = names
                .iter()
                .enumerate()
                .map(|(at, name)| (name.as_str(), Msg::Effects(Act::Preset(at))))
                .collect();
            words(look, (index, "Look", focused), at, (&options, now), parts);
        }
        Row::Place => {
            let places = effects.places();
            let list = effects.list();
            let own = list
                .get(effects.shader())
                .and_then(|one| one.shader.target.clone())
                .unwrap_or_else(|| "window".to_owned());
            let options: Vec<_> = places
                .iter()
                .enumerate()
                .map(|(at, (_, name))| (*name, Msg::Effects(Act::Place(at))))
                .collect();
            let now = places.iter().position(|(place, _)| *place == own);
            words(look, (index, "Over", focused), at, (&options, now), parts);
        }
        Row::Moves => {
            let options: Vec<_> = MOVES
                .iter()
                .enumerate()
                .map(|(at, (_, name))| (*name, Msg::Effects(Act::Moves(at))))
                .collect();
            let now = Some(effects.moves());
            words(look, (index, "Moves", focused), at, (&options, now), parts);
        }
        Row::Rate => {
            let rate = effects.rate();
            let value = if rate > 0.0 {
                format!("{rate:.0} / s")
            } else {
                "full rate".to_owned()
            };
            let place = effects.rate_place();
            let color = |to: f64| if to <= place { look.accent } else { look.line };
            name(look, (index, "Pictures", focused, false), at, parts);
            track(look, (index, place, &value), at, &color, parts);
        }
        Row::Late => {
            let options: Vec<_> = LATE
                .iter()
                .enumerate()
                .map(|(at, (_, name, _))| (*name, Msg::Effects(Act::Late(at))))
                .collect();
            let label = "When it runs late";
            let now = Some(effects.late());
            words(look, (index, label, focused), at, (&options, now), parts);
        }
        Row::Knob(parameter, part) => {
            knob_row(effects, look, (index, parameter, part), at, parts);
        }
    }
}

/// A shader of the stack: whether it is on, its name, and what it costs.
fn shader(
    effects: &Effects,
    look: &Palette,
    (place, cells, under): (usize, u16, Rgb),
    chosen: usize,
) -> Element<Msg> {
    let list = effects.list();
    let Some(one) = list.get(place) else {
        return Element::empty();
    };
    let entry = effects.known(place);
    let listed = chosen != usize::MAX;
    let is_chosen = place == chosen;
    let bg = if is_chosen { look.selected } else { under };
    let mut out = Paint::new();
    out.fill(Rect::new(0, 0, cells, 1), bg);
    if is_chosen {
        out.text(0, 0, "▌", on(look.accent, bg));
    }
    let x = switch(&mut out, 2, 0, one.enabled, look, bg);
    let mut end = cells.saturating_sub(1);
    let problem = entry.is_some_and(|entry| !entry.problems.is_empty());
    if problem {
        end = out.text_before(end, 0, "!", on(look.bad, bg).bold());
    } else if effects.is_off_for_late(place) {
        end = out.text_before(end, 0, "off here", on(look.faint, bg));
    } else if let Some(ms) = entry.and_then(effects::cost).filter(|_| one.enabled) {
        end = out.text_before(end, 0, &format!("{ms:.2} ms"), on(look.faint, bg));
    }
    let title = one.shader.preset.as_ref().map_or_else(
        || effects::name(&one.shader.shader),
        |preset| {
            format!(
                "{} {}",
                effects::name(&one.shader.shader),
                effects::name(preset)
            )
        },
    );
    let color = if one.enabled { look.fg } else { look.muted };
    let style = on(color, bg);
    out.text_to(
        x + 1,
        0,
        end.saturating_sub(1),
        &title,
        if is_chosen { style.bold() } else { style },
    );
    hover(out.done(), if is_chosen { bg } else { look.hover })
        .key(format!(
            "effect-{}-{place}",
            if listed { "shader" } else { "drawn-name" }
        ))
        .on_click(Msg::Effects(Act::Shader(place)))
        .role("option")
}

/// The name of a row, which takes a click for the keys.
fn name(
    look: &Palette,
    (index, label, focused, changed): (usize, &str, bool, bool),
    at: Rect,
    parts: &mut Parts,
) {
    let bg = look.bg;
    let mut out = Paint::new();
    if focused {
        out.text(0, 0, "▌", on(look.accent, bg));
    }
    let color = if focused { look.fg } else { look.muted };
    let style = on(color, bg);
    let end = out.text_to(
        2,
        0,
        LABEL - 1,
        label,
        if focused { style.bold() } else { style },
    );
    if changed {
        out.text(end, 0, "•", on(look.accent, bg));
    }
    parts.push((
        Rect::new(at.x, at.y, LABEL.min(at.w), 1),
        hover(out.done(), look.hover)
            .key(format!("effect-row-{index}"))
            .on_click(Msg::Effects(Act::Row(index))),
    ));
}

/// A row of words to choose one of. Where they do not fit, only the chosen one is there, between
/// arrows.
fn words(
    look: &Palette,
    (index, label, focused): (usize, &str, bool),
    at: Rect,
    (options, chosen): (&[(&str, Msg)], Option<usize>),
    parts: &mut Parts,
) {
    name(look, (index, label, focused, false), at, parts);
    let room = Rect::new(at.x + LABEL, at.y, at.w.saturating_sub(LABEL), 1);
    let wide: u16 = options.iter().map(|(name, _)| width(name) + 2).sum();
    if wide <= room.w {
        let chosen = chosen.unwrap_or(options.len());
        choice(options, chosen, focused, look, (room, look.bg), parts);
        return;
    }
    let shown = chosen.map_or("As it comes", |at| options[at].0);
    arrows(look, (index, shown, focused), room, parts);
}

/// The chosen one of many, with a way to the one before and after it.
fn arrows(
    look: &Palette,
    (index, shown, focused): (usize, &str, bool),
    at: Rect,
    parts: &mut Parts,
) {
    let bg = look.bg;
    let shown = fit(shown, at.w.saturating_sub(6));
    let wide = width(&shown) + 2;
    let style = if focused {
        on(look.on_accent, look.accent)
    } else {
        on(look.fg, look.line)
    };
    let mut out = Paint::new();
    out.text(3, 0, format!(" {shown} "), style.bold());
    parts.push((at, out.done()));
    for (x, mark, by) in [(0, " ‹ ", -1), (3 + wide, " › ", 1)] {
        let mut out = Paint::new();
        out.text(0, 0, mark, on(look.muted, bg));
        parts.push((
            Rect::new(at.x + x, at.y, 3, 1),
            hover(out.done(), look.hover)
                .key(format!("effect-step-{index}-{by}"))
                .on_click(Msg::Effects(Act::Step(index, by)))
                .role("button"),
        ));
    }
}

const VALUE: u16 = 12;

/// A slider with its value behind it.
fn track(
    look: &Palette,
    (index, place, value): (usize, f64, &str),
    at: Rect,
    color: &dyn Fn(f64) -> Rgb,
    parts: &mut Parts,
) {
    let bg = look.bg;
    let cells = at.w.saturating_sub(LABEL + VALUE).min(48);
    if cells < 6 {
        let mut out = Paint::new();
        out.text(0, 0, value, on(look.fg, bg));
        parts.push((
            Rect::new(at.x + LABEL, at.y, at.w.saturating_sub(LABEL), 1),
            out.done(),
        ));
        return;
    }
    let mut out = Paint::new();
    slider::track(&mut out, (0, 0), cells, place, color);
    out.text(cells + 1, 0, fit(value, VALUE - 1), on(look.muted, bg));
    parts.push((Rect::new(at.x + LABEL, at.y, cells + VALUE, 1), out.done()));
    let over = Rect::new(at.x + LABEL, at.y, cells, 1);
    parts.push((
        over,
        slider::input(
            &format!("effect-slider-{index}"),
            over,
            move |place| Msg::Effects(Act::Turn(index, place)),
            move |up| Msg::Effects(Act::Step(index, i32::from(up.signum()) * 2)),
        ),
    ));
}

fn knob_row(
    effects: &Effects,
    look: &Palette,
    (index, parameter, part): (usize, usize, Part),
    at: Rect,
    parts: &mut Parts,
) {
    let Some((parameter, value)) = effects.value(parameter) else {
        return;
    };
    let focused = effects.row() == index;
    let label = if part == Part::Whole {
        let own = if parameter.label.is_empty() {
            &parameter.name
        } else {
            &parameter.label
        };
        effects::name(own)
    } else {
        format!("  {}", part.name())
    };
    let changed = part == Part::Whole && value != parameter.default_value;
    name(look, (index, &label, focused, changed), at, parts);
    let bg = look.bg;
    let room = Rect::new(at.x + LABEL, at.y, at.w.saturating_sub(LABEL), 1);
    match (parameter.kind, knob::fraction(&parameter, &value, part)) {
        (ParameterKind::Bool, _) => {
            let is_on = value == "true";
            let mut out = Paint::new();
            switch(&mut out, 0, 0, is_on, look, bg);
            parts.push((
                Rect::new(room.x, room.y, 3.min(room.w), 1),
                hover(out.done(), look.hover)
                    .key(format!("effect-toggle-{index}"))
                    .on_click(Msg::Effects(Act::Step(index, 1)))
                    .role("switch"),
            ));
        }
        (ParameterKind::Choice, _) => {
            arrows(look, (index, &effects::name(&value), focused), room, parts);
        }
        (kind, Some(place)) => {
            let shown = if kind == ParameterKind::Color {
                String::new()
            } else if part == Part::Whole {
                format!("{value} {}", parameter.unit)
            } else {
                // One of several numbers.
                format!(
                    "{:.2}",
                    (parameter.max - parameter.min).mul_add(place, parameter.min)
                )
            };
            let color = |to: f64| {
                if kind == ParameterKind::Color {
                    knob::at(&parameter, &value, part, to)
                        .and_then(|value| knob::swatch(&value))
                        .unwrap_or(look.line)
                } else if to <= place {
                    look.accent
                } else {
                    look.line
                }
            };
            track(look, (index, place, shown.trim_end()), at, &color, parts);
        }
        // A color, whose parts are the rows below it.
        (_, None) => {
            let mut out = Paint::new();
            if let Some(color) = knob::swatch(&value) {
                super::tile(&mut out, Rect::new(0, 0, 4, 1), color, bg);
                out.text(5, 0, &value, on(look.muted, bg));
            } else {
                out.text(0, 0, fit(&value, room.w), on(look.muted, bg));
            }
            let square = knob::swatch(&value).map(|color| on(color, color));
            parts.push((
                room,
                kept_hover(out.done(), look.hover, square.as_slice())
                    .key(format!("effect-color-{index}"))
                    .on_click(Msg::Effects(Act::Row(index))),
            ));
        }
    }
}

/// What is wrong with the effects on show, if anything is.
fn problem(effects: &Effects) -> Option<String> {
    let list = effects.list();
    let report = effects.report()?;
    if !report.on && list.iter().any(|one| one.enabled) {
        let off = "Shaders are switched off: by `bmux shaders off`, or by `enabled = false` in \
                   bterm.toml";
        return Some(off.to_owned());
    }
    // In the window's own words.
    let problem = (0..list.len()).find_map(|place| {
        let entry = effects.known(place)?;
        entry.problems.first().filter(|_| entry.enabled)
    });
    let refused = report.settings_problem.as_ref();
    problem.or(refused).cloned().or_else(|| {
        let question = effects.question().filter(|one| !one.crashed)?;
        let (shown, wanted) = (question.shown_fps, question.wanted_fps);
        Some(format!(
            "It gets {shown:.0} of {wanted:.0} pictures a second here"
        ))
    })
}

/// What there is to say about the effects on show, below the picture in the stage. Returns the
/// rows used.
pub fn about(screen: &Screen, look: &Palette, at: Rect, parts: &mut Parts) -> u16 {
    let bg = look.raised;
    let effects = &screen.effects;
    if !effects.possible() {
        return 0;
    }
    let mut out = Paint::new();
    let mut y = 0;
    let shown = effects.look(effects.at()).filter(|_| !effects.tuning);
    if !effects.tuning {
        let title = shown.map_or_else(|| "No effects".to_owned(), effects::title);
        let package = shown.and_then(|shown| screen.package(&shown.shader));
        titled(&mut out, y, (0, at.w), (&title, package), look);
        y += 1;
        let about = shown.map_or("Everything is drawn as it is", |shown| shown.about.as_str());
        for line in wrap(about, at.w).into_iter().take(3) {
            if y < at.h {
                out.text(0, y, line, on(look.muted, bg));
                y += 1;
            }
        }
        if let Some(shown) = shown
            && y < at.h
        {
            let what = if shown.moving {
                "✦ Moves all the time"
            } else {
                "Moves only when something changes"
            };
            out.text(0, y, what, on(look.faint, bg));
            y += 1;
        }
        y += 1;
    } else if effects.rows().get(effects.row()) == Some(&Row::Late) {
        for line in wrap(LATE[effects.late()].2, at.w) {
            if y < at.h {
                out.text(0, y, line, on(look.muted, bg));
                y += 1;
            }
        }
        y += 1;
    }
    let list = effects.list();
    let mut over = Parts::new();
    if !list.is_empty() && y + 1 < at.h {
        out.text(0, y, "Drawn now", on(look.faint, bg));
        y += 1;
        let room = at.h.saturating_sub(y);
        for place in 0..list.len().min(usize::from(room)) {
            over.push((
                Rect::new(at.x, at.y + y, at.w, 1),
                shader(effects, look, (place, at.w, bg), usize::MAX),
            ));
            over.push((
                Rect::new(at.x + 2, at.y + y, 3, 1),
                Element::empty()
                    .fill()
                    .key(format!("effect-drawn-{place}"))
                    .on_click(Msg::Effects(Act::Toggle(place)))
                    .role("switch"),
            ));
            y += 1;
        }
    }
    if list.is_empty() && y + 1 < at.h {
        out.text(0, y, "Drawn now", on(look.faint, bg));
        out.text_to(2, y + 1, at.w, "Only your terminal", on(look.fg, bg));
        out.text_before(at.w, y + 1, "0 ms", on(look.faint, bg));
        y += 2;
    }
    let card = effects
        .report()
        .map_or("", |report| effects::card(&report.adapter));
    if !card.is_empty() && y + 2 < at.h {
        out.text(0, y + 1, "Drawn by", on(look.faint, bg));
        out.text_to(2, y + 2, at.w, card, on(look.muted, bg));
        y += 3;
    }
    if let Some(problem) = problem(effects) {
        y += 1;
        for line in wrap(&problem, at.w).into_iter().take(4) {
            if y < at.h {
                out.text(0, y, line, on(look.bad, bg));
                y += 1;
            }
        }
    }
    parts.push((at, out.done()));
    parts.append(&mut over);
    y
}

/// The buttons for the effects, after the one that keeps the look.
pub fn actions(screen: &Screen) -> Vec<Button<Msg>> {
    let effects = &screen.effects;
    let mut some = Vec::new();
    if !effects.possible() {
        return some;
    }
    if effects.tuning {
        some.push(Button::new("Done", "tab", Msg::Effects(Act::Tune)));
        if effects.is_changed() {
            some.push(Button::new("As it comes", "", Msg::Effects(Act::Plain)));
        }
    } else {
        if let Some(look) = effects.look(effects.at()) {
            if effects.is_trying() {
                some.push(Button::new("Add", "^A", Msg::Effects(Act::Add)));
            } else if effects.is_used(look) {
                some.push(Button::new("Take away", "^A", Msg::Effects(Act::Add)));
            }
        }
        if !effects.list().is_empty() {
            some.push(Button::new("Adjust", "^E", Msg::Effects(Act::Tune)));
        }
    }
    if screen.can(Command::Reset) {
        some.push(Button::new("As configured", "^R", Msg::Do(Command::Reset)));
    }
    some
}
