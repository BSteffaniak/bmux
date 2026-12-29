//! Shaders over this window: which are drawn, what they are told, and when they move.
//!
//! `bmux_shader_control` decides what the configuration, the theme and commands come to; the
//! renderer draws. This is what lies between: it follows the output shown, the cursor, focus
//! and keys, and asks for frames only while a shader moves.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bmux_frontend_runtime::presentation::{FrameRegion, PreparedDelivery};
use bmux_render_shaders::{
    Catalog, FrameUniforms, ParameterValues, PowerState, ShaderPackage, TargetSelector,
    ThemeUniforms,
};
use bmux_shader_control::{
    Command, Control, Entry, Glass, Happened, Library, Moment, Motion, Pane, ShaderConfiguration,
    Suspension, Timeline, selects,
};
use bmux_shader_graph::{Budget, Build, Compiler, EffectKey, Graph, Program, Rect, Target};
use bmux_shaders_plugin_api::shaders_types as wire;
use bterm_native_renderer::{
    CursorLook, CursorShown, NativeRenderer, ShaderChain, ShaderEffect, ShaderScene,
    TerminalPalette,
};

mod last;
mod link;
mod looks;
mod machine;
mod saved;
mod settings;
mod words;

use last::Last;
pub use last::path as last_path;
pub use link::Link;
use machine::Machine;
pub use settings::Settings;
use words::{Doing, Order};

/// Costs are told at most this often; everything else at once.
const COSTS_EVERY: Duration = Duration::from_secs(2);
/// A device lost this soon after a shader was first drawn is the shader's doing.
const SUSPECT: Duration = Duration::from_secs(10);
/// A device lost twice within this is every shader's doing.
const LOST_AGAIN: Duration = Duration::from_secs(300);
/// The first picture waits this long at most for the shaders over it, from when it could be
/// shown: with what was built before, they need far less.
const OPENING: Duration = Duration::from_millis(150);
/// Commands the plugin gave up counting.
const MOST_FAILURES: usize = 64;

/// The output a window is about to show, and how.
pub struct Shot<'a> {
    pub delivery: &'a PreparedDelivery,
    /// Pixels of a cell and of the window.
    pub cell: [f32; 2],
    pub size: [u32; 2],
    pub scale_factor: f32,
    pub cursor: Option<CursorShown>,
    pub blink_on: bool,
}

/// The cursor of a target and the one before it, in pixels of the window.
#[derive(Debug, Clone, Copy, Default)]
struct Trace {
    now: Option<CursorShown>,
    before: Option<CursorShown>,
    visible: bool,
}

impl Trace {
    /// Whether it moved or changed its look.
    fn follow(&mut self, cursor: Option<CursorShown>) -> bool {
        self.visible = cursor.is_some();
        let Some(cursor) = cursor else {
            return false;
        };
        if self.now == Some(cursor) {
            return false;
        }
        self.before = self.now.replace(cursor).or(Some(cursor));
        true
    }

    fn tell(&self, uniforms: &mut FrameUniforms, [left, top]: [f32; 2]) {
        // Ghostty gives the bottom edge.
        let place = |[x, y, width, height]: [f32; 4]| [x - left, y + height - top, width, height];
        let color = |[red, green, blue]: [u8; 3]| {
            let part = |part: u8| f32::from(part) / 255.0;
            [part(red), part(green), part(blue), 1.0]
        };
        let style = |look| match look {
            CursorLook::Block => 0,
            CursorLook::Hollow => 1,
            CursorLook::Bar => 2,
            CursorLook::Underline => 3,
        };
        if let Some(now) = self.now {
            uniforms.cursor = place(now.area);
            uniforms.cursor_color = color(now.color);
            uniforms.cursor_style = style(now.look);
        }
        if let Some(before) = self.before {
            uniforms.previous_cursor = place(before.area);
            uniforms.previous_cursor_color = color(before.color);
            uniforms.previous_cursor_style = style(before.look);
        }
        uniforms.cursor_visible = i32::from(self.visible);
    }
}

