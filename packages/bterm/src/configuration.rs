//! Captured Bterm configuration policy. No companion or directory creation is needed.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use bmux_config::{BmuxConfig, ConfigFamily, ConfigScopeTarget, ConfigSource};
use bmux_error::{Context as _, Result, ensure};
use bmux_remote_transport::pairings::Choice as Pairings;
use bmux_start_sessions::OnLaunch;
use serde::{Deserialize, Serialize};
use switchy_digest::Sha256;

use crate::runtime_paths::BtermPaths;

/// Which ambient source families are admitted during capture.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SourcePolicy {
    /// Normal Bterm sources, followed by the host BMUX family.
    #[default]
    Inherit,
    /// Normal Bterm sources, with no host BMUX family.
    BtermOnly,
    /// Only caller-selected source paths; environment never adds sources.
    Explicit,
}

/// An ordered source family: base < primary < mutable state < environment < CLI.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SourcePaths {
    pub base: Option<PathBuf>,
    pub primary: Option<PathBuf>,
    pub state: Option<PathBuf>,
    pub environment: Option<PathBuf>,
    pub cli: Option<PathBuf>,
    /// Captured inline environment document, below CLI files.
    pub inline: Option<String>,
    /// Root-to-leaf scoped local files, following the ordinary family sources.
    pub local: Vec<PathBuf>,
}

impl std::fmt::Debug for SourcePaths {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SourcePaths")
            .field("base", &self.base)
            .field("primary", &self.primary)
            .field("state", &self.state)
            .field("environment", &self.environment)
            .field("inline", &self.inline.as_ref().map(|_| "<redacted>"))
            .field("cli", &self.cli)
            .field("local", &self.local)
            .finish()
    }
}

impl SourcePaths {
    #[cfg(test)]
    fn sources(&self, cwd: &Path) -> Vec<ConfigSource> {
        let source = |path: &PathBuf, required| ConfigSource {
            path: absolute(cwd, path),
            required,
        };
        [&self.base, &self.primary, &self.state]
            .into_iter()
            .flatten()
            .map(|path| source(path, false))
            .chain(self.local.iter().map(|path| source(path, false)))
            .chain(
                [&self.environment, &self.cli]
                    .into_iter()
                    .flatten()
                    .map(|path| source(path, true)),
            )
            .collect()
    }

    /// Capture in precedence order: base < primary < state < local (project)
    /// documents < environment < inline environment < CLI. A project file is
    /// below every source the user chose for this launch, and is restricted by
    /// [`restrict_local_document`].
    fn capture(&self, cwd: &Path, local: Option<ConfigFamily>) -> Result<ConfigFamily> {
        use bmux_config::{ConfigLayer, ConfigRequirement};
        let file = |path: &PathBuf, required: bool| ConfigLayer::File {
            path: absolute(cwd, path),
            requirement: if required {
                ConfigRequirement::Required
            } else {
                ConfigRequirement::Optional
            },
        };
        let mut lower = Vec::new();
        for (name, path) in [
            ("base", &self.base),
            ("primary", &self.primary),
            ("state", &self.state),
        ] {
            if let Some(path) = path {
                lower.push((name.to_owned(), file(path, false)));
            }
        }
        let mut upper = Vec::new();
        if let Some(path) = &self.environment {
            upper.push(("environment".to_owned(), file(path, true)));
        }
        if let Some(text) = &self.inline {
            upper.push(("environment-inline".into(), ConfigLayer::Text(text.clone())));
        }
        if let Some(path) = &self.cli {
            upper.push(("cli".into(), file(path, true)));
        }
        let mut family = ConfigFamily::capture_layers(lower, cwd.to_owned(), BTreeMap::new())?;
        let ordinary = family.documents.len();
        if let Some(local) = local {
            family.documents.extend(local.documents);
        } else {
            let sources: Vec<_> = self
                .local
                .iter()
                .map(|path| ConfigSource {
                    path: absolute(cwd, path),
                    required: false,
                })
                .collect();
            family
                .documents
                .extend(ConfigFamily::capture_at(&sources, cwd)?.documents);
        }
        for document in &mut family.documents[ordinary..] {
            document.local = true;
            if let Some(value) = &mut document.value {
                restrict_local_document(value);
            }
        }
        if !upper.is_empty() {
            family.documents.extend(
                ConfigFamily::capture_layers(upper, cwd.to_owned(), BTreeMap::new())?.documents,
            );
        }
        Ok(family)
    }
}

