//! The panel's effects: shaders that a window with a GPU draws over what it shows.
//!
//! A card is a shader with one of its presets. The card under the cursor is on show in the
//! window, on top of the stack that was built so far; adding it, or changing one of its values,
//! makes it part of that stack. The window says what it draws ([`Report`]), and this puts the
//! stack together that it is to draw instead ([`Chosen`]).

pub mod knob;

use std::collections::BTreeMap;
use std::ops::Range;

use bmux_plugin::AttachInputModifiers;
use bmux_shaders_plugin_api::shaders_chosen_v1::{Chosen, ChosenShader};
use bmux_shaders_plugin_api::shaders_late_types::{Late, Question, SlowAnswer};
use bmux_shaders_plugin_api::shaders_theme_v1::ThemeShader;
use bmux_shaders_plugin_api::shaders_types::{Animation, AnimationMode, Entry, Parameter, Report};
use bmux_shaders_plugin_api::shaders_watch_v1::Look;

use knob::Part;

/// What a shader can be drawn over, and what that is called here.
pub const PLACES: [(&str, &str); 4] = [
    ("window", "Everything"),
    ("all-panes", "All panes"),
    ("focused-pane", "The one with focus"),
    ("unfocused-panes", "The others"),
];

pub const MOVES: [(AnimationMode, &str); 3] = [
    (AnimationMode::Static, "Never"),
    (AnimationMode::OnChange, "When something changes"),
    (AnimationMode::Animated, "Always"),
];

/// What a window does with a shader whose frames come late, and what that means.
pub const LATE: [(SlowAnswer, &str, &str); 4] = [
    (
        SlowAnswer::Ask,
        "Ask",
        "You are asked when its pictures come late for some time.",
    ),
    (
        SlowAnswer::Lighter,
        "Lighter",
        "Fewer pictures a second and a softer glow, on this screen with this graphics card.",
    ),
    (
        SlowAnswer::Keep,
        "Keep",
        "It stays as it is on this screen with this graphics card, however slow.",
    ),
    (
        SlowAnswer::Off,
        "Off",
        "It is not drawn on this screen with this graphics card, until you choose it again.",
    ),
];

/// The end of the slider for frames a second: from there on, as many as the screen shows.
const FULL: f64 = 125.0;

/// A row of the stack and of the values of its chosen shader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    /// A shader of the stack.
    Shader(usize),
    Preset,
    Place,
    Moves,
    Rate,
    Late,
    /// The heading above the parameter at this place.
    Group(usize),
    Knob(usize, Part),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Msg {
    /// Show the card at this place.
    Card(usize),
    /// Show it and keep the look.
    Use(usize),
    Scroll(i16),
    /// Add the card on show to the stack, or take it out.
    Add,
    Tune,
    /// Choose a shader of the stack.
    Shader(usize),
    Toggle(usize),
    Row(usize),
    Preset(usize),
    Place(usize),
    Moves(usize),
    Late(usize),
    /// Put the slider of a row to a place from 0 to 1.
    Turn(usize, f64),
    Step(usize, i32),
    /// Every value of the chosen shader as its preset has it.
    Plain,
}

#[derive(Default)]
pub struct Effects {
    /// What the window draws; none before it was asked, and for one that draws no shaders.
    report: Option<Report>,
    /// What it does with late looks; none for one that knows nothing of them.
    answered: Option<Late>,
    /// It was asked.
    pub asked: bool,
    looks: Vec<Look>,
    /// The choice the window had when this began. None is what the configuration and the theme
    /// ask for.
    kept: Option<Chosen>,
    /// What the window made of that, with whatever commands changed in it.
    before: Option<Chosen>,
    /// The stack that was built here instead, without the card that is only being tried.
    own: Option<Chosen>,
    /// When this began.
    now: u64,
    /// The card under the cursor.
    at: usize,
    /// It is on show, and not part of the stack yet.
    trying: bool,
    pub top: usize,
    /// The stack and its values are shown instead of the cards.
    pub tuning: bool,
    /// The shader of the stack whose values are shown.
    shader: usize,
    row: usize,
    /// What was said here about late looks, by shader and preset. The window is told once the look
    /// is kept, so that leaving the panel has nothing to put back.
    said: BTreeMap<(String, Option<String>), SlowAnswer>,
}

impl Effects {
    /// Begin with the choice a look has, at `now` in milliseconds.
    pub fn open(&mut self, chosen: Option<Chosen>, now: u64) {
        self.now = now;
        self.start_from(chosen);
    }

    /// Go on from the choice of another look.
    pub fn start_from(&mut self, chosen: Option<Chosen>) {
        self.before = None;
        self.kept = chosen;
        self.learn();
        self.own = None;
        self.said.clear();
        self.trying = false;
        self.tuning = false;
        self.shader = 0;
        self.row = 0;
        self.top = usize::MAX;
        self.at = self.first_used();
    }

    /// The same look, of which nothing is only tried any more.
    pub fn kept(&mut self) {
        if self.own.is_some() || self.trying {
            self.own = self.shown();
        }
        self.trying = false;
    }

    /// The window was told what was said about late looks.
    pub fn told(&mut self) {
        self.said.clear();
    }

    /// Take what the window draws as the stack to begin with, unless that is one tried here.
    fn learn(&mut self) {
        if self.before.is_some() || self.own.is_some() || self.trying {
            return;
        }
        let Some(report) = &self.report else { return };
        let chosen = report.entries.iter().any(|entry| entry.origin == "chosen");
        // Just put back, the configured ones are not there yet.
        if self.kept.is_some() || !chosen {
            self.before = Some(from_report(report));
        }
    }

