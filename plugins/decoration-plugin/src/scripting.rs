//! Lua scripting backend for the decoration plugin.
//!
//! Users can configure a `script = "decorations/name.lua"` path inside
//! their theme's `[plugins."bmux.decoration"]` section. When one or
//! more of the `scripting-*` cargo features is enabled, the
//! decoration plugin compiles the script via [`mlua`], caches the
//! compiled representation, and invokes a global `decorate(message)`
//! function. Event messages let Lua maintain its own state; render
//! messages ask Lua for per-surface paint commands before publishing
//! the next [`DecorationScene`].
//!
//! ## Backend selection
//!
//! The three `scripting-*` cargo features are mutually exclusive
//! (mlua enforces this at link time): `scripting-luajit` for maximum
//! performance on platforms where LuaJIT vendor-builds cleanly,
//! `scripting-luau` for a pure-Rust-friendlier build on
//! Windows-MSVC and other platforms where LuaJIT misbehaves, and
//! `scripting-lua54` for a middle-ground alternative. Consumers that
//! compile the decoration plugin without any scripting feature
//! receive a no-op backend — loading a script logs a warning and the
//! plugin proceeds with static decorations.
//!
//! ## Sandbox
//!
//! The backend strips `io`, `os`, `package`, `require`, `debug`, and
//! `dofile` from the Lua globals before script load. The only
//! external surface scripts can touch is the host-provided `print`
//! function (routed through the plugin log) plus the `bmux.*` helper
//! table injected at compile time.
//!
//! ## Performance monitoring
//!
//! Each `decorate()` invocation is wrapped with a wall-clock timer.
//! The backend tracks a rolling P95 over the last
//! [`PERF_WINDOW_FRAMES`] frames; when the P95 exceeds the
//! configurable `warn_script_ms` threshold (default
//! [`DEFAULT_WARN_MS`]), a `WARN`-level log is emitted at most once
//! per [`WARN_COOLDOWN`]. No hard budget or forced fallback — this
//! is user-owned performance, not a runtime kill switch.

#![allow(dead_code)] // Public surface is consumed by feature-gated call sites.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::missing_errors_doc,
    clippy::unnecessary_debug_formatting,
    clippy::doc_markdown
)] // Bounded numeric casts + trait-method doc noise are out of scope for this module's style.

use bmux_plugin::AttachInputResult;
use bmux_scene_protocol::scene_animations_v1::PaintPulse;
use bmux_scene_protocol::scene_protocol::PaintCommand;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use switchy_thread::sync::Mutex;
use switchy_time::Instant;

/// Rolling window size for P95 perf sampling.
pub const PERF_WINDOW_FRAMES: usize = 60;

/// Default soft P95 threshold above which the backend logs a warning.
pub const DEFAULT_WARN_MS: f32 = 8.0;

/// Minimum spacing between consecutive perf warnings per script.
pub const WARN_COOLDOWN: Duration = Duration::from_mins(1);

/// Message passed to a script's `decorate(message)` function.
///
/// Event messages update script-owned Lua state, and render messages request
/// paint commands for the current visible panes. This avoids invoking Lua once
/// per pane while keeping render inputs explicit.
#[derive(Debug, Clone)]
pub enum ScriptMessage {
    Event(ScriptEventMessage),
    Input(bmux_plugin::AttachInputEvent),
    Render(ScriptRenderMessage),
}

#[derive(Debug, Clone)]
pub struct ScriptEventMessage {
    pub source: String,
    pub kind: String,
    pub delivery: ScriptEventDelivery,
    pub payload: JsonValue,
    pub snapshot: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptServiceGrant {
    pub capability: String,
    pub kind: String,
    pub interface: String,
    pub operation: String,
}

#[derive(Debug, Clone)]
pub struct ScriptServiceCall {
    pub capability: String,
    pub kind: String,
    pub interface: String,
    pub operation: String,
    pub payload: JsonValue,
}

pub type ScriptServiceCaller =
    Arc<dyn Fn(ScriptServiceCall) -> Result<JsonValue, String> + Send + Sync>;

#[derive(Clone, Default)]
pub struct ScriptHostAccess {
    pub service_grants: Vec<ScriptServiceGrant>,
    pub service_caller: Option<ScriptServiceCaller>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptEventDelivery {
    Broadcast,
    State,
}

#[derive(Debug, Clone)]
pub struct ScriptRenderMessage {
    pub time_ms: u64,
    pub frame: u64,
    pub panes: JsonValue,
    pub visual: JsonValue,
    pub visual_bytes: BTreeMap<String, Arc<[u8]>>,
    pub visual_surface_bytes: BTreeMap<String, BTreeMap<String, Arc<[u8]>>>,
    pub component: Option<ScriptComponentMessage>,
}

#[derive(Debug, Clone)]
pub struct ScriptComponentMessage {
    pub id: String,
    pub entrypoint: Option<String>,
    pub settings: JsonValue,
}

/// Errors produced by script compile / invoke paths.
#[derive(Debug, switchy_error_derive::Error)]
pub enum ScriptError {
    /// Script source failed to compile.
    #[error("failed to compile decoration script {path:?}: {message}")]
    Compile { path: PathBuf, message: String },
    /// Script raised an error during `decorate(message)`.
    #[error("decoration script {path:?} runtime error: {message}")]
    Runtime { path: PathBuf, message: String },
    /// The bundled backend is a no-op stub (no `scripting-*` feature
    /// compiled in).
    #[error(
        "decoration scripting is not compiled into this build; enable one of the scripting-* features"
    )]
    NotAvailable,
    /// Filesystem error reading the script file.
    #[error("failed to read decoration script {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Result of a `decorate(message)` invocation. `surfaces` maps pane ids to the
/// paint commands the script wants applied; `pulses` the colour pulses of
/// some of them (indexes into that pane's commands), which renderers run by
/// themselves (a command's `pulse = { period_ms, min, max, crest }`);
/// `duration` is the wall-clock time the invocation consumed (used for perf
/// tracking).
#[derive(Debug)]
pub struct DecorateOutcome {
    pub surfaces: BTreeMap<String, Vec<PaintCommand>>,
    pub pulses: BTreeMap<String, Vec<PaintPulse>>,
    pub input_result: Option<AttachInputResult>,
    pub duration: Duration,
}

/// Interface a scripting backend exposes to the decoration plugin.
///
/// Backends hold a compiled Lua state internally and re-invoke it
/// per tick. The trait is intentionally minimal so alternative
/// backends (a pure-Rust expression language, a WASM runtime) can
/// be dropped in without churn.
pub trait ScriptBackend: Send + Sync {
    /// Load + compile `source` (tagged with `path` for error
    /// reporting). On success the backend stores the compiled
    /// script; subsequent [`Self::invoke`] calls run it.
    fn compile(&self, path: &Path, source: &str) -> Result<(), ScriptError>;
    /// Invoke the last-compiled script's global `decorate(message)`.
    fn invoke(&self, message: &ScriptMessage) -> Result<DecorateOutcome, ScriptError>;
    /// Short backend name ("luajit", "luau", "lua54", "stub").
    fn name(&self) -> &'static str;
    /// Whether this backend is a functional Lua runtime (as opposed
    /// to the stub emitted when no scripting feature is compiled in).
    fn is_functional(&self) -> bool;
}

/// Rolling perf sampler for [`ScriptBackend::invoke`] durations.
///
/// Tracks the last [`PERF_WINDOW_FRAMES`] durations and emits a
/// `WARN` log when the P95 exceeds `warn_ms` — at most once every
/// [`WARN_COOLDOWN`]. No hard budget; users who care about speed
/// act on the warning.
#[derive(Debug)]
pub struct PerfTracker {
    samples: Mutex<PerfInner>,
    warn_ms: f32,
    script_path: PathBuf,
}

#[derive(Debug)]
struct PerfInner {
    durations_micros: Vec<u32>,
    cursor: usize,
    last_warn_at: Option<Instant>,
}

impl PerfTracker {
    #[must_use]
    pub fn new(script_path: impl Into<PathBuf>, warn_ms: f32) -> Self {
        Self {
            samples: Mutex::new(PerfInner {
                durations_micros: Vec::with_capacity(PERF_WINDOW_FRAMES),
                cursor: 0,
                last_warn_at: None,
            }),
            warn_ms,
            script_path: script_path.into(),
        }
    }

    /// Record a `decorate()` invocation's duration. Returns the
    /// warning text when a perf threshold was crossed this sample
    /// (caller logs via `switchy_log::warn!`), or `None` otherwise.
    pub fn record(&self, duration: Duration) -> Option<String> {
        let Ok(mut inner) = self.samples.lock() else {
            return None;
        };
        let micros = u32::try_from(duration.as_micros()).unwrap_or(u32::MAX);
        if inner.durations_micros.len() < PERF_WINDOW_FRAMES {
            inner.durations_micros.push(micros);
        } else {
            let i = inner.cursor;
            inner.durations_micros[i] = micros;
            inner.cursor = (i + 1) % PERF_WINDOW_FRAMES;
        }
        // Need a full window before emitting any warning; saves us
        // from false positives during warmup.
        if inner.durations_micros.len() < PERF_WINDOW_FRAMES {
            return None;
        }
        let p95_micros = p95_of(&inner.durations_micros);
        let p95_ms = p95_micros as f32 / 1000.0;
        if p95_ms < self.warn_ms {
            return None;
        }
        if let Some(last) = inner.last_warn_at
            && last.elapsed() < WARN_COOLDOWN
        {
            return None;
        }
        inner.last_warn_at = Some(Instant::now());
        Some(format!(
            "decoration script {:?} P95={p95_ms:.2}ms exceeds warn threshold {:.2}ms — consider optimizing",
            self.script_path, self.warn_ms,
        ))
    }
}

/// Compute the 95th percentile of a sample slice. Copies into a
/// scratch buffer because the slice is expected to be a fixed-size
/// rolling window.
fn p95_of(samples: &[u32]) -> u32 {
    if samples.is_empty() {
        return 0;
    }
    let mut scratch = samples.to_vec();
    scratch.sort_unstable();
    let idx = ((scratch.len() as f32) * 0.95).floor() as usize;
    let idx = idx.min(scratch.len() - 1);
    scratch[idx]
}

/// Construct the active backend for this build. When exactly one
/// scripting feature is enabled this returns the corresponding real
/// backend; otherwise it returns a stub whose `invoke` / `compile`
/// both surface [`ScriptError::NotAvailable`].
#[must_use]
pub fn make_backend(access: ScriptHostAccess) -> Box<dyn ScriptBackend> {
    #[cfg(any(
        feature = "scripting-luajit",
        feature = "scripting-luau",
        feature = "scripting-lua54"
    ))]
    {
        Box::new(lua_backend::LuaScriptBackend::new(access))
    }
    #[cfg(not(any(
        feature = "scripting-luajit",
        feature = "scripting-luau",
        feature = "scripting-lua54"
    )))]
    {
        // No backend to hand the host access to: release it here.
        drop(access);
        Box::new(StubBackend)
    }
}

