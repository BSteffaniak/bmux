//! What the panel shows, and what keys and the pointer do to it.
//!
//! Nothing here waits: what the window or a file has to follow is asked of the panel's task
//! ([`super::Work`]) with an [`Ask`].

use std::ops::Range;
use std::sync::Arc;

use bmux_color::{Rgb, ensure_contrast};
use bmux_plugin::AttachInputModifiers;
use bmux_plugin_ui::{Effects, Element, PluginUi, ViewCx};
use bmux_plugin_ui_kit::Palette;
use bmux_plugin_ui_kit::card::Grid;
use bmux_plugin_ui_kit::control::{edit, one_line};
use bmux_plugin_ui_kit::picker::{Part, Picker};
use bmux_shaders_plugin_api::shaders_chosen_v1::Chosen;
use bmux_shaders_plugin_api::shaders_late_types::SlowAnswer;
use bmux_shaders_plugin_api::shaders_theme_v1::ThemeShader;
use bmux_text_edit::TextEditBuffer;
use switchy_async::sync::mpsc;

use super::effects::{self, Effects as EffectStack};
use super::mini::{self, Mini, Pictures, STYLES, style_index};
use super::server::{FEWER_THEMES, OLDER, RESTART, Server};
use super::view::{self, Frame};
use crate::ThemeSelection;
use crate::control_contract::appearance_origins_v1::Origins;
use crate::control_contract::appearance_v1::{Borders, Colors, Draft, Line, LineChange};
use crate::control_contract::appearance_v2::{Changes, Entry, Gallery};

/// What the panel's task is asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum Ask {
    /// Show this in the window, unless something else is asked for at once.
    Show(Look),
    /// Tell the window this about effects that run late, by their names there, once the look that
    /// is asked for next is kept.
    Answer(Vec<(String, SlowAnswer)>),
    Keep(Look),
    /// Put back what was there before the first look was shown.
    Restore,
    Favorite(String, bool),
    /// Write the draft of the look as this theme, and keep it.
    Save {
        name: String,
        replace: bool,
        look: Look,
    },
    Delete(String),
    /// Follow what the window draws while its effects are on show.
    Effects,
}

/// What there is to choose from.
#[derive(Debug)]
pub struct Offer {
    pub gallery: Gallery,
    /// The shaders the window has kept.
    pub effects: Option<Chosen>,
    pub origins: Origins,
}

/// A look, as the window shows it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Look {
    /// Empty for what the configuration names.
    pub theme: String,
    pub changes: Changes,
    pub draft: Option<Draft>,
    /// The shaders instead of those of the configuration and the theme.
    pub effects: Option<Chosen>,
    pub window_only: bool,
}

impl Look {
    /// The look a window has kept.
    pub fn kept(
        selection: &ThemeSelection,
        changes: Changes,
        effects: Option<Chosen>,
        window_only: bool,
    ) -> Self {
        Self {
            theme: match selection {
                ThemeSelection::Configured => String::new(),
                ThemeSelection::Preset { name } => name.clone(),
            },
            changes,
            draft: None,
            effects,
            window_only,
        }
    }

    pub fn selection(&self) -> ThemeSelection {
        if self.theme.is_empty() {
            ThemeSelection::Configured
        } else {
            ThemeSelection::Preset {
                name: self.theme.clone(),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Section {
    #[default]
    Themes,
    Effects,
    Borders,
}

/// Milliseconds since 1970.
fn now() -> u64 {
    let since = switchy_time::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

impl Section {
    /// What a command line calls it.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Themes => "themes",
            Self::Effects => "effects",
            Self::Borders => "borders",
        }
    }

    pub const ALL: [Self; 3] = [Self::Themes, Self::Effects, Self::Borders];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Themes => "Themes",
            Self::Effects => "Effects",
            Self::Borders => "Borders",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Dark,
    Light,
    Favorites,
}

impl Filter {
    pub const ALL: [Self; 4] = [Self::All, Self::Dark, Self::Light, Self::Favorites];

    pub const fn name(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::Favorites => "★",
        }
    }
}

/// A pane whose border is changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Pane {
    #[default]
    Focused,
    Others,
    Zoomed,
}

impl Pane {
    pub const ALL: [Self; 3] = [Self::Focused, Self::Others, Self::Zoomed];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Focused => "With focus",
            Self::Others => "Others",
            Self::Zoomed => "Zoomed",
        }
    }

    pub const fn line(self, borders: &Borders) -> &Line {
        match self {
            Self::Focused => &borders.focused,
            Self::Others => &borders.unfocused,
            Self::Zoomed => &borders.zoomed,
        }
    }

    pub const fn change(self, changes: &Changes) -> &LineChange {
        match self {
            Self::Focused => &changes.focused,
            Self::Others => &changes.unfocused,
            Self::Zoomed => &changes.zoomed,
        }
    }

    const fn change_mut(self, changes: &mut Changes) -> &mut LineChange {
        match self {
            Self::Focused => &mut changes.focused,
            Self::Others => &mut changes.unfocused,
            Self::Zoomed => &mut changes.zoomed,
        }
    }
}

/// A setting of the borders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Row {
    #[default]
    Pane,
    Style,
    Color,
    Gradient,
    From,
    To,
    Axis,
    /// The panes' own colors, not a border's.
    Inside,
}

impl Row {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Pane => "Pane",
            Self::Style => "Style",
            Self::Color => "Color",
            Self::Gradient => "Gradient",
            Self::From => "From",
            Self::To => "To",
            Self::Axis => "Direction",
            Self::Inside => "Inside",
        }
    }
}

pub const AXES: [(&str, &str); 3] = [
    ("horizontal", "Across"),
    ("vertical", "Down"),
    ("diagonal", "Diagonal"),
];

/// Settings the search finds, by these words.
pub const SETTINGS: [(&str, &str, Row); 5] = [
    (
        "Border style",
        "pane line rounded thick double dashed",
        Row::Style,
    ),
    ("Border color", "pane line", Row::Color),
    ("Border gradient", "pane line fade direction", Row::Gradient),
    ("Border of a zoomed pane", "line style color", Row::Pane),
    (
        "Colors of the panes",
        "background text terminal theme inside",
        Row::Inside,
    ),
];

/// A color a theme's editor changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Text,
    Ground,
    Cursor,
    Selection,
    Border,
    QuietBorder,
    GradientFrom,
    GradientTo,
    Bar,
    BarText,
    Tab,
}