    /// Take what the window says it draws. Returns whether that is news.
    pub fn take_report(&mut self, report: Option<Report>) -> bool {
        let news = !self.asked || self.report != report;
        let first = !self.asked;
        self.asked = true;
        self.report = report;
        self.learn();
        if first && !self.trying {
            self.at = self.first_used();
        }
        news
    }

    /// Take what the window says about late looks. Returns whether that is news.
    pub fn take_late(&mut self, late: Option<Late>) -> bool {
        let news = self.answered != late;
        self.answered = late;
        news
    }

    /// What the window asks the person who sees it.
    pub fn question(&self) -> Option<&Question> {
        self.answered.as_ref()?.question.as_ref()
    }

    /// What the window does when the look of an entry is late.
    fn answer_for(&self, entry: &Entry) -> SlowAnswer {
        let answers = self.answered.iter().flat_map(|late| &late.answers);
        let mut answers = answers.filter(|one| one.key == entry.key);
        answers.next().map_or(SlowAnswer::Ask, |one| one.answer)
    }

    pub fn take_looks(&mut self, looks: Vec<Look>) {
        // The cursor stays on what it is on.
        let on = self.look(self.at).cloned();
        self.looks = looks;
        self.at = on.map_or_else(|| self.first_used(), |on| self.place_of(&on).unwrap_or(0));
    }

    /// Whether the window draws shaders at all.
    pub const fn possible(&self) -> bool {
        self.report.is_some()
    }

    pub const fn report(&self) -> Option<&Report> {
        self.report.as_ref()
    }

    /// Whether there are cards to choose from yet.
    pub const fn ready(&self) -> bool {
        !self.looks.is_empty()
    }

    /// The look at a place among all cards; the first card is no effect at all.
    pub fn look(&self, at: usize) -> Option<&Look> {
        self.looks.get(at.checked_sub(1)?)
    }

    /// How many there are to choose from, once that is known.
    pub fn count(&self) -> Option<usize> {
        Some(self.looks.len()).filter(|count| *count > 0)
    }

    fn place_of(&self, look: &Look) -> Option<usize> {
        let same = |known: &Look| known.shader == look.shader && known.preset == look.preset;
        self.looks.iter().position(same).map(|at| at + 1)
    }

    /// Whether `name` means the shader of `look`. That of a package has its full name there, and
    /// a command may have used the short one.
    fn is_shader(&self, name: &str, look: &Look) -> bool {
        if name == look.shader {
            return true;
        }
        let ends = |look: &Look| {
            look.shader
                .split_once('/')
                .is_some_and(|(_, own)| own == name)
        };
        // What is called so itself is meant first, then that of the first package.
        ends(look)
            && !self.looks.iter().any(|one| one.shader == name)
            && self
                .looks
                .iter()
                .find(|one| ends(one))
                .is_some_and(|first| first.shader == look.shader)
    }

    fn is(&self, one: &ChosenShader, look: &Look) -> bool {
        one.shader.preset == look.preset && self.is_shader(&one.shader.shader, look)
    }

    fn uses(&self, chosen: &Chosen, look: &Look) -> bool {
        let mut stack = chosen.stack.iter();
        chosen.on && stack.any(|one| one.enabled && self.is(one, look))
    }

    /// The card of the first shader in use, else that of none.
    fn first_used(&self) -> usize {
        let stack = self.stack();
        (1..=self.looks.len())
            .find(|at| self.look(*at).is_some_and(|look| self.uses(&stack, look)))
            .unwrap_or(0)
    }

    /// The places of the cards that `words` leave.
    /// `more` says what else there is to find of one.
    pub fn cards(&self, words: &[String], more: impl Fn(&Look) -> String) -> Vec<usize> {
        (0..=self.looks.len())
            .filter(|at| {
                let about = self.look(*at).map_or_else(
                    || "no effects none off plain".to_owned(),
                    |look| {
                        let kind = if look.moving {
                            "moving animated"
                        } else {
                            "still"
                        };
                        format!("{} {} {kind} {}", title(look), look.about, more(look))
                            .to_lowercase()
                    },
                );
                words.iter().all(|word| about.contains(word.as_str()))
            })
            .collect()
    }

    pub const fn at(&self) -> usize {
        self.at
    }

    /// The stack before the card on show.
    fn stack(&self) -> Chosen {
        let known = self.own.as_ref().or(self.before.as_ref());
        let mut stack = known.or(self.kept.as_ref()).cloned().unwrap_or_default();
        stack.on = true;
        stack.chosen_at = self.now;
        stack
    }

    /// What the window is to draw; none leaves it to the configuration and the theme.
    pub fn shown(&self) -> Option<Chosen> {
        if !self.trying {
            return self.own.clone().or_else(|| self.kept.clone());
        }
        let mut chosen = self.stack();
        match self.look(self.at) {
            Some(look) => {
                let mut stack = chosen.stack.iter();
                let same = stack.position(|one| self.is_shader(&one.shader.shader, look));
                put(&mut chosen, look, same);
            }
            None => chosen.stack.clear(),
        }
        Some(chosen)
    }

    /// The shaders on show, in the order they are drawn.
    pub fn list(&self) -> Vec<ChosenShader> {
        if self.trying {
            self.shown().unwrap_or_default().stack
        } else {
            self.stack().stack
        }
    }

    /// Whether a card is part of the stack that was built.
    pub fn is_used(&self, look: &Look) -> bool {
        self.uses(&self.stack(), look)
    }

    pub const fn is_trying(&self) -> bool {
        self.trying
    }