/// No-op backend used when no `scripting-*` feature is compiled in.
pub struct StubBackend;

impl ScriptBackend for StubBackend {
    fn compile(&self, _path: &Path, _source: &str) -> Result<(), ScriptError> {
        Err(ScriptError::NotAvailable)
    }

    fn invoke(&self, _message: &ScriptMessage) -> Result<DecorateOutcome, ScriptError> {
        Err(ScriptError::NotAvailable)
    }

    fn name(&self) -> &'static str {
        "stub"
    }

    fn is_functional(&self) -> bool {
        false
    }
}

#[cfg(any(
    feature = "scripting-luajit",
    feature = "scripting-luau",
    feature = "scripting-lua54"
))]
mod lua_backend {
    //! Concrete `mlua`-backed implementation shared by all three
    //! scripting features. The backend holds a single Lua state
    //! across the life of the plugin; scripts are re-compiled on
    //! theme / script file changes.

    use super::{
        AttachInputResult, DecorateOutcome, PaintPulse, ScriptBackend, ScriptError,
        ScriptEventDelivery, ScriptHostAccess, ScriptMessage, ScriptServiceCall,
        ScriptServiceGrant,
    };
    use bmux_scene_protocol::scene_animations_v1::ColorPulse;
    use bmux_scene_protocol::scene_protocol::{
        Color, GradientAxis, NamedColor, PaintCommand, Rect, Style, TerminalCapability,
        TerminalCapabilityQuery,
    };
    use mlua::{Function, Lua, LuaOptions, StdLib, Table, Value};
    use serde_json::Value as JsonValue;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;
    use switchy_thread::sync::Mutex;
    use switchy_thread::sync::atomic::{AtomicU64, Ordering};
    use switchy_time::Instant;

    /// Wall-clock budget for one `decorate` call, including any host service
    /// calls the script makes. Generous: a frame normally takes microseconds;
    /// this only stops a script that never returns.
    const INVOKE_BUDGET: Duration = if cfg!(test) {
        Duration::from_millis(300)
    } else {
        Duration::from_secs(5)
    };
    /// Budget for running a script's top level when it is compiled.
    const COMPILE_BUDGET: Duration = if cfg!(test) {
        Duration::from_millis(300)
    } else {
        Duration::from_secs(10)
    };
    /// Heap ceiling for one Lua state. The bundled scripts use well under 1 MiB.
    const MEMORY_LIMIT_BYTES: usize = 256 * 1024 * 1024;

    /// The deadline of the Lua call in progress, as nanoseconds after
    /// `epoch` (zero: none). The VM polls it, so a script cannot loop forever.
    struct Budget {
        epoch: Instant,
        deadline: AtomicU64,
    }

