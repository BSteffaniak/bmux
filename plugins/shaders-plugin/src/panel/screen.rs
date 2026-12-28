//! What the panel shows and what a person does to it.

use std::cell::RefCell;
use std::collections::BTreeMap;

use bmux_plugin::AttachInputModifiers;
use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
use bmux_plugin_ui::{Effects, Element, PluginUi, ViewCx};
use bmux_shaders_plugin_api::shaders_types::{
    Animation, AnimationMode, Entry, Parameter, ParameterValue, Report, ShaderCommand, Window,
};
use bmux_tui_components::panel_layout::{
    PanelLayout, PanelLayoutOptions, PanelSpec, Size, column, panel,
};
use switchy_async::sync::mpsc;
use switchy_uuid::Uuid;

use super::knob::{self, Part};
use super::look::Palette;
use super::view;

/// The panel's width when there is room.
const WIDTH: u16 = 46;

/// The parts of the panel, each of which can be sized and folded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pane {
    Stack,
    Parameters,
    Motion,
}

impl Pane {
    pub const ALL: [Self; 3] = [Self::Stack, Self::Parameters, Self::Motion];

    pub const fn title(self) -> &'static str {
        match self {
            Self::Stack => "Stack",
            Self::Parameters => "Parameters",
            Self::Motion => "Motion",
        }
    }
}

/// A row of the parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    /// The shader's preset.
    Preset,
    /// Of the parameter at this place.
    Group(usize),
    Knob(usize, Part),
}

/// What moves a shader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionRow {
    Mode,
    Fps,
    PauseUnfocused,
}

impl MotionRow {
    pub const ALL: [Self; 3] = [Self::Mode, Self::Fps, Self::PauseUnfocused];
}

/// A list over the panel to pick from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    /// A shader to add.
    Add,
    /// A name for the stack.
    Save(String),
}

/// What the task beside the panel is asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum Ask {
    /// Read the windows again.
    Look,
    Change(Uuid, ShaderCommand),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    Key(String, AttachInputModifiers),
    Paste(String),
    Close,
    Focus(Pane),
    Fold(Pane),
    /// A pane's title was dragged to a row of the panel.
    Resize(Pane, u16),
    NextWindow,
    PickEntry(usize),
    ToggleEntry(usize),
    All,
    Scroll(Pane, i16),
    PickRow(usize),
    /// Put the knob in a row to a place from 0 to 1, in thousandths.
    Turn(usize, u16),
    Step(usize, i32),
    ResetRow(usize),
    StepMotion(usize, i32),
    Open(Overlay),
    PickShader(usize),
    NextPreset,
    Reset,
}

pub struct Screen {
    pub open: bool,
    pub look: Palette,
    pub windows: Vec<Window>,
    /// Whether the windows were read at all.
    pub known: bool,
    pub notice: Option<String>,
    /// The window shown.
    window: Option<Uuid>,
    /// The entry whose parameters are shown, by its key.
    entry: Option<String>,
    pub pane: Pane,
    pub layout: RefCell<PanelLayout<Pane>>,
    pub row: usize,
    pub motion: usize,
    pub tops: BTreeMap<Pane, usize>,
    pub overlay: Option<Overlay>,
    pub pick: usize,
    /// Values set here that the window has not reported yet, by entry and parameter.
    pending: BTreeMap<(String, String), String>,
    asks: mpsc::UnboundedSender<Ask>,
}

impl Screen {
    pub fn new(asks: mpsc::UnboundedSender<Ask>) -> Self {
        let layout = PanelLayout::new(column([
            panel(Pane::Stack).size(Size::cells(7)),
            panel(Pane::Parameters).fill(),
            panel(Pane::Motion).size(Size::cells(4)),
        ]));
        let mut layout = Pane::ALL.iter().fold(layout, |layout, pane| {
            layout.with_spec(pane, PanelSpec::new().closable(false).min_height(2))
        });
        // The title of a pane is the handle between it and the one above.
        layout.set_options(PanelLayoutOptions {
            divider_mode: bmux_tui_components::panel_group::PanelDividerMode::Overlay {
                before: 0,
                after: 1,
            },
            ..PanelLayoutOptions::default()
        });
        Self {
            open: false,
            look: Palette::default(),
            windows: Vec::new(),
            known: false,
            notice: None,
            window: None,
            entry: None,
            pane: Pane::Stack,
            layout: RefCell::new(layout),
            row: 0,
            motion: 0,
            tops: BTreeMap::new(),
            overlay: None,
            pick: 0,
            pending: BTreeMap::new(),
            asks,
        }
    }