/// What is remembered of a pane between frames.
#[derive(Debug, Default)]
struct PaneState {
    /// What the graph calls it.
    number: u64,
    moment: Moment,
    trace: Trace,
    focused: bool,
    output: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Pointer {
    at: [f32; 2],
    /// Where the main button went down, and whether it still is.
    pressed: Option<([f32; 2], bool)>,
    buttons: i32,
}

impl Pointer {
    fn tell(&self, uniforms: &mut FrameUniforms, [left, top]: [f32; 2]) {
        uniforms.pointer = [self.at[0] - left, self.at[1] - top];
        uniforms.buttons = self.buttons;
        if let Some((start, down)) = self.pressed {
            let start = [start[0] - left, start[1] - top];
            // Shadertoy has the position of the last drag, and negates its start afterwards.
            uniforms.mouse = if down {
                [uniforms.pointer[0], uniforms.pointer[1], start[0], start[1]]
            } else {
                [start[0], start[1], -start[0].abs(), -start[1].abs()]
            };
        }
    }
}

/// One effect of the last scene.
struct Drawn {
    key: EffectKey,
    policy: bmux_render_shaders::Animation,
    pane: Option<switchy_uuid::Uuid>,
}

/// What is told of the window, and when.
#[derive(Default)]
struct Telling {
    /// Why the settings on disk are not the ones in use.
    settings_problem: Option<String>,
    /// What commands the plugin counts from, and the last one carried out.
    epoch: u64,
    done: u64,
    failed: Vec<wire::Failure>,
    last: Option<wire::Report>,
    costs_told: Option<Instant>,
    revision: u64,
    shaders: Vec<wire::Available>,
    adapter: String,
}

/// An entry of the stack that is drawn, with all that takes.
struct Ready {
    entry: Entry,
    program: Arc<Program>,
    values: Arc<ParameterValues>,
}

type Wake = Arc<dyn Fn() + Send + Sync>;

/// Everything about the shaders of one window.
pub struct WindowShaders {
    control: Control,
    settings: Option<Settings>,
    /// None before the first shader is wanted, and where the system gives no thread.
    library: Option<Library>,
    catalog: Catalog,
    /// Where stacks are kept.
    saved: Option<PathBuf>,
    /// Builds for the renderer in use.
    compiler: Option<Compiler>,
    wake: Option<Wake>,
    link: Link,
    machine: Machine,
    software: bool,

    /// Something [`Control::resolve`] works from changed.
    stale: bool,
    /// The same, said by another thread: a shader was read or built, or the machine changed.
    stirred: Arc<AtomicBool>,
    /// The picture has to be drawn again for it.
    repaint: bool,
    /// What can be drawn now.
    ready: Arc<[Ready]>,
    timeline: Timeline,
    moment: Moment,
    trace: Trace,
    pointer: Pointer,
    focused: bool,
    panes: HashMap<switchy_uuid::Uuid, PaneState>,
    numbered: u64,
    motions: HashMap<EffectKey, Motion>,
    /// What the device refused, by entry.
    refused: BTreeMap<u64, String>,
    theme: ThemeUniforms,
    accent: Option<[f32; 3]>,
    selection_colors: Option<[f32; 3]>,

