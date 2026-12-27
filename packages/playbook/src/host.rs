//! What playbook execution borrows from the bmux it runs in.
//!
//! The engine owns deadlines, scheduling, assertions, recording and settlement.
//! bmux keeps its keymap and its attach client: a playbook parses keys with the
//! one and drives the other, headless. The playbook plugin reaches them through
//! [`port`], built in and installed alike.
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;
// simulation-safe: deadlines of the engine and of attaches, neither of which a server has.
use std::time::Instant;

use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_error::Result;
use bmux_keybind::RuntimeAction;
use bmux_keyboard::KeyStroke;
use serde::{Deserialize, Serialize};
use switchy_uuid::Uuid;

pub mod port;

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// The keymap of one configuration, fed key by key.
pub trait KeyProcessor: Send + Sync {
    /// # Errors
    /// The host is gone; so for every method here.
    fn set_scroll_mode(&mut self, active: bool) -> Result<()>;
    /// # Errors
    /// The host is gone.
    fn process_stroke(&mut self, stroke: KeyStroke) -> Result<Vec<RuntimeAction>>;
    /// # Errors
    /// The host is gone.
    fn flush(&mut self) -> Result<Vec<RuntimeAction>>;
}

/// Input to a real attach, as its terminal would read it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum AttachInput {
    Key(KeyStroke),
    Mouse(MouseEvent),
    Paste(String),
}

/// Which session a real attach shows, and on which server.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RealAttachRequest {
    pub session_id: Uuid,
    /// The context to select before attaching.
    pub context_id: Option<Uuid>,
    /// The sandbox whose server and configuration to use; the host's selected
    /// runtime without one.
    pub sandbox: Option<Roots>,
    pub viewport: (u16, u16),
    /// Where a managed run publishes its frames.
    pub export: Option<ManagedExport>,
}

/// A bmux's directories.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Roots {
    pub config: PathBuf,
    pub runtime: PathBuf,
    pub data: PathBuf,
    pub state: PathBuf,
}

impl From<&ConfigPaths> for Roots {
    fn from(paths: &ConfigPaths) -> Self {
        Self {
            config: paths.config_dir.clone(),
            runtime: paths.runtime_dir.clone(),
            data: paths.data_dir.clone(),
            state: paths.state_dir.clone(),
        }
    }
}

impl From<Roots> for ConfigPaths {
    fn from(roots: Roots) -> Self {
        Self::new(roots.config, roots.runtime, roots.data, roots.state)
    }
}

/// The attempt whose private root a managed run's frames go to.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagedExport {
    pub root: PathBuf,
    pub generation: u64,
}

/// Acknowledged input is paired with the committed attach target, not merely
/// enqueued. An unresolved delivery must fence subsequent input.
pub trait RealAttach: Send + Sync {
    fn send_input(&self, input: AttachInput, deadline: Instant) -> HostFuture<'_, Uuid>;
    /// Dispatch an action in the explicitly owned attach (never audience input).
    fn send_action(&self, action: String, deadline: Instant) -> HostFuture<'_, Uuid>;
    /// Effective key prefix of this acquired attach, not a runner default.
    fn prefix_chord(&self) -> &str;
    /// # Errors
    /// An input was not acknowledged, or the attach ended.
    fn ensure_input_resolved(&self) -> Result<()>;
    fn wait_until_ready(&self) -> HostFuture<'_, ()>;
    /// Resize the terminal and deliver the resize as acknowledged input.
    fn resize(&self, cols: u16, rows: u16, deadline: Instant) -> HostFuture<'_, Uuid>;
    /// The session it shows, once it attached.
    ///
    /// # Errors
    /// The host is gone.
    fn attached_session_id(&self) -> Result<Option<Uuid>>;
    /// The text of the screen as it is now, row by row.
    ///
    /// # Errors
    /// The attach has drawn nothing since the last input, or ended.
    fn rendered_text(&self) -> Result<String>;
    /// What the attach wrote since the last call.
    ///
    /// # Errors
    /// The host is gone.
    fn drain_output(&self) -> Result<Vec<Vec<u8>>>;
    /// # Errors
    /// The host is gone.
    fn output_byte_count(&self) -> Result<usize>;
    fn detach(self: Box<Self>) -> HostFuture<'static, ()>;
}

/// One operation on the host's attach simulation. Assertions and dispatch
/// remain in the executor.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SimulationStep {
    SeedPaneLines {
        lines: Vec<String>,
        row: u16,
        col: u16,
    },
    SeedVerticalSplitPanes,
    SeedFloatingPaneLayout,
    Render,
    ResizeViewport {
        cols: u16,
        rows: u16,
    },
    Mouse(MouseEvent),
}

/// What an attach simulation shows and holds.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SimulationState {
    pub rendered: String,
    pub effect_operations: Vec<String>,
    pub help_overlay_open: bool,
    pub help_overlay_scroll: usize,
    pub prompt_active: bool,
    pub scrollback_active: bool,
    pub selection_active: bool,
    pub scrollback_cursor: Option<(usize, usize)>,
}

/// The host's attach pipeline without a server.
pub trait AttachSimulation: Send {
    /// # Errors
    /// The step cannot be applied, or the host is gone.
    fn apply(&mut self, step: SimulationStep) -> Result<()>;
    /// Send a key chord; returns the names of the actions it ran.
    ///
    /// # Errors
    /// The chord does not parse, or the host is gone.
    fn send_attach_chord(&mut self, chord: &str) -> Result<Vec<String>>;
    /// # Errors
    /// The host is gone.
    fn state(&self) -> Result<SimulationState>;
    /// # Errors
    /// The host is gone.
    fn locate_text(&self, text: &str) -> Result<Option<LocatedText>>;
    /// # Errors
    /// The host is gone.
    fn selected_text(&mut self) -> Result<Option<String>>;
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct LocatedText {
    pub start_col: usize,
    pub end_col: usize,
    pub center_col: usize,
    pub row: usize,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum MousePhase {
    Down,
    Up,
    Drag,
    Move,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct MouseEvent {
    pub phase: MousePhase,
    pub button: Option<MouseButton>,
    pub col: u16,
    pub row: u16,
}

/// The bmux a playbook runs in. There is intentionally no default adapter: an
/// application must supply real capabilities explicitly.
pub trait HostAdapter: std::fmt::Debug + Send + Sync {
    /// The configuration and directories the invoking command selected. `None`
    /// retains standalone defaults.
    ///
    /// # Errors
    /// The host is gone.
    fn selected_runtime(&self) -> Result<Option<(BmuxConfig, ConfigPaths)>>;
    /// # Errors
    /// `chord` does not parse, or the host is gone.
    fn parse_key_chord(&self, chord: &str) -> Result<Vec<KeyStroke>>;
    /// # Errors
    /// The host is gone.
    fn key_processor(&self, config: &BmuxConfig) -> Result<Box<dyn KeyProcessor>>;
    fn start_real_attach(&self, request: RealAttachRequest) -> HostFuture<'_, Box<dyn RealAttach>>;
    /// # Errors
    /// The host is gone.
    fn simulation(&self, cols: u16, rows: u16) -> Result<Box<dyn AttachSimulation>>;
}

/// Where the plugins installed beside `host` are.
#[cfg(feature = "runtime")]
pub(crate) fn installed_plugins(host: &dyn HostAdapter) -> Result<PathBuf> {
    Ok(host
        .selected_runtime()?
        .map_or_else(ConfigPaths::default, |(_, paths)| paths)
        .installed_plugins_dir())
}

/// The time left until `deadline`.
fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}