    /// Takes what the windows say. Returns whether that changes what is shown.
    pub fn show(&mut self, windows: Vec<Window>) -> bool {
        let changed = !self.known || self.windows != windows;
        self.known = true;
        self.windows = windows;
        if self.window().is_none() {
            self.window = self.windows.first().map(|window| window.client);
        }
        // A value the window has is no longer only here.
        let pending = std::mem::take(&mut self.pending);
        self.pending = pending
            .into_iter()
            .filter(|((key, name), value)| {
                self.report().is_some_and(|report| {
                    report.entries.iter().any(|entry| {
                        entry.key == *key
                            && entry
                                .parameters
                                .iter()
                                .any(|one| one.name == *name && one.value != *value)
                    })
                })
            })
            .collect();
        self.settle();
        changed
    }

    /// Forgets values that were refused.
    pub fn forget_pending(&mut self) {
        self.pending.clear();
    }

    pub fn window(&self) -> Option<&Window> {
        self.windows
            .iter()
            .find(|window| Some(window.client) == self.window)
    }

    pub fn report(&self) -> Option<&Report> {
        self.window().map(|window| &window.report)
    }

    pub fn entry(&self) -> Option<&Entry> {
        let report = self.report()?;
        report
            .entries
            .iter()
            .find(|entry| Some(&entry.key) == self.entry.as_ref())
            .or_else(|| report.entries.first())
    }

    pub fn entry_index(&self) -> usize {
        let key = self.entry().map(|entry| &entry.key);
        self.report()
            .and_then(|report| {
                report
                    .entries
                    .iter()
                    .position(|entry| Some(&entry.key) == key)
            })
            .unwrap_or(0)
    }