impl Role {
    pub const ALL: [Self; 11] = [
        Self::Text,
        Self::Ground,
        Self::Cursor,
        Self::Selection,
        Self::Border,
        Self::QuietBorder,
        Self::GradientFrom,
        Self::GradientTo,
        Self::Bar,
        Self::BarText,
        Self::Tab,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Ground => "Background",
            Self::Cursor => "Cursor",
            Self::Selection => "Selection",
            Self::Border => "Border",
            Self::QuietBorder => "Other borders",
            Self::GradientFrom => "Gradient from",
            Self::GradientTo => "Gradient to",
            Self::Bar => "Bar",
            Self::BarText => "Bar text",
            Self::Tab => "Active tab",
        }
    }

    pub const fn of(self, colors: &Colors) -> &String {
        match self {
            Self::Text => &colors.foreground,
            Self::Ground => &colors.background,
            Self::Cursor => &colors.cursor,
            Self::Selection => &colors.selection,
            Self::Border => &colors.border,
            Self::QuietBorder => &colors.quiet_border,
            Self::GradientFrom => &colors.gradient_from,
            Self::GradientTo => &colors.gradient_to,
            Self::Bar => &colors.status_background,
            Self::BarText => &colors.status_foreground,
            Self::Tab => &colors.tab,
        }
    }

    const fn of_mut(self, colors: &mut Colors) -> &mut String {
        match self {
            Self::Text => &mut colors.foreground,
            Self::Ground => &mut colors.background,
            Self::Cursor => &mut colors.cursor,
            Self::Selection => &mut colors.selection,
            Self::Border => &mut colors.border,
            Self::QuietBorder => &mut colors.quiet_border,
            Self::GradientFrom => &mut colors.gradient_from,
            Self::GradientTo => &mut colors.gradient_to,
            Self::Bar => &mut colors.status_background,
            Self::BarText => &mut colors.status_foreground,
            Self::Tab => &mut colors.tab,
        }
    }

    /// What it is read on, and the contrast it needs there. The quiet ones only have to show.
    const fn against(self) -> Option<(Self, f64)> {
        match self {
            Self::Text => Some((Self::Ground, 4.5)),
            Self::Cursor | Self::Border => Some((Self::Ground, 3.0)),
            Self::BarText | Self::Tab => Some((Self::Bar, 4.5)),
            // The text on it is what has to be read.
            Self::Selection => Some((Self::Text, 3.0)),
            Self::Ground
            | Self::QuietBorder
            | Self::GradientFrom
            | Self::GradientTo
            | Self::Bar => None,
        }
    }

    /// The contrast it has, and whether that is enough.
    pub fn contrast(self, colors: &Colors) -> Option<(f64, bool)> {
        let (other, least) = self.against()?;
        let color = |role: Self| Rgb::from_hex(role.of(colors)).ok();
        let ratio = color(self)?.contrast_ratio(color(other)?);
        Some((ratio, ratio >= least))
    }
}

/// A theme being edited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    /// The theme it began as.
    pub base: Entry,
    pub colors: Colors,
    pub role: usize,
}

impl Editor {
    pub const fn role(&self) -> Role {
        Role::ALL[self.role]
    }

    pub fn dirty(&self) -> bool {
        self.colors != self.base.colors
    }

    fn draft(&self) -> Draft {
        Draft {
            name: self.base.name.clone(),
            colors: self.colors.clone(),
        }
    }
}

/// A color being picked.
#[derive(Debug, Clone)]
pub struct Picking {
    pub picker: Picker,
    pub part: Part,
    /// The digits typed so far; empty until one is.
    pub typed: TextEditBuffer,
    /// What Esc goes back to.
    before: Before,
}

/// The look before a color was picked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Before {
    Changes(Changes),
    Colors(Colors),
}

/// What a dialog's yes does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    /// Name the edited theme.
    Name,
    /// Throw the edits away.
    Discard,
    Delete(String),
}

#[derive(Debug, Clone)]
pub struct Dialog {
    pub question: Question,
    pub title: String,
    pub text: String,
    pub yes: &'static str,
    pub input: Option<TextEditBuffer>,
    pub problem: Option<String>,
}

/// Where the cursor is among the themes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spot {
    /// A setting the search found.
    Setting(usize),
    Theme(usize),
}

#[derive(Debug, Clone)]
pub enum Msg {
    Key(String, AttachInputModifiers),
    Paste(String),
    Section(Section),
    Filter(Filter),
    Theme(usize),
    /// Choose a theme and keep it.
    Use(usize),
    Setting(usize),
    Scroll(i16),
    Row(Row),
    Pane(Pane),
    Style(Option<usize>),
    /// One of [`Screen::suggested`] for a row; none is the theme's own.
    Color(Row, Option<usize>),
    Gradient(usize),
    Axis(usize),
    Pick(Row),
    Role(usize),
    PickRole(usize),
    PickAt(Part, f64),
    PickBy(Part, i16),
    WindowOnly(bool),
    Effects(effects::Msg),
    /// Whether panes use the theme's colors.
    Panes(bool),
    Do(Command),
    Yes,
    No,
    /// Take the click: nothing below the panel should get it.
    Nothing,
}

/// What a button or a shortcut does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Keep,
    Close,
    Favorite,
    Edit,
    Delete,
    Hide,
    /// Everything the theme's own again.
    Reset,
    Save,
    Fix,
    PickDone,
}

/// What says whether panes use the theme's colors.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PanesBy {
    /// Choosing a theme does.
    Theme,
    /// The switch did.
    Switch,
}

pub struct Screen {
    pub open: bool,
    /// Out of the way, to see the window.
    pub hidden: bool,
    pub look: Palette,
    pub gallery: Option<Arc<Gallery>>,
    origins: Origins,
    /// What the window's server can do.
    pub server: Server,
    /// How to get a newer one.
    pub restart: &'static str,
    pub notice: Option<(String, bool)>,
    /// Something is being kept or saved: no more of it until that is done.
    pub busy: bool,
    pub section: Section,
    pub search: TextEditBuffer,
    pub filter: Filter,
    /// The look on show.
    pub now: Look,
    /// The look in use.
    kept: Look,
    /// Of the settings the search found; none when a theme is chosen.
    setting: Option<usize>,
    /// The first row of cards in sight.
    pub top: usize,
    pub pane: Pane,
    pub row: Row,
    panes_by: PanesBy,
    pub effects: EffectStack,
    pub editor: Option<Editor>,
    pub picking: Option<Picking>,
    pub dialog: Option<Dialog>,
    pub pictures: Pictures,
    asks: mpsc::UnboundedSender<Ask>,
}

impl Screen {
    pub fn new(asks: mpsc::UnboundedSender<Ask>) -> Self {
        Self {
            open: false,
            hidden: false,
            look: Palette::default(),
            gallery: None,
            origins: Origins::default(),
            server: Server::default(),
            restart: RESTART,
            notice: None,
            busy: false,
            section: Section::default(),
            search: TextEditBuffer::new(),
            filter: Filter::default(),
            now: Look::default(),
            kept: Look::default(),
            setting: None,
            top: 0,
            pane: Pane::default(),
            row: Row::Style,
            panes_by: PanesBy::Theme,
            effects: EffectStack::default(),
            editor: None,
            picking: None,
            dialog: None,
            pictures: Pictures::default(),
            asks,
        }
    }

    /// Show the panel, as it was left but for the look, which is the window's.
    pub fn show(&mut self) {
        self.open = true;
        self.hidden = false;
        self.busy = false;
        self.notice = None;
        self.search.clear();
        self.filter = Filter::All;
        self.setting = None;
        self.editor = None;
        self.picking = None;
        self.dialog = None;
        // They may have changed since, or this may be another window.
        self.effects = EffectStack::default();
        self.watch_effects();
    }