/// Keys a project's `bterm.toml`/`bmux.toml` found above the working
/// directory (`--config-scope`) may not set: what runs (the shell, plugins
/// and their search paths), what listens or connects (web, presenter web,
/// kiosk, connections), and theme code. Theme selection stays available.
const LOCAL_DENIED_KEYS: &[&[&str]] = &[
    // Shaders are programs, and can make a window flicker.
    &["bterm", "shaders"],
    &["bterm", "scopes", "*", "shaders"],
    &["bterm", "profiles", "*", "shaders"],
    &["general", "default_shell"],
    &["web"],
    &["presenter", "web"],
    &["kiosk"],
    &["connections"],
    &["plugins", "enabled"],
    &["plugins", "disabled"],
    &["plugins", "search_paths"],
    &["plugins", "sources"],
    &["plugins", "routing"],
    &["plugins", "settings", "bmux.theme", "persistence"],
    &["plugins", "settings", "bmux.theme", "theme_settings"],
    &[
        "plugins",
        "settings",
        "bmux.theme",
        "components",
        "*",
        "script",
    ],
    &[
        "plugins",
        "settings",
        "bmux.theme",
        "components",
        "*",
        "script-access",
    ],
    &[
        "plugins",
        "settings",
        "bmux.theme",
        "components",
        "*",
        "script_access",
    ],
    &[
        "plugins",
        "settings",
        "bmux.theme",
        "components",
        "*",
        "script-instance",
    ],
    &[
        "plugins",
        "settings",
        "bmux.theme",
        "components",
        "*",
        "script_instance",
    ],
    &[
        "plugins",
        "settings",
        "bmux.theme",
        "components",
        "*",
        "entrypoint",
    ],
    &[
        "plugins",
        "settings",
        "bmux.theme",
        "components",
        "*",
        "visual-adapters",
    ],
    &[
        "plugins",
        "settings",
        "bmux.theme",
        "components",
        "*",
        "visual_adapters",
    ],
];

/// Restrict an untrusted local document before it is merged:
/// - remove [`LOCAL_DENIED_KEYS`], and every plugin's settings except the
///   theme plugin's (whose selection keys remain);
/// - drop `[bmux.scopes.all]` (a project addresses scopes by name);
/// - keep only `pane`/`new-pane` in a self-declared `bmux.config.default_scope`,
///   so a project file cannot widen itself to every scope.
fn restrict_local_document(value: &mut bmux_toml::Value) {
    let denied: Vec<Vec<String>> = LOCAL_DENIED_KEYS
        .iter()
        .map(|path| path.iter().map(|segment| (*segment).to_owned()).collect())
        .collect();
    let restrict_plugin_settings = |value: &mut bmux_toml::Value| {
        if let Some(settings) = value
            .get_mut("plugins")
            .and_then(|plugins| plugins.get_mut("settings"))
            .and_then(bmux_toml::Value::as_table_mut)
        {
            settings.retain(|plugin, _| plugin == "bmux.theme");
        }
    };
    restrict_plugin_settings(value);
    let Some(bmux) = value
        .get_mut("bmux")
        .and_then(bmux_toml::Value::as_table_mut)
    else {
        bmux_config::strip_local_document_keys(value, &denied);
        return;
    };
    if let Some(scopes) = bmux
        .get_mut("scopes")
        .and_then(bmux_toml::Value::as_table_mut)
    {
        scopes.retain(|scope, _| normalize_scope(scope) != "all");
        for scope in scopes.values_mut() {
            if let Some(config) = scope.get_mut("config") {
                restrict_plugin_settings(config);
            }
        }
    }
    if let Some(metadata) = bmux
        .get_mut("config")
        .and_then(bmux_toml::Value::as_table_mut)
        && let Some(default_scope) = metadata.get_mut("default_scope")
    {
        let allowed = |scope: &bmux_toml::Value| {
            scope
                .as_str()
                .is_some_and(|scope| matches!(normalize_scope(scope).as_str(), "pane" | "new-pane"))
        };
        let kept: Vec<bmux_toml::Value> = match &*default_scope {
            bmux_toml::Value::Array(scopes) => scopes
                .iter()
                .filter(|scope| allowed(scope))
                .cloned()
                .collect(),
            scope if allowed(scope) => vec![scope.clone()],
            _ => Vec::new(),
        };
        *default_scope = bmux_toml::Value::Array(kept);
    }
    bmux_config::strip_local_document_keys(value, &denied);
}

fn normalize_scope(scope: &str) -> String {
    scope.trim().to_ascii_lowercase().replace('_', "-")
}