    /// Show the card at `at`. Returns whether that changes the window.
    fn try_card(&mut self, at: usize) -> bool {
        if !self.possible() || at > self.looks.len() || (at == self.at && self.trying) {
            return false;
        }
        let before = self.shown();
        self.at = at;
        // One that is in use already is on show without being tried.
        self.trying = !self
            .look(at)
            .map_or_else(|| self.stack().stack.is_empty(), |look| self.is_used(look));
        self.shown() != before
    }

    /// Make the card on show part of the stack, or take it out.
    fn add(&mut self) {
        if self.trying {
            self.kept();
            return;
        }
        let Some(look) = self.look(self.at).cloned() else {
            return;
        };
        if self.is_used(&look) {
            let mut chosen = self.stack();
            chosen.stack.retain(|one| !self.is(one, &look));
            self.own = Some(chosen);
            self.at = 0;
        }
    }

    /// Change the stack for good, with the card on show in it.
    fn change(&mut self, change: impl FnOnce(&mut Vec<ChosenShader>)) {
        let mut chosen = self.stack();
        chosen.stack = self.list();
        change(&mut chosen.stack);
        self.own = Some(chosen);
        self.trying = false;
    }

    /// As the configuration and the theme have it.
    pub fn reset(&mut self) {
        self.start_from(None);
    }

    pub const fn is_reset(&self) -> bool {
        self.own.is_none() && self.kept.is_none() && !self.trying
    }

    /// What commands call a shader of the stack.
    fn key(list: &[ChosenShader], at: usize) -> Option<String> {
        let shader = &list.get(at)?.shader;
        let place = place(shader);
        let name = format!("{}@{place}", shader.shader);
        // Two of one shader in one place are told apart by a number.
        let before = list[..at]
            .iter()
            .filter(|one| one.shader.shader == shader.shader && self::place(&one.shader) == place)
            .count();
        Some(if before == 0 {
            name
        } else {
            format!("{name}#{}", before + 1)
        })
    }

    /// What the window says about a shader of the stack.
    pub fn known(&self, at: usize) -> Option<&Entry> {
        let list = self.list();
        let key = Self::key(&list, at)?;
        let shader = &list[at].shader.shader;
        let entries = &self.report.as_ref()?.entries;
        entries
            .iter()
            .find(|entry| entry.key == key)
            // Just moved to another place: its parameters are the same.
            .or_else(|| entries.iter().find(|entry| entry.shader == *shader))
    }

    /// What the window does, or will once this look is kept, when a shader of the stack is late.
    fn late_at(&self, at: usize) -> SlowAnswer {
        let list = self.list();
        let Some(shader) = list.get(at).map(|one| &one.shader) else {
            return SlowAnswer::Ask;
        };
        let look = (shader.shader.clone(), shader.preset.clone());
        self.said.get(&look).copied().unwrap_or_else(|| {
            self.known(at)
                // Another look has its own.
                .filter(|entry| entry.preset == shader.preset)
                .map_or(SlowAnswer::Ask, |entry| self.answer_for(entry))
        })
    }

    /// Where that is in [`LATE`], for the chosen shader.
    pub fn late(&self) -> usize {
        let now = self.late_at(self.shader);
        LATE.iter()
            .position(|(known, ..)| *known == now)
            .unwrap_or(0)
    }

    /// Whether a shader of the stack is off only because it was late.
    pub fn is_off_for_late(&self, at: usize) -> bool {
        let list = self.list();
        list.get(at).is_some_and(|one| !one.enabled)
            && self.known(at).is_some_and(|entry| {
                entry.preset == list[at].shader.preset && self.answer_for(entry) == SlowAnswer::Off
            })
    }

    fn set_late(&mut self, at: usize) {
        let Some((answer, ..)) = LATE.get(at) else {
            return;
        };
        let list = self.list();
        let Some(shader) = list.get(self.shader).map(|one| one.shader.clone()) else {
            return;
        };
        if *answer != SlowAnswer::Off && self.is_off_for_late(self.shader) {
            // Any other answer is about one that is drawn.
            let place = self.shader;
            self.change(|stack| stack[place].enabled = true);
        }
        let look = (shader.shader, shader.preset);
        self.said.remove(&look);
        if self.late_at(self.shader) != *answer {
            self.said.insert(look, *answer);
        }
    }

    /// Whether the window knows what to do about late looks; an older one does not.
    const fn can_answer(&self) -> bool {
        self.answered.is_some()
    }

    /// What to tell the window about late looks, with the names commands have for them.
    pub fn answers(&self) -> Vec<(String, SlowAnswer)> {
        if !self.can_answer() {
            return Vec::new();
        }
        let list = self.list();
        let said = |one: &ChosenShader| {
            let look = (one.shader.shader.clone(), one.shader.preset.clone());
            self.said.get(&look).copied()
        };
        list.iter()
            .enumerate()
            .filter_map(|(at, one)| Some((Self::key(&list, at)?, said(one)?)))
            .collect()
    }

    pub const fn shader(&self) -> usize {
        self.shader
    }

    pub const fn row(&self) -> usize {
        self.row
    }