    /// The value shown for a parameter: what was set here, until the window has it.
    pub fn value<'a>(&'a self, entry: &'a Entry, parameter: &'a Parameter) -> &'a str {
        self.pending
            .get(&(entry.key.clone(), parameter.name.clone()))
            .unwrap_or(&parameter.value)
    }

    pub fn rows(&self) -> Vec<Row> {
        let Some(entry) = self.entry() else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        if !entry.presets.is_empty() {
            rows.push(Row::Preset);
        }
        let mut group = "";
        for (index, parameter) in entry.parameters.iter().enumerate() {
            if parameter.group != group {
                group = &parameter.group;
                rows.push(Row::Group(index));
            }
            rows.push(Row::Knob(index, Part::Whole));
            let parts = knob::parts(parameter.kind);
            rows.extend(parts.iter().map(|part| Row::Knob(index, *part)));
        }
        rows
    }

    fn settle(&mut self) {
        let rows = self.rows();
        self.row = self.row.min(rows.len().saturating_sub(1));
        if matches!(rows.get(self.row), Some(Row::Group(_))) {
            self.row += 1;
        }
    }

    fn change(&mut self, command: ShaderCommand) {
        if let Some(window) = self.window {
            self.notice = None;
            // Fails only once the task ended with its attachment.
            let _ = self.asks.send(Ask::Change(window, command));
        }
    }

    fn set(&mut self, index: usize, value: Option<String>) {
        let Some(entry) = self.entry() else { return };
        let Some(parameter) = entry.parameters.get(index) else {
            return;
        };
        let place = (entry.key.clone(), parameter.name.clone());
        let command = ShaderCommand::Set {
            shader: entry.key.clone(),
            target: None,
            values: vec![ParameterValue {
                name: parameter.name.clone(),
                value: value.clone(),
            }],
        };
        match value {
            Some(value) if value == parameter.value => {
                self.pending.remove(&place);
            }
            Some(value) => {
                self.pending.insert(place, value);
            }
            None => {
                self.pending.remove(&place);
            }
        }
        self.change(command);
    }

    fn knob(&self, row: usize) -> Option<(usize, Part, &Parameter, &str)> {
        let Some(Row::Knob(index, part)) = self.rows().get(row).copied() else {
            return None;
        };
        let entry = self.entry()?;
        let parameter = entry.parameters.get(index)?;
        Some((index, part, parameter, self.value(entry, parameter)))
    }

    fn turn(&mut self, row: usize, thousandths: u16) {
        self.row = row;
        let turned = self.knob(row).and_then(|(index, part, parameter, now)| {
            let value = knob::at(parameter, now, part, f64::from(thousandths) / 1_000.0)?;
            (value != now).then_some((index, value))
        });
        if let Some((index, value)) = turned {
            self.set(index, Some(value));
        }
    }

    fn step(&mut self, row: usize, steps: i32) {
        self.row = row;
        if self.rows().get(row) == Some(&Row::Preset) {
            let Some(entry) = self.entry() else { return };
            let Some(preset) = next(&entry.presets, entry.preset.as_ref(), steps) else {
                return;
            };
            let command = ShaderCommand::ShaderPreset {
                shader: entry.key.clone(),
                target: None,
                preset: Some(preset),
            };
            self.pending.clear();
            self.change(command);
            return;
        }
        let stepped = self.knob(row).and_then(|(index, part, parameter, now)| {
            Some((index, knob::step(parameter, now, part, steps)?))
        });
        if let Some((index, value)) = stepped {
            self.set(index, Some(value));
        }
    }

    fn step_motion(&mut self, row: usize, steps: i32) {
        self.motion = row.min(MotionRow::ALL.len() - 1);
        let Some(entry) = self.entry() else { return };
        let now = &entry.animation;
        let mut animation = Animation::default();
        match MotionRow::ALL[self.motion] {
            MotionRow::Mode => {
                let modes = [
                    AnimationMode::Static,
                    AnimationMode::OnChange,
                    AnimationMode::Animated,
                ];
                animation.mode = next(&modes, now.mode.as_ref(), steps);
            }
            MotionRow::Fps => {
                let fps = 5.0_f64.mul_add(f64::from(steps), now.fps.unwrap_or(30.0));
                animation.fps = Some(fps.clamp(0.0, 240.0));
            }
            MotionRow::PauseUnfocused => {
                animation.pause_unfocused = Some(!now.pause_unfocused.unwrap_or(true));
            }
        }
        let command = ShaderCommand::Animate {
            shader: entry.key.clone(),
            target: None,
            animation,
        };
        self.change(command);
    }

    fn toggle_entry(&mut self, index: usize) {
        self.pick_entry(index);
        let Some(entry) = self.entry() else { return };
        let shader = entry.key.clone();
        self.change(if entry.enabled {
            ShaderCommand::Disable {
                shader,
                target: None,
            }
        } else {
            ShaderCommand::Enable {
                shader,
                target: None,
            }
        });
    }

    fn retarget(&mut self) {
        /// In the order they are gone through.
        const TARGETS: [&str; 4] = ["window", "all-panes", "focused-pane", "unfocused-panes"];
        let Some(entry) = self.entry() else { return };
        let kind = |target: &str| if target == "window" { "window" } else { "pane" };
        let fits: Vec<String> = TARGETS
            .into_iter()
            .filter(|target| entry.targets.iter().any(|one| one == kind(target)))
            .map(str::to_owned)
            .collect();
        let Some(to) = next(&fits, Some(&entry.target), 1) else {
            return;
        };
        let command = ShaderCommand::Retarget {
            shader: entry.key.clone(),
            from: None,
            to,
        };
        self.change(command);
    }

    fn pick_entry(&mut self, index: usize) {
        let key = self
            .report()
            .and_then(|report| report.entries.get(index))
            .map(|entry| entry.key.clone());
        if key != self.entry {
            self.entry = key;
            self.row = 0;
            self.tops.remove(&Pane::Parameters);
            self.settle();
        }
    }

    /// Shaders that can be added.
    pub fn shaders(&self) -> Vec<String> {
        self.report().map_or_else(Vec::new, |report| {
            report.shaders.iter().map(|one| one.name.clone()).collect()
        })
    }

    fn add(&mut self, index: usize) {
        self.overlay = None;
        if let Some(shader) = self.shaders().into_iter().nth(index) {
            self.change(ShaderCommand::Enable {
                shader,
                target: None,
            });
        }
    }

    fn move_down(&mut self, rows: isize) {
        match self.pane {
            Pane::Stack => {
                let index = self.entry_index().saturating_add_signed(rows);
                let count = self.report().map_or(0, |report| report.entries.len());
                self.pick_entry(index.min(count.saturating_sub(1)));
            }
            Pane::Parameters => {
                let all = self.rows();
                let mut row = self.row.saturating_add_signed(rows);
                if matches!(all.get(row), Some(Row::Group(_))) {
                    // Headings are passed over.
                    row = if rows < 0 && row > 0 {
                        row - 1
                    } else {
                        row + 1
                    };
                }
                if row < all.len() {
                    self.row = row;
                }
            }
            Pane::Motion => {
                self.motion = self
                    .motion
                    .saturating_add_signed(rows)
                    .min(MotionRow::ALL.len() - 1);
            }
        }
    }

    fn turn_pane(&mut self, forward: bool) {
        let count = Pane::ALL.len();
        let now = Pane::ALL.iter().position(|pane| *pane == self.pane);
        let step = if forward { 1 } else { count - 1 };
        self.pane = Pane::ALL[(now.unwrap_or(0) + step) % count];
    }

    fn pressed_in_overlay(&mut self, key: &str, overlay: &Overlay) {
        match (overlay, key) {
            (_, "esc") => self.overlay = None,
            (Overlay::Add, "enter") => self.add(self.pick),
            (Overlay::Add, "up") => self.pick = self.pick.saturating_sub(1),
            (Overlay::Add, "down") => {
                self.pick = (self.pick + 1).min(self.shaders().len().saturating_sub(1));
            }
            (Overlay::Save(name), "enter") => {
                let name = name.trim().to_owned();
                self.overlay = None;
                if !name.is_empty() {
                    self.change(ShaderCommand::SavePreset { name });
                }
            }
            (Overlay::Save(name), "backspace") => {
                let mut name = name.clone();
                name.pop();
                self.overlay = Some(Overlay::Save(name));
            }
            (Overlay::Save(name), key) if key.chars().count() == 1 => {
                self.overlay = Some(Overlay::Save(format!("{name}{key}")));
            }
            _ => {}
        }
    }

    fn pressed(&mut self, key: &str, modifiers: AttachInputModifiers, fx: &mut Effects) {
        if let Some(overlay) = self.overlay.clone() {
            return self.pressed_in_overlay(key, &overlay);
        }
        let steps = if modifiers.shift { 10 } else { 1 };
        match key {
            "esc" => fx.release_capture(),
            "q" => self.open = false,
            "tab" => self.turn_pane(!modifiers.shift),
            "backtab" => self.turn_pane(false),
            "up" | "k" => self.move_down(-1),
            "down" | "j" => self.move_down(1),
            "left" | "h" | "right" | "l" => {
                let steps = if matches!(key, "left" | "h") {
                    -steps
                } else {
                    steps
                };
                match self.pane {
                    Pane::Parameters => self.step(self.row, steps),
                    Pane::Motion => self.step_motion(self.motion, steps),
                    Pane::Stack if modifiers.shift => {}
                    Pane::Stack => self.move_entry(steps > 0),
                }
            }
            "enter" | "space" | " " => match self.pane {
                Pane::Stack => self.toggle_entry(self.entry_index()),
                Pane::Parameters => self.step(self.row, 1),
                Pane::Motion => self.step_motion(self.motion, 1),
            },
            "backspace" | "delete" if self.pane == Pane::Parameters => self.reset_row(self.row),
            "t" => self.retarget(),
            "a" => self.open_overlay(Overlay::Add),
            "s" => self.open_overlay(Overlay::Save(String::new())),
            "p" => self.change(ShaderCommand::NextPreset),
            "o" => self.change(ShaderCommand::All { on: None }),
            "r" => self.reset(),
            "w" => self.next_window(),
            _ => {
                fx.unchanged();
                fx.pass_through();
            }
        }
    }

    fn move_entry(&mut self, later: bool) {
        if let Some(entry) = self.entry() {
            let command = ShaderCommand::MoveEntry {
                shader: entry.key.clone(),
                target: None,
                later,
            };
            self.entry = Some(entry.key.clone());
            self.change(command);
        }
    }

    fn open_overlay(&mut self, overlay: Overlay) {
        self.pick = 0;
        self.overlay = Some(overlay);
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.change(ShaderCommand::Reset);
    }

    fn reset_row(&mut self, row: usize) {
        self.row = row;
        if let Some(index) = self.knob(row).map(|(index, ..)| index) {
            self.set(index, None);
        }
    }

    fn next_window(&mut self) {
        let clients: Vec<Uuid> = self.windows.iter().map(|window| window.client).collect();
        self.window = next(&clients, self.window.as_ref(), 1);
        self.pending.clear();
        self.entry = None;
        self.settle();
    }

    fn resize(&self, pane: Pane, row: u16) {
        let mut layout = self.layout.borrow_mut();
        let Some(arranged) = layout.arrangement() else {
            return;
        };
        let Some(top) = arranged.panel(&pane).map(|placed| placed.rect.y) else {
            return;
        };
        if let Some(divider) = arranged
            .dividers
            .iter()
            .position(|divider| divider.rect.y == top)
        {
            // Refused at a pane's smallest size, which is where the drag ends.
            let _ = layout.resize_divider(divider, i32::from(row) - i32::from(top));
        }
    }

    /// Keeps what the cursor is on in sight.
    fn reveal(&mut self, cx: &ViewCx) {
        let frame = view::Frame::of(self, cx);
        for pane in Pane::ALL {
            let at = match pane {
                Pane::Stack => self.entry_index(),
                Pane::Parameters => self.row,
                Pane::Motion => self.motion,
            };
            let shown = usize::from(frame.body(pane).map_or(0, |body| body.h)).max(1);
            let top = self.tops.entry(pane).or_default();
            *top = (*top).min(at).max((at + 1).saturating_sub(shown));
        }
    }
}