/// Inputs to discovery, distinct from the captured files used for resolution.
#[derive(Debug, Clone, Default)]
pub struct ConfigOptions {
    pub policy: SourcePolicy,
    pub bterm: SourcePaths,
    pub bmux: SourcePaths,
    pub forced_profile: Option<String>,
    pub scope: Option<ConfigScopeTarget>,
}

/// Native settings are additive to the complete BMUX root schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct NativeConfiguration {
    pub window: WindowConfiguration,
    pub companion: CompanionConfiguration,
    /// How the window shows the bell and notifications.
    pub alerts: crate::alerts::AlertConfiguration,
    /// Which runtime to attach to, when the command line names none.
    pub attach: AttachConfiguration,
    /// What a new window does first.
    pub start: StartConfiguration,
    /// How the cursor is drawn where the program leaves it to the terminal.
    pub cursor: CursorConfiguration,
    pub keyboard: KeyboardConfiguration,
    pub typography: crate::typography::TypographyConfiguration,
    /// Shared zoom policy and explicitly scoped bindings; omitted scopes are window-local.
    /// Pane targets are resolved from committed local-view state, never server arrangements.
    pub zoom: crate::zoom::ZoomConfiguration,
    /// What is drawn over the window's output (`docs/bterm-shaders.md`).
    pub shaders: bmux_shader_control::ShaderConfiguration,
}

/// Managed server policy, not native window presentation. This policy is part
/// of target identity so callers with different lifetimes never share a target.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CompanionConfiguration {
    /// Idle grace period in seconds. Zero disables automatic idle retirement.
    /// Outstanding execution/recovery authority still prevents retirement.
    pub idle_after_seconds: u64,
    /// Let the managed companion start remote access (`bmux.connections` remote,
    /// `auto_start`) when its configuration asks. Off by default: a companion
    /// inheriting the host's `bmux.toml` would otherwise listen on the address the
    /// host's own server already holds.
    pub remote_access: bool,
    /// Whose paired computers `bmux connect`, `bmux remote` and `bcode machine` have in its panes:
    /// `auto`, `shared`, `import` or `separate`. Only the companion with the default root has a
    /// choice; any other has only its own.
    pub pairings: Pairings,
}

impl Default for CompanionConfiguration {
    fn default() -> Self {
        Self {
            idle_after_seconds: 900,
            remote_access: false,
            pairings: Pairings::Auto,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct WindowConfiguration {
    pub decorations: bool,
    /// How the window's surface paces frames.
    pub present_mode: PresentMode,
    /// Initial width in logical pixels, when no remembered size applies.
    pub width: f64,
    /// Initial height in logical pixels, when no remembered size applies.
    pub height: f64,
    /// Open at the size the last window closed at (not when it was maximized or
    /// fullscreen), instead of `width` and `height`.
    pub remember_size: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    /// The window's identity to the window system: the Wayland `app_id` and X11
    /// `WM_CLASS` that docks, task switchers and window rules match.
    pub app_id: String,
}

impl Default for WindowConfiguration {
    fn default() -> Self {
        Self {
            decorations: true,
            present_mode: PresentMode::default(),
            width: 960.0,
            height: 640.0,
            remember_size: true,
            maximized: false,
            fullscreen: false,
            app_id: "bterm".into(),
        }
    }
}

impl WindowConfiguration {
    /// Reject sizes no window can have and identities window systems refuse.
    ///
    /// # Errors
    /// A size outside 64..=32768 logical pixels, or an empty or non-ASCII `app_id`.
    pub fn validate(&self) -> Result<()> {
        for (name, value) in [("width", self.width), ("height", self.height)] {
            ensure!(
                value.is_finite() && (64.0..=32768.0).contains(&value),
                "bterm.window.{name} must be between 64 and 32768 logical pixels"
            );
        }
        ensure!(
            !self.app_id.is_empty()
                && self.app_id.len() <= 255
                && self
                    .app_id
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character)),
            "bterm.window.app_id must be ASCII letters, digits, '.', '_' or '-'"
        );
        Ok(())
    }
}

/// `[bterm.cursor]`: the cursor where the program in the pane leaves it to the terminal
/// (`DECSCUSR 0`, no `OSC 12`). A program's own request wins.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CursorConfiguration {
    /// `block`, `underline` or `bar`.
    pub shape: CursorShape,
    /// Whether the cursor blinks.
    pub blink: bool,
    /// Half a blink: how long the cursor shows, then how long it hides.
    pub blink_interval_ms: u64,
    /// Stop blinking (show the cursor steadily) this long after the last key or output,
    /// so an idle window draws nothing. Zero blinks forever.
    pub blink_timeout_seconds: u64,
    /// The cursor's color (`#rrggbb`); the foreground color when unset.
    pub color: Option<String>,
    /// The color of the text under a block cursor; the background color when unset.
    pub text_color: Option<String>,
}