    /// Take what there is to choose from. The first time after opening, the window's look is
    /// the one on show.
    pub fn take(&mut self, offer: Offer, opened: bool) {
        let Offer {
            gallery,
            effects,
            origins,
        } = offer;
        self.origins = origins;
        self.kept = Look::kept(
            &gallery.current.selection,
            gallery.changes.clone(),
            effects,
            gallery.window_only,
        );
        if opened {
            self.now = self.kept.clone();
            self.panes_by = PanesBy::Theme;
            self.effects.open(self.now.effects.clone(), now());
            if !self.server.has_borders() {
                self.notice = Some((FEWER_THEMES.to_owned(), false));
            }
        }
        self.gallery = Some(Arc::new(gallery));
        self.top = usize::MAX;
        // Typed before there was anything to find.
        if opened && !self.search.is_empty() {
            self.searched();
        }
        self.leave_removed();
    }

    /// Go to what the configuration names when the theme on show went with its package. The
    /// window keeps the colors it has until something is chosen.
    fn leave_removed(&mut self) {
        if self.chosen().is_some() {
            return;
        }
        let gone = std::mem::take(&mut self.now.theme);
        self.editor = None;
        self.notice = Some((
            format!(
                "The theme {} is not installed any more. This window keeps its colors until you \
                 choose another look.",
                title_of(&gone)
            ),
            false,
        ));
    }

    pub fn tell(&mut self, text: impl Into<String>, bad: bool) {
        self.notice = Some((text.into(), bad));
        self.busy = false;
    }

    /// Every theme, what the configuration names first.
    fn all(&self) -> impl Iterator<Item = &Entry> {
        self.gallery
            .iter()
            .flat_map(|gallery| std::iter::once(&gallery.configured).chain(&gallery.themes))
    }