/// The one `steps` after `now`, going round.
fn next<T: Clone + PartialEq>(all: &[T], now: Option<&T>, steps: i32) -> Option<T> {
    let count = i32::try_from(all.len()).ok().filter(|count| *count > 0)?;
    let at = now.and_then(|now| all.iter().position(|one| one == now));
    let to = match at.and_then(|at| i32::try_from(at).ok()) {
        Some(at) => (at + steps).rem_euclid(count),
        None if steps < 0 => count - 1,
        None => 0,
    };
    all.get(usize::try_from(to).ok()?).cloned()
}

impl PluginUi for Screen {
    type Msg = Msg;

    fn view(&self, cx: &ViewCx) -> Element<Msg> {
        view::draw(self, cx)
    }

    fn visible(&self) -> bool {
        self.open
    }

    fn layout(&self, _cx: &ViewCx) -> Option<PluginLayoutRequest> {
        Some(layout_request(self.open))
    }

    fn key(&self, key: &str, modifiers: AttachInputModifiers, _shortcut: bool) -> Option<Msg> {
        self.open.then(|| Msg::Key(key.to_owned(), modifiers))
    }

    fn paste(&self, text: &str) -> Option<Msg> {
        self.open.then(|| Msg::Paste(text.to_owned()))
    }

    fn update(&mut self, msg: Msg, fx: &mut Effects) {
        let cx = fx.cx;
        let mut follow = true;
        match msg {
            Msg::Key(key, modifiers) => self.pressed(&key, modifiers, fx),
            Msg::Paste(text) => {
                if let Some(Overlay::Save(name)) = &mut self.overlay {
                    name.extend(text.chars().filter(|letter| !letter.is_control()));
                }
            }
            Msg::Close => self.open = false,
            Msg::Focus(pane) => self.pane = pane,
            Msg::Fold(pane) => {
                let _ = self.layout.borrow_mut().toggle_minimize(&pane);
            }
            Msg::Resize(pane, row) => self.resize(pane, row),
            Msg::NextWindow => self.next_window(),
            Msg::PickEntry(index) => {
                self.pane = Pane::Stack;
                self.pick_entry(index);
            }
            Msg::ToggleEntry(index) => self.toggle_entry(index),
            Msg::All => self.change(ShaderCommand::All { on: None }),
            Msg::Scroll(pane, up) => {
                follow = false;
                let frame = view::Frame::of(self, &cx);
                let shown = usize::from(frame.body(pane).map_or(0, |body| body.h));
                let count = match pane {
                    Pane::Stack => self.report().map_or(0, |report| report.entries.len()),
                    Pane::Parameters => self.rows().len(),
                    Pane::Motion => MotionRow::ALL.len(),
                };
                let top = self.tops.entry(pane).or_default();
                *top = top
                    .saturating_add_signed(-2 * isize::from(up.signum()))
                    .min(count.saturating_sub(shown));
            }
            Msg::PickRow(row) => {
                self.pane = Pane::Parameters;
                self.row = row;
            }
            Msg::Turn(row, thousandths) => {
                self.pane = Pane::Parameters;
                self.turn(row, thousandths);
            }
            Msg::Step(row, steps) => {
                self.pane = Pane::Parameters;
                self.step(row, steps);
            }
            Msg::ResetRow(row) => {
                self.pane = Pane::Parameters;
                self.reset_row(row);
            }
            Msg::StepMotion(row, steps) => {
                self.pane = Pane::Motion;
                self.step_motion(row, steps);
            }
            Msg::Open(overlay) => self.open_overlay(overlay),
            Msg::PickShader(index) => self.add(index),
            Msg::NextPreset => self.change(ShaderCommand::NextPreset),
            Msg::Reset => self.reset(),
        }
        if !self.open {
            fx.release_capture();
        }
        if follow {
            self.reveal(&cx);
        }
    }
}

pub fn layout_request(open: bool) -> PluginLayoutRequest {
    let id = PluginLayoutId::new(crate::PLUGIN_ID, "panel");
    if open {
        let extent = LayoutExtent::Reserving {
            preferred: WIDTH,
            minimum: 24,
            reserve: 40,
        };
        PluginLayoutRequest::split(id, 60, LayoutEdge::Right, extent)
    } else {
        PluginLayoutRequest::hidden(id, 60)
    }
}