impl Default for CursorConfiguration {
    fn default() -> Self {
        Self {
            shape: CursorShape::Block,
            blink: false,
            blink_interval_ms: 530,
            blink_timeout_seconds: 15,
            color: None,
            text_color: None,
        }
    }
}

/// `[bterm.cursor].shape`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Bar,
}

impl CursorConfiguration {
    /// Reject colors that do not parse and blink intervals no one could see.
    ///
    /// # Errors
    /// A color that is not `#rrggbb`/`#rgb`, or an interval outside 100..=5000 ms.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (100..=5000).contains(&self.blink_interval_ms),
            "bterm.cursor.blink_interval_ms must be between 100 and 5000"
        );
        for (name, color) in [("color", &self.color), ("text_color", &self.text_color)] {
            if let Some(color) = color {
                ensure!(
                    bmux_terminal_protocol::parse_hex_color(color).is_some(),
                    "bterm.cursor.{name} must be a #rrggbb color"
                );
            }
        }
        Ok(())
    }

    /// The renderer's default cursor.
    #[must_use]
    pub const fn options(&self) -> bterm_native_renderer::CursorOptions {
        use bterm_native_renderer::DefaultCursorShape;
        bterm_native_renderer::CursorOptions {
            shape: match self.shape {
                CursorShape::Block => DefaultCursorShape::Block,
                CursorShape::Underline => DefaultCursorShape::Underline,
                CursorShape::Bar => DefaultCursorShape::Bar,
            },
            blinking: self.blink,
        }
    }
}

/// The palette cells are drawn in: `behavior.terminal_colors` (what panes report to programs
/// that ask), the cursor's colors from `[bterm.cursor]`.
#[must_use]
pub fn terminal_palette(
    bmux: &BmuxConfig,
    cursor: &CursorConfiguration,
) -> bterm_native_renderer::TerminalPalette {
    let colors = &bmux.behavior.terminal_colors;
    let parse = |text: &Option<String>| {
        text.as_deref()
            .and_then(bmux_terminal_protocol::parse_hex_color)
    };
    let mut palette = bterm_native_renderer::TerminalPalette::default();
    if let Some(foreground) = parse(&colors.foreground) {
        palette.foreground = foreground;
    }
    if let Some(background) = parse(&colors.background) {
        palette.background = background;
    }
    for (slot, text) in palette.ansi.iter_mut().zip(&colors.palette) {
        if let Some(color) = bmux_terminal_protocol::parse_hex_color(text) {
            *slot = color;
        }
    }
    palette.cursor = parse(&cursor.color);
    palette.cursor_text = parse(&cursor.text_color);
    palette
}

/// `[bterm.attach]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct AttachConfiguration {
    /// Attach to this standard BMUX runtime (`default` is the server `bmux attach` uses)
    /// instead of starting Bterm's own managed companion. `--runtime` overrides it; an
    /// explicit `--runtime-root`, slot or sandbox ignores it.
    pub runtime: Option<String>,
}

/// `[bterm.start]`: overrides what the start screen was told to remember.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct StartConfiguration {
    /// What to do at every launch.
    pub on_launch: Option<OnLaunch>,
    /// The start screen's scene, by name, or `random` for another one each time. Without it, the
    /// one that was switched to last.
    pub scene: Option<String>,
}

impl StartConfiguration {
    fn validate(&self) -> Result<()> {
        if let Some(scene) = &self.scene {
            let known: Vec<_> = bterm_start_scenes::names().chain(["random"]).collect();
            ensure!(
                known.contains(&scene.as_str()),
                "[bterm.start].scene is one of {}",
                known.join(", ")
            );
        }
        Ok(())
    }
}

/// `[bterm.keyboard]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct KeyboardConfiguration {
    /// Which Option keys act as Alt on macOS (so `alt+1` bindings work) rather than
    /// typing composed characters (`¡`): `both`, `left`, `right` or `none`.
    pub option_as_alt: OptionAsAlt,
    /// Shortcuts that switch the window between fullscreen and windowed; the program in
    /// the pane never sees them. Empty disables it.
    pub toggle_fullscreen: Vec<String>,
    /// Shortcuts that maximize the window or restore its size.
    pub toggle_maximized: Vec<String>,
    /// Shortcuts that open another window, which asks what to open in it.
    pub new_window: Vec<String>,
}