    /// The package that a theme or a shader called `name` came in, as it calls itself.
    pub fn package<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        let (id, _) = name.split_once('/')?;
        let mut packages = self.origins.packages.iter();
        let known = packages.find(|package| package.id == id);
        Some(known.map_or(id, |package| &package.name))
    }

    /// The shaders that a theme brings.
    pub fn brings(&self, theme: &str) -> &[ThemeShader] {
        let mut looks = self.origins.looks.iter();
        let look = looks.find(|look| look.theme == theme);
        look.map_or(&[], |look| &look.shaders.stack)
    }

    /// Whether the window draws the shaders that the theme on show brings, and none chosen
    /// instead.
    pub const fn has_its_effects(&self) -> bool {
        self.now.effects.is_none()
    }

    pub fn is_favorite(&self, name: &str) -> bool {
        self.gallery
            .as_ref()
            .is_some_and(|gallery| gallery.favorites.iter().any(|known| known == name))
    }

    pub fn is_kept(&self, entry: &Entry) -> bool {
        self.kept.theme == entry.name
    }

    /// The themes the filter and the search leave.
    pub fn themes(&self) -> Vec<&Entry> {
        let words = self.words();
        self.all()
            .filter(|entry| {
                let light = || Mini::of(entry, &Changes::default()).is_light();
                match self.filter {
                    Filter::All => true,
                    Filter::Dark => !light(),
                    Filter::Light => light(),
                    Filter::Favorites => self.is_favorite(&entry.name),
                }
            })
            .filter(|entry| {
                if words.is_empty() {
                    return true;
                }
                let kind = |is, word: &'static str| if is { word } else { "" };
                let light = Mini::of(entry, &Changes::default()).is_light();
                let about = format!(
                    "{} {} {} {} {} {} {} {}",
                    title(entry),
                    entry.name,
                    self.package(&entry.name).unwrap_or_default(),
                    kind(entry.name.contains('/'), "installed"),
                    entry.description,
                    if light { "light" } else { "dark" },
                    kind(entry.own, "yours own"),
                    kind(entry.animated, "animated"),
                )
                .to_lowercase();
                words.iter().all(|word| about.contains(word.as_str()))
            })
            .collect()
    }

    /// The settings the search finds.
    pub fn settings(&self) -> Vec<usize> {
        let words = self.words();
        if words.is_empty() {
            return Vec::new();
        }
        (0..SETTINGS.len())
            .filter(|at| {
                let (name, more, row) = SETTINGS[*at];
                let can = match row {
                    Row::Inside => self.server.is_whole(),
                    _ => self.server.has_borders(),
                };
                let about = format!("{name} {more}").to_lowercase();
                can && words.iter().all(|word| about.contains(word.as_str()))
            })
            .collect()
    }

    fn words(&self) -> Vec<String> {
        self.search
            .text()
            .split_whitespace()
            .map(str::to_lowercase)
            .collect()
    }

    pub fn chosen(&self) -> Option<&Entry> {
        self.all().find(|entry| entry.name == self.now.theme)
    }

    /// Where the cursor is. The theme on show may be filtered out.
    pub fn spot(&self) -> Option<Spot> {
        let settings = self.settings();
        if let Some(at) = self.setting.filter(|at| *at < settings.len()) {
            return Some(Spot::Setting(at));
        }
        let themes = self.themes();
        themes
            .iter()
            .position(|entry| entry.name == self.now.theme)
            .map(Spot::Theme)
            .or_else(|| (themes.is_empty() && !settings.is_empty()).then_some(Spot::Setting(0)))
    }

    /// The colors and borders of the look on show.
    pub fn mini(&self) -> Option<Mini> {
        let entry = self.chosen()?;
        let edited = |colors: &Colors| {
            let mut borders = mini::borders(&entry.borders, &Changes::default());
            borders.focused.color.clone_from(&colors.border);
            borders
                .focused
                .gradient_from
                .clone_from(&colors.gradient_from);
            borders.focused.gradient_to.clone_from(&colors.gradient_to);
            borders.unfocused.color.clone_from(&colors.quiet_border);
            Mini::new(
                colors,
                &entry.mode,
                mini::borders(&borders, &self.now.changes),
            )
        };
        let mut mini = self.editor.as_ref().map_or_else(
            || Mini::of(entry, &self.now.changes),
            |editor| edited(&editor.colors),
        );
        mini.zoomed =
            self.section == Section::Borders && self.editor.is_none() && self.pane == Pane::Zoomed;
        Some(mini)
    }

    /// The border on show of the pane being changed.
    pub fn line(&self) -> Line {
        self.chosen().map_or_else(Line::default, |entry| {
            let borders = mini::borders(&entry.borders, &self.now.changes);
            self.pane.line(&borders).clone()
        })
    }

    pub const fn change(&self) -> &LineChange {
        self.pane.change(&self.now.changes)
    }

    /// 0 for the theme's gradient, 1 for none, 2 for one of the user's.
    pub const fn gradient(&self) -> usize {
        let change = self.change();
        match (&change.gradient_from, &change.gradient_to) {
            (None, None) => 0,
            (Some(from), Some(to)) if from.is_empty() && to.is_empty() => 1,
            _ => 2,
        }
    }

    /// The settings of the borders in sight.
    pub const fn rows(&self) -> &'static [Row] {
        let rows: &[Row] = if self.gradient() == 2 {
            &[
                Row::Pane,
                Row::Style,
                Row::Color,
                Row::Gradient,
                Row::From,
                Row::To,
                Row::Axis,
                Row::Inside,
            ]
        } else {
            &[
                Row::Pane,
                Row::Style,
                Row::Color,
                Row::Gradient,
                Row::Inside,
            ]
        };
        match rows.split_last() {
            Some((Row::Inside, borders)) if !self.server.is_whole() => borders,
            _ => rows,
        }
    }

    /// The theme's own colors, to choose a border's from.
    pub fn suggested(&self) -> Vec<String> {
        let Some(entry) = self.chosen() else {
            return Vec::new();
        };
        let colors = &entry.colors;
        let mut some = Vec::new();
        for color in [
            &colors.border,
            &colors.cursor,
            &colors.tab,
            &colors.gradient_from,
            &colors.gradient_to,
            &colors.foreground,
            &colors.quiet_border,
        ] {
            let color = color.to_lowercase();
            if !color.is_empty() && !some.contains(&color) {
                some.push(color);
            }
        }
        some
    }

    /// The change that `row` makes.
    pub const fn color_of(&self, row: Row) -> Option<&String> {
        let change = self.change();
        match row {
            Row::Color => change.color.as_ref(),
            Row::From => change.gradient_from.as_ref(),
            Row::To => change.gradient_to.as_ref(),
            _ => None,
        }
    }

    /// Have the window say what it draws while that is on show.
    fn watch_effects(&self) {
        if self.open && self.section == Section::Effects && self.server.is_whole() {
            let _ = self.asks.send(Ask::Effects);
        }
    }

    /// The effects the search leaves.
    pub fn effect_cards(&self) -> Vec<usize> {
        self.effects.cards(&self.words(), |look| {
            let package = self.package(&look.shader).unwrap_or_default();
            format!("{package} {}", look.shader)
        })
    }

    /// The first row of their cards in sight. Until it is scrolled, the chosen card is.
    pub fn effect_top(&self, grid: &Grid) -> usize {
        if self.effects.top == usize::MAX {
            let at = self.effect_cards();
            let at = at.iter().position(|card| *card == self.effects.at());
            grid.follow(0, at.unwrap_or(0))
        } else {
            self.effects.top.min(grid.last_top())
        }
    }

    /// Do something to the effects, and show it.
    fn change_effects(&mut self, msg: effects::Msg, cx: &ViewCx) {
        if let effects::Msg::Scroll(up) = msg {
            let grid = Frame::of(cx).grid(0, self.effect_cards().len());
            self.effects.top = self
                .effect_top(&grid)
                .saturating_add_signed(-isize::from(up.signum()))
                .min(grid.last_top());
            return;
        }
        let keep = self.effects.update(msg);
        self.show_effects(cx);
        if keep {
            self.keep();
        }
    }

    /// Show the effects as they are now, with the chosen card in sight.
    fn show_effects(&mut self, cx: &ViewCx) {
        let cards = self.effect_cards();
        let grid = Frame::of(cx).grid(0, cards.len());
        if let Some(at) = cards.iter().position(|card| *card == self.effects.at()) {
            self.effects.top = grid.follow(self.effect_top(&grid), at);
        }
        let shown = self.effects.shown();
        if self.now.effects != shown {
            self.now.effects = shown;
            self.preview();
        }
    }

    /// Whether `key` does something among the effects.
    fn effect_key(&mut self, key: &str, modifiers: AttachInputModifiers, cx: &ViewCx) -> bool {
        if self.effects.tuning {
            if key == "enter" {
                self.keep();
            } else if self.effects.tune_key(key, modifiers) {
                self.show_effects(cx);
            }
            return true;
        }
        let cards = self.effect_cards();
        let grid = Frame::of(cx).grid(0, cards.len());
        let page = isize::try_from(grid.shown_rows()).unwrap_or(1);
        let step = match key {
            "left" | "right" if modifiers.control => return false,
            "up" => (0, -1),
            "down" => (0, 1),
            "left" => (-1, 0),
            "right" => (1, 0),
            "pageup" => (0, -page),
            "pagedown" => (0, page),
            "home" => (0, isize::MIN / 2),
            "end" => (0, isize::MAX / 2),
            "enter" => {
                self.keep();
                return true;
            }
            _ => return false,
        };
        let now = cards.iter().position(|card| *card == self.effects.at());
        let to = match (now, step.1) {
            (_, 1000..) => cards.len().saturating_sub(1),
            (Some(now), -999..=999) => grid.step(now, step.0, step.1),
            _ => 0,
        };
        self.effects.go(&cards, to);
        self.show_effects(cx);
        true
    }

    /// Show the look in the window.
    fn preview(&self) {
        let mut look = self.now.clone();
        look.draft = self.editor.as_ref().map(Editor::draft);
        // Fails only once the task ended with its attachment.
        let _ = self.asks.send(Ask::Show(look));
    }

    fn change_line(&mut self, change: impl FnOnce(&mut LineChange)) {
        change(self.pane.change_mut(&mut self.now.changes));
        self.preview();
    }

    fn choose(&mut self, name: String) {
        self.setting = None;
        if self.now.theme != name {
            // Whoever never chose a theme here keeps their panes; choosing one means all of it.
            if self.server.is_whole()
                && self.panes_by == PanesBy::Theme
                && self.kept.changes.panes.is_none()
            {
                self.now.changes.panes = (name != self.kept.theme).then_some(true);
            }
            self.now.theme = name;
            self.preview();
        }
    }

    /// Whether panes use the theme's colors.
    pub fn panes(&self) -> bool {
        self.now.changes.panes == Some(true)
    }

    fn set_panes(&mut self, themed: bool) {
        if !self.server.is_whole() {
            self.tell(OLDER, true);
        } else if self.panes() != themed {
            self.panes_by = PanesBy::Switch;
            self.now.changes.panes = Some(themed);
            self.preview();
        }
    }

    /// The changes without those to the borders.
    fn unbordered(&self) -> Changes {
        Changes {
            panes: self.now.changes.panes,
            ..Changes::default()
        }
    }

    fn choose_at(&mut self, at: usize) {
        let name = self.themes().get(at).map(|entry| entry.name.clone());
        if let Some(name) = name {
            self.choose(name);
        }
    }

    /// Keep the cursor on something the search still shows, and in sight.
    fn searched(&mut self) {
        self.setting = None;
        self.top = 0;
        if self.spot().is_none() {
            self.choose_at(0);
        }
    }

    /// Go to a section, unless a theme is being edited.
    pub fn turn(&mut self, section: Section) {
        if self.editor.is_none() {
            if self.section != section {
                // What was searched for in one of them is not in the other.
                self.search.clear();
            }
            self.section = section;
            self.picking = None;
            self.effects.tuning = false;
            self.watch_effects();
        }
    }

    fn keep(&mut self) {
        if self.busy || self.gallery.is_none() {
            return;
        }
        let answers = self.effects.answers();
        if self.now == self.kept && answers.is_empty() {
            self.close();
            return;
        }
        self.busy = true;
        if !answers.is_empty() {
            let _ = self.asks.send(Ask::Answer(answers));
        }
        let _ = self.asks.send(Ask::Keep(self.now.clone()));
    }

    /// Leave, and put back what was there.
    fn close(&mut self) {
        self.open = false;
        self.pictures.clear();
        self.hidden = false;
        let _ = self.asks.send(Ask::Restore);
    }

    /// The task kept the look on show, and the panel is done.
    pub fn done(&mut self) {
        self.open = false;
        self.pictures.clear();
        self.busy = false;
        self.kept = self.now.clone();
        self.effects.kept();
        self.effects.told();
    }

    /// Whether a command does something now; its button is there only then.
    pub fn can(&self, command: Command) -> bool {
        let chosen = self.chosen();
        match command {
            Command::Favorite | Command::Edit | Command::Delete
                if self.section == Section::Effects =>
            {
                false
            }
            Command::Favorite | Command::Edit | Command::Delete if !self.server.has_borders() => {
                false
            }
            Command::Reset if self.section == Section::Effects => !self.effects.is_reset(),
            Command::Reset if self.section == Section::Themes => {
                !self.brings(&self.now.theme).is_empty()
                    && (self.now.effects.is_some() || self.kept.effects.is_some())
            }
            Command::Favorite | Command::Edit => {
                self.editor.is_none() && chosen.is_some_and(|entry| !entry.name.is_empty())
            }
            Command::Delete => self.editor.is_none() && chosen.is_some_and(|entry| entry.own),
            Command::Reset => self.now.changes != self.unbordered(),
            Command::Save => self.editor.is_some(),
            Command::Fix => self.fixed().is_some(),
            Command::PickDone => self.picking.is_some(),
            Command::Keep | Command::Close | Command::Hide => true,
        }
    }

    fn run(&mut self, command: Command) {
        if !self.can(command) {
            let needs = matches!(command, Command::Favorite | Command::Edit | Command::Delete);
            if needs && !self.server.has_borders() {
                self.tell(OLDER, true);
            }
            return;
        }
        match command {
            Command::Keep => self.keep(),
            Command::Close => self.close(),
            Command::Hide => self.hidden = true,
            Command::Favorite => {
                let name = self.now.theme.clone();
                let on = !self.is_favorite(&name);
                if let Some(gallery) = &mut self.gallery {
                    let gallery = Arc::make_mut(gallery);
                    gallery.favorites.retain(|known| *known != name);
                    if on {
                        gallery.favorites.push(name.clone());
                    }
                }
                let _ = self.asks.send(Ask::Favorite(name, on));
            }
            Command::Edit => {
                let editor = self.chosen().map(|entry| Editor {
                    base: entry.clone(),
                    colors: entry.colors.clone(),
                    role: 0,
                });
                self.section = Section::Themes;
                self.editor = editor;
            }
            Command::Delete => {
                let name = self.now.theme.clone();
                self.dialog = Some(Dialog {
                    title: format!("Delete {}?", self.chosen().map_or_default(title)),
                    text: "Its file is removed. This cannot be undone.".to_owned(),
                    question: Question::Delete(name),
                    yes: "Delete",
                    input: None,
                    problem: None,
                });
            }
            Command::Reset if self.section == Section::Effects => {
                self.effects.reset();
                self.now.effects = None;
                self.preview();
            }
            Command::Reset if self.section == Section::Themes => {
                // Between the theme's and those that were there before.
                let effects = if self.has_its_effects() {
                    self.kept.effects.clone()
                } else {
                    None
                };
                self.effects.start_from(effects.clone());
                self.now.effects = effects;
                self.preview();
            }
            Command::Reset => {
                self.now.changes = self.unbordered();
                self.picking = None;
                self.row = Row::Style;
                self.preview();
            }
            Command::Save => self.ask_name(),
            Command::Fix => {
                if let (Some(color), Some(editor)) = (self.fixed(), &mut self.editor) {
                    let role = editor.role();
                    role.of_mut(&mut editor.colors).clone_from(&color);
                    if let (Some(picking), Ok(color)) = (&mut self.picking, Rgb::from_hex(&color)) {
                        picking.picker.set_color(color);
                        picking.typed.clear();
                    }
                    self.preview();
                }
            }
            Command::PickDone => self.picking = None,
        }
    }

    /// The edited color changed so that it can be read, if it cannot.
    pub fn fixed(&self) -> Option<String> {
        let editor = self.editor.as_ref()?;
        let role = editor.role();
        let (other, least) = role.against()?;
        let (_, enough) = role.contrast(&editor.colors)?;
        if enough {
            return None;
        }
        let color = |role: Role| Rgb::from_hex(role.of(&editor.colors)).ok();
        let fixed = ensure_contrast(color(role)?, color(other)?, least + 0.1);
        Some(fixed.to_hex())
    }

    fn ask_name(&mut self) {
        let Some(editor) = &self.editor else { return };
        let taken = |name: &str| self.all().any(|entry| entry.name == name);
        let name = if editor.base.own {
            editor.base.name.clone()
        } else {
            (2..u32::MAX)
                .map(|number| format!("{}-{number}", editor.base.name))
                .find(|name| !taken(name))
                .unwrap_or_default()
        };
        self.dialog = Some(Dialog {
            question: Question::Name,
            title: "Save this theme".to_owned(),
            text: "It becomes a file in the themes folder of your configuration.".to_owned(),
            yes: "Save and use",
            input: Some(TextEditBuffer::from_text(name)),
            problem: None,
        });
    }

    fn answer(&mut self, yes: bool) {
        if !yes {
            self.dialog = None;
            return;
        }
        if self.busy {
            return;
        }
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        match dialog.question.clone() {
            Question::Name => {
                let name = dialog
                    .input
                    .as_ref()
                    .map_or_default(|input| input.text().trim().to_owned());
                let Some(editor) = &self.editor else { return };
                if name.is_empty() {
                    dialog.problem = Some("It needs a name".to_owned());
                    return;
                }
                let look = Look {
                    draft: Some(editor.draft()),
                    ..self.now.clone()
                };
                let replace = editor.base.own && editor.base.name == name;
                self.busy = true;
                let _ = self.asks.send(Ask::Save {
                    name,
                    replace,
                    look,
                });
            }
            Question::Discard => {
                self.dialog = None;
                self.leave_editor();
            }
            Question::Delete(name) => {
                self.dialog = None;
                // The window must not show what is about to go.
                self.now = self.kept.clone();
                self.preview();
                let _ = self.asks.send(Ask::Delete(name));
            }
        }
    }

    fn leave_editor(&mut self) {
        self.editor = None;
        self.picking = None;
        self.preview();
    }

    /// The edited theme was saved as `name`, and is in use.
    pub fn saved(&mut self, name: String) {
        self.editor = None;
        self.picking = None;
        self.dialog = None;
        self.search.clear();
        self.filter = Filter::All;
        self.now.theme = name;
        self.now.draft = None;
        self.kept = self.now.clone();
        self.busy = false;
    }

    /// Something asked for did not work.
    pub fn failed(&mut self, error: String) {
        self.busy = false;
        match &mut self.dialog {
            Some(dialog) => dialog.problem = Some(error),
            None => self.notice = Some((error, true)),
        }
    }

    fn pick(&mut self, color: &str) {
        let start = Rgb::from_hex(color).unwrap_or(self.look.accent);
        self.picking = Some(Picking {
            picker: Picker::new(start),
            part: Part::Hue,
            typed: TextEditBuffer::new(),
            before: self.editor.as_ref().map_or_else(
                || Before::Changes(self.now.changes.clone()),
                |editor| Before::Colors(editor.colors.clone()),
            ),
        });
    }

    fn pick_row(&mut self, row: Row) {
        self.row = row;
        let line = self.line();
        let color = match row {
            Row::Color => line.color,
            Row::From => line.gradient_from,
            Row::To => line.gradient_to,
            _ => return,
        };
        self.pick(&color);
    }

    fn pick_role(&mut self, role: usize) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        editor.role = role.min(Role::ALL.len() - 1);
        let role = editor.role();
        let color = role.of(&editor.colors).clone();
        // A gradient has two ends.
        if color.is_empty() {
            let own = editor.colors.border.clone();
            editor.colors.gradient_from.clone_from(&own);
            editor.colors.gradient_to.clone_from(&own);
            self.pick(&own);
            self.preview();
        } else {
            self.pick(&color);
        }
    }

    /// Give the color being picked to what it is for.
    fn picked(&mut self) {
        if let Some(picking) = &self.picking {
            let color = picking.picker.color().to_hex();
            self.set_color(color);
        }
    }

    fn set_color(&mut self, color: String) {
        if let Some(editor) = &mut self.editor {
            let role = editor.role();
            *role.of_mut(&mut editor.colors) = color;
            self.preview();
        } else {
            self.set_row_color(self.row, Some(color));
        }
    }

    fn set_row_color(&mut self, row: Row, color: Option<String>) {
        // A gradient would hide the color.
        let hidden = !self.line().gradient_from.is_empty();
        self.change_line(|line| match row {
            Row::Color => {
                if color.is_some() && hidden {
                    line.gradient_from = Some(String::new());
                    line.gradient_to = Some(String::new());
                }
                line.color = color;
            }
            Row::From => line.gradient_from = color.or_else(|| line.gradient_from.take()),
            Row::To => line.gradient_to = color.or_else(|| line.gradient_to.take()),
            _ => {}
        });
    }

    fn set_gradient(&mut self, kind: usize) {
        let line = self.line();
        let entry = self.chosen().map(|entry| entry.colors.clone());
        self.change_line(|change| match kind {
            0 => {
                change.gradient_from = None;
                change.gradient_to = None;
                change.gradient_axis = None;
            }
            1 => {
                change.gradient_from = Some(String::new());
                change.gradient_to = Some(String::new());
                change.gradient_axis = None;
            }
            _ => {
                let or = |color: String, other: String| {
                    if color.is_empty() { other } else { color }
                };
                let cursor = entry.map_or_else(|| line.color.clone(), |colors| colors.cursor);
                change.gradient_from = Some(or(line.gradient_from, line.color));
                change.gradient_to = Some(or(line.gradient_to, cursor));
            }
        });
    }

    fn set_style(&mut self, style: Option<usize>) {
        let name = style
            .and_then(|at| STYLES.get(at))
            .map(|(name, ..)| (*name).to_owned());
        self.change_line(|change| change.style = name);
    }

    /// Where the style on show is among the choices: the theme's own first.
    pub fn style(&self) -> usize {
        self.change()
            .style
            .as_deref()
            .map_or(0, |style| style_index(style).map_or(0, |at| at + 1))
    }

    /// Where the color of `row` is among its choices: for the color itself the theme's own
    /// first. None for a color that was picked.
    pub fn color_at(&self, row: Row) -> Option<usize> {
        let lead = usize::from(row == Row::Color);
        self.color_of(row).map_or(Some(0), |color| {
            self.suggested()
                .iter()
                .position(|known| known.eq_ignore_ascii_case(color))
                .map(|at| at + lead)
        })
    }

    /// Change the setting under the cursor by one, to the left or the right.
    fn change_by(&mut self, by: isize) {
        let step = |at: usize, count: usize| at.saturating_add_signed(by).min(count - 1);
        match self.row {
            Row::Pane => {
                let at = Pane::ALL.iter().position(|pane| *pane == self.pane);
                self.pane = Pane::ALL[step(at.unwrap_or(0), Pane::ALL.len())];
            }
            Row::Style => {
                let at = step(self.style(), STYLES.len() + 1);
                self.set_style(at.checked_sub(1));
            }
            Row::Color | Row::From | Row::To => {
                let colors = self.suggested();
                let lead = usize::from(self.row == Row::Color);
                let count = colors.len() + lead;
                if count == 0 {
                    return;
                }
                let at = self
                    .color_at(self.row)
                    .map_or(count - 1, |at| step(at, count));
                let color = at.checked_sub(lead).map(|at| colors[at].clone());
                self.set_row_color(self.row, color);
            }
            Row::Gradient => {
                let kind = step(self.gradient(), 3);
                if kind != self.gradient() {
                    self.set_gradient(kind);
                }
            }
            Row::Axis => {
                let axis = self.line().gradient_axis;
                let at = AXES.iter().position(|(name, _)| *name == axis);
                self.set_axis(step(at.unwrap_or(0), AXES.len()));
            }
            Row::Inside => self.set_panes(by < 0),
        }
    }

    fn set_axis(&mut self, at: usize) {
        self.change_line(|change| {
            change.gradient_axis = AXES.get(at).map(|(name, _)| (*name).to_owned());
        });
    }

    fn move_row(&mut self, down: isize) {
        let rows = self.rows();
        let at = rows.iter().position(|row| *row == self.row).unwrap_or(0);
        self.row = rows[at.saturating_add_signed(down).min(rows.len() - 1)];
    }

    fn move_card(&mut self, across: isize, down: isize, cx: &ViewCx) {
        let settings = self.settings().len();
        let themes = self.themes().len();
        match self.spot() {
            Some(Spot::Setting(at)) => {
                let next = at.saturating_add_signed(across + down);
                if next < settings {
                    self.setting = Some(next);
                } else if themes > 0 {
                    self.setting = None;
                    self.choose_at(0);
                }
            }
            Some(Spot::Theme(at)) => {
                let grid = Frame::of(cx).grid(settings, themes);
                if down < 0 && at < grid.columns() && settings > 0 {
                    self.setting = Some(settings - 1);
                    return;
                }
                self.choose_at(grid.step(at, across, down));
            }
            None => self.choose_at(0),
        }
        self.follow(cx);
    }

    /// Scroll as little as needed to show the chosen card.
    fn follow(&mut self, cx: &ViewCx) {
        let grid = Frame::of(cx).grid(self.settings().len(), self.themes().len());
        if let Some(Spot::Theme(at)) = self.spot() {
            self.top = grid.follow(view::top(self, &grid), at);
        }
    }

    /// Go where the cursor is.
    fn activate(&mut self) {
        match self.spot() {
            Some(Spot::Setting(at)) => self.go_to_setting(at),
            _ => self.keep(),
        }
    }

    fn go_to_setting(&mut self, at: usize) {
        let Some(at) = self.settings().get(at).copied() else {
            return;
        };
        self.section = Section::Borders;
        self.row = SETTINGS[at].2;
        if self.row == Row::Pane {
            self.pane = Pane::Zoomed;
        }
        self.setting = None;
        self.search.clear();
    }

    fn escape(&mut self) {
        if self.dialog.is_some() {
            self.answer(false);
        } else if let Some(picking) = self.picking.take() {
            match (picking.before, &mut self.editor) {
                (Before::Colors(before), Some(editor)) if editor.colors != before => {
                    editor.colors = before;
                    self.preview();
                }
                (Before::Changes(before), None) if self.now.changes != before => {
                    self.now.changes = before;
                    self.preview();
                }
                _ => {}
            }
        } else if let Some(editor) = &self.editor {
            if editor.dirty() {
                self.dialog = Some(Dialog {
                    question: Question::Discard,
                    title: "Discard your changes?".to_owned(),
                    text: "The theme stays as it was.".to_owned(),
                    yes: "Discard",
                    input: None,
                    problem: None,
                });
            } else {
                self.leave_editor();
            }
        } else if self.section == Section::Effects && self.effects.tuning {
            self.effects.tuning = false;
        } else if !self.search.is_empty() {
            self.search.clear();
            self.setting = None;
        } else {
            self.close();
        }
    }

    fn pressed(&mut self, key: &str, modifiers: AttachInputModifiers, cx: &ViewCx) {
        if self.hidden {
            self.hidden = false;
            match key {
                "enter" => self.keep(),
                "esc" => self.close(),
                _ => {}
            }
            return;
        }
        if key == "esc" {
            self.escape();
            return;
        }
        if self.dialog.is_some() {
            if key == "enter" {
                self.answer(true);
            } else if let Some(input) = self
                .dialog
                .as_mut()
                .and_then(|dialog| dialog.input.as_mut())
            {
                edit(input, key, modifiers);
            }
            return;
        }
        if modifiers.control && self.shortcut(key, cx) {
            return;
        }
        if self.picking.is_some() {
            self.pick_key(key, modifiers);
        } else if self.editor.is_some() {
            self.edit_key(key);
        } else if (self.section == Section::Borders && self.border_key(key, modifiers))
            || (self.section == Section::Effects && self.effect_key(key, modifiers, cx))
        {
            // Done.
        } else {
            self.theme_key(key, modifiers, cx);
        }
    }

    /// Whether `key`, pressed with Control, is one.
    fn shortcut(&mut self, key: &str, cx: &ViewCx) -> bool {
        if self.section == Section::Effects {
            let msg = match key {
                "a" => Some(effects::Msg::Add),
                "e" => Some(effects::Msg::Tune),
                _ => None,
            };
            if let Some(msg) = msg {
                self.change_effects(msg, cx);
                return true;
            }
        }
        let command = match key {
            "p" => Command::Hide,
            "s" if self.editor.is_some() => Command::Save,
            "s" => Command::Keep,
            "f" if self.editor.is_some() => Command::Fix,
            "f" => Command::Favorite,
            "e" => Command::Edit,
            "x" => Command::Delete,
            "r" => Command::Reset,
            "t" => {
                self.now.window_only = !self.now.window_only;
                return true;
            }
            "b" => {
                self.set_panes(!self.panes());
                return true;
            }
            "l" if self.section == Section::Themes && self.editor.is_none() => {
                let at = Filter::ALL.iter().position(|kind| *kind == self.filter);
                self.set_filter(Filter::ALL[(at.unwrap_or(0) + 1) % Filter::ALL.len()]);
                return true;
            }
            _ => return false,
        };
        self.run(command);
        true
    }

    const fn set_filter(&mut self, filter: Filter) {
        self.filter = filter;
        self.top = 0;
    }

    fn pick_key(&mut self, key: &str, modifiers: AttachInputModifiers) {
        let Some(picking) = &mut self.picking else {
            return;
        };
        let part = Part::ALL.iter().position(|part| *part == picking.part);
        let part = part.unwrap_or(0);
        let coarse = if modifiers.shift { 5 } else { 1 };
        match key {
            "enter" | "tab" => self.picking = None,
            "up" => picking.part = Part::ALL[part.saturating_sub(1)],
            "down" => picking.part = Part::ALL[(part + 1).min(Part::ALL.len() - 1)],
            "left" | "right" | "home" | "end" => {
                let part = picking.part;
                match key {
                    "left" => picking.picker.turn(part, -coarse),
                    "right" => picking.picker.turn(part, coarse),
                    "home" => picking.picker.set(part, 0.0),
                    _ => picking.picker.set(part, 1.0),
                }
                picking.typed.clear();
                self.picked();
            }
            _ => {
                let hex = |letter: char| letter.is_ascii_hexdigit() || letter == '#';
                let editing = matches!(key, "backspace" | "delete");
                if editing || (key.chars().count() == 1 && key.chars().all(hex)) {
                    edit(&mut picking.typed, key, AttachInputModifiers::default());
                    self.typed_color();
                }
            }
        }
    }

    /// Take the color typed so far once it is one.
    fn typed_color(&mut self) {
        if let Some(picking) = &mut self.picking
            && let Ok(color) = Rgb::from_hex(picking.typed.text())
        {
            picking.picker.set_color(color);
            self.picked();
        }
    }

    fn edit_key(&mut self, key: &str) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let role = editor.role;
        match key {
            "up" | "backtab" => editor.role = role.saturating_sub(1),
            "down" => editor.role = (role + 1).min(Role::ALL.len() - 1),
            "home" => editor.role = 0,
            "end" => editor.role = Role::ALL.len() - 1,
            "enter" | "tab" | "right" | "space" => self.pick_role(role),
            // A gradient can be taken away; a color cannot.
            "delete" | "backspace"
                if matches!(editor.role(), Role::GradientFrom | Role::GradientTo) =>
            {
                editor.colors.gradient_from.clear();
                editor.colors.gradient_to.clear();
                self.preview();
            }
            _ => {}
        }
    }

    /// Whether `key` does something among the borders; other keys search.
    fn border_key(&mut self, key: &str, modifiers: AttachInputModifiers) -> bool {
        match key {
            "enter" if !self.server.has_borders() => self.keep(),
            "up" | "down" | "left" | "right" | "delete" | "backspace"
                if !self.server.has_borders() && !modifiers.control => {}
            "up" => self.move_row(-1),
            "down" => self.move_row(1),
            "left" if !modifiers.control => self.change_by(-1),
            "right" if !modifiers.control => self.change_by(1),
            "enter" => match self.row {
                Row::Color | Row::From | Row::To => self.pick_row(self.row),
                _ => self.keep(),
            },
            "delete" | "backspace" => match self.row {
                Row::Style => self.set_style(None),
                Row::Color => self.set_row_color(Row::Color, None),
                Row::Gradient | Row::From | Row::To | Row::Axis => {
                    self.row = Row::Gradient;
                    self.set_gradient(0);
                }
                Row::Pane | Row::Inside => {}
            },
            "home" | "end" | "pageup" | "pagedown" => {}
            _ => return false,
        }
        true
    }

    fn theme_key(&mut self, key: &str, modifiers: AttachInputModifiers, cx: &ViewCx) {
        let page = || {
            let grid = Frame::of(cx).grid(self.settings().len(), self.themes().len());
            isize::try_from(grid.shown_rows()).unwrap_or(1)
        };
        match key {
            "tab" => self.turn(next(self.section, 1)),
            "backtab" => self.turn(next(self.section, -1)),
            "left" if modifiers.control => self.turn(next(self.section, -1)),
            "right" if modifiers.control => self.turn(next(self.section, 1)),
            "up" => self.move_card(0, -1, cx),
            "down" => self.move_card(0, 1, cx),
            "left" => self.move_card(-1, 0, cx),
            "right" => self.move_card(1, 0, cx),
            "pageup" => self.move_card(0, -page(), cx),
            "pagedown" => self.move_card(0, page(), cx),
            "home" => {
                self.choose_at(0);
                self.follow(cx);
            }
            "end" => {
                self.choose_at(self.themes().len().saturating_sub(1));
                self.follow(cx);
            }
            "enter" => self.activate(),
            _ => {
                let before = self.search.text().to_owned();
                edit(&mut self.search, key, modifiers);
                if self.search.text() != before {
                    self.found(cx);
                }
            }
        }
    }

    /// Go to the first of what is searched for, among the effects or the themes.
    fn found(&mut self, cx: &ViewCx) {
        if self.section == Section::Effects {
            // Nothing is shown in the window for it: a card is passed by, not chosen.
            self.effects.top = usize::MAX;
            return;
        }
        self.section = Section::Themes;
        self.searched();
        self.follow(cx);
    }

    fn pasted(&mut self, text: &str, cx: &ViewCx) {
        let text = one_line(text);
        if let Some(dialog) = &mut self.dialog {
            if let Some(input) = &mut dialog.input {
                input.insert_str(&text);
            }
        } else if let Some(picking) = &mut self.picking {
            picking.typed = TextEditBuffer::from_text(text);
            self.typed_color();
        } else if self.editor.is_none() {
            self.search.insert_str(&text);
            self.found(cx);
        }
    }
}