    drawn: Vec<Drawn>,
    drawn_at: Option<Instant>,
    glass: Glass,
    /// When each entry was drawn first.
    since: HashMap<u64, Instant>,
    lost: Option<Instant>,
    telling: Telling,
    /// What was asked for last, for the next window.
    last: Last,
    /// Until when the window's first picture waits; none before there is one.
    opening: Option<Instant>,
}

fn from_bytes(rgb: [u8; 3]) -> [f32; 3] {
    rgb.map(|part| f32::from(part) / 255.0)
}

fn color(text: &str) -> Option<[f32; 3]> {
    bmux_terminal_protocol::parse_hex_color(text).map(from_bytes)
}

/// Cells as pixels, with the edges where the renderer has them.
fn pixels(cells: bmux_tui::geometry::Rect, cell: [f32; 2]) -> [f32; 4] {
    let edge = |at: u32, side: f32| {
        #[allow(clippy::cast_precision_loss)] // Cell coordinates are 16 bits.
        let at = at as f32;
        (at * side).round()
    };
    let (left, top) = (edge(cells.x.into(), cell[0]), edge(cells.y.into(), cell[1]));
    let right = edge(u32::from(cells.x) + u32::from(cells.width), cell[0]);
    let bottom = edge(u32::from(cells.y) + u32::from(cells.height), cell[1]);
    [left, top, right - left, bottom - top]
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and not negative.
const fn whole([x, y, width, height]: [f32; 4]) -> Rect {
    Rect::new(x as u32, y as u32, width as u32, height as u32)
}

/// The smallest rectangle around all of `rects`; all 0 around none.
fn bounds(rects: impl IntoIterator<Item = [f32; 4]>) -> [f32; 4] {
    rects
        .into_iter()
        .reduce(|[ax, ay, aw, ah], [bx, by, bw, bh]| {
            let (x, y) = (ax.min(bx), ay.min(by));
            [x, y, (ax + aw).max(bx + bw) - x, (ay + ah).max(by + bh) - y]
        })
        .unwrap_or_default()
}

fn reads(package: &ShaderPackage, field: &str) -> bool {
    package
        .passes
        .iter()
        .any(|pass| pass.facts.frame.contains(field))
}

impl WindowShaders {
    /// `directory` is the user's shader directory; plugins in `packs` may ship more.
    pub fn new(
        configuration: ShaderConfiguration,
        directory: Option<PathBuf>,
        packs: &[PathBuf],
    ) -> Self {
        let now = Instant::now();
        let saved = directory
            .as_ref()
            .map(|directory| directory.join("presets"));
        let mut control = Control::new(configuration);
        if let Some(saved) = &saved {
            control.set_saved_presets(saved::load(saved));
        }
        let mut catalog = Catalog::new(directory, switchy_fs::directories::home_dir());
        for root in packs {
            catalog.add_plugins_in(root);
        }
        let link = Link::default();
        link.set_catalog(catalog.clone());
        Self {
            control,
            settings: None,
            library: None,
            catalog,
            saved,
            compiler: None,
            wake: None,
            link,
            machine: Machine::default(),
            software: false,
            stale: true,
            stirred: Arc::default(),
            repaint: false,
            ready: Arc::default(),
            timeline: Timeline::new(now),
            moment: Moment::default(),
            trace: Trace::default(),
            pointer: Pointer::default(),
            focused: true,
            panes: HashMap::new(),
            numbered: 0,
            motions: HashMap::new(),
            refused: BTreeMap::new(),
            theme: ThemeUniforms::default(),
            accent: None,
            selection_colors: None,
            drawn: Vec::new(),
            drawn_at: None,
            glass: Glass::default(),
            since: HashMap::new(),
            lost: None,
            telling: Telling::default(),
            last: Last::default(),
            opening: None,
        }
    }

    /// Begin with what the last window that kept it in `file` was asked for, so that it is built
    /// before the attachment can say anything. What the attachment then says counts.
    pub fn remember(&mut self, file: PathBuf) {
        self.last = Last::load(file);
        let (theme, choice) = self.last.asked();
        self.control.set_theme(words::theme_stack(theme));
        self.control.set_chosen(words::chosen(choice));
        if let Some(off) = self.last.off() {
            self.control.stay_off_for(words::chosen(&off));
        }
        self.stale = true;
    }

    /// Keep what this window was asked for. For when it closes.
    pub fn save(&self) {
        if let Err(error) = self.last.save() {
            eprintln!("bterm: the window's shaders are not remembered: {error}");
        }
    }

    /// Until when the window's first picture, which could be shown `now`, waits for its shaders.
    /// None once they are there or took too long, and always for a window without any.
    pub fn opening(&mut self, now: Instant) -> Option<Instant> {
        self.catch_up(now);
        let until = *self.opening.get_or_insert(now + OPENING);
        (now < until && self.is_building()).then_some(until)
    }

    /// Whether shaders that are to be drawn are still read or built.
    fn is_building(&self) -> bool {
        let Some(compiler) = self.compiler.as_ref().filter(|_| self.control.is_on()) else {
            return false;
        };
        self.control.entries().iter().any(|entry| {
            let built = || {
                entry
                    .drawn()
                    .is_none_or(|package| !matches!(compiler.program(package), Build::Pending))
            };
            entry.enabled && (entry.loading || !built())
        })
    }

    /// Takes the settings from their files from now on, whenever those change.
    pub fn follow(&mut self, settings: Option<Settings>) {
        self.settings = settings;
    }

    /// Shared with the attachment.
    pub fn link(&self) -> Link {
        self.link.clone()
    }

    /// What wakes the window, from any thread.
    pub fn set_wake(&mut self, wake: impl Fn() + Send + Sync + 'static) {
        self.wake = Some(Arc::new(wake));
    }

    fn waker(&self) -> impl Fn() + Clone + Send + Sync + 'static {
        let (wake, stirred) = (self.wake.clone(), Arc::clone(&self.stirred));
        move || {
            stirred.store(true, Ordering::Release);
            if let Some(wake) = &wake {
                wake();
            }
        }
    }

    /// Takes a renderer, whose device everything is built for from now on.
    pub fn renderer_ready(&mut self, renderer: &NativeRenderer) {
        self.compiler = renderer
            .shader_compiler(self.waker())
            .inspect_err(|error| eprintln!("bterm: no shaders: {error}"))
            .ok();
        let changed = self.waker();
        if let Some(settings) = &mut self.settings {
            settings.start(changed);
        }
        self.software = renderer.draws_on_processor();
        self.telling.adapter = renderer.adapter_summary();
        self.refused.clear();
        self.stale = true;
    }

    /// The renderer is gone. Its programs go with it.
    pub fn renderer_gone(&mut self) {
        self.compiler = None;
        self.ready = Arc::default();
        self.drawn.clear();
        self.stale = true;
    }

    /// The device failed. Shaders that may be the reason are not drawn again until they change.
    pub fn device_lost(&mut self, reason: &str, now: Instant) {
        let again = self
            .lost
            .replace(now)
            .is_some_and(|before| now.saturating_duration_since(before) < LOST_AGAIN);
        let mut suspects: Vec<u64> = self.drawn.iter().map(|drawn| drawn.key.effect).collect();
        suspects.sort_unstable();
        suspects.dedup();
        for id in suspects {
            let new = self
                .since
                .get(&id)
                .is_some_and(|since| now.saturating_duration_since(*since) < SUSPECT);
            if new || again {
                self.control
                    .suspend(id, Suspension::Device(reason.to_owned()));
            }
        }
        self.renderer_gone();
    }

    pub fn set_configuration(&mut self, configuration: ShaderConfiguration) {
        if *self.control.configuration() != configuration {
            self.control.set_configuration(configuration);
            self.stale = true;
        }
    }

    /// The colours cells are drawn in.
    pub fn set_palette(&mut self, palette: &TerminalPalette) {
        let foreground = from_bytes(palette.foreground);
        let background = from_bytes(palette.background);
        let mut colors = [[0.0; 3]; 256];
        for (number, color) in (0..=u8::MAX).zip(&mut colors) {
            *color = from_bytes(
                palette.rgb(bmux_tui::style::Color::Indexed(number), palette.foreground),
            );
        }
        let accent = self.accent.unwrap_or(colors[4]);
        self.theme = ThemeUniforms {
            palette: colors,
            background,
            foreground,
            cursor_background: palette.cursor.map_or(foreground, from_bytes),
            cursor_text: palette.cursor_text.map_or(background, from_bytes),
            selection_foreground: background,
            selection_background: self.selection_colors.unwrap_or(foreground),
            accent,
        };
    }

    pub fn set_focused(&mut self, focused: bool, now: Instant) {
        if self.focused == focused {
            return;
        }
        self.focused = focused;
        let what = if focused {
            Happened::Focused
        } else {
            Happened::Unfocused
        };
        self.moment.note(what, now);
        for pane in self.panes.values_mut().filter(|pane| pane.focused) {
            pane.moment.note(what, now);
        }
        if focused {
            self.link.repeat();
        }
    }

    pub fn key(&mut self, now: Instant) {
        self.note_everywhere(Happened::Key, now);
    }

    pub fn bell(&mut self, now: Instant) {
        self.note_everywhere(Happened::Bell, now);
    }

    fn note_everywhere(&mut self, what: Happened, now: Instant) {
        self.moment.note(what, now);
        for pane in self.panes.values_mut().filter(|pane| pane.focused) {
            pane.moment.note(what, now);
        }
    }

    /// The pointer and its buttons, in pixels of the window.
    pub fn input(&mut self, input: &bmux_frontend_runtime::input::InputEvent, now: Instant) {
        use bmux_frontend_runtime::input::{InputEvent, KeyPhase, PointerButton};
        match input {
            InputEvent::Key(_) => self.key(now),
            #[allow(clippy::cast_possible_truncation)] // Window coordinates.
            InputEvent::PointerMoved { position } => {
                self.pointer.at = [position.x as f32, position.y as f32];
            }
            InputEvent::PointerButton { button, phase, .. } => {
                let down = *phase != KeyPhase::Release;
                let bit = match button {
                    PointerButton::Left => 1,
                    PointerButton::Right => 2,
                    PointerButton::Middle => 4,
                    _ => 0,
                };
                if down {
                    self.pointer.buttons |= bit;
                } else {
                    self.pointer.buttons &= !bit;
                }
                if *button == PointerButton::Left {
                    self.pointer.pressed = if down {
                        Some((self.pointer.at, true))
                    } else {
                        // Where the drag ended.
                        self.pointer.pressed.map(|_| (self.pointer.at, false))
                    };
                }
            }
            _ => {}
        }
    }

    /// How shown content is bent, in cells.
    pub const fn glass(&self) -> &Glass {
        &self.glass
    }

    /// Takes what came from elsewhere: commands, the theme, shaders read or built.
    fn catch_up(&mut self, now: Instant) {
        if !self.stirred.swap(false, Ordering::AcqRel) && !self.stale && !self.link.has_news() {
            return;
        }
        match self.settings.as_ref().and_then(Settings::take) {
            Some(Ok(configuration)) => {
                self.set_configuration(configuration);
                self.telling.settings_problem = None;
            }
            Some(Err(problem)) => {
                eprintln!("bterm: shaders keep their settings: {problem}");
                self.telling.settings_problem = Some(problem);
            }
            None => {}
        }
        let news = self.link.news();
        if let Some(theme) = news.theme {
            self.last.theme(&theme);
            self.control.set_theme(words::theme_stack(&theme));
            self.stale = true;
        }
        if let Some(choice) = &news.choice {
            self.last.choice(choice);
        }
        if let Some(choice) = news.choice
            && self.control.set_chosen(words::chosen(&choice))
        {
            self.stale = true;
            self.note_everywhere(Happened::Other, now);
        }
        if let Some(appearance) = news.appearance {
            self.selection_colors = color(&appearance.selection_background);
            self.accent = color(&appearance.border.active);
            if let Some(selection) = self.selection_colors {
                self.theme.selection_background = selection;
            }
            if let Some(accent) = self.accent {
                self.theme.accent = accent;
            }
        }
        let facts = self.machine.facts();
        self.control.set_machine(self.software, facts.reduce_motion);
        if self.library.is_none() && self.wants_library(news.orders.as_ref()) {
            self.library = Library::new(self.catalog.clone(), self.waker())
                .inspect_err(|error| eprintln!("bterm: no shaders: {error}"))
                .ok();
        }
        if let Some(library) = &self.library {
            self.control.resolve(library);
        }
        if let Some(orders) = news.orders {
            self.carry_out(orders, now);
        }
        self.telling.shaders = self
            .catalog
            .list()
            .into_iter()
            .map(|shader| wire::Available {
                name: shader.name,
                origin: shader.source.to_string(),
            })
            .collect();
        if let Some(compiler) = &self.compiler {
            let wanted: Vec<[u8; 32]> = self
                .control
                .entries()
                .iter()
                .filter_map(|entry| Some(entry.package.as_ref()?.hash))
                .collect();
            compiler.retain(|hash| wanted.contains(hash));
        }
        self.ready = if self.control.is_on() {
            let entries = self.control.entries().to_vec();
            entries
                .into_iter()
                .filter_map(|entry| {
                    let program = self.program(&entry)?;
                    Some(Ready {
                        values: Arc::new(entry.values.clone()),
                        entry,
                        program,
                    })
                })
                .collect()
        } else {
            Arc::default()
        };
        self.repaint = true;
        self.stale = false;
    }

    /// Nothing is read, and no thread started, for a window that draws no shaders.
    fn wants_library(&self, orders: Option<&wire::Orders>) -> bool {
        self.control.wants_shaders() || orders.is_some_and(|orders| !orders.commands.is_empty())
    }

    /// Does the commands not done yet.
    fn carry_out(&mut self, orders: wire::Orders, now: Instant) {
        if self.telling.epoch != orders.epoch {
            self.telling.epoch = orders.epoch;
            self.telling.done = 0;
            self.telling.failed.clear();
            self.telling.last = None;
        }
        let mut did = false;
        let was_off = self.control.is_switched_off();
        for numbered in orders.commands {
            if numbered.sequence <= self.telling.done {
                continue;
            }
            self.telling.done = numbered.sequence;
            did = true;
            if let Err(error) = self.obey(&numbered.command)
                && self.telling.failed.len() < MOST_FAILURES
            {
                self.telling.failed.push(wire::Failure {
                    sequence: numbered.sequence,
                    error,
                });
            }
        }
        let is_off = self.control.is_switched_off();
        if was_off != is_off
            && let Err(error) = self.last.set_off(is_off)
        {
            eprintln!("bterm: `shaders off` is not remembered: {error}");
        }
        if did {
            self.note_everywhere(Happened::Other, now);
        }
    }

    fn obey(&mut self, command: &wire::ShaderCommand) -> Result<(), String> {
        match words::order(command)? {
            Order::Do(command) => self.command(&command),
            Order::Save(name) => {
                let directory = self.saved.as_ref().ok_or("there is no shader directory")?;
                saved::save(directory, &name, &self.control.as_preset())?;
                self.control.set_saved_presets(saved::load(directory));
                Ok(())
            }
        }
    }

    fn command(&mut self, command: &Command) -> Result<(), String> {
        let library = self.library.as_ref().ok_or("shaders cannot be read")?;
        self.control
            .command(command, library)
            .map_err(|error| error.to_string())
    }

    /// Follows the output about to be shown.
    fn observe(&mut self, shot: &Shot<'_>, now: Instant) {
        let regions = &shot.delivery.regions;
        self.panes
            .retain(|id, _| regions.iter().any(|region| region.id == *id));
        if self.trace.follow(shot.cursor) {
            self.moment.note(Happened::Cursor, now);
        }
        for region in regions.iter() {
            let new = !self.panes.contains_key(&region.id);
            let pane = self.panes.entry(region.id).or_default();
            if new {
                self.numbered += 1;
                pane.number = self.numbered;
                pane.output = region.output;
                pane.focused = region.focused;
            }
            if pane.output != region.output {
                pane.output = region.output;
                pane.moment.note(Happened::Output, now);
                self.moment.note(Happened::Output, now);
            }
            if pane.focused != region.focused {
                pane.focused = region.focused;
                // In a window without focus, no pane has it.
                if self.focused {
                    pane.moment.note(
                        if region.focused {
                            Happened::Focused
                        } else {
                            Happened::Unfocused
                        },
                        now,
                    );
                }
            }
            // The program with the keys has the cursor.
            if pane.trace.follow(shot.cursor.filter(|_| region.focused)) {
                pane.moment.note(Happened::Cursor, now);
            }
        }
    }

    fn power(&self, visible: bool) -> PowerState {
        let facts = self.machine.facts();
        PowerState {
            focused: self.focused,
            visible,
            on_battery: facts.on_battery,
            reduce_motion: facts.reduce_motion,
        }
    }

    /// What `entry` draws with, once it is built.
    fn program(&mut self, entry: &Entry) -> Option<Arc<Program>> {
        let package = entry.drawn()?;
        match self.compiler.as_ref()?.program(package) {
            Build::Ready(program) => {
                self.refused.remove(&entry.id);
                Some(program)
            }
            Build::Pending => None,
            Build::Failed(error) => {
                if self.refused.insert(entry.id, error.clone()).as_ref() != Some(&error) {
                    eprintln!("bterm: the shader {} is not drawn: {error}", entry.shader);
                }
                None
            }
        }
    }

    /// What shaders draw over `shot`; `None` for nothing at all.
    pub fn scene(&mut self, shot: &Shot<'_>, now: Instant) -> Option<ShaderScene> {
        self.catch_up(now);
        self.repaint = false;
        let ready = Arc::clone(&self.ready);
        self.drawn.clear();
        self.since
            .retain(|id, _| ready.iter().any(|one| one.entry.id == *id));
        if ready.is_empty() {
            self.glass = Glass::default();
            self.motions.clear();
            self.panes.clear();
            self.trace = Trace::default();
            return None;
        }
        self.machine.look(now, self.waker());
        self.observe(shot, now);
        let still = !self.motions.values().any(Motion::is_moving);
        if self.timeline.rewind(now, still) {
            self.motions.values_mut().for_each(Motion::rewound);
        }
        let selection: Vec<[f32; 4]> = shot
            .delivery
            .regions
            .iter()
            .flat_map(|region| &region.selection)
            .map(|cells| pixels(*cells, shot.cell))
            .collect();
        let mut chains = Vec::new();
        let mut bent = Vec::new();
        for region in shot.delivery.regions.iter() {
            let chosen = ready.iter().filter(|one| {
                selects(
                    &one.entry.target,
                    &region.id.to_string(),
                    region.name.as_deref(),
                    region.focused,
                )
            });
            let chosen: Vec<_> = chosen.collect();
            if !chosen.is_empty() && !region.visible.is_empty() {
                let (chain, pane) = self.chain(&chosen, shot, Some(region), now);
                chains.push(chain);
                bent.push(pane);
            }
        }
        let over: Vec<_> = ready
            .iter()
            .filter(|one| one.entry.target == TargetSelector::Window)
            .collect();
        let window = (!over.is_empty()).then(|| {
            let (chain, pane) = self.chain(&over, shot, None, now);
            chains.push(chain);
            pane
        });
        self.glass = Glass::new(window, bent);
        self.motions
            .retain(|key, _| self.drawn.iter().any(|drawn| drawn.key == *key));
        for one in ready.iter() {
            self.since.entry(one.entry.id).or_insert(now);
        }
        self.drawn_at = Some(now);
        Some(ShaderScene {
            chains,
            theme: self.theme.clone(),
            content: shot
                .delivery
                .regions
                .iter()
                .flat_map(|region| &region.visible)
                .map(|cells| pixels(*cells, shot.cell))
                .collect(),
            selection,
        })
    }

    /// The chain over one pane or, without a region, over the window; and how it bends it.
    fn chain(
        &mut self,
        chosen: &[&Ready],
        shot: &Shot<'_>,
        region: Option<&FrameRegion>,
        now: Instant,
    ) -> (ShaderChain, Pane) {
        #[allow(clippy::cast_precision_loss)] // Sizes of windows.
        let window = shot.size.map(|side| side as f32);
        let area = region.map_or([0.0, 0.0, window[0], window[1]], |region| {
            pixels(region.rect, shot.cell)
        });
        let origin = [area[0], area[1]];
        let pane = region.and_then(|region| self.panes.get(&region.id));
        let number = pane.map(|pane| pane.number);
        let moment = pane.map_or(self.moment, |pane| pane.moment);
        let trace = pane.map_or(self.trace, |pane| pane.trace);
        let focused = self.focused && region.is_none_or(|region| region.focused);
        let mut common = FrameUniforms {
            focus: i32::from(focused),
            window_focus: i32::from(self.focused),
            cursor_blink: i32::from(shot.blink_on),
            target_size: [area[2], area[3]],
            target_origin: origin,
            window_size: window,
            cell_size: shot.cell,
            grid_size: region.map_or_else(
                || {
                    let cells = shot.delivery.prepared.buffer().area();
                    [f32::from(cells.width), f32::from(cells.height)]
                },
                |region| [f32::from(region.rect.width), f32::from(region.rect.height)],
            ),
            scale_factor: shot.scale_factor,
            ..FrameUniforms::default()
        };
        trace.tell(&mut common, origin);
        let selected = shot
            .delivery
            .regions
            .iter()
            .filter(|one| region.is_none_or(|region| region.id == one.id))
            .flat_map(|region| &region.selection)
            .map(|cells| pixels(*cells, shot.cell));
        let selected = bounds(selected);
        if selected[2] > 0.0 {
            common.selection = [
                selected[0] - origin[0],
                selected[1] - origin[1],
                selected[2],
                selected[3],
            ];
        }
        let power = self.power(true);
        let mut warps = Vec::new();
        let effects = chosen
            .iter()
            .map(|one| {
                let Ready {
                    entry,
                    program,
                    values,
                } = one;
                let key = EffectKey {
                    pane: number,
                    effect: entry.id,
                };
                let package = program.package();
                let mut uniforms = common.clone();
                // Told only to those that read them: they change all the time.
                if ["pointer", "mouse", "buttons"]
                    .iter()
                    .any(|field| reads(package, field))
                {
                    self.pointer.tell(&mut uniforms, origin);
                }
                if reads(package, "date") {
                    uniforms.date = local_date();
                }
                self.motions.entry(key).or_default().step(
                    (&self.timeline, now),
                    &entry.animation,
                    power,
                    &moment,
                    &mut uniforms,
                );
                let manifest = &package.manifest;
                warps.push(manifest.warp.bind(&manifest.parameters, values, &uniforms));
                self.drawn.push(Drawn {
                    key,
                    policy: entry.animation,
                    pane: region.map(|region| region.id),
                });
                ShaderEffect {
                    id: entry.id,
                    program: Arc::clone(program),
                    values: Arc::clone(values),
                    uniforms,
                }
            })
            .collect();
        let cells = region.map_or(
            [0.0, 0.0, window[0] / shot.cell[0], window[1] / shot.cell[1]],
            |region| {
                [
                    f32::from(region.rect.x),
                    f32::from(region.rect.y),
                    f32::from(region.rect.width),
                    f32::from(region.rect.height),
                ]
            },
        );
        (
            ShaderChain {
                target: Target {
                    pane: number,
                    area: whole(area),
                    visible: region.map_or_else(
                        || vec![whole(area)],
                        |region| {
                            region
                                .visible
                                .iter()
                                .map(|cells| whole(pixels(*cells, shot.cell)))
                                .collect()
                        },
                    ),
                },
                effects,
            },
            Pane { area: cells, warps },
        )
    }

    /// Takes what came from elsewhere, and says when the window is to be drawn again for its shaders. `now` or earlier is at once.
    /// `frame` is how long the display shows one, which no shader outruns.
    pub fn service(&mut self, now: Instant, frame: Duration, visible: bool) -> Option<Instant> {
        self.catch_up(now);
        if !visible {
            // What fades is gone when somebody looks again.
            self.motions.values_mut().for_each(Motion::hide);
        }
        if self.repaint && visible {
            return Some(now);
        }
        let power = self.power(visible);
        let earliest = self.drawn_at.map_or(now, |drawn| drawn + frame);
        self.drawn
            .iter()
            .filter_map(|drawn| {
                let moment = drawn
                    .pane
                    .and_then(|pane| self.panes.get(&pane))
                    .map_or(&self.moment, |pane| &pane.moment);
                self.motions
                    .get(&drawn.key)?
                    .due(now, &drawn.policy, power, moment)
            })
            .min()
            .map(|due| due.max(earliest))
    }

    /// How long one shader may take.
    pub fn budget(&self) -> Option<Budget> {
        let configuration = self.control.configuration();
        (configuration.budget_ms > 0.0).then_some(Budget {
            ms: configuration.budget_ms,
            frames: configuration.budget_frames,
        })
    }

    /// Switches off what took too long, by what `graph` measured.
    pub fn enforce(&mut self, graph: &Graph) {
        let Some(budget) = self.budget() else {
            return;
        };
        let slow: Vec<(u64, f32)> = graph
            .exceeded()
            .map(|key| {
                let took = graph.cost(key).unwrap_or_default().iter().sum();
                (key.effect, took)
            })
            .collect();
        for (id, took) in slow {
            self.control.suspend(
                id,
                Suspension::Budget {
                    took,
                    allowed: budget.ms,
                },
            );
            self.stale = true;
        }
    }

    /// Tells the plugin what changed since it was told last.
    pub fn tell(&mut self, graph: Option<&Graph>, now: Instant) {
        // A window that draws none, and was never asked to, stays quiet but once: so that
        // commands find it.
        let doing = |entry: &Entry| {
            let keys = || {
                self.drawn
                    .iter()
                    .map(|drawn| drawn.key)
                    .filter(|key| key.effect == entry.id)
            };
            let mut cost: Vec<f32> = Vec::new();
            for key in keys() {
                let passes = graph.and_then(|graph| graph.cost(key)).unwrap_or_default();
                cost.resize(cost.len().max(passes.len()), 0.0);
                for (sum, ms) in cost.iter_mut().zip(passes) {
                    *sum += ms;
                }
            }
            Doing {
                active: keys().next().is_some(),
                moving: keys().any(|key| self.motions.get(&key).is_some_and(Motion::is_moving)),
                cost,
                refused: self.refused.get(&entry.id).cloned(),
            }
        };
        let telling = &self.telling;
        let mut report = words::report(&self.control, doing, &telling.shaders, &telling.adapter);
        report.done = telling.done;
        report
            .settings_problem
            .clone_from(&telling.settings_problem);
        let costs_due = telling
            .costs_told
            .is_none_or(|told| now.saturating_duration_since(told) >= COSTS_EVERY);
        if let Some(last) = &telling.last
            && !costs_due
        {
            // The costs told before stand in, so that only other changes count.
            for entry in &mut report.entries {
                if let Some(old) = last.entries.iter().find(|old| old.key == entry.key)
                    && old.passes.len() == entry.passes.len()
                {
                    entry.passes.clone_from(&old.passes);
                }
            }
        }
        if telling.last.as_ref() == Some(&report) && telling.failed.is_empty() {
            return;
        }
        if costs_due {
            self.telling.costs_told = Some(now);
        }
        self.telling.last = Some(report.clone());
        self.telling.revision += 1;
        report.revision = self.telling.revision;
        report.failed = std::mem::take(&mut self.telling.failed);
        self.link.report(self.telling.epoch, report);
    }
}

/// Year, month from 0, day, and seconds since midnight, in local time.
#[cfg(unix)]
#[allow(clippy::cast_precision_loss)] // Seconds of a day fit.
fn local_date() -> [f32; 4] {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let Ok(seconds) = libc::time_t::try_from(since.as_secs()) else {
        return [0.0; 4];
    };
    let mut parts = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: both pointers are to values of our own; the call fills in the second one.
    let parts = unsafe {
        if libc::localtime_r(&raw const seconds, parts.as_mut_ptr()).is_null() {
            return [0.0; 4];
        }
        parts.assume_init()
    };
    let of_day = parts.tm_hour * 3600 + parts.tm_min * 60 + parts.tm_sec;
    [
        (parts.tm_year + 1900) as f32,
        parts.tm_mon as f32,
        parts.tm_mday as f32,
        of_day as f32 + since.subsec_millis() as f32 / 1000.0,
    ]
}

#[cfg(windows)]
fn local_date() -> [f32; 4] {
    let mut now = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    // SAFETY: the call only writes the time into `now`.
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&raw mut now) };
    let part = f32::from;
    [
        part(now.wYear),
        part(now.wMonth) - 1.0,
        part(now.wDay),
        part(now.wHour).mul_add(3600.0, part(now.wMinute) * 60.0)
            + part(now.wSecond)
            + part(now.wMilliseconds) / 1000.0,
    ]
}

#[cfg(test)]
#[path = "window_shaders/tests.rs"]
mod tests;