impl Default for KeyboardConfiguration {
    fn default() -> Self {
        Self {
            option_as_alt: OptionAsAlt::default(),
            toggle_fullscreen: crate::window_shortcuts::default_fullscreen(),
            toggle_maximized: crate::window_shortcuts::default_maximize(),
            new_window: crate::window_shortcuts::default_new_window(),
        }
    }
}

/// `[bterm.keyboard].option_as_alt`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum OptionAsAlt {
    None,
    Left,
    Right,
    #[default]
    Both,
}

impl OptionAsAlt {
    #[must_use]
    pub const fn platform(self) -> bterm_native_platform::input::OptionAsAlt {
        use bterm_native_platform::input::OptionAsAlt as Platform;
        match self {
            Self::None => Platform::None,
            Self::Left => Platform::Left,
            Self::Right => Platform::Right,
            Self::Both => Platform::Both,
        }
    }
}

/// `[bterm.window].present_mode`: how the window's surface paces frames.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PresentMode {
    /// The lowest-latency mode that never tears: mailbox where supported, else vsync with
    /// one frame queued.
    #[default]
    Auto,
    /// Show each frame as soon as it is drawn, without waiting for vertical blank: lowest
    /// latency, but frames may tear. Falls back to `auto` where unsupported.
    Immediate,
}

impl PresentMode {
    /// The renderer's present policy for this setting.
    #[must_use]
    pub const fn policy(self) -> bterm_native_renderer::PresentPolicy {
        match self {
            Self::Auto => bterm_native_renderer::PresentPolicy::LowLatency,
            Self::Immediate => bterm_native_renderer::PresentPolicy::Immediate,
        }
    }
}

/// Captured files and their exact selected paths. Retain this value for reload.
#[derive(Clone)]
pub struct ConfigInputs {
    pub paths: BtermPaths,
    pub options: ConfigOptions,
    pub cwd: PathBuf,
    pub bterm: ConfigFamily,
    pub bmux: ConfigFamily,
    // Captured once, never serialized into diagnostics.
    environment: BTreeMap<String, OsString>,
}

impl ConfigInputs {
    /// The state directory of the user's own bmux, if this window's companion may use what is
    /// paired there: only one that takes over the user's bmux settings, and has the root that
    /// Bterm has by default. Any other root is one of its own on purpose, such as a test's.
    #[must_use]
    pub fn usual_pairings(&self) -> Option<PathBuf> {
        let base = self
            .environment
            .get("XDG_STATE_HOME")
            .filter(|_| !cfg!(any(target_os = "macos", windows)))
            .map(PathBuf::from)
            .or_else(|| {
                let home = self.environment.get("HOME")?;
                Some(PathBuf::from(home).join(".local/state"))
            })?;
        let is_usual = self.options.policy == SourcePolicy::Inherit
            && self.paths.state_dir == base.join("bterm");
        is_usual.then(bmux_config::paths::usual_state_dir)
    }

    /// Where the user keeps shaders: with bmux's configuration, where `bmux shaders` looks,
    /// or with this window's own where that is not read.
    #[must_use]
    pub fn shaders_dir(&self) -> PathBuf {
        let own = || self.paths.config_dir.join("shaders");
        if self.options.policy != SourcePolicy::Inherit {
            return own();
        }
        if let Some(named) = self.environment.get(bmux_config::paths::SHADERS_DIR_ENV)
            && !named.is_empty()
        {
            return self.cwd.join(named);
        }
        BtermPaths::for_application("bmux", "BMUX", &self.cwd, &self.environment)
            .map_or_else(|_| own(), |host| host.config_dir.join("shaders"))
    }
}

/// Safe source metadata: no arbitrary TOML values or environment values.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SourceProvenance {
    pub family: String,
    pub path: PathBuf,
    pub inline_origin: Option<String>,
    pub required: bool,
    pub present: bool,
    /// SHA-256 of the parsed TOML representation, not an unstable file reread.
    pub sha256: Option<String>,
}

/// Full runtime result. The snapshot is private launch data, NOT inspect output.
#[derive(Clone)]
pub struct ResolvedConfiguration {
    pub bmux: BmuxConfig,
    pub native: NativeConfiguration,
    pub bmux_toml: String,
    pub generation: String,
    /// Effective companion configuration only; native presentation and source
    /// provenance are deliberately excluded. Computed before target path routing.
    pub runtime_configuration_id: String,
    pub sources: Vec<SourceProvenance>,
    pub resolution: serde_json::Value,
    pub inputs: ConfigInputs,
}