/// The section `by` from this one, going round.
fn next(section: Section, by: isize) -> Section {
    let count = Section::ALL.len();
    let at = Section::ALL.iter().position(|known| *known == section);
    let at = (at.unwrap_or(0) + count).saturating_add_signed(by) % count;
    Section::ALL[at]
}

/// A theme's name as it is shown: words with capitals, without the package it came in.
pub fn title(entry: &Entry) -> String {
    if entry.name.is_empty() {
        return "Your configuration".to_owned();
    }
    title_of(&entry.name)
}

/// The same for a theme's name alone.
pub fn title_of(name: &str) -> String {
    let name = name.split_once('/').map_or(name, |(_, name)| name);
    let mut shown = String::with_capacity(name.len());
    let mut start = true;
    for letter in name.chars() {
        let letter = if matches!(letter, '-' | '_') {
            ' '
        } else {
            letter
        };
        if start {
            shown.extend(letter.to_uppercase());
        } else {
            shown.push(letter);
        }
        start = letter == ' ';
    }
    shown
}

/// The part of `count` rows of `size` cells that fits into `cells` when `at` has to be in it.
pub fn window(at: usize, count: usize, size: u16, cells: u16) -> Range<usize> {
    let fit = usize::from(cells / size.max(1)).max(1);
    let first = (at + 1).saturating_sub(fit).min(count.saturating_sub(fit));
    first..(first + fit).min(count)
}