    impl Budget {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                epoch: Instant::now(),
                deadline: AtomicU64::new(0),
            })
        }

        fn start(&self, budget: Duration) -> BudgetGuard<'_> {
            let deadline = self.epoch.elapsed().saturating_add(budget);
            let nanos = u64::try_from(deadline.as_nanos())
                .unwrap_or(u64::MAX)
                .max(1);
            self.deadline.store(nanos, Ordering::Release);
            BudgetGuard(self)
        }

        fn exceeded(&self) -> bool {
            let deadline = self.deadline.load(Ordering::Acquire);
            deadline != 0
                && u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX) > deadline
        }

        fn install(self: &Arc<Self>, lua: &Lua) {
            let budget = Arc::clone(self);
            let check = move || {
                if budget.exceeded() {
                    Err(mlua::Error::runtime(
                        "decoration script exceeded its time budget",
                    ))
                } else {
                    Ok(mlua::VmState::Continue)
                }
            };
            #[cfg(feature = "scripting-luau")]
            lua.set_interrupt(move |_| check());
            #[cfg(not(feature = "scripting-luau"))]
            if let Err(error) = lua.set_hook(
                mlua::HookTriggers::new().every_nth_instruction(10_000),
                move |_, _| check(),
            ) {
                switchy_log::warn!(target: "decoration.script", %error, "decoration script time budget unavailable");
            }
            // LuaJIT manages its own heap; there the limit is unavailable.
            if let Err(error) = lua.set_memory_limit(MEMORY_LIMIT_BYTES) {
                switchy_log::debug!(target: "decoration.script", %error, "decoration script memory limit unavailable");
            }
        }
    }

    /// Clears the deadline when the call ends, however it ends.
    struct BudgetGuard<'a>(&'a Budget);

    impl Drop for BudgetGuard<'_> {
        fn drop(&mut self) {
            self.0.deadline.store(0, Ordering::Release);
        }
    }

    const BACKEND_NAME: &str = {
        #[cfg(feature = "scripting-luajit")]
        {
            "luajit"
        }
        #[cfg(all(feature = "scripting-luau", not(feature = "scripting-luajit")))]
        {
            "luau"
        }
        #[cfg(all(
            feature = "scripting-lua54",
            not(feature = "scripting-luajit"),
            not(feature = "scripting-luau")
        ))]
        {
            "lua54"
        }
    };

    /// Thread-safe mlua-backed backend.
    pub struct LuaScriptBackend {
        inner: Mutex<LuaInner>,
    }

    struct LuaInner {
        lua: Lua,
        budget: Arc<Budget>,
        current_path: Option<PathBuf>,
        /// Compiled `decorate` function; refreshed on every
        /// `compile()` call. Kept as a registry key so the Lua state
        /// owns the actual function value.
        registry_key: Option<mlua::RegistryKey>,
    }

    impl LuaScriptBackend {
        #[must_use]
        pub fn new(access: ScriptHostAccess) -> Self {
            // Build the sandboxed standard library: disable `io`,
            // `os`, `package`, `debug`, `ffi`. Keep `string`,
            // `math`, `table`, and the backend's supported Unicode/coroutine
            // libraries. LuaJIT provides coroutine support in its base library
            // and has no standard utf8 library.
            let std_libs = StdLib::STRING | StdLib::MATH | StdLib::TABLE;
            #[cfg(not(feature = "scripting-luajit"))]
            let std_libs = std_libs | StdLib::UTF8 | StdLib::COROUTINE;
            let lua = Lua::new_with(std_libs, LuaOptions::new())
                .expect("constructing sandboxed mlua Lua state must succeed");
            // Remove the standard `print` function; scripts can log
            // via `bmux.log(...)` below. `dofile` / `loadfile` /
            // `loadstring` aren't exposed by the chosen StdLib set.
            let _ = lua.globals().set("print", Value::Nil);
            // Lua seeds its random numbers from the clock and an address: in a simulated run no
            // script may use them unnoticed.
            #[cfg(feature = "simulator")]
            for random in ["random", "randomseed"] {
                let _ = lua
                    .globals()
                    .get::<Table>("math")
                    .and_then(|math| math.set(random, Value::Nil));
            }
            // Install the `bmux.*` helper table scripts use to
            // construct paint commands.
            install_bmux_helpers(&lua, access).expect("installing bmux helpers");
            let budget = Budget::new();
            budget.install(&lua);
            Self {
                inner: Mutex::new(LuaInner {
                    lua,
                    budget,
                    current_path: None,
                    registry_key: None,
                }),
            }
        }
    }

    impl ScriptBackend for LuaScriptBackend {
        fn compile(&self, path: &Path, source: &str) -> Result<(), ScriptError> {
            let mut inner = self.inner.lock().map_err(|_| ScriptError::Runtime {
                path: path.to_path_buf(),
                message: "script state mutex poisoned".into(),
            })?;
            // Evaluate the chunk — running the top-level source
            // registers the `decorate` function as a global.
            let chunk = inner.lua.load(source).set_name(
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("decoration"),
            );
            // Held to the end: reading `decorate` back may run metamethods.
            let budget = Arc::clone(&inner.budget);
            let _running = budget.start(COMPILE_BUDGET);
            chunk.exec().map_err(|e| ScriptError::Compile {
                path: path.to_path_buf(),
                message: e.to_string(),
            })?;
            let decorate: Function =
                inner
                    .lua
                    .globals()
                    .get("decorate")
                    .map_err(|e| ScriptError::Compile {
                        path: path.to_path_buf(),
                        message: format!("script did not define global `decorate` function: {e}"),
                    })?;
            let key =
                inner
                    .lua
                    .create_registry_value(decorate)
                    .map_err(|e| ScriptError::Compile {
                        path: path.to_path_buf(),
                        message: format!("registry write failed: {e}"),
                    })?;
            // Drop the previous registry key first.
            if let Some(prev) = inner.registry_key.take() {
                let _ = inner.lua.remove_registry_value(prev);
            }
            inner.registry_key = Some(key);
            inner.current_path = Some(path.to_path_buf());
            Ok(())
        }

        fn invoke(&self, message: &ScriptMessage) -> Result<DecorateOutcome, ScriptError> {
            let inner = self.inner.lock().map_err(|_| ScriptError::Runtime {
                path: PathBuf::new(),
                message: "script state mutex poisoned".into(),
            })?;
            let path = inner
                .current_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("<no script>"));
            let Some(key) = inner.registry_key.as_ref() else {
                return Err(ScriptError::Runtime {
                    path,
                    message: "no script compiled".into(),
                });
            };
            let decorate: Function =
                inner
                    .lua
                    .registry_value(key)
                    .map_err(|e| ScriptError::Runtime {
                        path: path.clone(),
                        message: format!("registry read failed: {e}"),
                    })?;
            let message_table =
                message_to_lua_table(&inner.lua, message).map_err(|e| ScriptError::Runtime {
                    path: path.clone(),
                    message: format!("building script message table: {e}"),
                })?;
            let started_at = Instant::now();
            // Held through result conversion, which may run metamethods.
            let _running = inner.budget.start(INVOKE_BUDGET);
            let result: Value = decorate
                .call(message_table)
                .map_err(|e| ScriptError::Runtime {
                    path: path.clone(),
                    message: e.to_string(),
                })?;
            let duration = started_at.elapsed();
            let (surfaces, pulses, input_result) = match result {
                Value::Nil => (BTreeMap::new(), BTreeMap::new(), None),
                Value::Table(t) => {
                    let (surfaces, pulses) =
                        result_table_to_surfaces(&t).map_err(|e| ScriptError::Runtime {
                            path: path.clone(),
                            message: format!("converting result: {e}"),
                        })?;
                    let input_result =
                        result_table_to_input_result(&t).map_err(|e| ScriptError::Runtime {
                            path: path.clone(),
                            message: format!("converting input result: {e}"),
                        })?;
                    (surfaces, pulses, input_result)
                }
                other => {
                    return Err(ScriptError::Runtime {
                        path,
                        message: format!("expected script result table, got {other:?}"),
                    });
                }
            };
            Ok(DecorateOutcome {
                surfaces,
                pulses,
                input_result,
                duration,
            })
        }

        fn name(&self) -> &'static str {
            BACKEND_NAME
        }

        fn is_functional(&self) -> bool {
            true
        }
    }

    fn message_to_lua_table(lua: &Lua, message: &ScriptMessage) -> mlua::Result<Table> {
        let t = lua.create_table()?;
        t.set("api_version", 1_u16)?;
        match message {
            ScriptMessage::Event(event) => {
                t.set("kind", "event")?;
                let event_table = lua.create_table()?;
                event_table.set("kind", event.kind.as_str())?;
                event_table.set("source", event.source.as_str())?;
                event_table.set(
                    "delivery",
                    match event.delivery {
                        ScriptEventDelivery::Broadcast => "broadcast",
                        ScriptEventDelivery::State => "state",
                    },
                )?;
                event_table.set("snapshot", event.snapshot)?;
                event_table.set("payload", json_to_lua(lua, &event.payload)?)?;
                t.set("event", event_table)?;
            }
            ScriptMessage::Input(input) => {
                t.set("kind", "input")?;
                let value = serde_json::to_value(input).map_err(mlua::Error::external)?;
                t.set("input", json_to_lua(lua, &value)?)?;
            }
            ScriptMessage::Render(render) => {
                t.set("kind", "render")?;
                t.set("time_ms", render.time_ms)?;
                t.set("frame", render.frame)?;
                t.set("panes", json_to_lua(lua, &render.panes)?)?;
                t.set("visual", json_to_lua(lua, &render.visual)?)?;
                t.set(
                    "visual_bytes",
                    visual_bytes_to_lua(lua, &render.visual_bytes)?,
                )?;
                t.set(
                    "visual_surface_bytes",
                    visual_surface_bytes_to_lua(lua, &render.visual_surface_bytes)?,
                )?;
                if let Some(component) = &render.component {
                    let component_table = lua.create_table()?;
                    component_table.set("id", component.id.as_str())?;
                    if let Some(entrypoint) = component.entrypoint.as_deref() {
                        component_table.set("entrypoint", entrypoint)?;
                    }
                    component_table.set("settings", json_to_lua(lua, &component.settings)?)?;
                    t.set("component", component_table)?;
                }
            }
        }
        Ok(t)
    }

    fn visual_bytes_to_lua(lua: &Lua, values: &BTreeMap<String, Arc<[u8]>>) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        for (key, bytes) in values {
            table.set(key.as_str(), lua.create_string(bytes.as_ref())?)?;
        }
        Ok(Value::Table(table))
    }

    fn visual_surface_bytes_to_lua(
        lua: &Lua,
        values: &BTreeMap<String, BTreeMap<String, Arc<[u8]>>>,
    ) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        for (request_id, surfaces) in values {
            let surface_table = lua.create_table()?;
            for (surface_id, bytes) in surfaces {
                surface_table.set(surface_id.as_str(), lua.create_string(bytes.as_ref())?)?;
            }
            table.set(request_id.as_str(), surface_table)?;
        }
        Ok(Value::Table(table))
    }

    fn json_to_lua(lua: &Lua, value: &JsonValue) -> mlua::Result<Value> {
        match value {
            JsonValue::Null => Ok(Value::Nil),
            JsonValue::Bool(value) => Ok(Value::Boolean(*value)),
            JsonValue::Number(number) => Ok(Value::Number(number.as_f64().unwrap_or_default())),
            JsonValue::String(value) => Ok(Value::String(lua.create_string(value)?)),
            JsonValue::Array(values) => {
                let table = lua.create_table()?;
                for (index, item) in values.iter().enumerate() {
                    table.set(index + 1, json_to_lua(lua, item)?)?;
                }
                Ok(Value::Table(table))
            }
            JsonValue::Object(values) => {
                let table = lua.create_table()?;
                for (key, item) in values {
                    table.set(key.as_str(), json_to_lua(lua, item)?)?;
                }
                Ok(Value::Table(table))
            }
        }
    }

    fn rect_tuple_to_table(lua: &Lua, rect: (u16, u16, u16, u16)) -> mlua::Result<Table> {
        let t = lua.create_table()?;
        t.set("x", rect.0)?;
        t.set("y", rect.1)?;
        t.set("w", rect.2)?;
        t.set("h", rect.3)?;
        Ok(t)
    }

    /// Install the `bmux` helper table into Lua globals. This is the
    /// only scripting surface the sandbox exposes beyond the reduced
    /// stdlib.
    fn install_bmux_helpers(lua: &Lua, access: ScriptHostAccess) -> mlua::Result<()> {
        let bmux = lua.create_table()?;
        // `bmux.log(level, msg)` — routes into tracing via the host
        // plugin log. Level is one of "info"/"warn"/"error"; anything
        // else defaults to "info".
        let log_fn = lua.create_function(|_, (level, message): (String, String)| {
            match level.as_str() {
                "warn" => switchy_log::warn!(target: "decoration.script", "{message}"),
                "error" => switchy_log::error!(target: "decoration.script", "{message}"),
                _ => switchy_log::info!(target: "decoration.script", "{message}"),
            }
            Ok(())
        })?;
        bmux.set("log", log_fn)?;
        // `bmux.rgb(r, g, b) -> table` — returns a table shaped like
        // our Rust `Color::Rgb` variant. Scripts never interact with
        // the raw serde layout; they use these helpers.
        let rgb_fn = lua.create_function(|lua, (r, g, b): (u8, u8, u8)| {
            let t = lua.create_table()?;
            t.set("kind", "rgb")?;
            t.set("r", r)?;
            t.set("g", g)?;
            t.set("b", b)?;
            Ok(t)
        })?;
        bmux.set("rgb", rgb_fn)?;
        // Only compiled-in, versioned modules are loadable; no filesystem or
        // package search path is exposed. A fresh module has caller-local state.
        let module_fn = lua.create_function(|lua, name: String| {
            let source = super::bundled_decoration_modules()
                .iter()
                .find_map(|(id, source)| (*id == name).then_some(*source))
                .ok_or_else(|| mlua::Error::external("unknown bundled decoration module"))?;
            lua.load(source).set_name(&name).eval::<Table>()
        })?;
        bmux.set("module", module_fn)?;
        // `bmux.named(name) -> table` — named-color helper.
        let named_fn = lua.create_function(|lua, name: String| {
            let t = lua.create_table()?;
            t.set("kind", "named")?;
            t.set("name", name)?;
            Ok(t)
        })?;
        bmux.set("named", named_fn)?;
        // `bmux.hsl_to_rgb(h, s, l) -> (r, g, b)` — scripts pass the
        // returned triple to `bmux.rgb()` if they want to construct a
        // truecolor directly.
        let hsl_fn = lua.create_function(|_, (h, s, l): (f32, f32, f32)| {
            let (r, g, b) = hsl_to_rgb(h, s, l);
            Ok((r, g, b))
        })?;
        bmux.set("hsl_to_rgb", hsl_fn)?;
        let service_grants = access.service_grants;
        let service_caller = access.service_caller;
        let call_service_fn = lua.create_function(move |lua, request: Table| {
            let call = ScriptServiceCall {
                capability: request.get("capability")?,
                kind: request.get("kind")?,
                interface: request.get("interface")?,
                operation: request.get("operation")?,
                payload: table_field_to_json(&request, "payload")?,
            };
            if !service_call_is_granted(&service_grants, &call) {
                return lua_error_table(
                    lua,
                    "denied",
                    "service call was not declared in script_access.services",
                );
            }
            let Some(caller) = service_caller.as_ref() else {
                return lua_error_table(lua, "unavailable", "host service caller is unavailable");
            };
            match caller(call) {
                Ok(value) => {
                    let out = lua.create_table()?;
                    out.set("ok", true)?;
                    out.set("value", json_to_lua(lua, &value)?)?;
                    Ok(out)
                }
                Err(message) => lua_error_table(lua, "failed", &message),
            }
        })?;
        bmux.set("call_service", call_service_fn)?;
        lua.globals().set("bmux", bmux)?;
        Ok(())
    }

    fn service_call_is_granted(grants: &[ScriptServiceGrant], call: &ScriptServiceCall) -> bool {
        grants.iter().any(|grant| {
            grant.capability == call.capability
                && grant.kind == call.kind
                && grant.interface == call.interface
                && grant.operation == call.operation
        })
    }

    fn lua_error_table(lua: &Lua, code: &str, message: &str) -> mlua::Result<Table> {
        let out = lua.create_table()?;
        out.set("ok", false)?;
        out.set("code", code)?;
        out.set("message", message)?;
        Ok(out)
    }

    fn table_field_to_json(table: &Table, field: &str) -> mlua::Result<JsonValue> {
        match table.get::<Value>(field) {
            Ok(value) => lua_value_to_json(value),
            Err(_) => Ok(JsonValue::Null),
        }
    }

    fn lua_value_to_json(value: Value) -> mlua::Result<JsonValue> {
        match value {
            Value::Boolean(value) => Ok(JsonValue::Bool(value)),
            Value::Integer(value) => Ok(JsonValue::from(value)),
            Value::Number(value) => Ok(JsonValue::from(value)),
            Value::String(value) => Ok(JsonValue::String(value.to_str()?.to_string())),
            Value::Table(table) => lua_table_to_json(&table),
            _ => Ok(JsonValue::Null),
        }
    }

    fn lua_table_to_json(table: &Table) -> mlua::Result<JsonValue> {
        let mut array = Vec::new();
        let mut object = serde_json::Map::new();
        let mut is_array = true;
        let mut expected_index = 1_i64;
        for pair in table.clone().pairs::<Value, Value>() {
            let (key, value) = pair?;
            match key {
                Value::Integer(index) if is_array && index == expected_index => {
                    array.push(lua_value_to_json(value)?);
                    expected_index += 1;
                }
                Value::String(key) => {
                    is_array = false;
                    object.insert(key.to_str()?.to_string(), lua_value_to_json(value)?);
                }
                Value::Integer(index) => {
                    is_array = false;
                    object.insert(index.to_string(), lua_value_to_json(value)?);
                }
                _ => {}
            }
        }
        if is_array {
            Ok(JsonValue::Array(array))
        } else {
            Ok(JsonValue::Object(object))
        }
    }

    /// HSL → RGB. `h` in [0,360), `s`/`l` in [0,1].
    // The single-letter names mirror the canonical HSL→RGB formula
    // (hue/saturation/lightness plus the derived chroma `c`, intermediate
    // `x`, and match lightness `m`); renaming them hurts readability vs.
    // the standard pseudocode.
    #[allow(clippy::many_single_char_names)]
    fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
        let h = (h.rem_euclid(360.0)) / 60.0;
        let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
        let x = c * (1.0 - (h.rem_euclid(2.0) - 1.0).abs());
        let (r1, g1, b1) = match h as u32 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let m = l - c / 2.0;
        let clamp = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
        (clamp(r1), clamp(g1), clamp(b1))
    }

    /// Convert a Lua-side table of paint-command descriptors into our
    /// typed `PaintCommand` enum. Scripts construct entries as plain
    /// tables with a `kind` string field plus the variant fields;
    /// unknown kinds are skipped with a warning log.
    type ScriptSurfaces = (
        BTreeMap<String, Vec<PaintCommand>>,
        BTreeMap<String, Vec<PaintPulse>>,
    );

    fn result_table_to_surfaces(t: &Table) -> mlua::Result<ScriptSurfaces> {
        let mut out = BTreeMap::new();
        let mut pulses = BTreeMap::new();
        let Some(surfaces): Option<Table> = t.get("surfaces")? else {
            return Ok((out, pulses));
        };
        for pair in surfaces.pairs::<String, Table>() {
            let (pane_id, commands) = pair?;
            let (commands, pane_pulses) = table_to_paint_commands(&commands)?;
            if !pane_pulses.is_empty() {
                pulses.insert(pane_id.clone(), pane_pulses);
            }
            out.insert(pane_id, commands);
        }
        Ok((out, pulses))
    }

    /// A paint command's `pulse = { period_ms, min, max, crest }`: brightness
    /// fractions at the trough and the crest (0..=1), and the foreground at
    /// the crest.
    fn pulse_from_table(t: &Table) -> Option<ColorPulse> {
        let period_ms: f64 = t.get("period_ms").ok()?;
        let min: f64 = t.get::<Option<f64>>("min").ok().flatten().unwrap_or(1.0);
        let max: f64 = t.get::<Option<f64>>("max").ok().flatten().unwrap_or(1.0);
        if !(period_ms.is_finite() && period_ms >= 1.0 && min.is_finite() && max.is_finite()) {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped first.
        let permille = |fraction: f64| (fraction.clamp(0.0, 1.0) * 1000.0).round() as u16;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped first.
        let period_ms = period_ms.min(f64::from(u32::MAX)) as u32;
        Some(ColorPulse {
            period_ms,
            min_permille: permille(min),
            max_permille: permille(max),
            crest: t
                .get::<Option<Table>>("crest")
                .ok()
                .flatten()
                .and_then(|crest| color_from_table(&crest)),
        })
    }

    fn result_table_to_input_result(t: &Table) -> mlua::Result<Option<AttachInputResult>> {
        let consumed = t.get::<Option<bool>>("consumed")?.unwrap_or(false);
        let capture_pointer = t.get::<Option<bool>>("capture_pointer")?.unwrap_or(false);
        let release_capture = t.get::<Option<bool>>("release_capture")?.unwrap_or(false);
        let dirty = t.get::<Option<bool>>("dirty")?.unwrap_or(consumed);
        let capture_keyboard = if let Some(keys) = t.get::<Option<Table>>("capture_keyboard")? {
            keys.sequence_values::<String>()
                .collect::<mlua::Result<Vec<_>>>()?
        } else if t.get::<Option<bool>>("capture_keyboard")?.unwrap_or(false) {
            vec!["up".to_string(), "down".to_string(), "esc".to_string()]
        } else {
            Vec::new()
        };
        if !consumed
            && !capture_pointer
            && !release_capture
            && !dirty
            && capture_keyboard.is_empty()
        {
            return Ok(None);
        }
        Ok(Some(AttachInputResult {
            preserve_focus: false,
            consumed,
            capture_pointer,
            capture_keyboard,
            release_capture,
            preserve_capture_across_revisions: false,
            dirty,
            status_message: None,
            service_invocation: None,
        }))
    }

    fn table_to_paint_commands(t: &Table) -> mlua::Result<(Vec<PaintCommand>, Vec<PaintPulse>)> {
        let mut out = Vec::new();
        let mut pulses = Vec::new();
        for pair in t.sequence_values::<Table>() {
            let entry = pair?;
            let before = out.len();
            let kind: String = entry.get("kind").unwrap_or_default();
            let z: i16 = entry.get("z").unwrap_or(0);
            match kind.as_str() {
                "text" => {
                    let col: u16 = entry.get("col")?;
                    let row: u16 = entry.get("row")?;
                    let text: String = entry.get("text")?;
                    let style = style_from_table(entry.get("style").ok());
                    out.push(PaintCommand::Text {
                        col,
                        row,
                        z,
                        text,
                        style,
                    });
                }
                "filled_rect" => {
                    let rect_tbl: Table = entry.get("rect")?;
                    let rect = rect_from_table(&rect_tbl)?;
                    let glyph: String = entry.get("glyph")?;
                    let style = style_from_table(entry.get("style").ok());
                    out.push(PaintCommand::FilledRect {
                        rect,
                        z,
                        glyph,
                        style,
                    });
                }
                "gradient_run" => {
                    let col: u16 = entry.get("col")?;
                    let row: u16 = entry.get("row")?;
                    let text: String = entry.get("text")?;
                    let from_style = style_from_table(entry.get("from_style").ok());
                    let to_style = style_from_table(entry.get("to_style").ok());
                    let axis_str: String = entry
                        .get("axis")
                        .unwrap_or_else(|_| "horizontal".to_string());
                    let axis = if axis_str == "vertical" {
                        GradientAxis::Vertical
                    } else {
                        GradientAxis::Horizontal
                    };
                    out.push(PaintCommand::GradientRun {
                        col,
                        row,
                        z,
                        text,
                        axis,
                        from_style,
                        to_style,
                    });
                }
                "box_border" => {
                    let rect_tbl: Table = entry.get("rect")?;
                    let rect = rect_from_table(&rect_tbl)?;
                    let glyphs_name: String = entry
                        .get("glyphs")
                        .unwrap_or_else(|_| "single_line".to_string());
                    let glyphs = crate::glyphs::parse_border_glyphs(&glyphs_name);
                    let style = style_from_table(entry.get("style").ok());
                    out.push(PaintCommand::BoxBorder {
                        rect,
                        z,
                        glyphs,
                        style,
                    });
                }
                "semantic_border" => out.push(semantic_border_from_table(&entry, z)?),
                other => {
                    switchy_log::warn!(
                        target: "decoration.script",
                        "unknown paint-command kind {other:?}; skipping",
                    );
                }
            }
            if out.len() > before
                && let Some(pulse) = entry
                    .get::<Option<Table>>("pulse")
                    .ok()
                    .flatten()
                    .and_then(|pulse| pulse_from_table(&pulse))
            {
                pulses.push(PaintPulse {
                    before_content: false,
                    index: u32::try_from(before).unwrap_or(u32::MAX),
                    pulse,
                });
            }
        }
        Ok((out, pulses))
    }

    fn semantic_border_from_table(entry: &Table, z: i16) -> mlua::Result<PaintCommand> {
        let rect_tbl: Table = entry.get("rect")?;
        let rect = rect_from_table(&rect_tbl)?;
        let glyphs_name: String = entry
            .get("fallback_glyphs")
            .or_else(|_| entry.get("glyphs"))
            .unwrap_or_else(|_| "single_line".to_string());
        let fallback_glyphs = crate::glyphs::parse_border_glyphs(&glyphs_name);
        let style = style_from_table(entry.get("style").ok());
        let thickness_px = entry.get("thickness_px").unwrap_or(1);
        let radius_px = entry.get("radius_px").unwrap_or(0);
        let when = if let Some(when_tbl) = entry.get::<Option<Table>>("when")? {
            Some(capability_query_from_table(&when_tbl)?)
        } else {
            None
        };
        Ok(PaintCommand::SemanticBorder {
            rect,
            z,
            style,
            fallback_glyphs,
            thickness_px,
            radius_px,
            when,
        })
    }

    fn rect_from_table(t: &Table) -> mlua::Result<Rect> {
        Ok(Rect {
            x: t.get("x")?,
            y: t.get("y")?,
            w: t.get("w")?,
            h: t.get("h")?,
        })
    }

    fn capability_query_from_table(t: &Table) -> mlua::Result<TerminalCapabilityQuery> {
        Ok(TerminalCapabilityQuery {
            all: capability_list_from_table(t.get::<Option<Table>>("all")?)?,
            any: capability_list_from_table(t.get::<Option<Table>>("any")?)?,
            none: capability_list_from_table(t.get::<Option<Table>>("none")?)?,
        })
    }

    fn capability_list_from_table(t: Option<Table>) -> mlua::Result<Vec<TerminalCapability>> {
        let Some(t) = t else {
            return Ok(Vec::new());
        };
        t.sequence_values::<String>()
            .map(|value| value.map(|value| parse_terminal_capability(&value)))
            .collect()
    }

    fn parse_terminal_capability(value: &str) -> TerminalCapability {
        match value {
            "unicode_box_drawing" | "unicode-box-drawing" => TerminalCapability::UnicodeBoxDrawing,
            "unicode_block_elements" | "unicode-block-elements" => {
                TerminalCapability::UnicodeBlockElements
            }
            "graphics_kitty" | "graphics-kitty" | "kitty" => TerminalCapability::GraphicsKitty,
            "graphics_sixel" | "graphics-sixel" | "sixel" => TerminalCapability::GraphicsSixel,
            "graphics_iterm2" | "graphics-iterm2" | "iterm2" => TerminalCapability::GraphicsIterm2,
            "graphics_alpha" | "graphics-alpha" | "alpha" => TerminalCapability::GraphicsAlpha,
            "cell_pixels" | "cell-pixels" => TerminalCapability::CellPixels,
            _ => TerminalCapability::Truecolor,
        }
    }

    fn style_from_table(t: Option<Table>) -> Style {
        let mut style = Style {
            fg: None,
            bg: None,
            bold: false,
            underline: false,
            italic: false,
            reverse: false,
            dim: false,
            blink: false,
            strikethrough: false,
        };
        let Some(t) = t else {
            return style;
        };
        if let Ok(fg) = t.get::<Option<Table>>("fg") {
            style.fg = fg.and_then(|tbl| color_from_table(&tbl));
        }
        if let Ok(bg) = t.get::<Option<Table>>("bg") {
            style.bg = bg.and_then(|tbl| color_from_table(&tbl));
        }
        style.bold = t.get("bold").unwrap_or(false);
        style.underline = t.get("underline").unwrap_or(false);
        style.italic = t.get("italic").unwrap_or(false);
        style.reverse = t.get("reverse").unwrap_or(false);
        style.dim = t.get("dim").unwrap_or(false);
        style.blink = t.get("blink").unwrap_or(false);
        style.strikethrough = t.get("strikethrough").unwrap_or(false);
        style
    }

    fn color_from_table(t: &Table) -> Option<Color> {
        let kind: String = t.get("kind").ok()?;
        match kind.as_str() {
            "rgb" => {
                let r: u8 = t.get("r").ok()?;
                let g: u8 = t.get("g").ok()?;
                let b: u8 = t.get("b").ok()?;
                Some(Color::Rgb { r, g, b })
            }
            "named" => {
                let name: String = t.get("name").ok()?;
                Some(Color::Named {
                    name: parse_named_color(&name),
                })
            }
            "indexed" => {
                let index: u8 = t.get("index").ok()?;
                Some(Color::Indexed { index })
            }
            _ => None,
        }
    }

    fn parse_named_color(name: &str) -> NamedColor {
        match name {
            "black" => NamedColor::Black,
            "red" => NamedColor::Red,
            "green" => NamedColor::Green,
            "yellow" => NamedColor::Yellow,
            "blue" => NamedColor::Blue,
            "magenta" => NamedColor::Magenta,
            "cyan" => NamedColor::Cyan,
            "bright_black" => NamedColor::BrightBlack,
            "bright_red" => NamedColor::BrightRed,
            "bright_green" => NamedColor::BrightGreen,
            "bright_yellow" => NamedColor::BrightYellow,
            "bright_blue" => NamedColor::BrightBlue,
            "bright_magenta" => NamedColor::BrightMagenta,
            "bright_cyan" => NamedColor::BrightCyan,
            "bright_white" => NamedColor::BrightWhite,
            _ => NamedColor::White,
        }
    }
}