impl ConfigOptions {
    /// Capture the environment and working directory once, without creating paths.
    pub fn capture(self, managed_root: Option<&Path>) -> Result<ConfigInputs> {
        let cwd = std::env::current_dir().context("capture Bterm working directory")?;
        let environment = std::env::vars_os()
            .filter_map(|(key, value)| key.into_string().ok().map(|key| (key, value)))
            .collect();
        self.capture_with_environment(cwd, environment, managed_root)
    }

    /// Dependency-injected discovery; does not read the process environment.
    /// An explicit managed root is self-contained by default. Use selected paths
    /// through `capture_selected` to deliberately import anything outside it.
    pub fn capture_with_environment(
        mut self,
        cwd: PathBuf,
        environment: BTreeMap<String, OsString>,
        managed_root: Option<&Path>,
    ) -> Result<ConfigInputs> {
        ensure!(cwd.is_absolute(), "captured cwd must be absolute");
        let paths = if let Some(root) = managed_root {
            self.policy = SourcePolicy::Explicit;
            self.bmux
                .primary
                .get_or_insert_with(|| root.join("config/bmux.toml"));
            self.bmux
                .state
                .get_or_insert_with(|| root.join("state/config-overlay.toml"));
            BtermPaths::from_root(root.to_path_buf())?
        } else {
            BtermPaths::from_environment(&cwd, &environment)?
        };
        if self.policy != SourcePolicy::Explicit || managed_root.is_some() {
            self.bterm
                .primary
                .get_or_insert_with(|| paths.config_file());
            self.bterm
                .state
                .get_or_insert_with(|| paths.state_config_file());
        }
        if self.policy != SourcePolicy::Explicit {
            fill_environment_sources(&mut self.bterm, "BTERM", &environment);
            if self.policy == SourcePolicy::Inherit {
                // Host selectors affect config inputs ONLY, never managed writable roots.
                let host = BtermPaths::for_application("bmux", "BMUX", &cwd, &environment)?;
                let mut primary = host.config_dir.join("bmux.toml");
                // Preserve BMUX's macOS fallback without consulting ambient state.
                if cfg!(target_os = "macos")
                    && !environment.contains_key("BMUX_CONFIG_DIR")
                    && !primary.exists()
                    && let Some(home) = environment.get("HOME")
                {
                    let fallback = PathBuf::from(home).join(".config/bmux/bmux.toml");
                    if fallback.exists() {
                        primary = fallback;
                    }
                }
                self.bmux.primary.get_or_insert(primary);
                self.bmux
                    .state
                    .get_or_insert_with(|| host.state_dir.join("config-overlay.toml"));
                fill_environment_sources(&mut self.bmux, "BMUX", &environment);
            }
        }
        let mut bterm_local = None;
        let mut bmux_local = None;
        if self.policy != SourcePolicy::Explicit && self.scope.is_some() {
            bterm_local = discover_local_sources(&mut self.bterm, &cwd, "bterm.toml")?;
            if self.policy == SourcePolicy::Inherit {
                bmux_local = discover_local_sources(&mut self.bmux, &cwd, "bmux.toml")?;
            }
        }
        self.capture_selected_with_locals(paths, cwd, environment, bterm_local, bmux_local)
    }

    /// Capture already-selected sandbox paths. No ambient source discovery or
    /// process environment reads occur, regardless of the policy label.
    pub fn capture_selected(self, paths: BtermPaths, cwd: PathBuf) -> Result<ConfigInputs> {
        self.capture_selected_with_environment(paths, cwd, BTreeMap::new())
    }

    pub fn capture_selected_with_environment(
        self,
        paths: BtermPaths,
        cwd: PathBuf,
        environment: BTreeMap<String, OsString>,
    ) -> Result<ConfigInputs> {
        self.capture_selected_with_locals(paths, cwd, environment, None, None)
    }

    fn capture_selected_with_locals(
        self,
        paths: BtermPaths,
        cwd: PathBuf,
        environment: BTreeMap<String, OsString>,
        bterm_local: Option<ConfigFamily>,
        bmux_local: Option<ConfigFamily>,
    ) -> Result<ConfigInputs> {
        ensure!(cwd.is_absolute(), "captured cwd must be absolute");
        for path in [
            &paths.config_dir,
            &paths.data_dir,
            &paths.state_dir,
            &paths.log_dir,
            &paths.cache_dir,
        ] {
            crate::runtime_paths::validate_absolute(path)?;
        }
        let bterm = self.bterm.capture(&cwd, bterm_local)?;
        let bmux = self.bmux.capture(&cwd, bmux_local)?;
        Ok(ConfigInputs {
            paths,
            options: self,
            cwd,
            bterm,
            bmux,
            environment,
        })
    }
}