impl PluginUi for Screen {
    type Msg = Msg;

    fn view(&self, cx: &ViewCx) -> Element<Msg> {
        view::draw(self, cx)
    }

    // Only the panel's own layer is shown.
    fn visible(&self) -> bool {
        false
    }

    fn key(&self, key: &str, modifiers: AttachInputModifiers, _shortcut: bool) -> Option<Msg> {
        self.open.then(|| Msg::Key(key.to_owned(), modifiers))
    }

    fn paste(&self, text: &str) -> Option<Msg> {
        (self.open && !self.hidden).then(|| Msg::Paste(text.to_owned()))
    }

    fn update(&mut self, msg: Msg, fx: &mut Effects) {
        let cx = fx.cx;
        self.notice = None;
        match msg {
            Msg::Key(key, modifiers) => self.pressed(&key, modifiers, &cx),
            Msg::Paste(text) => self.pasted(&text, &cx),
            Msg::Section(section) => self.turn(section),
            Msg::Filter(filter) => self.set_filter(filter),
            Msg::Theme(at) => {
                self.choose_at(at);
                self.follow(&cx);
            }
            Msg::Use(at) => {
                self.choose_at(at);
                self.keep();
            }
            Msg::Setting(at) => self.go_to_setting(at),
            Msg::Scroll(up) => {
                let grid = Frame::of(&cx).grid(self.settings().len(), self.themes().len());
                self.top = view::top(self, &grid)
                    .saturating_add_signed(-isize::from(up.signum()))
                    .min(grid.last_top());
            }
            Msg::Row(row) => self.row = row,
            Msg::Pane(pane) => {
                self.row = Row::Pane;
                self.pane = pane;
                self.picking = None;
            }
            Msg::Style(style) => {
                self.row = Row::Style;
                self.set_style(style);
            }
            Msg::Color(row, at) => {
                self.row = row;
                self.picking = None;
                let color = at.and_then(|at| self.suggested().get(at).cloned());
                self.set_row_color(row, color);
            }
            Msg::Gradient(kind) => {
                self.row = Row::Gradient;
                self.picking = None;
                self.set_gradient(kind);
            }
            Msg::Axis(at) => {
                self.row = Row::Axis;
                self.set_axis(at);
            }
            Msg::Pick(row) => self.pick_row(row),
            Msg::Role(role) => {
                self.picking = None;
                if let Some(editor) = &mut self.editor {
                    editor.role = role.min(Role::ALL.len() - 1);
                }
            }
            Msg::PickRole(role) => self.pick_role(role),
            Msg::PickAt(part, value) => {
                if let Some(picking) = &mut self.picking {
                    picking.part = part;
                    picking.picker.set(part, value);
                    picking.typed.clear();
                    self.picked();
                }
            }
            Msg::PickBy(part, up) => {
                if let Some(picking) = &mut self.picking {
                    picking.part = part;
                    picking.picker.turn(part, i32::from(up.signum()) * 2);
                    picking.typed.clear();
                    self.picked();
                }
            }
            Msg::WindowOnly(only) => self.now.window_only = only,
            Msg::Effects(msg) => self.change_effects(msg, &cx),
            Msg::Panes(themed) => {
                self.row = Row::Inside;
                self.set_panes(themed);
            }
            Msg::Do(command) => self.run(command),
            Msg::Yes => self.answer(true),
            Msg::No => self.answer(false),
            Msg::Nothing => self.hidden = false,
        }
    }
}