    pub fn rows(&self) -> Vec<Row> {
        let list = self.list();
        let mut rows: Vec<Row> = (0..list.len()).map(Row::Shader).collect();
        let Some(entry) = self.known(self.shader).filter(|_| self.shader < list.len()) else {
            return rows;
        };
        if !entry.presets.is_empty() {
            rows.push(Row::Preset);
        }
        rows.extend([Row::Place, Row::Moves]);
        if self.moves() != 0 {
            rows.push(Row::Rate);
        }
        if self.can_answer() {
            rows.push(Row::Late);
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

    /// A parameter of the chosen shader with the value it has.
    pub fn value(&self, index: usize) -> Option<(Parameter, String)> {
        let parameter = self.known(self.shader)?.parameters.get(index)?.clone();
        let list = self.list();
        let shader = &list.get(self.shader)?.shader;
        let value = shader
            .params
            .get(&parameter.name)
            .unwrap_or(&parameter.default_value)
            .clone();
        Some((parameter, value))
    }

    fn knob(&self, row: usize) -> Option<(Part, Parameter, String)> {
        let Row::Knob(index, part) = *self.rows().get(row)? else {
            return None;
        };
        let (parameter, value) = self.value(index)?;
        Some((part, parameter, value))
    }

    fn set(&mut self, name: String, value: Option<String>) {
        let at = self.shader;
        self.change(|stack| {
            if let Some(one) = stack.get_mut(at) {
                match value {
                    Some(value) => {
                        one.shader.params.insert(name, value);
                    }
                    None => {
                        one.shader.params.remove(&name);
                    }
                }
            }
        });
    }

    /// Where the chosen shader's way of moving is in [`MOVES`].
    pub fn moves(&self) -> usize {
        let list = self.list();
        let own = list
            .get(self.shader)
            .and_then(|one| one.shader.animation.mode);
        let mode = own.or_else(|| self.known(self.shader)?.animation.mode);
        MOVES
            .iter()
            .position(|(known, _)| Some(known) == mode.as_ref())
            .unwrap_or(0)
    }

    /// Frames a second while the chosen shader moves; 0 is as many as the screen shows.
    pub fn rate(&self) -> f64 {
        let list = self.list();
        let own = list
            .get(self.shader)
            .and_then(|one| one.shader.animation.fps);
        own.or_else(|| self.known(self.shader)?.animation.fps)
            .unwrap_or(30.0)
    }

    /// The presets of the chosen shader, and which one it has.
    pub fn presets(&self) -> (Vec<String>, Option<usize>) {
        let presets = self
            .known(self.shader)
            .map(|entry| entry.presets.clone())
            .unwrap_or_default();
        let list = self.list();
        let own = list
            .get(self.shader)
            .and_then(|one| one.shader.preset.as_ref());
        let at = presets.iter().position(|name| Some(name) == own);
        (presets, at)
    }

    /// The places the chosen shader can be drawn over.
    pub fn places(&self) -> Vec<(&'static str, &'static str)> {
        let targets = self
            .known(self.shader)
            .map(|entry| entry.targets.as_slice())
            .unwrap_or_default();
        PLACES
            .into_iter()
            .filter(|(place, _)| fits(targets, place))
            .collect()
    }

    fn animate(&mut self, animation: impl FnOnce(&mut Animation)) {
        let at = self.shader;
        self.change(|stack| {
            if let Some(one) = stack.get_mut(at) {
                animation(&mut one.shader.animation);
            }
        });
    }

    fn set_rate(&mut self, rate: f64) {
        let rate = if rate < FULL { rate.max(5.0) } else { 0.0 };
        self.animate(|animation| animation.fps = Some(rate));
    }

    /// Where [`Self::rate`] is on its slider, from 0 to 1.
    pub fn rate_place(&self) -> f64 {
        let rate = self.rate();
        if rate > 0.0 {
            rate.min(FULL - 5.0) / FULL
        } else {
            1.0
        }
    }

    fn set_preset(&mut self, preset: Option<String>) {
        let at = self.shader;
        self.change(|stack| {
            if let Some(one) = stack.get_mut(at) {
                // Another preset starts anew, and moves as it is meant to.
                one.shader.preset = preset;
                one.shader.params.clear();
                one.shader.animation = Animation::default();
            }
        });
    }

    fn step(&mut self, row: usize, by: i32) {
        self.row = row;
        match self.rows().get(row) {
            Some(Row::Shader(at)) => self.shader = *at,
            Some(Row::Preset) => {
                let (presets, now) = self.presets();
                let next = around(now, presets.len(), by);
                if let Some(preset) = next.and_then(|at| presets.get(at)) {
                    self.set_preset(Some(preset.clone()));
                }
            }
            Some(Row::Place) => {
                let places = self.places();
                let list = self.list();
                let now = list.get(self.shader).map(|one| place(&one.shader));
                let now = places.iter().position(|(place, _)| Some(*place) == now);
                if let Some(next) = around(now, places.len(), by) {
                    self.set_place(next);
                }
            }
            Some(Row::Moves) => {
                let next = around(Some(self.moves()), MOVES.len(), by);
                self.set_moves(next.unwrap_or(0));
            }
            Some(Row::Rate) => {
                let rate = self.rate();
                let now = if rate > 0.0 { rate.min(FULL) } else { FULL };
                self.set_rate(5.0_f64.mul_add(f64::from(by), now));
            }
            Some(Row::Late) => {
                let next = around(Some(self.late()), LATE.len(), by);
                self.set_late(next.unwrap_or(0));
            }
            Some(Row::Knob(..)) => {
                if let Some((part, parameter, now)) = self.knob(row)
                    && let Some(value) = knob::step(&parameter, &now, part, by)
                {
                    self.set(parameter.name, Some(value));
                }
            }
            Some(Row::Group(_)) | None => {}
        }
    }

    fn set_place(&mut self, at: usize) {
        let Some((place, _)) = self.places().get(at).copied() else {
            return;
        };
        let shader = self.shader;
        self.change(|stack| {
            if let Some(one) = stack.get_mut(shader) {
                one.shader.target = Some(place.to_owned());
            }
        });
    }

    fn set_moves(&mut self, at: usize) {
        if let Some((mode, _)) = MOVES.get(at) {
            self.animate(|animation| animation.mode = Some(*mode));
        }
    }

    /// Draw the chosen shader earlier or later than the others.
    fn move_shader(&mut self, by: isize) {
        let at = self.shader;
        let count = self.list().len();
        let to = at.saturating_add_signed(by);
        if to < count && to != at {
            self.change(|stack| stack.swap(at, to));
            self.shader = to;
            self.row = to;
        }
    }

    fn toggle(&mut self, at: usize) {
        self.shader = at;
        self.row = at;
        self.change(|stack| {
            if let Some(one) = stack.get_mut(at) {
                one.enabled = !one.enabled;
            }
        });
    }

    fn move_row(&mut self, by: isize) {
        let rows = self.rows();
        let mut to = self
            .row
            .saturating_add_signed(by)
            .min(rows.len().max(1) - 1);
        // Headings are passed over; one is never the first or the last.
        if matches!(rows.get(to), Some(Row::Group(_))) {
            to = to.saturating_add_signed(by.signum());
        }
        self.row = to;
        if let Some(Row::Shader(at)) = rows.get(to) {
            self.shader = *at;
        }
    }

    /// Show the stack with its values. Without one there is nothing to show.
    fn tune(&mut self) {
        let list = self.list();
        if list.is_empty() {
            return;
        }
        // Those of the card under the cursor.
        if let Some(look) = self.look(self.at)
            && let Some(at) = list.iter().position(|one| self.is(one, look))
        {
            self.shader = at;
        }
        self.shader = self.shader.min(list.len() - 1);
        self.row = self.shader;
        self.tuning = true;
    }

    /// A key while the stack is shown. Returns whether it means anything.
    pub fn tune_key(&mut self, key: &str, modifiers: AttachInputModifiers) -> bool {
        let steps = if modifiers.shift { 10 } else { 1 };
        match key {
            "up" if modifiers.shift => self.move_shader(-1),
            "down" if modifiers.shift => self.move_shader(1),
            "up" => self.move_row(-1),
            "down" => self.move_row(1),
            "pageup" => self.move_row(-8),
            "pagedown" => self.move_row(8),
            "left" => self.step(self.row, -steps),
            "right" => self.step(self.row, steps),
            "space" | " " => match self.rows().get(self.row) {
                Some(Row::Shader(at)) => self.toggle(*at),
                _ => self.step(self.row, 1),
            },
            "delete" | "backspace" => self.take_back(),
            "tab" | "backtab" => self.tuning = false,
            _ => return false,
        }
        true
    }

    /// Take a shader out of the stack, or a value back to its preset's.
    fn take_back(&mut self) {
        match self.rows().get(self.row).copied() {
            Some(Row::Shader(at)) => {
                self.change(|stack| {
                    if at < stack.len() {
                        stack.remove(at);
                    }
                });
                self.shader = at.min(self.list().len().max(1) - 1);
                self.row = self.shader;
                self.tuning = !self.list().is_empty();
            }
            Some(Row::Knob(..)) => {
                if let Some((_, parameter, _)) = self.knob(self.row) {
                    self.set(parameter.name, None);
                }
            }
            Some(Row::Late) => self.set_late(0),
            Some(Row::Moves | Row::Rate) => self.animate(|own| *own = Animation::default()),
            _ => {}
        }
    }

    /// Do what was clicked. Returns whether the look is to be kept.
    pub fn update(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Card(at) => {
                self.try_card(at);
            }
            Msg::Use(at) => {
                self.try_card(at);
                return true;
            }
            // The cards' place is known only where they are drawn.
            Msg::Scroll(_) => {}
            Msg::Add => self.add(),
            Msg::Tune if self.tuning => self.tuning = false,
            Msg::Tune => self.tune(),
            Msg::Shader(at) => {
                self.tune();
                self.shader = at;
                self.row = at;
            }
            Msg::Toggle(at) => self.toggle(at),
            Msg::Row(row) => self.row = row,
            Msg::Preset(at) => {
                let preset = self.presets().0.get(at).cloned();
                self.focus(Row::Preset);
                self.set_preset(preset);
            }
            Msg::Place(at) => {
                self.focus(Row::Place);
                self.set_place(at);
            }
            Msg::Moves(at) => {
                self.focus(Row::Moves);
                self.set_moves(at);
            }
            Msg::Late(at) => {
                self.focus(Row::Late);
                self.set_late(at);
            }
            Msg::Turn(row, place) => {
                self.row = row;
                if self.rows().get(row) == Some(&Row::Rate) {
                    self.set_rate((place * FULL / 5.0).round() * 5.0);
                } else if let Some((part, parameter, now)) = self.knob(row)
                    && let Some(value) = knob::at(&parameter, &now, part, place)
                    && value != now
                {
                    self.set(parameter.name, Some(value));
                }
            }
            Msg::Step(row, by) => self.step(row, by),
            Msg::Plain => {
                let preset = self
                    .list()
                    .get(self.shader)
                    .and_then(|one| one.shader.preset.clone());
                self.set_preset(preset);
            }
        }
        false
    }

    fn focus(&mut self, row: Row) {
        if let Some(at) = self.rows().iter().position(|known| *known == row) {
            self.row = at;
        }
    }

    /// Move the cursor to the card at `at` of those in sight.
    pub fn go(&mut self, cards: &[usize], at: usize) {
        if let Some(card) = cards.get(at) {
            self.try_card(*card);
        }
    }

    /// Whether the chosen shader has values of its own.
    pub fn is_changed(&self) -> bool {
        self.list()
            .get(self.shader)
            .is_some_and(|one| !one.shader.params.is_empty())
    }

    /// The rows in sight when `cells` of them fit.
    pub fn window(&self, count: usize, cells: u16) -> Range<usize> {
        super::screen::window(self.row, count, 1, cells)
    }
}

/// The one `by` further than `now` of `count`, going round.
fn around(now: Option<usize>, count: usize, by: i32) -> Option<usize> {
    let count = i32::try_from(count).ok().filter(|count| *count > 0)?;
    let next = match now.and_then(|now| i32::try_from(now).ok()) {
        Some(now) => (now + by).rem_euclid(count),
        None if by < 0 => count - 1,
        None => 0,
    };
    usize::try_from(next).ok()
}

fn fits(targets: &[String], place: &str) -> bool {
    let kind = if place == "window" { "window" } else { "pane" };
    targets.iter().any(|target| target == kind)
}

fn place(shader: &ThemeShader) -> &str {
    shader.target.as_deref().unwrap_or("window")
}

/// Draw `look` too, in place of the shader at `same`, which is the same with another preset.
fn put(chosen: &mut Chosen, look: &Look, same: Option<usize>) {
    chosen.on = true;
    let target = if fits(&look.targets, "window") {
        "window"
    } else {
        "all-panes"
    };
    let mut new = ChosenShader {
        shader: ThemeShader {
            shader: look.shader.clone(),
            target: Some(target.to_owned()),
            preset: look.preset.clone(),
            ..ThemeShader::default()
        },
        enabled: true,
    };
    match same.and_then(|at| chosen.stack.get_mut(at)) {
        Some(old) => {
            new.shader.target = old.shader.target.take();
            *old = new;
        }
        None => chosen.stack.push(new),
    }
}

/// What a window draws, as a choice: with the values that its presets alone would not give.
fn from_report(report: &Report) -> Chosen {
    let stack = report.entries.iter().map(|entry| ChosenShader {
        shader: ThemeShader {
            shader: entry.shader.clone(),
            target: Some(entry.target.clone()),
            preset: entry.preset.clone(),
            params: entry
                .parameters
                .iter()
                .filter(|parameter| parameter.value != parameter.default_value)
                .map(|parameter| (parameter.name.clone(), parameter.value.clone()))
                .collect(),
            animation: entry.animation.clone(),
        },
        // All of them being off is each of them being off: then one can be chosen alone.
        enabled: entry.enabled && report.on,
    });
    Chosen {
        on: true,
        stack: stack.collect(),
        chosen_at: 0,
    }
}

/// A shader's or preset's name as it is shown.
pub fn name(name: &str) -> String {
    // The package it came in is told beside it.
    let name = name.split_once('/').map_or(name, |(_, name)| name);
    let words = name.split(['-', '_', ' ']).filter(|word| !word.is_empty());
    let words: Vec<String> = words
        .map(|word| {
            // The tube, and terminals by their makers' short names: VT220, but Apple2.
            let digits = word.find(|letter: char| letter.is_ascii_digit());
            if word == "crt" || digits.is_some_and(|at| at <= 3) {
                return word.to_uppercase();
            }
            let mut letters = word.chars();
            letters
                .next()
                .map(|first| first.to_uppercase().chain(letters).collect())
                .unwrap_or_default()
        })
        .collect();
    words.join(" ")
}

pub fn title(look: &Look) -> String {
    title_of(&look.shader, look.preset.as_deref())
}

pub fn title_of(shader: &str, preset: Option<&str>) -> String {
    preset.map_or_else(
        || name(shader),
        |preset| format!("{} {}", name(shader), name(preset)),
    )
}

/// Milliseconds of the GPU's time that an entry takes for a frame.
pub fn cost(entry: &Entry) -> Option<f64> {
    let sum: u32 = entry.passes.iter().map(|pass| pass.gpu_us).sum();
    (sum > 0).then(|| f64::from(sum) / 1_000.0)
}

/// The graphics card's name, out of what a window says of what it draws with.
pub fn card(adapter: &str) -> &str {
    let quoted = adapter
        .strip_prefix("gpu=\"")
        .and_then(|rest| rest.split('"').next());
    // Behind the name, some drivers give their own in brackets.
    let name = quoted.unwrap_or(adapter);
    name.split(" (").next().unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use bmux_shaders_plugin_api::shaders_types::{ParameterKind, PassCost};

    use super::*;
    use bmux_shaders_plugin_api::shaders_late_types::LookAnswer;

    fn look(shader: &str, preset: Option<&str>) -> Look {
        Look {
            shader: shader.to_owned(),
            preset: preset.map(str::to_owned),
            about: String::new(),
            targets: vec!["window".to_owned(), "pane".to_owned()],
            moving: false,
            tint: String::new(),
        }
    }

    fn entry(shader: &str, preset: Option<&str>) -> Entry {
        Entry {
            key: format!("{shader}@window"),
            shader: shader.to_owned(),
            target: "window".to_owned(),
            targets: vec!["window".to_owned(), "pane".to_owned()],
            enabled: true,
            preset: preset.map(str::to_owned),
            presets: vec!["amber".to_owned(), "green".to_owned()],
            parameters: vec![Parameter {
                name: "glow".to_owned(),
                kind: ParameterKind::Float,
                max: 1.0,
                step: 0.1,
                value: "0.5".to_owned(),
                default_value: "0.3".to_owned(),
                ..Parameter::default()
            }],
            passes: vec![PassCost {
                name: "tube".to_owned(),
                gpu_us: 420,
            }],
            ..Entry::default()
        }
    }

    fn effects(chosen: Option<Chosen>, drawn: Vec<Entry>) -> Effects {
        let mut effects = Effects::default();
        effects.open(chosen, 7);
        effects.take_report(Some(Report {
            on: true,
            entries: drawn,
            ..Report::default()
        }));
        effects.take_looks(vec![
            look("bloom", None),
            look("crt", None),
            look("crt", Some("amber")),
            look("crt", Some("green")),
        ]);
        effects
    }

    fn names(chosen: Option<Chosen>) -> Vec<(String, Option<String>)> {
        let stack = chosen.expect("a choice").stack.into_iter();
        stack
            .map(|one| (one.shader.shader, one.shader.preset))
            .collect()
    }

    #[test]
    fn passing_cards_shows_each_over_the_stack_and_leaves_it_alone() {
        let mut effects = effects(None, vec![entry("crt", Some("amber"))]);
        // On the one in use, and nothing chosen yet.
        assert_eq!(effects.at(), 3);
        assert_eq!(effects.shown(), None);
        effects.update(Msg::Card(4));
        let green = ("crt".to_owned(), Some("green".to_owned()));
        assert_eq!(names(effects.shown()), [green]);
        effects.update(Msg::Card(1));
        let amber = ("crt".to_owned(), Some("amber".to_owned()));
        let bloom = ("bloom".to_owned(), None);
        assert_eq!(names(effects.shown()), [amber.clone(), bloom.clone()]);
        // Back on the first, all is as it was.
        effects.update(Msg::Card(3));
        assert_eq!(effects.shown(), None);
        effects.update(Msg::Card(0));
        assert_eq!(names(effects.shown()), []);

        effects.update(Msg::Card(1));
        effects.update(Msg::Add);
        effects.update(Msg::Card(3));
        assert_eq!(names(effects.shown()), [amber, bloom.clone()]);
        effects.update(Msg::Add);
        assert_eq!(names(effects.shown()), [bloom]);
    }

    #[test]
    fn a_packages_shader_is_known_by_its_short_name() {
        let mut effects = effects(None, vec![entry("dusk", None)]);
        effects.take_looks(vec![
            look("a.pack/dusk", None),
            look("a.pack/dusk", Some("late")),
            look("b.pack/dusk", None),
            look("crt", None),
            look("c.pack/crt", None),
        ]);
        let used = |effects: &Effects, at| effects.is_used(effects.look(at).unwrap());
        assert!(used(&effects, 1) && !used(&effects, 3));
        effects.update(Msg::Card(2));
        let late = ("a.pack/dusk".to_owned(), Some("late".to_owned()));
        assert_eq!(names(effects.shown()), [late], "in its place");
        assert!(!effects.is_shader("crt", &look("c.pack/crt", None)));
    }

    #[test]
    fn a_value_joins_what_the_window_had_and_goes_back() {
        let mut effects = effects(None, vec![entry("crt", Some("amber"))]);
        effects.update(Msg::Tune);
        let row = effects
            .rows()
            .iter()
            .position(|row| *row == Row::Knob(0, Part::Whole))
            .unwrap();
        // The configuration's value, not the preset's.
        assert_eq!(effects.value(0).unwrap().1, "0.5");
        effects.update(Msg::Step(row, 1));
        assert_eq!(effects.value(0).unwrap().1, "0.6");
        let chosen = effects.shown().unwrap();
        assert_eq!(chosen.stack[0].shader.params["glow"], "0.6");
        assert!(effects.tune_key("delete", AttachInputModifiers::default()));
        assert_eq!(effects.value(0).unwrap().1, "0.3");
        assert!(!effects.is_changed());
    }

    /// A window with one effect says what it does when that runs late.
    fn hear(effects: &mut Effects, answer: SlowAnswer) {
        let entry = Entry {
            enabled: answer != SlowAnswer::Off,
            ..entry("crt", Some("amber"))
        };
        let key = entry.key.clone();
        effects.take_late(Some(Late {
            answers: vec![LookAnswer { key, answer }],
            ..Late::default()
        }));
        effects.take_report(Some(Report {
            on: true,
            entries: vec![entry],
            ..Report::default()
        }));
    }

    #[test]
    fn what_is_said_about_a_late_look_waits_and_belongs_to_it() {
        let mut effects = effects(None, vec![entry("crt", Some("amber"))]);
        effects.update(Msg::Tune);
        assert!(!effects.rows().contains(&Row::Late), "an older window");
        hear(&mut effects, SlowAnswer::Ask);
        assert!(effects.rows().contains(&Row::Late));
        effects.update(Msg::Late(1));
        assert_eq!(LATE[effects.late()].0, SlowAnswer::Lighter);
        assert_eq!(effects.shown(), None, "the look is the same");
        let lighter = ("crt@window".to_owned(), SlowAnswer::Lighter);
        assert_eq!(effects.answers(), std::slice::from_ref(&lighter));
        // Another look of the shader has its own, and nothing is said about one not in use.
        effects.update(Msg::Preset(1));
        assert_eq!(LATE[effects.late()].0, SlowAnswer::Ask);
        assert_eq!(effects.answers(), []);
        effects.update(Msg::Preset(0));
        assert_eq!(effects.answers(), [lighter]);
        effects.update(Msg::Late(0));
        assert_eq!(effects.answers(), [], "as the window has it");
        effects.update(Msg::Late(1));
        assert!(effects.take_late(None));
        assert_eq!(effects.answers(), [], "an older window took its place");
        hear(&mut effects, SlowAnswer::Ask);
        effects.update(Msg::Late(3));
        effects.open(None, 9);
        assert_eq!(effects.answers(), [], "left without keeping it");
    }

    #[test]
    fn the_rate_ends_at_what_the_screen_shows() {
        let mut moving = entry("crt", Some("amber"));
        moving.animation = Animation {
            mode: Some(AnimationMode::Animated),
            fps: Some(0.0),
            ..Animation::default()
        };
        let mut effects = effects(None, vec![moving]);
        effects.update(Msg::Tune);
        let row = effects.rows().iter().position(|row| *row == Row::Rate);
        let row = row.expect("a row for the rate");
        let mut rate_after = |msg| {
            effects.update(msg);
            (effects.rate(), effects.rate_place())
        };
        assert_eq!(rate_after(Msg::Step(row, 1)), (0.0, 1.0));
        assert_eq!(rate_after(Msg::Step(row, -1)), (120.0, 0.96));
        assert_eq!(rate_after(Msg::Turn(row, 0.0)), (5.0, 0.04));
        assert_eq!(rate_after(Msg::Turn(row, 0.48)), (60.0, 0.48));
        assert_eq!(rate_after(Msg::Turn(row, 1.0)), (0.0, 1.0));
    }

    #[test]
    fn a_look_that_is_off_for_being_late_comes_back() {
        let kept = Chosen {
            on: true,
            stack: vec![ChosenShader {
                shader: ThemeShader {
                    shader: "crt".to_owned(),
                    preset: Some("amber".to_owned()),
                    ..ThemeShader::default()
                },
                enabled: true,
            }],
            chosen_at: 3,
        };
        let mut effects = Effects::default();
        effects.open(Some(kept.clone()), 7);
        hear(&mut effects, SlowAnswer::Off);
        effects.update(Msg::Shader(0));
        assert!(effects.is_off_for_late(0));
        assert_eq!(effects.shown(), Some(kept), "looking changes nothing");
        effects.update(Msg::Late(2));
        assert!(!effects.is_off_for_late(0));
        let shown = effects.shown().unwrap();
        assert!(shown.stack[0].enabled && shown.chosen_at == 7);
        assert_eq!(
            effects.answers(),
            [("crt@window".to_owned(), SlowAnswer::Keep)]
        );
    }

    #[test]
    fn shaders_go_off_move_and_leave() {
        let none = AttachInputModifiers::default();
        let shift = AttachInputModifiers {
            shift: true,
            ..none
        };
        let mut effects = effects(None, vec![entry("crt", None), entry("bloom", None)]);
        effects.update(Msg::Shader(0));
        assert!(effects.tune_key("space", none));
        assert!(!effects.shown().unwrap().stack[0].enabled);
        effects.tune_key("down", shift);
        assert_eq!(effects.list()[1].shader.shader, "crt");
        assert_eq!(effects.shader(), 1);
        effects.tune_key("delete", none);
        assert_eq!(effects.list().len(), 1);
        effects.tune_key("delete", none);
        assert!(!effects.tuning);
        assert_eq!(effects.shown().unwrap().stack.len(), 0);
        effects.reset();
        assert_eq!(effects.shown(), None);
    }

    #[test]
    fn shaders_that_are_all_off_come_back_one_by_one() {
        let mut effects = Effects::default();
        effects.open(None, 7);
        effects.take_report(Some(Report {
            on: false,
            entries: vec![entry("crt", Some("amber"))],
            ..Report::default()
        }));
        effects.take_looks(vec![look("bloom", None), look("crt", Some("amber"))]);
        assert_eq!(effects.at(), 0);
        effects.update(Msg::Card(1));
        let shown = effects.shown().unwrap();
        let on: Vec<bool> = shown.stack.iter().map(|one| one.enabled).collect();
        assert_eq!(on, [false, true]);
    }

    /// Switched off by a command, the same shaders are drawn once they are chosen again, and Esc
    /// finds the choice that was switched off.
    #[test]
    fn a_choice_made_again_is_another_one() {
        let kept = Chosen {
            on: true,
            stack: vec![ChosenShader {
                shader: ThemeShader {
                    shader: "crt".to_owned(),
                    preset: Some("amber".to_owned()),
                    target: Some("window".to_owned()),
                    ..ThemeShader::default()
                },
                enabled: true,
            }],
            chosen_at: 3,
        };
        let mut effects = Effects::default();
        effects.open(Some(kept.clone()), 7);
        effects.take_report(Some(Report {
            on: false,
            entries: vec![entry("crt", Some("amber"))],
            ..Report::default()
        }));
        effects.take_looks(vec![look("crt", Some("amber"))]);
        assert_eq!(effects.shown(), Some(kept.clone()));
        assert!(!effects.is_used(&look("crt", Some("amber"))));
        effects.update(Msg::Card(1));
        let again = effects.shown().unwrap();
        assert_eq!(again.chosen_at, 7);
        assert!(again.stack[0].enabled);
        effects.open(Some(kept.clone()), 9);
        assert_eq!(effects.shown(), Some(kept));
    }

    #[test]
    fn names_read_well_and_costs_add_up() {
        let adapter = "gpu=\"AMD Radeon 610M (RADV RAPHAEL)\" gpu_kind=\"IntegratedGpu\"";
        assert_eq!(card(adapter), "AMD Radeon 610M");
        assert_eq!(card("Some card"), "Some card");
        assert_eq!(card(""), "");
        assert_eq!(title(&look("crt", Some("vt220"))), "CRT VT220");
        assert_eq!(title(&look("focus-dim", None)), "Focus Dim");
        assert_eq!(title(&look("example.pack/dusk", None)), "Dusk");
        assert_eq!(cost(&entry("crt", None)), Some(0.42));
        assert_eq!(cost(&Entry::default()), None);
    }
}