/// Versioned reusable modules, separate from executable decoration scripts.
#[cfg(any(
    feature = "scripting-luajit",
    feature = "scripting-luau",
    feature = "scripting-lua54"
))]
fn bundled_decoration_modules() -> &'static [(&'static str, &'static str)] {
    #[cfg(feature = "bundled-decoration-scripts")]
    {
        &[(
            "performance-colors-v1",
            include_str!("../assets/decorations/performance_colors_v1.lua"),
        )]
    }
    #[cfg(not(feature = "bundled-decoration-scripts"))]
    {
        &[]
    }
}

/// Bundled Lua sample scripts shipped with the decoration plugin.
/// Each entry is `(name, source)` — `name` is the file stem users
/// reference in their theme's `script = "decorations/{name}.lua"`.
///
/// The list is empty when the `bundled-decoration-scripts` cargo
/// feature is disabled. A `scripting-*` feature is *not* required
/// for the list itself — the scripts are bundled as plain strings.
#[must_use]
pub fn bundled_decoration_scripts() -> &'static [(&'static str, &'static str)] {
    #[cfg(feature = "bundled-decoration-scripts")]
    {
        &[
            ("pulse", include_str!("../assets/decorations/pulse.lua")),
            (
                "rainbow_snake",
                include_str!("../assets/decorations/rainbow_snake.lua"),
            ),
            (
                "performance_header",
                include_str!("../assets/decorations/performance_header.lua"),
            ),
            ("pong", include_str!("../assets/decorations/pong.lua")),
            ("tetris", include_str!("../assets/decorations/tetris.lua")),
        ]
    }
    #[cfg(not(feature = "bundled-decoration-scripts"))]
    {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p95_of_returns_highest_for_small_windows() {
        assert_eq!(p95_of(&[1, 2, 3, 4, 5]), 5);
    }

    #[test]
    fn p95_of_handles_full_window() {
        let mut v = Vec::with_capacity(PERF_WINDOW_FRAMES);
        for i in 0..PERF_WINDOW_FRAMES as u32 {
            v.push(i);
        }
        // 95th percentile of 0..60 ≈ index 57.
        assert_eq!(p95_of(&v), 57);
    }

    #[test]
    fn perf_tracker_only_warns_after_full_window() {
        let tracker = PerfTracker::new("/tmp/x.lua", 1.0);
        for _ in 0..(PERF_WINDOW_FRAMES - 1) {
            let warn = tracker.record(Duration::from_millis(50));
            assert!(warn.is_none(), "no warn before the window fills");
        }
        // The filling sample should trigger a warn.
        let warn = tracker.record(Duration::from_millis(50));
        assert!(warn.is_some(), "should warn once window is full");
    }

    #[test]
    fn perf_tracker_cooldown_suppresses_followups() {
        let tracker = PerfTracker::new("/tmp/x.lua", 1.0);
        // Fill + trip.
        for _ in 0..PERF_WINDOW_FRAMES {
            tracker.record(Duration::from_millis(50));
        }
        // Immediate follow-up must NOT warn again (cooldown).
        let next = tracker.record(Duration::from_millis(50));
        assert!(next.is_none());
    }

    #[test]
    fn stub_backend_is_not_functional() {
        let backend = StubBackend;
        assert!(!backend.is_functional());
        assert_eq!(backend.name(), "stub");
        let err = backend.compile(Path::new("x.lua"), "").unwrap_err();
        assert!(matches!(err, ScriptError::NotAvailable));
    }

    #[test]
    fn make_backend_returns_some_backend() {
        let b = make_backend(ScriptHostAccess::default());
        #[cfg(any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        ))]
        assert!(b.is_functional());
        #[cfg(not(any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )))]
        assert!(!b.is_functional());
    }

    // Real-Lua integration tests. Gated on a scripting feature being
    // enabled; the CI matrix picks whichever backend builds on each
    // target and inherits the coverage.
    #[cfg(any(
        feature = "scripting-luajit",
        feature = "scripting-luau",
        feature = "scripting-lua54"
    ))]
    mod lua_integration {
        use super::super::{
            ScriptEventDelivery, ScriptEventMessage, ScriptHostAccess, ScriptMessage,
            ScriptRenderMessage, ScriptServiceGrant, make_backend,
        };
        use serde_json::json;
        use std::collections::BTreeMap;
        use std::path::Path;
        use std::sync::Arc;

        fn render_message() -> ScriptMessage {
            render_message_with_focus(true)
        }

        fn render_message_with_focus(focused: bool) -> ScriptMessage {
            ScriptMessage::Render(ScriptRenderMessage {
                time_ms: 500,
                frame: 10,
                panes: json!([
                    {
                        "id": "test-pane",
                        "rect": { "x": 0, "y": 0, "w": 20, "h": 5 },
                        "content_rect": { "x": 1, "y": 1, "w": 18, "h": 3 },
                        "focused": focused,
                        "zoomed": false,
                        "status": "running"
                    }
                ]),
                visual: json!({}),
                visual_bytes: BTreeMap::new(),
                visual_surface_bytes: BTreeMap::new(),
                component: None,
            })
        }

        fn render_message_with_visual_bytes() -> ScriptMessage {
            let mut visual_bytes = BTreeMap::new();
            visual_bytes.insert(
                "pong.content-presence".to_string(),
                Arc::<[u8]>::from([0, 1, 255]),
            );
            ScriptMessage::Render(ScriptRenderMessage {
                time_ms: 500,
                frame: 10,
                panes: json!([]),
                visual: json!({
                    "pong.content-presence": {
                        "encoding": "presence-bitset-bin-v1",
                        "byte_length": 3,
                    }
                }),
                visual_bytes,
                visual_surface_bytes: BTreeMap::new(),
                component: None,
            })
        }

        fn broadcast_event_message() -> ScriptMessage {
            ScriptMessage::Event(ScriptEventMessage {
                source: "third.party/custom-event".to_string(),
                kind: "third.party/custom-event".to_string(),
                delivery: ScriptEventDelivery::Broadcast,
                snapshot: false,
                payload: json!({ "value": "observed" }),
            })
        }

        fn compile_event_render_script(backend: &dyn super::super::ScriptBackend) {
            let source = r#"
                local external_value = nil

                function decorate(message)
                    if message.kind == "event" then
                        if message.event.kind == "third.party/custom-event" then
                            external_value = message.event.payload.value
                        end
                        return nil
                    end

                    assert(message.kind == "render", "expected render message")
                    assert(message.time_ms == 500, "time_ms should be present")
                    assert(message.frame == 10, "frame should be present")
                    local pane = message.panes[1]
                    assert(pane.id == "test-pane", "pane id should be present")
                    assert(pane.rect.w == 20, "rect.w should be 20")
                    assert(external_value == "observed", "custom event should be cached")
                    return {
                        surfaces = {
                            [pane.id] = {
                                {
                                    kind = "text",
                                    col = 0,
                                    row = 0,
                                    z = 0,
                                    text = "hello",
                                    style = { fg = bmux.rgb(255, 0, 0), bold = true },
                                },
                            },
                        },
                    }
                end
            "#;
            backend
                .compile(Path::new("<test>"), source)
                .expect("compile");
        }

        fn deliver_test_state(backend: &dyn super::super::ScriptBackend) {
            backend
                .invoke(&broadcast_event_message())
                .expect("broadcast invoke");
        }

        // Not in simulator builds: their clock stands still while a script computes.
        #[cfg(not(feature = "simulator"))]
        #[test]
        fn script_that_never_returns_is_stopped_by_its_budget() {
            let backend = make_backend(ScriptHostAccess::default());
            assert!(
                backend
                    .compile(Path::new("<test>"), "while true do end")
                    .is_err()
            );
            backend
                .compile(
                    Path::new("<test>"),
                    "function decorate(message) while true do end end",
                )
                .expect("compile");
            let error = backend
                .invoke(&render_message())
                .expect_err("endless decorate must fail");
            assert!(error.to_string().contains("time budget"), "{error}");
            // The state stays usable after an interrupted call.
            backend
                .compile(
                    Path::new("<test>"),
                    "function decorate(message) return { surfaces = {} } end",
                )
                .expect("recompile");
            assert!(backend.invoke(&render_message()).is_ok());
        }

        #[test]
        fn script_allocation_beyond_the_memory_limit_fails() {
            let backend = make_backend(ScriptHostAccess::default());
            backend
                .compile(
                    Path::new("<test>"),
                    "function decorate(message) local s = string.rep('x', 512 * 1024 * 1024) return nil end",
                )
                .expect("compile");
            assert!(backend.invoke(&render_message()).is_err());
        }

        #[test]
        fn event_render_script_returns_single_text_paint_command() {
            let backend = make_backend(ScriptHostAccess::default());
            compile_event_render_script(backend.as_ref());
            deliver_test_state(backend.as_ref());
            let outcome = backend.invoke(&render_message()).expect("render invoke");
            assert_eq!(outcome.surfaces["test-pane"].len(), 1);
        }

        #[test]
        fn render_message_exposes_visual_byte_sidecars() {
            let backend = make_backend(ScriptHostAccess::default());
            let source = r#"
                function decorate(message)
                    assert(message.kind == "render", "expected render message")
                    assert(message.visual["pong.content-presence"].encoding == "presence-bitset-bin-v1")
                    local bytes = message.visual_bytes["pong.content-presence"]
                    assert(bytes ~= nil, "visual bytes should be exposed")
                    assert(string.len(bytes) == 3, "visual byte length should be preserved")
                    assert(string.byte(bytes, 1) == 0, "first byte should be zero")
                    assert(string.byte(bytes, 3) == 255, "third byte should be 255")
                    return { surfaces = {} }
                end
            "#;
            backend
                .compile(Path::new("<test>"), source)
                .expect("compile");
            let outcome = backend
                .invoke(&render_message_with_visual_bytes())
                .expect("render invoke");
            assert!(outcome.surfaces.is_empty());
        }

        #[test]
        fn event_invocation_may_return_nil() {
            let backend = make_backend(ScriptHostAccess::default());
            let source = r#"
                function decorate(message)
                    if message.kind == "event" then
                        return nil
                    end
                    return { surfaces = {} }
                end
            "#;
            backend
                .compile(Path::new("<test>"), source)
                .expect("compile");
            let outcome = backend
                .invoke(&broadcast_event_message())
                .expect("event invoke");
            assert!(outcome.surfaces.is_empty());
        }

        #[test]
        fn render_result_may_omit_surfaces() {
            let backend = make_backend(ScriptHostAccess::default());
            let source = r"
                function decorate(message)
                    return {}
                end
            ";
            backend
                .compile(Path::new("<test>"), source)
                .expect("compile");
            let outcome = backend.invoke(&render_message()).expect("render invoke");
            assert!(outcome.surfaces.is_empty());
        }

        #[test]
        fn script_with_syntax_error_returns_compile_error() {
            let backend = make_backend(ScriptHostAccess::default());
            let err = backend
                .compile(Path::new("<test>"), "function decorate(ctx return {}")
                .expect_err("syntax error must surface");
            match err {
                super::super::ScriptError::Compile { .. } => {}
                other => panic!("expected Compile error, got {other:?}"),
            }
        }

        #[test]
        fn script_reading_host_io_is_sandboxed_away() {
            let backend = make_backend(ScriptHostAccess::default());
            // `io` and `os` should not be reachable. We expect the
            // script to throw a runtime error when it tries to read.
            let source = r#"
                function decorate(message)
                    local f = io.open("/etc/passwd", "r")
                    return { surfaces = {} }
                end
            "#;
            backend
                .compile(Path::new("<test>"), source)
                .expect("compile");
            let err = backend
                .invoke(&render_message())
                .expect_err("io.open must not be reachable in sandbox");
            match err {
                super::super::ScriptError::Runtime { .. } => {}
                other => panic!("expected Runtime error, got {other:?}"),
            }
        }

        #[test]
        fn undeclared_service_call_returns_denied() {
            let backend = make_backend(ScriptHostAccess::default());
            let source = r#"
                function decorate(message)
                    local response = bmux.call_service({
                        capability = "third.party.read",
                        kind = "query",
                        interface = "metrics",
                        operation = "pane",
                        payload = { pane_id = "p1" },
                    })
                    assert(response.ok == false, "undeclared call must be denied")
                    assert(response.code == "denied", "denied code should be returned")
                    return { surfaces = {} }
                end
            "#;
            backend
                .compile(Path::new("<test>"), source)
                .expect("compile");
            let outcome = backend.invoke(&render_message()).expect("render invoke");
            assert!(outcome.surfaces.is_empty());
        }

        #[test]
        fn declared_service_call_returns_callback_value() {
            let access = ScriptHostAccess {
                service_grants: vec![ScriptServiceGrant {
                    capability: "third.party.read".to_string(),
                    kind: "query".to_string(),
                    interface: "metrics".to_string(),
                    operation: "pane".to_string(),
                }],
                service_caller: Some(Arc::new(|call| {
                    assert_eq!(call.payload["pane_id"], "p1");
                    Ok(json!({ "answer": 42 }))
                })),
            };
            let backend = make_backend(access);
            let source = r#"
                function decorate(message)
                    local response = bmux.call_service({
                        capability = "third.party.read",
                        kind = "query",
                        interface = "metrics",
                        operation = "pane",
                        payload = { pane_id = "p1" },
                    })
                    assert(response.ok == true, "declared call must be allowed")
                    assert(response.value.answer == 42, "callback value should be returned")
                    return { surfaces = {} }
                end
            "#;
            backend
                .compile(Path::new("<test>"), source)
                .expect("compile");
            let outcome = backend.invoke(&render_message()).expect("render invoke");
            assert!(outcome.surfaces.is_empty());
        }

        #[test]
        #[allow(clippy::too_many_lines)] // Embedded Lua fixture keeps related Pong collision cases in one script.
        fn bundled_pong_script_sweeps_content_collisions() {
            let backend = make_backend(ScriptHostAccess::default());
            let source = format!(
                "{}\n{}",
                include_str!("../assets/decorations/pong.lua"),
                r#"
                local function le16(n)
                    return string.char(n % 256, math.floor(n / 256) % 256)
                end

                local function le32(n)
                    return string.char(
                        n % 256,
                        math.floor(n / 256) % 256,
                        math.floor(n / 65536) % 256,
                        math.floor(n / 16777216) % 256
                    )
                end

                local function make_visual(width, height, occupied_cells)
                    local words_per_row = math.floor((width + 31) / 32)
                    local words = {}
                    for i = 1, words_per_row * height do
                        words[i] = 0
                    end
                    for _, cell in ipairs(occupied_cells) do
                        local x = cell[1]
                        local y = cell[2]
                        local word_index = y * words_per_row + math.floor(x / 32) + 1
                        words[word_index] = words[word_index] + (2 ^ (x % 32))
                    end
                    local bytes = "PBB1" .. le16(width) .. le16(height) .. le16(words_per_row) .. le16(0)
                        .. string.char(1, 0, 0, 0, 0, 0, 0, 0)
                    for _, word in ipairs(words) do
                        bytes = bytes .. le32(word)
                    end
                    return {
                        width = width,
                        height = height,
                        words_per_row = words_per_row,
                        grid_revision = 1,
                        bytes = bytes,
                    }
                end

                local function make_test_game(width, height, x, y, vx, vy, visual)
                    local game = new_game(1, width, height, 5500)
                    game.x = x
                    game.y = y
                    game.vx = vx
                    game.vy = vy
                    game.content_bounce = true
                    game.visual = visual
                    game.visual_inside = nil
                    game.visual_revision = nil
                    game.left.center = y
                    game.right.center = y
                    return game
                end

                local vertical_wall = make_visual(10, 5, { { 5, 2 } })
                local game = make_test_game(10, 5, 3, 2, 0.2, 0, vertical_wall)
                advance_ball(game, 20)
                assert(game.vx < 0, "fast horizontal content hit should reverse x velocity")
                assert(game.x < 5, "fast horizontal content hit should stop before the occupied cell")

                local diagonal_wall = make_visual(10, 5, { { 5, 3 } })
                game = make_test_game(10, 5, 3, 2, 0.1, 0.05, diagonal_wall)
                advance_ball(game, 30)
                assert(game.vx < 0, "diagonal vertical-face hit should reverse x velocity")
                assert(game.vy > 0, "diagonal vertical-face hit should preserve y direction")

                local corner_wall = make_visual(10, 5, { { 4, 3 } })
                game = make_test_game(10, 5, 3, 2, 0.1, 0.1, corner_wall)
                advance_ball(game, 20)
                assert(game.vx < 0, "corner hit should reverse one axis")
                assert(game.vy > 0, "corner hit should preserve one axis instead of reversing back")

                local later_wall = make_visual(10, 5, { { 6, 1 } })
                game = make_test_game(10, 5, 4, 1, 0.1, -0.1, later_wall)
                advance_ball(game, 40)
                assert(game.vy > 0, "top wall collision should be handled inside the frame")
                assert(game.vx < 0, "later content collision should also be handled inside the frame")

                game = make_test_game(20, 10, 0, 4, -0.02, 0.012, nil)
                game.base_vx = 0.02
                game.left.center = 4
                game.left.prev_center = 4.2
                game.left.target = 4
                bounce(game, game.left, "left")
                assert(game.vy > 0, "centered paddle hit should usually preserve incoming vertical inertia")

                game = make_test_game(20, 10, 0, 1, -0.02, 0.012, nil)
                game.base_vx = 0.02
                game.left.center = 4
                game.left.prev_center = 5.2
                game.left.target = 4
                bounce(game, game.left, "left")
                assert(game.vy < 0, "strong edge paddle hit may cut the ball back")

                local start_inside = make_visual(10, 5, { { 3, 2 } })
                game = make_test_game(10, 5, 3, 2, 0.1, 0, start_inside)
                advance_ball(game, 40)
                assert(game.vx > 0, "starting inside content should not immediately reflect")
                assert(game.x > 4, "starting inside content should still advance out of the cell")

                game = make_test_game(10, 5, 1, 1, 0, 0, nil)
                game.content_bounce = false
                game.now_ms = 0
                reset_stuck_tracker(game)
                assert(not maybe_respawn_stuck_ball(game), "stuck ball should arm the respawn timer first")
                game.now_ms = 9999
                assert(not maybe_respawn_stuck_ball(game), "stuck ball should wait for the respawn threshold")
                game.now_ms = 10000
                assert(maybe_respawn_stuck_ball(game), "stuck ball should respawn after ten seconds")
                assert(game.rally == 1, "stuck respawn should serve a new rally")

                local wide_wall = make_visual(30, 5, { { 12, 2 } })
                local pane = { id = "test-current-visual", content_rect = { w = 30, h = 5 } }
                local state = pane_state(pane)
                state.game = make_test_game(30, 5, 10, 2, 0.1, 0, wide_wall)
                state.game_key = simulation_cache_key(pane, 30, 5, 5500)
                state.game_active_ms = 0
                local simulated = simulate(pane, 40, 5500, 3500, true, wide_wall)
                assert(simulated.vx < 0, "simulate should use the current visual projection before stepping")
                "#,
            );
            backend
                .compile(Path::new("pong.lua"), &source)
                .expect("compile");
        }

        #[cfg(feature = "bundled-decoration-scripts")]
        #[test]
        fn performance_color_provider_is_versioned_and_defaults_to_cpu() {
            let backend = make_backend(ScriptHostAccess::default());
            backend
                .compile(
                    Path::new("provider-test.lua"),
                    r#"
                local p = bmux.module("performance-colors-v1")
                local snapshot = { system = { memory_total_bytes = 100 }, panes = {
                    durable = { available = true, cpu_normalized_percent = 10, memory_bytes = 50 }
                } }
                local pane = { id = "surface", pane_id = "durable" }
                assert(p.heat(snapshot, pane, {}) == 10)
                assert(p.heat(snapshot, pane, { ["heat-mode"] = "cpu-memory" }) == 100)
                assert(p.heat(snapshot, pane, { ["heat-mode"] = "cpu-memory",
                    ["memory-red-percent"] = "100" }) < 100)
                assert(not pcall(p.heat, snapshot, pane, { ["heat-mode"] = "unknown" }))
                assert(not pcall(bmux.module, "../performance-colors-v1"))
                assert(not pcall(bmux.module, "performance-colors-v2"))
                function decorate(message) return nil end
            "#,
                )
                .expect("provider contract");
        }

        #[cfg(feature = "bundled-decoration-scripts")]
        #[test]
        fn standalone_performance_is_steady_and_pulse_falls_back_without_metrics() {
            for (script, source) in [
                (
                    "performance",
                    include_str!("../assets/decorations/performance_header.lua"),
                ),
                ("pulse", include_str!("../assets/decorations/pulse.lua")),
            ] {
                let backend = make_backend(ScriptHostAccess::default());
                let checks = if script == "performance" {
                    r#"
                    local pane = { id = "p", focused = true, rect = { x = 0, y = 0 } }
                    local function color(time)
                        return decorate({ kind = "render", time_ms = time, panes = { pane } }).surfaces.p[1].style.fg
                    end
                    local a, b = color(500), color(1500)
                    assert(a.r == 60 and a.g == 220 and a.b == 90)
                    assert(a.r == b.r and a.g == b.g and a.b == b.b)
                    "#
                } else {
                    r#"
                    local pane = { id = "p", focused = true, rect = {} }
                    local message = { kind = "render", time_ms = 500, panes = { pane } }
                    local border = decorate(message).surfaces.p[1]
                    local a = border.style.fg
                    assert(a.r == 57 and a.g == 255 and a.b == 20)
                    local crest = border.pulse.crest
                    assert(crest.r == 0 and crest.g == 255 and crest.b == 200)
                    assert(border.pulse.period_ms == 2000 and border.pulse.min == 1)
                    message.component = { settings = { ["color-source"] = "performance-colors-v1" } }
                    local b = decorate(message).surfaces.p[1].style.fg
                    assert(a.r == b.r and a.g == b.g and a.b == b.b)
                    pane.focused = false
                    assert(decorate(message).surfaces.p == nil)
                    "#
                };
                backend
                    .compile(Path::new(script), &format!("{source}\n{checks}"))
                    .expect("standalone behavior");
            }
        }

        #[cfg(feature = "bundled-decoration-scripts")]
        #[test]
        fn pulse_composes_performance_colors_with_smoothing() {
            use bmux_scene_protocol::scene_protocol::{Color, PaintCommand};

            let backend = make_backend(ScriptHostAccess::default());
            backend
                .compile(
                    Path::new("pulse.lua"),
                    include_str!("../assets/decorations/pulse.lua"),
                )
                .expect("compile");
            let metrics = |cpu: u32, memory: u32, total: u32| {
                backend
                    .invoke(&ScriptMessage::Event(ScriptEventMessage {
                        source: "bmux.performance/metrics-state".to_string(),
                        kind: "bmux.performance/metrics-state".to_string(),
                        delivery: ScriptEventDelivery::State,
                        snapshot: true,
                        payload: json!({
                            "system": { "memory_total_bytes": total },
                            "panes": { "test-pane": {
                                "available": true,
                                "cpu_normalized_percent": cpu,
                                "memory_bytes": memory
                            } }
                        }),
                    }))
                    .expect("metrics");
            };
            let color = |time_ms, visible: bool| {
                let ScriptMessage::Render(mut message) = render_message() else {
                    panic!("expected render");
                };
                message.time_ms = time_ms;
                message.component = Some(super::super::ScriptComponentMessage {
                    id: "pulse.border".to_string(),
                    entrypoint: None,
                    settings: json!({ "color-source": "performance-colors-v1", "heat-mode": "cpu-memory", "smoothing-ms": "500" }),
                });
                if !visible {
                    message.panes = json!([]);
                }
                let outcome = backend
                    .invoke(&ScriptMessage::Render(message))
                    .expect("render");
                outcome.surfaces.get("test-pane").and_then(|commands| {
                    commands.iter().find_map(|command| match command {
                        PaintCommand::BoxBorder { style, .. } => style.fg.clone(),
                        _ => None,
                    })
                })
            };
            for (memory, expected) in [
                (0, (60, 220, 90)),
                (5, (60, 220, 90)),
                (15, (255, 170, 90)),
                (30, (255, 122, 62)),
                (50, (255, 75, 35)),
                (90, (255, 75, 35)),
            ] {
                color(500, false); // Removed panes must not retain animation history.
                metrics(0, memory, 100);
                let (r, g, b) = expected;
                assert_eq!(color(500, true), Some(Color::Rgb { r, g, b }));
            }
            let rgb = |r, g, b| Some(Color::Rgb { r, g, b });
            metrics(0, 0, 100);
            // A new sample at the same timestamp cannot jump straight to green.
            assert_eq!(color(500, true), rgb(255, 75, 35));
            assert_eq!(color(10_500, true), rgb(60, 219, 90));
            color(10_500, false);
            metrics(100, 0, 100);
            assert_eq!(color(500, true), rgb(255, 75, 35));
            // The renderer breathes it: the scene's colour stays put.
            assert_eq!(color(1500, true), rgb(255, 75, 35));
            color(1500, false);
            metrics(0, 50, 0);
            assert_eq!(color(500, true), rgb(60, 220, 90));
        }

        /// A paint command's `pulse` reaches the outcome as the command's pulse,
        /// in thousandths, with its crest colour; commands without one have none.
        #[test]
        fn paint_command_pulses_are_returned_with_their_command_index() {
            use bmux_scene_protocol::scene_animations_v1::{ColorPulse, PaintPulse};
            use bmux_scene_protocol::scene_protocol::Color;
            let backend = make_backend(ScriptHostAccess::default());
            backend
                .compile(
                    Path::new("pulses.lua"),
                    r#"
                    function decorate(message)
                        local rect = { x = 0, y = 0, w = 4, h = 3 }
                        return { surfaces = { p = {
                            { kind = "text", col = 0, row = 0, text = "a", style = {} },
                            { kind = "box_border", rect = rect, style = {},
                              pulse = { period_ms = 2000, min = 0.6, max = 1,
                                        crest = bmux.rgb(1, 2, 3) } },
                            { kind = "text", col = 0, row = 1, text = "b", style = {},
                              pulse = { min = 0.5 } },
                        } } }
                    end
                    "#,
                )
                .expect("compile");
            let outcome = backend.invoke(&render_message()).expect("render");
            assert_eq!(outcome.surfaces["p"].len(), 3);
            assert_eq!(
                outcome.pulses["p"],
                vec![PaintPulse {
                    before_content: false,
                    index: 1,
                    pulse: ColorPulse {
                        period_ms: 2000,
                        min_permille: 600,
                        max_permille: 1000,
                        crest: Some(Color::Rgb { r: 1, g: 2, b: 3 }),
                    },
                }],
                "a pulse without a period is ignored"
            );
        }

        #[cfg(feature = "bundled-decoration-scripts")]
        #[test]
        fn bundled_performance_header_script_uses_metrics_state() {
            let backend = make_backend(ScriptHostAccess::default());
            backend
                .compile(
                    Path::new("performance_header.lua"),
                    include_str!("../assets/decorations/performance_header.lua"),
                )
                .expect("compile");
            backend
                .invoke(&ScriptMessage::Event(ScriptEventMessage {
                    source: "bmux.performance/metrics-state".to_string(),
                    kind: "bmux.performance/metrics-state".to_string(),
                    delivery: ScriptEventDelivery::State,
                    snapshot: true,
                    payload: json!({
                        "system": { "cpu_percent": 12.0, "cpu_normalized_percent": 12.0 },
                        "panes": {
                            "test-pane": {
                                "available": true,
                                "cpu_percent": 450.0,
                                "cpu_normalized_percent": 86.0,
                                "memory_bytes": 104_857_600,
                                "process_count": 17
                            }
                        }
                    }),
                }))
                .expect("metrics event invoke");
            let outcome = backend.invoke(&render_message()).expect("render invoke");
            let commands = &outcome.surfaces["test-pane"];
            assert!(commands.iter().any(|command| matches!(
                command,
                bmux_scene_protocol::scene_protocol::PaintCommand::SemanticBorder {
                    fallback_glyphs: bmux_scene_protocol::scene_protocol::BorderGlyphs::Thick,
                    thickness_px: 3,
                    style,
                    ..
                } if style.bold
            )));
            assert!(commands.iter().any(|command| matches!(
                command,
                bmux_scene_protocol::scene_protocol::PaintCommand::Text { text, .. } if text == " CPU 86% MEM 100M P 17 "
            )));
        }

        #[cfg(feature = "bundled-decoration-scripts")]
        #[test]
        fn bundled_performance_header_script_renders_unfocused_low_cpu_header() {
            let backend = make_backend(ScriptHostAccess::default());
            backend
                .compile(
                    Path::new("performance_header.lua"),
                    include_str!("../assets/decorations/performance_header.lua"),
                )
                .expect("compile");
            backend
                .invoke(&ScriptMessage::Event(ScriptEventMessage {
                    source: "bmux.performance/metrics-state".to_string(),
                    kind: "bmux.performance/metrics-state".to_string(),
                    delivery: ScriptEventDelivery::State,
                    snapshot: true,
                    payload: json!({
                        "system": { "cpu_percent": 12.0, "cpu_normalized_percent": 12.0 },
                        "panes": {
                            "test-pane": {
                                "available": true,
                                "cpu_percent": 12.0,
                                "cpu_normalized_percent": 12.0,
                                "memory_bytes": 104_857_600,
                                "process_count": 3
                            }
                        }
                    }),
                }))
                .expect("metrics event invoke");
            let outcome = backend
                .invoke(&render_message_with_focus(false))
                .expect("render invoke");
            let commands = &outcome.surfaces["test-pane"];
            assert!(commands.iter().any(|command| matches!(
                command,
                bmux_scene_protocol::scene_protocol::PaintCommand::Text { text, .. } if text == " CPU 12% MEM 100M P 3 "
            )));
        }

        fn performance_header_texts(payload: serde_json::Value) -> Vec<String> {
            let backend = make_backend(ScriptHostAccess::default());
            backend
                .compile(
                    Path::new("performance_header.lua"),
                    include_str!("../assets/decorations/performance_header.lua"),
                )
                .expect("compile");
            backend
                .invoke(&ScriptMessage::Event(ScriptEventMessage {
                    source: "bmux.performance/metrics-state".to_string(),
                    kind: "bmux.performance/metrics-state".to_string(),
                    delivery: ScriptEventDelivery::State,
                    snapshot: true,
                    payload,
                }))
                .expect("metrics event invoke");
            let outcome = backend.invoke(&render_message()).expect("render invoke");
            outcome.surfaces["test-pane"]
                .iter()
                .filter_map(|command| match command {
                    bmux_scene_protocol::scene_protocol::PaintCommand::Text { text, .. } => {
                        Some(text.clone())
                    }
                    _ => None,
                })
                .collect()
        }

        #[cfg(feature = "bundled-decoration-scripts")]
        #[test]
        fn performance_header_never_shows_system_totals_as_pane_usage() {
            let system = json!({
                "cpu_percent": 97.0,
                "cpu_normalized_percent": 97.0,
                "memory_used_bytes": 18_u64 << 30,
                "memory_total_bytes": 64_u64 << 30
            });
            for panes in [
                json!({}),
                json!({ "test-pane": { "available": false, "process_count": 0 } }),
            ] {
                assert_eq!(
                    performance_header_texts(json!({ "system": system, "panes": panes })),
                    vec![" CPU -- MEM -- P -- "]
                );
            }
        }

        #[cfg(feature = "bundled-decoration-scripts")]
        #[test]
        fn performance_header_formats_large_pane_memory_in_gibibytes() {
            assert_eq!(
                performance_header_texts(json!({
                    "system": { "memory_total_bytes": 64_u64 << 30 },
                    "panes": { "test-pane": {
                        "available": true,
                        "cpu_normalized_percent": 3.4,
                        "memory_bytes": (18_u64 << 30) + (1_u64 << 29),
                        "process_count": 41
                    } }
                })),
                vec![" CPU 3% MEM 18.5G P 41 "]
            );
        }

        #[cfg(feature = "bundled-decoration-scripts")]
        #[test]
        fn bundled_performance_header_script_formats_zero_without_padding() {
            let backend = make_backend(ScriptHostAccess::default());
            backend
                .compile(
                    Path::new("performance_header.lua"),
                    include_str!("../assets/decorations/performance_header.lua"),
                )
                .expect("compile");
            backend
                .invoke(&ScriptMessage::Event(ScriptEventMessage {
                    source: "bmux.performance/metrics-state".to_string(),
                    kind: "bmux.performance/metrics-state".to_string(),
                    delivery: ScriptEventDelivery::State,
                    snapshot: true,
                    payload: json!({
                        "system": { "cpu_percent": 0.0, "cpu_normalized_percent": 0.0 },
                        "panes": {
                            "test-pane": {
                                "available": true,
                                "cpu_percent": 0.0,
                                "cpu_normalized_percent": 0.0,
                                "memory_bytes": 0,
                                "process_count": 0
                            }
                        }
                    }),
                }))
                .expect("metrics event invoke");
            let outcome = backend.invoke(&render_message()).expect("render invoke");
            let commands = &outcome.surfaces["test-pane"];
            assert!(commands.iter().any(|command| matches!(
                command,
                bmux_scene_protocol::scene_protocol::PaintCommand::Text { text, .. } if text == " CPU 0% MEM 0M P 0 "
            )));
        }
    }
}