impl ConfigInputs {
    /// Re-read the same selected paths, without rediscovering host configuration.
    pub fn reload(&self) -> Result<Self> {
        self.options.clone().capture_selected_with_environment(
            self.paths.clone(),
            self.cwd.clone(),
            self.environment.clone(),
        )
    }

    /// Resolve captured documents using the shared merge engine and an explicit
    /// evaluation context. No ambient environment or working-directory reads.
    pub fn resolve(&self) -> Result<ResolvedConfiguration> {
        let context = bmux_config::ConfigEvaluationContext {
            cwd: Some(self.cwd.clone()),
            environment: self.environment.clone(),
        };
        let mut resolved = bmux_config::resolve_application_configuration_with_context(
            &self.bterm,
            &self.bmux,
            self.options.forced_profile.as_deref(),
            self.options.scope.as_ref(),
            &context,
        )?;
        let native: NativeConfiguration = bmux_toml::from_value(resolved.application.clone())
            .map_err(|_| {
                bmux_error::err!("invalid [bterm] configuration (source values redacted)")
            })?;
        native.typography.validate()?;
        native.zoom.validate()?;
        native.window.validate()?;
        native.cursor.validate()?;
        native.start.validate()?;
        let problems = native.shaders.problems();
        ensure!(problems.is_empty(), "{}", problems.join("; "));
        if let Some(runtime) = &native.attach.runtime {
            crate::runtime_paths::validate_runtime_name(runtime)?;
        }
        crate::window_shortcuts::WindowShortcuts::validate(&native.keyboard)?;
        // Match CLI startup precedence, but use only the captured environment.
        // Pin before snapshotting and hashing so a later ambient SHELL cannot
        // change server behavior while retaining the same managed target ID.
        if resolved
            .bmux
            .general
            .default_shell
            .as_ref()
            .is_none_or(|shell| shell.trim().is_empty())
        {
            let shell = self
                .environment
                .get("SHELL")
                .and_then(|shell| shell.to_str())
                .filter(|shell| !shell.trim().is_empty())
                .unwrap_or(if cfg!(windows) { "cmd.exe" } else { "/bin/sh" });
            resolved.bmux.general.default_shell = Some(shell.to_owned());
        }
        if !native.companion.remote_access {
            disable_remote_access(&mut resolved.bmux);
        }
        // Pin the complete effective BMUX configuration so companion-side legacy
        // primary/state layers cannot reintroduce values omitted from a sparse
        // source document. Composition has already resolved exactly once.
        let bmux_toml = bmux_toml::to_string(&resolved.startup_snapshot()?)
            .context("serialize captured BMUX configuration")?;
        let mut sources = Vec::new();
        for (name, family) in [("bterm", &self.bterm), ("bmux", &self.bmux)] {
            for document in &family.documents {
                sources.push(SourceProvenance {
                    family: name.to_owned(),
                    path: document.source.path.clone(),
                    inline_origin: document.inline_origin.clone(),
                    required: document.source.required,
                    present: document.value.is_some(),
                    sha256: document
                        .value
                        .as_ref()
                        .map(|value| hash(value.to_string().as_bytes())),
                });
            }
        }
        let mut runtime_fingerprint = Sha256::new();
        runtime_fingerprint.update(b"bterm-runtime-configuration-v2\0");
        // Length-delimited components prevent ambiguous concatenations. Native
        // companion policy affects the server; window presentation does not.
        let snapshot_length =
            u64::try_from(bmux_toml.len()).context("captured BMUX configuration is too large")?;
        runtime_fingerprint.update(snapshot_length.to_be_bytes());
        runtime_fingerprint.update(bmux_toml.as_bytes());
        runtime_fingerprint.update(serde_json::to_vec(&native.companion)?);
        let runtime_configuration_id = hex(&runtime_fingerprint.finalize());
        let mut fingerprint = Sha256::new();
        fingerprint.update(b"bterm-configuration-v1\0");
        fingerprint.update(bmux_toml.as_bytes());
        fingerprint.update(serde_json::to_vec(&native)?);
        fingerprint.update(serde_json::to_vec(&sources)?);
        let resolution = serde_json::json!({
            "bterm": resolved.application_family.resolution,
            "bmux": resolved.bmux_family.resolution,
            "origins": resolved.application_family.origins.iter().filter(|(key, _)| key.first().is_some_and(|part| part == "bterm")).map(|(key, path)| {
                serde_json::json!({"family": "bterm", "key": key, "source": path})
            }).collect::<Vec<_>>(),
        });
        Ok(ResolvedConfiguration {
            bmux: resolved.bmux,
            resolution,
            native,
            bmux_toml,
            generation: hex(&fingerprint.finalize()),
            runtime_configuration_id,
            sources,
            inputs: self.clone(),
        })
    }
}

impl ResolvedConfiguration {
    /// Every shader there is for a window on the runtime that keeps its data in `data_dir`.
    /// What is installed there counts from then on, not only what is there now.
    #[must_use]
    pub fn shader_catalog(&self, data_dir: &Path) -> bmux_render_shaders::Catalog {
        let own = self.inputs.shaders_dir();
        let home = switchy_fs::directories::home_dir();
        let mut catalog = bmux_render_shaders::Catalog::new(Some(own), home);
        for root in self.shader_packs() {
            catalog.add_plugins_in(&root);
        }
        catalog.add_installed(
            data_dir.join("installed-plugins"),
            bmux_cli::shader_packs::installed,
        );
        catalog
    }

    /// Where the companion's plugins are, which may ship shaders.
    fn shader_packs(&self) -> Vec<PathBuf> {
        let beside = std::env::current_exe()
            .ok()
            .and_then(|bterm| Some(bterm.parent()?.join("plugins")));
        let companion = self.inputs.paths.managed_roots();
        let companion = companion.ok().map(|roots| roots.data_dir.join("plugins"));
        let named = self.bmux.plugins.search_paths.iter();
        beside
            .into_iter()
            .chain(companion)
            .chain(named.filter(|path| path.is_absolute()).cloned())
            .collect()
    }

    /// Allowlisted effective output. Never serialize BMUX config or raw TOML:
    /// plugin options, commands, arbitrary extensions and tokens may hold secrets.
    pub fn effective_json(&self) -> serde_json::Value {
        serde_json::json!({
            "generation": self.generation,
            "runtime_configuration_id": self.runtime_configuration_id,
            "bterm": self.native,
            "bmux": "[redacted: private configuration]",
            "sources": self.sources,
            "composition": self.resolution,
        })
    }

    pub fn reload(&self) -> Result<Self> {
        self.inputs.reload()?.resolve()
    }
}

/// Turn off remote access's automatic start (`[plugins.settings."bmux.connections".remote]`
/// `auto_start`) in a managed companion's configuration: the host's own server, configured by
/// the same `bmux.toml`, holds its address.
fn disable_remote_access(bmux: &mut BmuxConfig) {
    if let Some(remote) = bmux
        .plugins
        .settings
        .get_mut("bmux.connections")
        .and_then(bmux_toml::Value::as_table_mut)
        .and_then(|settings| settings.get_mut("remote"))
        .and_then(bmux_toml::Value::as_table_mut)
        && remote.contains_key("auto_start")
    {
        remote.insert("auto_start".to_owned(), bmux_toml::Value::Boolean(false));
    }
}

/// What names a configuration source among others: its file, or for settings given as text what
/// gave them. Their path is made up from the directory bterm was started in, which says only
/// where their own relative paths begin.
pub(crate) fn source_name<'a>(path: &'a Path, inline_origin: Option<&'a str>) -> &'a Path {
    inline_origin.map_or(path, Path::new)
}

fn fill_environment_sources(
    paths: &mut SourcePaths,
    prefix: &str,
    env: &BTreeMap<String, OsString>,
) {
    if paths.inline.is_none() {
        paths.inline = env
            .get(&format!("{prefix}_CONFIG_TOML"))
            .map(|value| value.to_string_lossy().into_owned());
    }
    if paths.environment.is_none() {
        paths.environment = env.get(&format!("{prefix}_CONFIG")).map(PathBuf::from);
    }
    if env
        .get(&format!("{prefix}_NO_BASE_CONFIG"))
        .is_some_and(|value| {
            matches!(
                value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    {
        paths.base = None;
    } else if paths.base.is_none() {
        paths.base = env.get(&format!("{prefix}_BASE_CONFIG")).map(PathBuf::from);
    }
}

fn discover_local_sources(
    paths: &mut SourcePaths,
    cwd: &Path,
    filename: &str,
) -> Result<Option<ConfigFamily>> {
    if !paths.local.is_empty() {
        return Ok(None);
    }
    let family = ConfigFamily::capture_ancestors(
        cwd,
        filename,
        paths.primary.as_deref().unwrap_or(Path::new("")),
    )?;
    paths.local = family
        .documents
        .iter()
        .map(|document| document.source.path.clone())
        .collect();
    Ok(Some(family))
}

fn absolute(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn hash(bytes: &[u8]) -> String {
    hex(&switchy_digest::sha256(bytes))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(result, "{byte:02x}").expect("writing into a String cannot fail");
    }
    result
}
