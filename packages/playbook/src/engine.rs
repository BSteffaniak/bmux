//! Playbook execution engine.
//!
//! Orchestrates the full lifecycle: parse → sandbox → execute steps → report.

use std::collections::BTreeMap;
use std::io::Write;
use std::time::{Duration, Instant};

use crate::host::{
    AttachInput, HostAdapter, KeyProcessor, ManagedExport, RealAttachRequest, Roots, SimulationStep,
};
use crate::real_attach::RealAttachRuntime as RealAttachPlaybookRuntime;
use crate::transport::ExecutionClient as BmuxClient;
use bmux_appearance::RuntimeAppearance;
use bmux_attach_layout_protocol::{PaneSelector, PaneSplitDirection};
use bmux_attach_pipeline::render::render_attach_scene_with_stats_and_trace;
use bmux_attach_pipeline::{
    AttachRenderTrace, AttachRenderTraceOp as AttachTraceOp, AttachSceneRenderStats,
    DamageCoalescingPolicy, FrameDamage, PaneRenderBuffer,
};
use bmux_client::{AttachLayoutState, BmuxClient as RawClient};
use bmux_config::BmuxConfig;
use bmux_contexts_plugin_api::contexts_state;
use bmux_error::{Context, Result, bail, ensure};
use bmux_ipc::InvokeServiceKind;
use bmux_pane_runtime_plugin_client::BmuxPaneRuntimeClientExt as _;
use bmux_performance_plugin_api::{performance_commands, performance_state};
use bmux_performance_state::{PerformanceRecordingLevel, PerformanceRuntimeSettings};
use bmux_plugin_sdk::{
    PluginCliCommandRequest, PluginCliCommandResponse, TypedServiceEndpoint,
    perf_telemetry::{ALL_PHASE_CHANNELS, PhaseChannel, emit as emit_phase_timing},
};
use bmux_recording_plugin_api::{
    recording_commands,
    recording_types::{RecordingError, RecordingEventKind},
};
use bmux_recording_protocol::{DisplayActivityKind, RecordingSummary};
use bmux_session_models::SessionSelector;
use bmux_sessions_plugin_api::{sessions_commands, sessions_state};
use bmux_tabs_plugin_api::tabs_commands;
use bmux_terminal::event::{
    Event as TermEvent, KeyCode as TermKeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use bmux_workspaces_plugin_api::{whole_sessions_commands_v1, whole_sessions_state_v1};
use std::sync::Arc;
use switchy_log::{debug, info, warn};
use switchy_regex::Regex;
use switchy_uuid::Uuid;

use super::RunOptions;
use super::parse_dsl::parse_action_line;
use super::sandbox::{SandboxServer, SandboxStartOptions};
use super::screen::ScreenInspector;
use super::subst::RuntimeVars;
use super::types::{
    Action, PaneCapture, Playbook, PlaybookDriver, PlaybookRenderRowRef,
    PlaybookRenderRowSegmentRef, PlaybookRenderSummary, PlaybookRenderTraceOp, PlaybookResult,
    RenderAssertion, ServiceKind, SimTerminalEvent, SnapshotCapture, SplitDirection, Step,
    StepFailure, StepResult, StepStatus,
};

const SERVER_STARTUP_TIMEOUT: Duration = crate::sandbox::SANDBOX_STARTUP_BOUND;
/// Max bytes to read from attach output per drain cycle.
const ATTACH_OUTPUT_MAX_BYTES: usize = 256 * 1024;

const VISUAL_RENDER_INTERVAL: Duration = Duration::from_millis(50);
const VISUAL_REFRESH_INTERVAL: Duration = Duration::from_millis(60);
const VISUAL_PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(30);
const PLAYBOOK_ATTACH_COMMAND_EXECUTION_ENV: &str = "BMUX_PLAYBOOK_ATTACH_COMMAND_EXECUTION";
const PLAYBOOK_PRODUCTION_COMMAND_ENV: &str = "BMUX_PLAYBOOK_PRODUCTION_COMMAND_NAME";
const SELECTED_CONTEXT_METADATA_KEY: &str = "bmux.contexts.selected_context_id";

#[must_use]
fn ipc_to_session_selector(selector: SessionSelector) -> sessions_state::SessionSelector {
    match selector {
        SessionSelector::ById(id) => sessions_state::SessionSelector {
            id: Some(id),
            name: None,
        },
        SessionSelector::ByName(name) => sessions_state::SessionSelector {
            id: None,
            name: Some(name),
        },
    }
}

#[must_use]
fn ipc_to_windows_selector(selector: SessionSelector) -> tabs_commands::Selector {
    match selector {
        SessionSelector::ById(id) => tabs_commands::Selector {
            id: Some(id),
            name: None,
            index: None,
        },
        SessionSelector::ByName(name) => tabs_commands::Selector {
            id: None,
            name: Some(name),
            index: None,
        },
    }
}

#[must_use]
const fn pane_to_windows_selector(selector: &PaneSelector) -> tabs_commands::Selector {
    match selector {
        PaneSelector::ById(id) => tabs_commands::Selector {
            id: Some(*id),
            name: None,
            index: None,
        },
        PaneSelector::ByIndex(index) => tabs_commands::Selector {
            id: None,
            name: None,
            index: Some(*index),
        },
        PaneSelector::Active => tabs_commands::Selector {
            id: None,
            name: None,
            index: None,
        },
    }
}

#[must_use]
const fn ipc_split_to_windows_direction(
    direction: PaneSplitDirection,
) -> tabs_commands::PaneDirection {
    match direction {
        PaneSplitDirection::Vertical => tabs_commands::PaneDirection::Vertical,
        PaneSplitDirection::Horizontal => tabs_commands::PaneDirection::Horizontal,
    }
}

fn emit_attach_phase_timing(payload: &serde_json::Value) {
    emit_phase_timing(PhaseChannel::Attach, payload);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybookInteractiveMode {
    Disabled,
    Prompt,
    Visual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybookAttachCommandExecution {
    Production,
    DirectWindowService,
}

impl PlaybookAttachCommandExecution {
    fn from_env() -> Self {
        match std::env::var(PLAYBOOK_ATTACH_COMMAND_EXECUTION_ENV).as_deref() {
            Ok("production") => Self::Production,
            Ok("direct-window-service") | Err(_) => Self::DirectWindowService,
            Ok(other) => {
                warn!(
                    value = other,
                    "unknown playbook attach command execution mode; using direct-window-service"
                );
                Self::DirectWindowService
            }
        }
    }

    fn should_use_production_for(command_name: &str) -> bool {
        if Self::from_env() != Self::Production {
            return false;
        }
        std::env::var(PLAYBOOK_PRODUCTION_COMMAND_ENV).map_or(true, |target| target == command_name)
    }
}

const fn resolve_interactive_mode(
    interactive_requested: bool,
    stdin_is_tty: bool,
    stdout_is_tty: bool,
) -> PlaybookInteractiveMode {
    if !interactive_requested {
        return PlaybookInteractiveMode::Disabled;
    }
    if stdin_is_tty && stdout_is_tty {
        PlaybookInteractiveMode::Visual
    } else {
        PlaybookInteractiveMode::Prompt
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisualCheckpointPhase {
    BeforeStep,
    InStep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisualControlAction {
    TogglePause,
    StepOnce,
    ContinueLive,
    Abort,
    Help,
    PromptDsl,
}

#[derive(Debug)]
struct InteractiveAbort;

impl std::fmt::Display for InteractiveAbort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "interactive run aborted by operator")
    }
}

impl std::error::Error for InteractiveAbort {}

const fn parse_visual_control_action(key: KeyEvent) -> Option<VisualControlAction> {
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return None;
    }

    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, TermKeyCode::Char('c' | 'd'))
    {
        return Some(VisualControlAction::Abort);
    }

    match key.code {
        TermKeyCode::Char(' ') => Some(VisualControlAction::TogglePause),
        TermKeyCode::Char('n') => Some(VisualControlAction::StepOnce),
        TermKeyCode::Char('c' | 'l') => Some(VisualControlAction::ContinueLive),
        TermKeyCode::Char('q') | TermKeyCode::Esc => Some(VisualControlAction::Abort),
        TermKeyCode::Char(':') => Some(VisualControlAction::PromptDsl),
        TermKeyCode::Char('?' | 'h') => Some(VisualControlAction::Help),
        _ => None,
    }
}

// Independent live-tour controls are clearer as flags than a combinatorial enum.
#[allow(clippy::struct_excessive_bools)]
pub struct VisualInteractiveState {
    terminal: crate::visual_terminal::VisualTerminal,
    paused: bool,
    step_once_requested: bool,
    single_step_inflight: bool,
    abort_requested: bool,
    status_line: String,
    current_step_label: String,
    current_step_position: usize,
    total_steps: usize,
    last_step_line: String,
    started_at: Instant,
    last_render_at: Instant,
    last_refresh_at: Instant,
}

impl VisualInteractiveState {
    fn enter(total_steps: usize) -> Result<Self> {
        let now = Instant::now();
        Ok(Self {
            terminal: crate::visual_terminal::VisualTerminal::enter()?,
            paused: true,
            step_once_requested: false,
            single_step_inflight: false,
            abort_requested: false,
            status_line: "paused (press n to step, c/l to run live)".to_string(),
            current_step_label: "<waiting>".to_string(),
            current_step_position: 0,
            total_steps,
            last_step_line: String::new(),
            started_at: now,
            last_render_at: now.checked_sub(VISUAL_RENDER_INTERVAL).unwrap_or(now),
            last_refresh_at: now.checked_sub(VISUAL_REFRESH_INTERVAL).unwrap_or(now),
        })
    }

    fn set_current_step(&mut self, step_position: usize, step: &Step) {
        self.current_step_position = step_position;
        self.current_step_label = step.to_dsl();
        self.force_render();
    }

    fn mark_step_result(
        &mut self,
        step_position: usize,
        action_name: &str,
        status: StepStatus,
        elapsed_ms: u128,
        detail: Option<&str>,
    ) {
        let symbol = match status {
            StepStatus::Pass => "+",
            StepStatus::Fail => "-",
            StepStatus::Skip => "~",
        };
        self.last_step_line = if let Some(detail) = detail {
            format!(
                "[{symbol}] step {}/{} {action_name} ({elapsed_ms}ms) {detail}",
                step_position + 1,
                self.total_steps,
            )
        } else {
            format!(
                "[{symbol}] step {}/{} {action_name} ({elapsed_ms}ms)",
                step_position + 1,
                self.total_steps,
            )
        };

        if self.single_step_inflight {
            self.single_step_inflight = false;
            self.paused = true;
            self.step_once_requested = false;
            self.status_line = "paused after single-step".to_string();
        }
        self.force_render();
    }

    fn mark_status(&mut self, status: impl Into<String>) {
        self.status_line = status.into();
        self.force_render();
    }

    fn force_render(&mut self) {
        let now = Instant::now();
        self.last_render_at = now.checked_sub(VISUAL_RENDER_INTERVAL).unwrap_or(now);
    }

    #[allow(clippy::unused_self)]
    fn parse_next_control_action(&self) -> Result<Option<VisualControlAction>> {
        loop {
            let Some(event) = self.terminal.poll_event()? else {
                return Ok(None);
            };
            if let TermEvent::Key(key) = event
                && let Some(action) = parse_visual_control_action(key)
            {
                return Ok(Some(action));
            }
        }
    }

    fn apply_control_action(
        &mut self,
        action: VisualControlAction,
        phase: VisualCheckpointPhase,
    ) -> bool {
        match action {
            VisualControlAction::TogglePause => {
                self.paused = !self.paused;
                self.status_line = if self.paused {
                    "paused".to_string()
                } else {
                    "resumed".to_string()
                };
                self.step_once_requested = false;
                self.force_render();
                false
            }
            VisualControlAction::StepOnce => {
                match phase {
                    VisualCheckpointPhase::BeforeStep => {
                        self.paused = true;
                        self.step_once_requested = true;
                        self.status_line = "single-step armed".to_string();
                    }
                    VisualCheckpointPhase::InStep => {
                        self.paused = false;
                        self.status_line = "resumed current step".to_string();
                    }
                }
                self.force_render();
                false
            }
            VisualControlAction::ContinueLive => {
                self.paused = false;
                self.step_once_requested = false;
                self.status_line = "running live".to_string();
                self.force_render();
                false
            }
            VisualControlAction::Abort => {
                self.abort_requested = true;
                self.status_line = "abort requested".to_string();
                self.force_render();
                false
            }
            VisualControlAction::Help => {
                self.status_line =
                    "space pause/resume | n step | c/l live | : ad-hoc dsl | q quit".to_string();
                self.force_render();
                false
            }
            VisualControlAction::PromptDsl => true,
        }
    }

    fn prompt_for_dsl_command(&mut self) -> Result<Option<String>> {
        self.terminal.suspend_for_line_input()?;

        let read_result = (|| -> Result<Option<String>> {
            switchy_process::eprint!("playbook:dsl> ");
            switchy_process::stderr()
                .flush()
                .context("failed flushing visual DSL prompt")?;
            let line = crate::visual_terminal::read_line()?;
            let read = line.len();
            if read == 0 {
                return Ok(None);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        })();

        let resume_result = self.terminal.resume_after_line_input();
        resume_result?;

        self.force_render();
        read_result
    }

    async fn maybe_refresh_and_render(
        &mut self,
        client: &mut BmuxClient,
        inspector: &mut ScreenInspector,
        session_id: Option<Uuid>,
        attached: bool,
        force: bool,
    ) -> Result<()> {
        let now = Instant::now();
        if force || now.duration_since(self.last_refresh_at) >= VISUAL_REFRESH_INTERVAL {
            if attached
                && let Some(sid) = session_id
                && let Err(error) = inspector.refresh(client, sid).await
            {
                self.status_line = format!("screen refresh failed: {error:#}");
            }
            self.last_refresh_at = now;
        }

        if force || now.duration_since(self.last_render_at) >= VISUAL_RENDER_INTERVAL {
            self.render(inspector, attached, session_id)?;
            self.last_render_at = Instant::now();
        }

        Ok(())
    }

    fn render(
        &mut self,
        inspector: &ScreenInspector,
        attached: bool,
        session_id: Option<Uuid>,
    ) -> Result<()> {
        let (cols, rows) = self.terminal.size().unwrap_or((80, 24));
        let cols_usize = usize::from(cols.max(1));
        let rows_usize = usize::from(rows.max(1));

        let mut lines = Vec::new();
        let mode = if self.abort_requested {
            "ABORTING"
        } else if self.paused {
            "PAUSED"
        } else {
            "RUNNING"
        };
        lines.push(truncate_display_line(
            &format!(
                "bmux playbook live tour [{mode}] step {}/{} elapsed {}ms",
                self.current_step_position.saturating_add(1),
                self.total_steps,
                self.started_at.elapsed().as_millis(),
            ),
            cols_usize,
        ));
        lines.push(truncate_display_line(
            "keys: space pause/resume | n step | c/l live | : dsl | q quit | ? help",
            cols_usize,
        ));
        lines.push(truncate_display_line(
            &format!("step: {}", self.current_step_label),
            cols_usize,
        ));
        let last_line = if self.last_step_line.is_empty() {
            "last: <none>".to_string()
        } else {
            format!("last: {}", self.last_step_line)
        };
        lines.push(truncate_display_line(&last_line, cols_usize));
        lines.push(truncate_display_line(
            &format!(
                "status: {} | session: {}",
                self.status_line,
                session_id.map_or_else(|| "none".to_string(), |id| id.to_string())
            ),
            cols_usize,
        ));
        lines.push("-".repeat(cols_usize));

        if !attached {
            lines.push(truncate_display_line(
                "waiting for session attach (run will start with new-session)",
                cols_usize,
            ));
        } else if let Some(panes) = inspector.capture_all_safe() {
            if panes.is_empty() {
                lines.push(truncate_display_line("no panes captured", cols_usize));
            } else {
                for pane in panes {
                    let focus_marker = if pane.focused { "*" } else { " " };
                    lines.push(truncate_display_line(
                        &format!(
                            "[{focus_marker}] pane {} cursor {}:{}",
                            pane.index,
                            pane.cursor_row.saturating_add(1),
                            pane.cursor_col.saturating_add(1)
                        ),
                        cols_usize,
                    ));
                    for pane_line in pane.screen_text.lines() {
                        lines.push(truncate_display_line(pane_line, cols_usize));
                        if lines.len() >= rows_usize {
                            break;
                        }
                    }
                    if lines.len() >= rows_usize {
                        break;
                    }
                    lines.push(String::new());
                }
            }
        } else {
            lines.push(truncate_display_line(
                "waiting for first screen snapshot",
                cols_usize,
            ));
        }

        if lines.len() > rows_usize {
            lines.truncate(rows_usize);
        }

        self.terminal.paint_lines(&lines)?;
        Ok(())
    }
}

fn truncate_display_line(input: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let mut out = String::new();
    for ch in input.chars().take(max_cols) {
        out.push(ch);
    }
    out
}

pub struct AttachInputRuntime {
    processor: Box<dyn KeyProcessor>,
    host: Arc<dyn HostAdapter>,
    state: AttachInputState,
}

#[derive(Debug, Clone)]
pub struct AttachInputState {
    attached_id: Uuid,
    attached_context_id: Option<Uuid>,
    window_context_ids: Vec<Uuid>,
    scrollback_active: bool,
    scrollback_offset: usize,
}

impl AttachInputState {
    fn select_target(&mut self, session_id: Uuid, context_id: Option<Uuid>) {
        self.attached_id = session_id;
        self.attached_context_id = context_id;
        if let Some(context_id) = context_id
            && !self.window_context_ids.contains(&context_id)
        {
            self.window_context_ids.push(context_id);
        }
        self.scrollback_active = false;
        self.scrollback_offset = 0;
    }
}

#[derive(Default)]
struct PlaybookRenderTraceState {
    enabled: bool,
    marks: std::collections::BTreeMap<String, usize>,
    summaries: Vec<PlaybookRenderSummary>,
    attach_render_buffers: BTreeMap<Uuid, PaneRenderBuffer>,
    /// Presents the traced frames as the attach client does, for their byte counts.
    attach_presenter: bmux_attach_pipeline::frame_presenter::FramePresenter,
}

struct PlaybookRenderRecordContext<'a> {
    client: &'a mut BmuxClient,
    inspector: &'a ScreenInspector,
    session_id: Option<Uuid>,
    attached: bool,
    viewport: (u16, u16),
}

impl PlaybookRenderTraceState {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            marks: std::collections::BTreeMap::new(),
            summaries: Vec::new(),
            attach_render_buffers: BTreeMap::new(),
            attach_presenter: bmux_attach_pipeline::frame_presenter::FramePresenter::new(),
        }
    }

    fn mark(&mut self, id: String) {
        self.marks.insert(id, self.summaries.len());
    }

    async fn record_delta(
        &mut self,
        context: PlaybookRenderRecordContext<'_>,
        before: Option<&[PaneCapture]>,
        after: Option<&[PaneCapture]>,
    ) -> Option<PlaybookRenderSummary> {
        if !self.enabled {
            return None;
        }
        let delta_summary = summarize_playbook_render_delta(before, after);
        let summary = if context.attached {
            match self
                .record_attach_render_trace(
                    context.client,
                    context.inspector,
                    context.session_id,
                    before,
                    after,
                    context.viewport,
                )
                .await
            {
                Ok(Some(summary)) => summary,
                Ok(None) => delta_summary,
                Err(error) => {
                    warn!("failed to collect attach render trace for playbook step: {error:#}");
                    delta_summary
                }
            }
        } else {
            delta_summary
        };
        self.summaries.push(summary.clone());
        Some(summary)
    }

    async fn record_attach_render_trace(
        &mut self,
        client: &mut BmuxClient,
        inspector: &ScreenInspector,
        session_id: Option<Uuid>,
        before: Option<&[PaneCapture]>,
        after: Option<&[PaneCapture]>,
        viewport: (u16, u16),
    ) -> Result<Option<PlaybookRenderSummary>> {
        let Some(session_id) = session_id else {
            return Ok(None);
        };
        let layout = client
            .attach_layout(session_id)
            .await
            .map_err(|error| bmux_error::err!("attach layout for render trace failed: {error}"))?;
        inspector.sync_attach_render_buffers(&layout, &mut self.attach_render_buffers);
        let damage = frame_damage_from_render_delta(&layout, before, after);
        if damage.is_empty() {
            return Ok(None);
        }
        let damage_stats = damage.stats();
        let mut trace = AttachRenderTrace::new();
        let buffers = &mut self.attach_render_buffers;
        let trace_ref = &mut trace;
        let frame = self.attach_presenter.present(
            &bmux_attach_pipeline::frame_presenter::FrameSpec {
                full: damage.is_full_frame(),
                size: viewport,
                margins: false,
                host: true,
            },
            |canvas| {
                let rendered = render_attach_scene_with_stats_and_trace(
                    canvas,
                    &layout.scene,
                    &layout.panes,
                    buffers,
                    &damage,
                    0,
                    0,
                    // Playbook render facts capture live pane content.
                    &bmux_attach_pipeline::PaneScrollbackViews::new(),
                    layout.zoomed,
                    viewport,
                    &RuntimeAppearance::default(),
                    DamageCoalescingPolicy::default(),
                    &[],
                    Some(trace_ref),
                )?;
                canvas.set_cursor(rendered.0);
                Ok::<_, bmux_error::Error>(rendered)
            },
        )?;
        let (_, stats) = frame.result;
        let bytes = match frame.presented {
            bmux_attach_pipeline::frame_presenter::Presented::Frame(bytes) => bytes,
            bmux_attach_pipeline::frame_presenter::Presented::Unchanged => Vec::new(),
            bmux_attach_pipeline::frame_presenter::Presented::Unsupported(reason) => {
                bmux_error::bail!("traced attach frame cannot be presented: {reason}")
            }
        };
        let facts = PlaybookAttachRenderFrameFacts {
            scene_render: stats,
            frame_bytes: bytes.len(),
            damage_rects: damage_stats.rect_count,
            damage_area_cells: damage_stats.rect_area_cells,
            full_surface_fallbacks: damage_stats.full_surface_count,
            full_frame_fallback: damage.is_full_frame(),
            status_rendered: false,
            overlay_rendered: damage.overlay_damaged() && !damage.is_full_frame(),
        };
        let surface_panes = trace_surface_pane_indexes(&layout);
        Ok(Some(summarize_attach_render_trace(
            &trace,
            &facts,
            &surface_panes,
        )))
    }

    fn assert_since(
        &self,
        since: &str,
        assertion: &RenderAssertion,
    ) -> Result<PlaybookRenderSummary> {
        let Some(start) = self.marks.get(since).copied() else {
            bail!("assert-render: unknown render mark '{since}'");
        };
        let summary = aggregate_render_summaries(&self.summaries[start..]);
        validate_render_assertion(since, &summary, assertion)?;
        Ok(summary)
    }
}

fn handle_render_trace_step(
    step: &Step,
    trace_state: &mut PlaybookRenderTraceState,
    trace_enabled: bool,
) -> Option<(StepStatus, Option<String>, Option<String>)> {
    match &step.action {
        Action::RenderMark { id } => {
            trace_state.mark(id.clone());
            Some((
                StepStatus::Pass,
                Some(format!("render mark '{id}' set")),
                None,
            ))
        }
        Action::AssertRender { since, assertion } => {
            if !trace_enabled {
                let message = "assert-render requires @render-trace true".to_string();
                return Some((StepStatus::Fail, Some(message.clone()), Some(message)));
            }
            match trace_state.assert_since(since, assertion) {
                Ok(summary) => Some((
                    StepStatus::Pass,
                    Some(format!(
                        "render assertion passed since '{since}': frames={} rows={} cells={}",
                        summary.frames, summary.rows_emitted, summary.cells_emitted
                    )),
                    None,
                )),
                Err(error) => {
                    let message = error.to_string();
                    Some((StepStatus::Fail, Some(message.clone()), Some(message)))
                }
            }
        }
        _ => None,
    }
}

fn trace_surface_pane_indexes(layout: &AttachLayoutState) -> BTreeMap<usize, u32> {
    layout
        .scene
        .surfaces
        .iter()
        .enumerate()
        .filter_map(|(surface_index, surface)| {
            let pane_id = surface.pane_id?;
            let pane_index = layout
                .panes
                .iter()
                .find(|pane| pane.id == pane_id)
                .map(|pane| pane.index)?;
            Some((surface_index, pane_index))
        })
        .collect()
}

fn frame_damage_from_render_delta(
    layout: &AttachLayoutState,
    before: Option<&[PaneCapture]>,
    after: Option<&[PaneCapture]>,
) -> FrameDamage {
    let Some(after) = after else {
        return FrameDamage::default();
    };
    if before.is_none_or(|panes| panes.len() != after.len()) {
        return FrameDamage::full_frame();
    }
    let before_by_index = before
        .unwrap_or_default()
        .iter()
        .map(|pane| (pane.index, pane))
        .collect::<BTreeMap<_, _>>();
    let pane_ids_by_index = layout
        .panes
        .iter()
        .map(|pane| (pane.index, pane.id))
        .collect::<BTreeMap<_, _>>();
    let mut damage = FrameDamage::default();
    for pane in after {
        let Some(previous) = before_by_index.get(&pane.index) else {
            return FrameDamage::full_frame();
        };
        let Some(pane_id) = pane_ids_by_index.get(&pane.index).copied() else {
            continue;
        };
        let (rows, _, _, _) =
            changed_render_rows(pane.index, &previous.screen_text, &pane.screen_text);
        // As a live client does for pane output: the pane's content changed, and its grid says
        // which rows.
        if rows > 0 {
            damage.mark_content_surface(pane_id);
        }
    }
    damage
}

fn summarize_playbook_render_delta(
    before: Option<&[PaneCapture]>,
    after: Option<&[PaneCapture]>,
) -> PlaybookRenderSummary {
    let mut summary = PlaybookRenderSummary::default();
    let Some(after) = after else {
        return summary;
    };
    let before_by_index = before
        .unwrap_or_default()
        .iter()
        .map(|pane| (pane.index, pane))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut full_frame = before.is_none_or(|panes| panes.len() != after.len());
    let mut trace_ops = Vec::new();
    for pane in after {
        let Some(previous) = before_by_index.get(&pane.index) else {
            full_frame = true;
            let (changed_rows, changed_segments) = new_pane_render_rows(pane);
            summary.rows_emitted = summary
                .rows_emitted
                .saturating_add(u64::try_from(changed_rows.len()).unwrap_or(u64::MAX));
            summary.row_segments_emitted = summary
                .row_segments_emitted
                .saturating_add(u64::try_from(changed_segments.len()).unwrap_or(u64::MAX));
            summary.cells_emitted = summary.cells_emitted.saturating_add(
                changed_segments
                    .iter()
                    .map(|segment| u64::from(segment.cells))
                    .sum(),
            );
            trace_ops.extend(changed_segments.iter().map(render_segment_ref_to_trace_op));
            summary.emitted_rows.extend(changed_rows);
            summary.emitted_row_segments.extend(changed_segments);
            continue;
        };
        let (rows, cells, emitted_rows, emitted_segments) =
            changed_render_rows(pane.index, &previous.screen_text, &pane.screen_text);
        summary.rows_emitted = summary.rows_emitted.saturating_add(rows);
        summary.row_segments_emitted = summary
            .row_segments_emitted
            .saturating_add(u64::try_from(emitted_segments.len()).unwrap_or(u64::MAX));
        summary.cells_emitted = summary.cells_emitted.saturating_add(cells);
        trace_ops.extend(emitted_segments.iter().map(render_segment_ref_to_trace_op));
        summary.emitted_rows.extend(emitted_rows);
        summary.emitted_row_segments.extend(emitted_segments);
    }
    if summary.rows_emitted > 0 || full_frame {
        summary.frames = 1;
        summary.damage_rects = summary.rows_emitted.max(u64::from(full_frame));
        summary.damage_area_cells = summary.cells_emitted;
        summary.frame_bytes = summary.cells_emitted;
    }
    if full_frame && summary.frames > 0 {
        summary.full_frame_frames = 1;
        summary.trace_ops.push(PlaybookRenderTraceOp::FullFrame);
    }
    summary.trace_ops.extend(trace_ops);
    summary
}

const fn render_segment_ref_to_trace_op(
    segment: &PlaybookRenderRowSegmentRef,
) -> PlaybookRenderTraceOp {
    PlaybookRenderTraceOp::PaneRowSegment {
        pane: segment.pane,
        row: segment.row,
        start_col: segment.start_col,
        cells: segment.cells,
    }
}

#[derive(Debug, Clone, Default)]
pub struct PlaybookAttachRenderFrameFacts {
    pub scene_render: AttachSceneRenderStats,
    pub frame_bytes: usize,
    pub damage_rects: usize,
    pub damage_area_cells: u64,
    pub full_surface_fallbacks: usize,
    pub full_frame_fallback: bool,
    pub status_rendered: bool,
    pub overlay_rendered: bool,
}

#[must_use]
pub fn summarize_attach_render_trace(
    trace: &AttachRenderTrace,
    facts: &PlaybookAttachRenderFrameFacts,
    surface_pane_indexes: &BTreeMap<usize, u32>,
) -> PlaybookRenderSummary {
    let stats = &facts.scene_render;
    let mut summary = PlaybookRenderSummary {
        frames: u64::from(attach_render_facts_has_frame(trace, facts)),
        full_frame_frames: u64::from(facts.full_frame_fallback || stats.full_frame),
        full_surface_fallbacks: u64::try_from(facts.full_surface_fallbacks).unwrap_or(u64::MAX),
        damage_rects: u64::try_from(facts.damage_rects).unwrap_or(u64::MAX),
        damage_area_cells: facts.damage_area_cells,
        rows_emitted: stats.pane_rows_emitted,
        // The renderer draws whole rows (the host's terminal writes the cells that change).
        row_segments_emitted: stats.pane_rows_emitted,
        cells_emitted: stats.pane_cells_emitted,
        frame_bytes: u64::try_from(facts.frame_bytes).unwrap_or(u64::MAX),
        status_rendered_frames: u64::from(facts.status_rendered),
        overlay_rendered_frames: u64::from(facts.overlay_rendered),
        terminal_graphic_transmits: stats.terminal_graphic_transmits,
        terminal_graphic_places: stats.terminal_graphic_places,
        terminal_graphic_deletes: stats.terminal_graphic_deletes,
        terminal_graphic_bytes: stats.terminal_graphic_bytes,
        retained_scene_calls: stats.retained_scene_calls,
        retained_scene_items: stats.retained_scene_items,
        retained_scene_diff_items: stats.retained_scene_diff_items,
        retained_scene_output_items: stats.retained_scene_output_items,
        retained_scene_graphic_items: stats.retained_scene_graphic_items,
        retained_scene_output_graphic_items: stats.retained_scene_output_graphic_items,
        retained_scene_added_items: stats.retained_scene_added_items,
        retained_scene_changed_items: stats.retained_scene_changed_items,
        retained_scene_removed_items: stats.retained_scene_removed_items,
        retained_scene_unchanged_items: stats.retained_scene_unchanged_items,
        retained_scene_update_cells: stats.retained_scene_update_cells,
        retained_scene_stale_cleanup_cells: stats.retained_scene_stale_cleanup_cells,
        retained_scene_content_replay_cells: stats.retained_scene_content_replay_cells,
        retained_scene_full_surface_fallbacks: stats.retained_scene_full_surface_fallbacks,
        ..PlaybookRenderSummary::default()
    };
    if facts.full_frame_fallback || stats.full_frame {
        summary.trace_ops.push(PlaybookRenderTraceOp::FullFrame);
    }
    for op in trace.ops() {
        record_attach_trace_op(&mut summary, *op, surface_pane_indexes);
    }
    summary
}

fn attach_render_facts_has_frame(
    trace: &AttachRenderTrace,
    facts: &PlaybookAttachRenderFrameFacts,
) -> bool {
    facts.frame_bytes > 0
        || facts.full_frame_fallback
        || facts.status_rendered
        || facts.overlay_rendered
        || facts.scene_render.full_frame
        || facts.scene_render.pane_rows_examined > 0
        || facts.scene_render.extension_render_calls > 0
        || !trace.ops().is_empty()
}

fn record_attach_trace_op(
    summary: &mut PlaybookRenderSummary,
    op: AttachTraceOp,
    surface_pane_indexes: &BTreeMap<usize, u32>,
) {
    let trace_op = match op {
        AttachTraceOp::ClearRow { row, cells } => PlaybookRenderTraceOp::ClearRow { row, cells },
        AttachTraceOp::PaneRowFull {
            surface_index,
            row,
            cells,
        } => record_attach_trace_pane_row_full(
            summary,
            surface_pane_indexes,
            surface_index,
            row,
            cells,
        ),
        AttachTraceOp::PaneRowCacheSkip { surface_index, row } => {
            PlaybookRenderTraceOp::PaneRowCacheSkip {
                pane: trace_surface_pane(surface_pane_indexes, surface_index),
                row,
            }
        }
        AttachTraceOp::PaneRowsSyncDeferred {
            surface_index,
            rows,
        } => PlaybookRenderTraceOp::PaneRowsSyncDeferred {
            pane: trace_surface_pane(surface_pane_indexes, surface_index),
            rows,
        },
        AttachTraceOp::ExtensionOps {
            surface_index,
            regions,
            full_surface,
        } => PlaybookRenderTraceOp::ExtensionOps {
            surface: trace_surface_index(surface_index),
            regions,
            full_surface,
        },
        AttachTraceOp::StatusLine { .. } => {
            summary.status_rendered_frames = 1;
            PlaybookRenderTraceOp::StatusLine
        }
        AttachTraceOp::HelpOverlay { .. } => {
            summary.overlay_rendered_frames = 1;
            PlaybookRenderTraceOp::HelpOverlay
        }
        AttachTraceOp::PromptOverlay { .. } => {
            summary.overlay_rendered_frames = 1;
            PlaybookRenderTraceOp::PromptOverlay
        }
        AttachTraceOp::DamageOverlay { rects, cells } => {
            summary.overlay_rendered_frames = 1;
            PlaybookRenderTraceOp::DamageOverlay { rects, cells }
        }
        AttachTraceOp::VacatedCellsCleared {
            surface_index,
            regions,
            cells,
        } => PlaybookRenderTraceOp::VacatedCellsCleared {
            surface: trace_surface_index(surface_index),
            regions,
            cells,
        },
        AttachTraceOp::Cursor {
            surface_index,
            visible,
        } => PlaybookRenderTraceOp::Cursor {
            pane: trace_surface_pane(surface_pane_indexes, surface_index),
            visible,
        },
    };
    summary.trace_ops.push(trace_op);
}

fn record_attach_trace_pane_row_full(
    summary: &mut PlaybookRenderSummary,
    surface_pane_indexes: &BTreeMap<usize, u32>,
    surface_index: usize,
    row: u16,
    cells: u16,
) -> PlaybookRenderTraceOp {
    let pane = trace_surface_pane(surface_pane_indexes, surface_index);
    summary
        .emitted_rows
        .push(PlaybookRenderRowRef { pane, row });
    summary
        .emitted_row_segments
        .push(PlaybookRenderRowSegmentRef {
            pane,
            row,
            start_col: 0,
            cells,
        });
    PlaybookRenderTraceOp::PaneRowFull { pane, row, cells }
}

fn trace_surface_pane(surface_pane_indexes: &BTreeMap<usize, u32>, surface_index: usize) -> u32 {
    surface_pane_indexes
        .get(&surface_index)
        .copied()
        .unwrap_or_else(|| trace_surface_index(surface_index))
}

fn trace_surface_index(surface_index: usize) -> u32 {
    u32::try_from(surface_index).unwrap_or(u32::MAX)
}

fn new_pane_render_rows(
    pane: &PaneCapture,
) -> (Vec<PlaybookRenderRowRef>, Vec<PlaybookRenderRowSegmentRef>) {
    pane.screen_text
        .lines()
        .enumerate()
        .map(|(row, line)| {
            let row = u16::try_from(row).unwrap_or(u16::MAX);
            (
                PlaybookRenderRowRef {
                    pane: pane.index,
                    row,
                },
                PlaybookRenderRowSegmentRef {
                    pane: pane.index,
                    row,
                    start_col: 0,
                    cells: u16::try_from(line.len()).unwrap_or(u16::MAX),
                },
            )
        })
        .unzip()
}

fn changed_render_rows(
    pane_index: u32,
    before: &str,
    after: &str,
) -> (
    u64,
    u64,
    Vec<PlaybookRenderRowRef>,
    Vec<PlaybookRenderRowSegmentRef>,
) {
    let before_lines = before.lines().collect::<Vec<_>>();
    let after_lines = after.lines().collect::<Vec<_>>();
    let max_len = before_lines.len().max(after_lines.len());
    let mut rows = 0_u64;
    let mut cells = 0_u64;
    let mut emitted_rows = Vec::new();
    let mut emitted_segments = Vec::new();
    for index in 0..max_len {
        let before_line = before_lines.get(index).copied().unwrap_or_default();
        let after_line = after_lines.get(index).copied().unwrap_or_default();
        if before_line != after_line {
            let segment = changed_render_row_segment(pane_index, index, before_line, after_line);
            rows = rows.saturating_add(1);
            cells = cells.saturating_add(u64::from(segment.cells));
            emitted_rows.push(PlaybookRenderRowRef {
                pane: pane_index,
                row: u16::try_from(index).unwrap_or(u16::MAX),
            });
            emitted_segments.push(segment);
        }
    }
    (rows, cells, emitted_rows, emitted_segments)
}

fn changed_render_row_segment(
    pane_index: u32,
    row: usize,
    before: &str,
    after: &str,
) -> PlaybookRenderRowSegmentRef {
    let before_bytes = before.as_bytes();
    let after_bytes = after.as_bytes();
    let min_len = before_bytes.len().min(after_bytes.len());
    let start_col = before_bytes
        .iter()
        .zip(after_bytes.iter())
        .take_while(|(before, after)| before == after)
        .count();
    let suffix = before_bytes[start_col..]
        .iter()
        .rev()
        .zip(after_bytes[start_col..].iter().rev())
        .take(min_len.saturating_sub(start_col))
        .take_while(|(before, after)| before == after)
        .count();
    let changed_extent = before_bytes
        .len()
        .max(after_bytes.len())
        .saturating_sub(start_col)
        .saturating_sub(suffix);
    PlaybookRenderRowSegmentRef {
        pane: pane_index,
        row: u16::try_from(row).unwrap_or(u16::MAX),
        start_col: u16::try_from(start_col).unwrap_or(u16::MAX),
        cells: u16::try_from(changed_extent).unwrap_or(u16::MAX),
    }
}

fn aggregate_render_summaries(summaries: &[PlaybookRenderSummary]) -> PlaybookRenderSummary {
    summaries
        .iter()
        .fold(PlaybookRenderSummary::default(), |mut acc, summary| {
            acc.frames = acc.frames.saturating_add(summary.frames);
            acc.full_frame_frames = acc
                .full_frame_frames
                .saturating_add(summary.full_frame_frames);
            acc.full_surface_fallbacks = acc
                .full_surface_fallbacks
                .saturating_add(summary.full_surface_fallbacks);
            acc.damage_rects = acc.damage_rects.saturating_add(summary.damage_rects);
            acc.damage_area_cells = acc
                .damage_area_cells
                .saturating_add(summary.damage_area_cells);
            acc.rows_emitted = acc.rows_emitted.saturating_add(summary.rows_emitted);
            acc.row_segments_emitted = acc
                .row_segments_emitted
                .saturating_add(summary.row_segments_emitted);
            acc.cells_emitted = acc.cells_emitted.saturating_add(summary.cells_emitted);
            acc.frame_bytes = acc.frame_bytes.saturating_add(summary.frame_bytes);
            acc.status_rendered_frames = acc
                .status_rendered_frames
                .saturating_add(summary.status_rendered_frames);
            acc.overlay_rendered_frames = acc
                .overlay_rendered_frames
                .saturating_add(summary.overlay_rendered_frames);
            acc.terminal_graphic_transmits = acc
                .terminal_graphic_transmits
                .saturating_add(summary.terminal_graphic_transmits);
            acc.terminal_graphic_places = acc
                .terminal_graphic_places
                .saturating_add(summary.terminal_graphic_places);
            acc.terminal_graphic_deletes = acc
                .terminal_graphic_deletes
                .saturating_add(summary.terminal_graphic_deletes);
            acc.terminal_graphic_bytes = acc
                .terminal_graphic_bytes
                .saturating_add(summary.terminal_graphic_bytes);
            acc.retained_scene_calls = acc
                .retained_scene_calls
                .saturating_add(summary.retained_scene_calls);
            acc.retained_scene_items = acc
                .retained_scene_items
                .saturating_add(summary.retained_scene_items);
            acc.retained_scene_diff_items = acc
                .retained_scene_diff_items
                .saturating_add(summary.retained_scene_diff_items);
            acc.retained_scene_output_items = acc
                .retained_scene_output_items
                .saturating_add(summary.retained_scene_output_items);
            acc.retained_scene_graphic_items = acc
                .retained_scene_graphic_items
                .saturating_add(summary.retained_scene_graphic_items);
            acc.retained_scene_output_graphic_items = acc
                .retained_scene_output_graphic_items
                .saturating_add(summary.retained_scene_output_graphic_items);
            acc.retained_scene_added_items = acc
                .retained_scene_added_items
                .saturating_add(summary.retained_scene_added_items);
            acc.retained_scene_changed_items = acc
                .retained_scene_changed_items
                .saturating_add(summary.retained_scene_changed_items);
            acc.retained_scene_removed_items = acc
                .retained_scene_removed_items
                .saturating_add(summary.retained_scene_removed_items);
            acc.retained_scene_unchanged_items = acc
                .retained_scene_unchanged_items
                .saturating_add(summary.retained_scene_unchanged_items);
            acc.retained_scene_update_cells = acc
                .retained_scene_update_cells
                .saturating_add(summary.retained_scene_update_cells);
            acc.retained_scene_stale_cleanup_cells = acc
                .retained_scene_stale_cleanup_cells
                .saturating_add(summary.retained_scene_stale_cleanup_cells);
            acc.retained_scene_content_replay_cells = acc
                .retained_scene_content_replay_cells
                .saturating_add(summary.retained_scene_content_replay_cells);
            acc.retained_scene_full_surface_fallbacks = acc
                .retained_scene_full_surface_fallbacks
                .saturating_add(summary.retained_scene_full_surface_fallbacks);
            acc.emitted_rows
                .extend(summary.emitted_rows.iter().copied());
            acc.emitted_row_segments
                .extend(summary.emitted_row_segments.iter().copied());
            acc.trace_ops.extend(summary.trace_ops.iter().copied());
            acc
        })
}

fn validate_render_assertion(
    since: &str,
    summary: &PlaybookRenderSummary,
    assertion: &RenderAssertion,
) -> Result<()> {
    macro_rules! assert_max {
        ($field:ident, $actual:expr) => {
            if let Some(max) = assertion.$field
                && $actual > max
            {
                bail!(
                    "assert-render since='{since}': {} expected <= {}, got {}",
                    stringify!($field),
                    max,
                    $actual
                );
            }
        };
    }
    if let Some(min) = assertion.min_frames
        && summary.frames < min
    {
        bail!(
            "assert-render since='{since}': min_frames expected >= {min}, got {}",
            summary.frames
        );
    }
    assert_max!(max_frames, summary.frames);
    assert_max!(max_full_frame_frames, summary.full_frame_frames);
    assert_max!(max_full_surface_fallbacks, summary.full_surface_fallbacks);
    assert_max!(max_damage_rects, summary.damage_rects);
    assert_max!(max_damage_area_cells, summary.damage_area_cells);
    assert_max!(max_rows_emitted, summary.rows_emitted);
    assert_max!(max_row_segments_emitted, summary.row_segments_emitted);
    assert_max!(max_cells_emitted, summary.cells_emitted);
    assert_max!(max_frame_bytes, summary.frame_bytes);
    if let Some(expected) = assertion.full_frame {
        let actual = summary.full_frame_frames > 0;
        if actual != expected {
            bail!("assert-render since='{since}': full_frame expected {expected}, got {actual}");
        }
    }
    if let Some(expected) = assertion.status_rendered {
        let actual = summary.status_rendered_frames > 0;
        if actual != expected {
            bail!(
                "assert-render since='{since}': status_rendered expected {expected}, got {actual}"
            );
        }
    }
    if let Some(expected) = assertion.overlay_rendered {
        let actual = summary.overlay_rendered_frames > 0;
        if actual != expected {
            bail!(
                "assert-render since='{since}': overlay_rendered expected {expected}, got {actual}"
            );
        }
    }
    if let Some(expected) = assertion.expected_emitted_rows.as_deref()
        && summary.emitted_rows != expected
    {
        bail!(
            "assert-render since='{since}': expected_emitted_rows expected {}, got {}",
            super::types::render_row_refs_to_dsl(expected),
            super::types::render_row_refs_to_dsl(&summary.emitted_rows)
        );
    }
    if let Some(expected) = assertion.expected_emitted_row_segments.as_deref()
        && summary.emitted_row_segments != expected
    {
        bail!(
            "assert-render since='{since}': expected_emitted_row_segments expected {}, got {}",
            super::types::render_row_segment_refs_to_dsl(expected),
            super::types::render_row_segment_refs_to_dsl(&summary.emitted_row_segments)
        );
    }
    if let Some(expected) = assertion.expected_trace_ops.as_deref()
        && summary.trace_ops != expected
    {
        bail!(
            "assert-render since='{since}': expected_trace_ops expected {}, got {}",
            super::types::render_trace_ops_to_dsl(expected),
            super::types::render_trace_ops_to_dsl(&summary.trace_ops)
        );
    }
    Ok(())
}

impl AttachInputRuntime {
    fn select_attachment(&mut self, attach_info: &bmux_client::AttachOpenInfo) -> Result<()> {
        self.state
            .select_target(attach_info.session_id, attach_info.context_id);
        self.processor.set_scroll_mode(false)?;
        Ok(())
    }

    /// # Errors
    /// The host's keymap is not available.
    pub fn new(
        attach_info: bmux_client::AttachOpenInfo,
        host: Arc<dyn HostAdapter>,
    ) -> Result<Self> {
        let mut config = BmuxConfig::default();
        "normal".clone_into(&mut config.keybindings.initial_mode);
        Ok(Self {
            processor: host.key_processor(&config)?,
            host,
            state: AttachInputState {
                attached_id: attach_info.session_id,
                attached_context_id: attach_info.context_id,
                window_context_ids: attach_info.context_id.into_iter().collect(),
                scrollback_active: false,
                scrollback_offset: 0,
            },
        })
    }
}

async fn switch_window_by_id_playbook(client: &mut BmuxClient, id: Uuid) -> bmux_error::Result<()> {
    tabs_commands::client::switch_tab(client, id.to_string())
        .await
        .map_err(|error| bmux_error::err!("switch-tab transport failed: {error}"))?
        .map_err(|error| bmux_error::err!("switch-tab failed: {error:?}"))?;
    Ok(())
}

#[derive(Debug, Clone, Copy, Default)]
struct PlaybookWindowCycleTiming {
    known_contexts: bool,
    resolve_us: u128,
    invoke_us: u128,
    fallback_us: u128,
    total_us: u128,
}

async fn cycle_window_playbook(client: &mut BmuxClient, reverse: bool) -> bmux_error::Result<()> {
    let contexts = list_contexts_playbook(client).await?;
    if contexts.len() < 2 {
        return Err(bmux_error::err!("no alternate window available"));
    }
    let current_context = current_context_playbook(client).await?;
    let current_index = current_context
        .and_then(|current| contexts.iter().position(|context| context.id == current.id))
        .unwrap_or(0);
    let target_index = if reverse {
        (current_index + contexts.len() - 1) % contexts.len()
    } else {
        (current_index + 1) % contexts.len()
    };
    switch_window_by_id_playbook(client, contexts[target_index].id).await
}

async fn cycle_known_window_playbook(
    client: &mut BmuxClient,
    runtime: &AttachInputRuntime,
    reverse: bool,
) -> bmux_error::Result<(Uuid, PlaybookWindowCycleTiming)> {
    let total_started = Instant::now();
    let contexts = &runtime.state.window_context_ids;
    if contexts.len() < 2 {
        let fallback_started = Instant::now();
        cycle_window_playbook(client, reverse).await?;
        let context_id = current_context_playbook(client)
            .await?
            .map(|context| context.id)
            .ok_or_else(|| bmux_error::err!("current context unavailable after window switch"))?;
        return Ok((
            context_id,
            PlaybookWindowCycleTiming {
                fallback_us: fallback_started.elapsed().as_micros(),
                total_us: total_started.elapsed().as_micros(),
                ..PlaybookWindowCycleTiming::default()
            },
        ));
    }
    let resolve_started = Instant::now();
    let current_index = runtime
        .state
        .attached_context_id
        .and_then(|current| contexts.iter().position(|context| *context == current))
        .unwrap_or(0);
    let target_index = if reverse {
        (current_index + contexts.len() - 1) % contexts.len()
    } else {
        (current_index + 1) % contexts.len()
    };
    let target_id = contexts[target_index];
    let resolve_us = resolve_started.elapsed().as_micros();
    let invoke_started = Instant::now();
    switch_window_by_id_playbook(client, target_id).await?;
    Ok((
        target_id,
        PlaybookWindowCycleTiming {
            known_contexts: true,
            resolve_us,
            invoke_us: invoke_started.elapsed().as_micros(),
            total_us: total_started.elapsed().as_micros(),
            ..PlaybookWindowCycleTiming::default()
        },
    ))
}

async fn goto_known_window_playbook(
    client: &mut BmuxClient,
    runtime: &AttachInputRuntime,
    args: &[String],
) -> bmux_error::Result<(Uuid, PlaybookWindowCycleTiming)> {
    let total_started = Instant::now();
    let target_index = args
        .first()
        .ok_or_else(|| bmux_error::err!("goto-tab requires an index argument"))?
        .parse::<usize>()
        .map_err(|error| bmux_error::err!("invalid goto-tab index: {error}"))?
        .checked_sub(1)
        .ok_or_else(|| bmux_error::err!("goto-tab index must be at least 1"))?;
    let contexts = &runtime.state.window_context_ids;
    if contexts.is_empty() {
        return Err(bmux_error::err!("known window context list is empty"));
    }
    let resolve_started = Instant::now();
    let Some(target_id) = contexts.get(target_index).copied() else {
        return Err(bmux_error::err!(
            "goto-tab index {} is out of range for {} known windows",
            target_index + 1,
            contexts.len()
        ));
    };
    let resolve_us = resolve_started.elapsed().as_micros();
    let invoke_started = Instant::now();
    switch_window_by_id_playbook(client, target_id).await?;
    Ok((
        target_id,
        PlaybookWindowCycleTiming {
            known_contexts: true,
            resolve_us,
            invoke_us: invoke_started.elapsed().as_micros(),
            total_us: total_started.elapsed().as_micros(),
            ..PlaybookWindowCycleTiming::default()
        },
    ))
}

async fn run_known_attach_plugin_command_playbook(
    client: &mut BmuxClient,
    plugin_id: &str,
    command_name: &str,
    args: &[String],
) -> bmux_error::Result<Option<PluginCliCommandResponse>> {
    if plugin_id != "bmux.tabs" {
        return Ok(None);
    }
    match command_name {
        "new-tab" => {
            let name = args.first().cloned();
            tabs_commands::client::new_tab(client, name)
                .await
                .map_err(|error| bmux_error::err!("new-tab transport failed: {error}"))?
                .map_err(|error| bmux_error::err!("new-tab failed: {error:?}"))?;
            Ok(Some(PluginCliCommandResponse::new(0)))
        }
        "next-tab" => {
            cycle_window_playbook(client, false).await?;
            Ok(Some(PluginCliCommandResponse::new(0)))
        }
        "prev-tab" => {
            cycle_window_playbook(client, true).await?;
            Ok(Some(PluginCliCommandResponse::new(0)))
        }
        _ => Ok(None),
    }
}

/// Invoke a `sessions-commands` typed operation on a [`BmuxClient`].
async fn invoke_sessions_command_bmux<Req, Resp>(
    client: &mut BmuxClient,
    operation: &str,
    args: &Req,
) -> bmux_error::Result<Resp>
where
    Req: serde::Serialize + Sync,
    Resp: serde::de::DeserializeOwned,
{
    let payload = bmux_plugin_sdk::encode_service_message(args)
        .map_err(|error| bmux_error::err!("encoding {operation}: {error}"))?;
    let response_bytes = client
        .invoke_service_raw(
            sessions_commands::client::KillSessionEndpoint::CAPABILITY.as_str(),
            bmux_ipc::InvokeServiceKind::Command,
            sessions_commands::INTERFACE_ID.as_str(),
            operation,
            payload,
        )
        .await
        .map_err(|e| bmux_error::err!("client invoke_service_raw failed: {e}"))?;
    bmux_plugin_sdk::decode_service_message::<Resp>(&response_bytes)
        .map_err(|error| bmux_error::err!("decoding {operation} response: {error}"))
}

async fn current_context_playbook(
    client: &mut BmuxClient,
) -> bmux_error::Result<Option<bmux_contexts_plugin_api::contexts_state::ContextSummary>> {
    contexts_state::client::current_context(client)
        .await
        .map_err(|error| bmux_error::err!("current-context failed: {error}"))
}

async fn list_contexts_playbook(
    client: &mut BmuxClient,
) -> bmux_error::Result<Vec<bmux_contexts_plugin_api::contexts_state::ContextSummary>> {
    contexts_state::client::list_contexts(client)
        .await
        .map_err(|error| bmux_error::err!("list-contexts failed: {error}"))
}

async fn retarget_attach_to_current_context_playbook(
    client: &mut BmuxClient,
    inspector: &ScreenInspector,
    runtime: &mut AttachInputRuntime,
    plugin_id: Option<&str>,
    command_name: Option<&str>,
) -> bmux_error::Result<()> {
    let current_started = Instant::now();
    let Some(context) = current_context_playbook(client).await? else {
        return Ok(());
    };
    let current_context_us = current_started.elapsed().as_micros();
    retarget_attach_to_context_playbook(
        client,
        inspector,
        runtime,
        context.id,
        current_context_us,
        plugin_id,
        command_name,
    )
    .await
}

pub async fn retarget_attach_to_context_playbook(
    client: &mut BmuxClient,
    inspector: &ScreenInspector,
    runtime: &mut AttachInputRuntime,
    context_id: Uuid,
    current_context_us: u128,
    plugin_id: Option<&str>,
    command_name: Option<&str>,
) -> bmux_error::Result<()> {
    let total_started = Instant::now();
    let from_session_id = runtime.state.attached_id;
    let (cols, rows) = inspector.viewport_size();
    let attach_info = client
        .retarget_attach_context(context_id, cols, rows)
        .await
        .map_err(|e| bmux_error::err!("attach context retarget failed: {e}"))?;
    let retarget_service_us = total_started.elapsed().as_micros();
    runtime.state.attached_id = attach_info.session_id;
    runtime.state.attached_context_id = attach_info.context_id;
    emit_attach_phase_timing(&serde_json::json!({
        "phase": "attach.retarget_context",
        "plugin_id": plugin_id,
        "command_name": command_name,
        "from_session_id": from_session_id,
        "to_context_id": context_id,
        "selected_context_id": attach_info.context_id,
        "selected_session_id": attach_info.session_id,
        "current_context_us": current_context_us,
        "retarget_service_us": retarget_service_us,
        "grant_us": 0_u128,
        "open_us": retarget_service_us,
        "viewport_us": 0_u128,
        "total_us": total_started.elapsed().as_micros(),
    }));
    Ok(())
}

struct PlaybookPluginCommandExecution {
    response: PluginCliCommandResponse,
    selected_context_id: Option<Uuid>,
}

async fn run_plugin_command_pipeline_playbook(
    client: &mut BmuxClient,
    plugin_id: &str,
    command_name: &str,
    args: Vec<String>,
) -> bmux_error::Result<PlaybookPluginCommandExecution> {
    let started_at = Instant::now();
    let request =
        PluginCliCommandRequest::new(plugin_id.to_string(), command_name.to_string(), args);
    let payload = bmux_plugin_sdk::encode_service_message(&request)
        .context("failed encoding plugin command pipeline request")?;
    let pipeline = bmux_ipc::ServicePipelineRequest {
        inputs: std::collections::BTreeMap::new(),
        steps: vec![bmux_ipc::ServicePipelineStep {
            capability: bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY.to_string(),
            kind: InvokeServiceKind::Command,
            interface_id: bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1.to_string(),
            operation: bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1.to_string(),
            payload: bmux_ipc::ServicePipelinePayload::Encoded { payload },
        }],
    };
    let results = client
        .invoke_service_pipeline_raw(pipeline)
        .await
        .map_err(|e| bmux_error::err!("plugin command pipeline failed: {e}"))?;
    let result = results
        .first()
        .ok_or_else(|| bmux_error::err!("plugin command pipeline returned no results"))?;
    let response = bmux_plugin_sdk::decode_service_message(&result.payload)
        .context("failed decoding plugin command pipeline response")?;
    let selected_context_id = result
        .metadata
        .get(SELECTED_CONTEXT_METADATA_KEY)
        .and_then(serde_json::Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok());
    emit_attach_phase_timing(&serde_json::json!({
        "phase": "attach.plugin_command_pipeline",
        "plugin_id": plugin_id,
        "command_name": command_name,
        "selected_context_id": selected_context_id,
        "total_us": started_at.elapsed().as_micros(),
    }));
    Ok(PlaybookPluginCommandExecution {
        response,
        selected_context_id,
    })
}

async fn run_plugin_command_playbook(
    client: &mut BmuxClient,
    plugin_id: &str,
    command_name: &str,
    args: Vec<String>,
) -> bmux_error::Result<PlaybookPluginCommandExecution> {
    if let Some(response) =
        run_known_attach_plugin_command_playbook(client, plugin_id, command_name, &args).await?
    {
        return Ok(PlaybookPluginCommandExecution {
            response,
            selected_context_id: None,
        });
    }
    let request =
        PluginCliCommandRequest::new(plugin_id.to_string(), command_name.to_string(), args);
    let payload = bmux_plugin_sdk::encode_service_message(&request)
        .context("failed encoding plugin command request")?;
    let response_payload = client
        .invoke_service_raw(
            "bmux.commands",
            InvokeServiceKind::Command,
            "cli-command/v1",
            "run_plugin",
            payload,
        )
        .await
        .map_err(|e| bmux_error::err!("plugin command bridge failed: {e}"))?;
    let response = bmux_plugin_sdk::decode_service_message(&response_payload)
        .context("failed decoding plugin command response")?;
    Ok(PlaybookPluginCommandExecution {
        response,
        selected_context_id: None,
    })
}

/// Invoke the typed `sessions-commands:new-session` operation. Returns
/// the new session's id on success.
pub async fn typed_new_session_playbook(
    client: &mut BmuxClient,
    name: Option<String>,
) -> bmux_error::Result<Uuid> {
    #[derive(serde::Serialize)]
    struct Args {
        name: Option<String>,
    }
    let outcome = invoke_sessions_command_bmux::<
        _,
        std::result::Result<
            bmux_sessions_plugin_api::sessions_commands::SessionAck,
            bmux_sessions_plugin_api::sessions_commands::NewSessionError,
        >,
    >(client, "new-session", &Args { name })
    .await?;
    outcome
        .map(|ack| ack.id)
        .map_err(|err| bmux_error::err!("new-session failed: {err:?}"))
}

/// End the session `selector` names, or the tab when no session has that name
/// (the first `new-session` of a server names the tab of its main session).
/// Returns the id of what ended.
async fn typed_kill_session_playbook(
    client: &mut BmuxClient,
    selector: SessionSelector,
) -> bmux_error::Result<Uuid> {
    let whole = whole_sessions_state_v1::SessionSelector {
        id: None,
        name: match &selector {
            SessionSelector::ByName(name) => Some(name.clone()),
            SessionSelector::ById(_) => None,
        },
    };
    // Without the workspaces plugin there are only tabs.
    if let Ok(Ok(ack)) =
        whole_sessions_commands_v1::client::kill_session(client, whole, false).await
    {
        return Ok(ack.id);
    }
    let args = sessions_commands::client::KillSessionRequest {
        selector: ipc_to_session_selector(selector),
        force_local: false,
    };
    let outcome = invoke_sessions_command_bmux::<
        _,
        std::result::Result<
            bmux_sessions_plugin_api::sessions_commands::SessionAck,
            bmux_sessions_plugin_api::sessions_commands::KillSessionError,
        >,
    >(client, "kill-session", &args)
    .await?;
    outcome
        .map(|ack| ack.id)
        .map_err(|err| bmux_error::err!("kill-session failed: {err:?}"))
}

/// Run a playbook to completion, returning the result.
///
/// Handles Ctrl+C gracefully: on signal, the sandbox server is cleaned up
/// via `SandboxServer`'s `Drop` impl.
///
/// # Errors
///
/// Returns an error if the playbook execution fails (server startup, IPC, etc.).
pub async fn run_playbook(
    playbook: Playbook,
    target_server: bool,
    options: RunOptions,
    host: Arc<dyn HostAdapter>,
) -> Result<PlaybookResult> {
    if let Some(control) = super::managed::ManagedRun::from_env()? {
        ensure!(
            !target_server && !options.interactive,
            "managed runs cannot target a user server or acquire a terminal"
        );
        control.publish("starting", 0, None, false, None)?;
        let result = run_playbook_inner(playbook, false, options, host).await;
        if let Err(error) = result.as_ref() {
            control.publish_failure(&format!("{error:#}"))?;
        }
        return result;
    }
    run_playbook_inner(playbook, target_server, options, host).await
}

#[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
fn run_attach_sim_playbook(
    playbook: &Playbook,
    started: Instant,
    host: &dyn HostAdapter,
) -> Result<PlaybookResult> {
    let playbook_name = playbook.config.name.clone();
    let mut sim = host.simulation(playbook.config.viewport.cols, playbook.config.viewport.rows)?;
    let mut runtime_vars = RuntimeVars::new(playbook.config.vars.clone());
    let mut step_results = Vec::new();
    let mut snapshots = Vec::new();
    let mut error_msg = None;

    for step in &playbook.steps {
        let step_started = Instant::now();
        let result = execute_attach_sim_step(step, sim.as_mut(), &mut runtime_vars, &mut snapshots);
        #[allow(clippy::cast_possible_truncation)]
        let elapsed_ms = step_started.elapsed().as_millis() as u64;
        match result {
            Ok(detail) => step_results.push(StepResult {
                index: step.index,
                action: step.action.to_dsl(),
                status: StepStatus::Pass,
                elapsed_ms,
                detail,
                expected: None,
                actual: None,
                failure_captures: None,
                render_summary: None,
                continue_on_error: step.continue_on_error,
            }),
            Err(error) => {
                let message = error.to_string();
                step_results.push(StepResult {
                    index: step.index,
                    action: step.action.to_dsl(),
                    status: StepStatus::Fail,
                    elapsed_ms,
                    detail: Some(message.clone()),
                    expected: None,
                    actual: sim.state().ok().map(|state| state.rendered),
                    failure_captures: None,
                    render_summary: None,
                    continue_on_error: step.continue_on_error,
                });
                if !step.continue_on_error {
                    error_msg = Some(message);
                    break;
                }
            }
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    let total_elapsed_ms = started.elapsed().as_millis() as u64;

    Ok(PlaybookResult {
        playbook_name,
        pass: error_msg.is_none(),
        steps: step_results,
        snapshots,
        recording_id: None,
        recording_path: None,
        total_elapsed_ms,
        error: error_msg,
        sandbox_root: None,
    })
}

// This dispatcher intentionally keeps attach-sim action handling in one place
// so unsupported actions fail with a consistent driver-specific message.
#[allow(clippy::too_many_lines)]
fn execute_attach_sim_step(
    step: &Step,
    sim: &mut dyn crate::host::AttachSimulation,
    runtime_vars: &mut RuntimeVars,
    snapshots: &mut Vec<SnapshotCapture>,
) -> Result<Option<String>> {
    match &step.action {
        Action::SeedTabList { .. } => {
            bail!("seed-window-list is obsolete; window presentation is plugin-owned")
        }
        Action::SeedPaneText {
            lines,
            cursor_row,
            cursor_col,
        } => {
            let resolved_lines = lines
                .iter()
                .map(|line| runtime_vars.resolve_opt(line))
                .collect::<Vec<_>>();
            let count = resolved_lines.len();
            sim.apply(SimulationStep::SeedPaneLines {
                lines: resolved_lines,
                row: *cursor_row,
                col: *cursor_col,
            })?;
            Ok(Some(format!("seeded {count} pane lines")))
        }
        Action::SeedPaneLayout { split } => {
            let split = runtime_vars.resolve_opt(split);
            match split.as_str() {
                "vertical" => sim.apply(SimulationStep::SeedVerticalSplitPanes)?,
                "floating" => sim.apply(SimulationStep::SeedFloatingPaneLayout)?,
                other => bail!("unsupported attach-sim pane layout split '{other}'"),
            }
            Ok(Some(format!("seeded {split} pane layout")))
        }
        Action::Render => {
            sim.apply(SimulationStep::Render)?;
            Ok(Some(sim.state()?.rendered))
        }
        Action::ResizeViewport { cols, rows } => {
            sim.apply(SimulationStep::ResizeViewport {
                cols: *cols,
                rows: *rows,
            })?;
            Ok(Some(format!(
                "attach-sim viewport resized to {cols}x{rows}"
            )))
        }
        Action::Locate { id, text } => {
            let resolved_text = runtime_vars.resolve_opt(text);
            let location = sim
                .locate_text(&resolved_text)?
                .with_context(|| format!("could not locate '{resolved_text}'"))?;
            runtime_vars
                .static_vars
                .insert(format!("{id}.start_col"), location.start_col.to_string());
            runtime_vars
                .static_vars
                .insert(format!("{id}.end_col"), location.end_col.to_string());
            runtime_vars
                .static_vars
                .insert(format!("{id}.center_col"), location.center_col.to_string());
            runtime_vars
                .static_vars
                .insert(format!("{id}.row"), location.row.to_string());
            Ok(Some(format!(
                "{id}: cols {}-{} row {}",
                location.start_col, location.end_col, location.row
            )))
        }
        Action::Snapshot { id } => {
            let id = runtime_vars.resolve_opt(id);
            snapshots.push(SnapshotCapture {
                id: id.clone(),
                panes: vec![PaneCapture {
                    index: 1,
                    focused: true,
                    screen_text: sim.state()?.rendered,
                    cursor_row: 0,
                    cursor_col: 0,
                }],
            });
            Ok(Some(format!("captured attach-sim snapshot '{id}'")))
        }
        Action::TerminalEvent(event) => {
            let terminal_event = playbook_mouse_event(event, runtime_vars)?;
            sim.apply(SimulationStep::Mouse(terminal_event))?;
            Ok(Some("terminal event consumed".to_string()))
        }
        Action::SendAttach { key } => {
            let key = runtime_vars.resolve_opt(key);
            let emitted = sim.send_attach_chord(&key)?;
            Ok(Some(format!("emitted {} attach actions", emitted.len())))
        }
        Action::AssertEffect { operation } => {
            let operation = runtime_vars.resolve_opt(operation);
            ensure!(
                sim.state()?.effect_operations.contains(&operation),
                "expected effect '{operation}' was not emitted"
            );
            Ok(None)
        }
        Action::AssertNoEffect { operation } => {
            let operation = runtime_vars.resolve_opt(operation);
            ensure!(
                !sim.state()?.effect_operations.contains(&operation),
                "unexpected effect '{operation}' was emitted"
            );
            Ok(None)
        }
        Action::AssertState { path, equals } => {
            let path = runtime_vars.resolve_opt(path);
            let expected = runtime_vars.resolve_opt(equals);
            let state = sim.state()?;
            let actual = match path.as_str() {
                "windows.names"
                | "windows.active_name"
                | "status.tab_labels"
                | "tab_rename.active"
                | "tab_rename.text"
                | "tab_menu.open"
                | "tab_menu.items"
                | "tab_menu.focused" => {
                    bail!(
                        "attach-sim window presentation state is obsolete; use plugin product tests"
                    )
                }
                "scrollback.active" => serde_json::to_string(&state.scrollback_active)?,
                "help_overlay.open" => serde_json::to_string(&state.help_overlay_open)?,
                "help_overlay.scroll" => serde_json::to_string(&state.help_overlay_scroll)?,
                "prompt.active" => serde_json::to_string(&state.prompt_active)?,
                "selection.active" => serde_json::to_string(&state.selection_active)?,
                "selection.text" => serde_json::to_string(&sim.selected_text()?)?,
                "scrollback.cursor" => serde_json::to_string(&state.scrollback_cursor)?,
                other => bail!("unsupported attach-sim state path '{other}'"),
            };
            ensure!(
                actual == expected,
                "state assertion failed for {path}: expected {expected}, got {actual}"
            );
            Ok(None)
        }
        Action::AssertRendered { contains, matches } => {
            let rendered = sim.state()?.rendered;
            if let Some(contains) = contains {
                let contains = runtime_vars.resolve_opt(contains);
                ensure!(
                    rendered.contains(&contains),
                    "rendered output did not contain '{contains}'"
                );
            }
            if let Some(pattern) = matches {
                let pattern = runtime_vars.resolve_opt(pattern);
                let re = switchy_regex::Regex::new(&pattern)
                    .with_context(|| format!("invalid regex: {pattern}"))?;
                ensure!(
                    re.is_match(&rendered),
                    "rendered output did not match '{pattern}'"
                );
            }
            Ok(None)
        }
        Action::SetConfig { path, value } => {
            let path = runtime_vars.resolve_opt(path);
            let value = runtime_vars.resolve_opt(value);
            bail!("unsupported attach-sim config {path}={value}")
        }
        other => bail!(
            "action '{}' is not supported by @driver attach-sim",
            other.name()
        ),
    }
}

fn playbook_mouse_event(
    event: &SimTerminalEvent,
    runtime_vars: &RuntimeVars,
) -> Result<crate::host::MouseEvent> {
    use crate::host::{
        MouseButton as TerminalMouseButton, MouseEvent as TerminalMouseEvent,
        MousePhase as TerminalMousePhase,
    };

    let kind = runtime_vars.resolve_opt(&event.kind);
    ensure!(kind == "mouse", "terminal-event only supports kind=mouse");
    let phase = match runtime_vars.resolve_opt(&event.phase).as_str() {
        "down" => TerminalMousePhase::Down,
        "up" => TerminalMousePhase::Up,
        "drag" => TerminalMousePhase::Drag,
        "move" => TerminalMousePhase::Move,
        "scroll-up" => TerminalMousePhase::ScrollUp,
        "scroll-down" => TerminalMousePhase::ScrollDown,
        "scroll-left" => TerminalMousePhase::ScrollLeft,
        "scroll-right" => TerminalMousePhase::ScrollRight,
        other => bail!("unsupported terminal-event phase '{other}'"),
    };
    let button = match event
        .button
        .as_deref()
        .map(|button| runtime_vars.resolve_opt(button))
    {
        Some(button) => Some(match button.as_str() {
            "left" => TerminalMouseButton::Left,
            "right" => TerminalMouseButton::Right,
            "middle" => TerminalMouseButton::Middle,
            other => bail!("unsupported terminal-event button '{other}'"),
        }),
        None => None,
    };
    Ok(TerminalMouseEvent {
        phase,
        button,
        col: runtime_vars.resolve_opt(&event.col).parse()?,
        row: runtime_vars.resolve_opt(&event.row).parse()?,
    })
}

/// Find `text` in rendered rows: zero-based cell columns (one per character)
/// and row of its first occurrence.
fn locate_rendered_text(rendered: &str, text: &str) -> Option<crate::host::LocatedText> {
    let width = text.chars().count().checked_sub(1)?;
    rendered.lines().enumerate().find_map(|(row, line)| {
        let byte = line.find(text)?;
        let start_col = line[..byte].chars().count();
        let end_col = start_col + width;
        Some(crate::host::LocatedText {
            start_col,
            end_col,
            center_col: start_col + width / 2,
            row,
        })
    })
}

/// Core playbook execution logic.
#[allow(clippy::too_many_lines)]
async fn run_playbook_inner(
    playbook: Playbook,
    target_server: bool,
    options: RunOptions,
    host: Arc<dyn HostAdapter>,
) -> Result<PlaybookResult> {
    let started = Instant::now();
    let mut managed = super::managed::ManagedRun::from_env()?;
    if managed.is_some() {
        super::managed::validate_environment(&playbook)?;
        ensure!(
            !playbook.config.render_trace,
            "managed render counters are unavailable; use wait-rendered/assert-rendered on the owned attach"
        );
        ensure!(
            !target_server,
            "managed execution cannot target a live server"
        );
    }
    let playbook_name = playbook.config.name.clone();
    let should_record = playbook.config.record && managed.is_none();

    let mut step_results = Vec::new();
    let mut snapshots = Vec::new();
    let mut error_msg: Option<String> = None;
    let mut recording_id: Option<Uuid> = None;

    if matches!(playbook.config.driver, PlaybookDriver::AttachSim) {
        return run_attach_sim_playbook(&playbook, started, host.as_ref());
    }

    // Either connect to an existing server or spin up a sandbox.
    let sandbox: Option<SandboxServer>;
    let mut client: BmuxClient;

    if target_server {
        sandbox = None;
        client = BmuxClient::new(
            match host.selected_runtime()? {
                Some((config, paths)) => {
                    RawClient::connect_with_paths_and_timeout(
                        &paths,
                        "bmux-playbook-runner",
                        Duration::from_millis(config.general.server_timeout.max(1)),
                    )
                    .await
                }
                None => RawClient::connect_default("bmux-playbook-runner").await,
            }
            .map_err(|e| bmux_error::err!("failed connecting to live server: {e}"))?,
            host.clone(),
        );
    } else {
        let application_environment = playbook
            .config
            .application_environment(|name| std::env::var_os(name))?;
        let sb = SandboxServer::start(SandboxStartOptions {
            shell: playbook.config.shell.as_deref(),
            input_profile: playbook.config.input_profile,
            plugin_config: &playbook.config.plugins,
            recording_requested: should_record,
            startup_timeout: SERVER_STARTUP_TIMEOUT,
            env: &application_environment,
            env_mode: playbook.config.effective_env_mode(),
            binary: playbook.config.binary.as_deref(),
            sandbox_config_file: playbook.config.sandbox_config_file.as_deref(),
            bundled_plugin_ids: &playbook.config.bundled_plugin_ids,
            installed_plugins: Some(&crate::host::installed_plugins(host.as_ref())?),
        })
        .await
        .context("failed starting sandbox server")?;
        client = BmuxClient::new(sb.connect("bmux-playbook-runner").await?, host.clone());
        sandbox = Some(sb);
    }

    let mut inspector =
        ScreenInspector::new(playbook.config.viewport.cols, playbook.config.viewport.rows);
    inspector.programs.resources = Some(playbook.config.resources.clone());

    // Runtime variable context for substitution
    let mut runtime_vars = RuntimeVars::new(playbook.config.vars.clone());

    // Session tracking
    let mut session_id: Option<Uuid> = None;
    let mut attached = false;
    let mut events_subscribed = false;
    let mut attach_runtime: Option<AttachInputRuntime> = None;
    let mut display_track: Option<super::display_track::PlaybookDisplayTrackWriter> = None;
    // Recording setup consumes the same execution budget as the DSL steps.
    let playbook_start = Instant::now();
    let deadline = playbook_start + playbook.config.timeout;
    let previous_perf_settings = if should_record {
        crate::rt::timeout_at(deadline, set_playbook_perf_recording_level(&mut client))
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    // Start recording before any steps execute so that all events (including
    // NewSession) are captured. Uses session_id: None since no session exists
    // yet — the sandbox is ephemeral so there's no noise from other sessions.
    if should_record {
        match requested_recording_start(deadline, start_recording(&mut client, None)).await {
            Ok(rid) => {
                info!("recording started: {rid}");
                recording_id = Some(rid);

                // Create display track writer for GIF export.
                if let Some(ref sb) = sandbox {
                    let rec_dir = sb.paths().recordings_dir().join(rid.to_string());
                    let client_id =
                        bmux_clients_plugin_api::clients_state::client::current_client(&mut client)
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .map_or_else(Uuid::new_v4, |client| client.id);
                    match super::display_track::PlaybookDisplayTrackWriter::new(
                        &rec_dir,
                        client_id,
                        rid,
                        playbook.config.viewport.cols,
                        playbook.config.viewport.rows,
                    ) {
                        Ok(dt) => {
                            display_track = Some(dt);
                        }
                        Err(e) => {
                            warn!("failed to create display track: {e:#}");
                        }
                    }
                }
            }
            Err(error) => {
                error_msg = Some(format!("{error:#}"));
            }
        }
    }

    let recording_setup_failed = should_record && error_msg.is_some();
    // Execute each step only after requested recording setup succeeds.
    let pacing_credit = std::sync::atomic::AtomicU64::new(0);
    let total_steps = playbook.steps.len();
    let interactive_mode = resolve_interactive_mode(
        options.interactive,
        crate::visual_terminal::is_interactive(),
        crate::visual_terminal::is_interactive(),
    );
    let mut interactive_prompt_active = matches!(interactive_mode, PlaybookInteractiveMode::Prompt);
    let mut visual_interactive =
        if error_msg.is_none() && matches!(interactive_mode, PlaybookInteractiveMode::Visual) {
            Some(VisualInteractiveState::enter(total_steps)?)
        } else {
            None
        };
    let mut render_trace_state = PlaybookRenderTraceState::new(playbook.config.render_trace);
    let mut real_attach_runtime: Option<RealAttachPlaybookRuntime> = None;
    let mut interactive_abort_from_step: Option<usize> = None;

    if matches!(interactive_mode, PlaybookInteractiveMode::Prompt) && options.interactive {
        switchy_process::eprintln!(
            "bmux: --interactive visual live tour requires a TTY; using prompt fallback controls"
        );
        switchy_process::eprintln!(
            "interactive playbook controls: n next | c/l continue | s screen | :<dsl> command | q quit"
        );
    }

    for (step_position, step) in playbook.steps.iter().enumerate() {
        if recording_setup_failed {
            if let Some(error) = error_msg.as_deref() {
                // Setup failure skips original actions, regardless of continue-on-error.
                step_results.extend(recording_setup_skipped_steps(&playbook.steps, error));
            }
            break;
        }
        if let Some(control) = managed.as_mut() {
            control.action(step.action.name(), total_steps);
            control.publish("running", step_position, session_id, false, None)?;
            if let Err(error) = crate::rt::timeout_at(
                deadline + super::pacing::overhead(&pacing_credit),
                control.permission(),
            )
            .await
            .unwrap_or_else(|_| Err(bmux_error::err!("deadline exceeded while paused")))
            {
                error_msg = Some(error.to_string());
                break;
            }
        }
        let deadline = deadline + super::pacing::overhead(&pacing_credit);
        if let Some(ref mut visual_state) = visual_interactive {
            let prompt_decision = visual_wait_for_step_permission(
                visual_state,
                step,
                step_position,
                total_steps,
                &mut client,
                &mut inspector,
                &mut session_id,
                &mut attached,
                &mut events_subscribed,
                &mut attach_runtime,
                &playbook.config.viewport.cols,
                &playbook.config.viewport.rows,
                &mut snapshots,
                deadline,
                &mut display_track,
                &mut runtime_vars,
            )
            .await?;

            match prompt_decision {
                InteractivePromptDecision::RunNextStep => {}
                InteractivePromptDecision::ContinueRemaining => {
                    visual_state.mark_status("running live");
                }
                InteractivePromptDecision::AbortRun => {
                    interactive_abort_from_step = Some(step_position);
                    error_msg = Some(format!(
                        "interactive run aborted before step {} ({})",
                        step.index,
                        step.action.name()
                    ));
                    break;
                }
            }
        } else if interactive_prompt_active {
            let prompt_decision = interactive_step_prompt(
                step,
                step_position,
                total_steps,
                &mut client,
                &mut inspector,
                &mut session_id,
                &mut attached,
                &mut events_subscribed,
                &mut attach_runtime,
                &playbook.config.viewport.cols,
                &playbook.config.viewport.rows,
                &mut snapshots,
                deadline,
                &mut display_track,
                &mut runtime_vars,
                &mut visual_interactive,
            )
            .await?;

            match prompt_decision {
                InteractivePromptDecision::RunNextStep => {}
                InteractivePromptDecision::ContinueRemaining => {
                    interactive_prompt_active = false;
                }
                InteractivePromptDecision::AbortRun => {
                    interactive_abort_from_step = Some(step_position);
                    error_msg = Some(format!(
                        "interactive run aborted before step {} ({})",
                        step.index,
                        step.action.name()
                    ));
                    break;
                }
            }
        }

        if Instant::now() > deadline {
            let elapsed = playbook_start.elapsed().as_millis();
            error_msg = Some(format!(
                "playbook timeout exceeded after {elapsed}ms (at step {}: {})",
                step.index,
                step.action.name()
            ));
            step_results.push(StepResult {
                index: step.index,
                action: step.action.name().to_string(),
                status: StepStatus::Skip,
                elapsed_ms: 0,
                detail: Some("skipped: playbook timeout".to_string()),
                expected: None,
                actual: None,
                failure_captures: None,
                render_summary: None,
                continue_on_error: step.continue_on_error,
            });
        }

        if let Some(render_result) =
            handle_render_trace_step(step, &mut render_trace_state, playbook.config.render_trace)
        {
            let (status, detail, error) = render_result;
            if status == StepStatus::Fail && !step.continue_on_error {
                error_msg.clone_from(&detail);
            }
            step_results.push(StepResult {
                index: step.index,
                action: step.action.name().to_string(),
                status,
                elapsed_ms: 0,
                detail,
                expected: None,
                actual: None,
                failure_captures: None,
                render_summary: None,
                continue_on_error: step.continue_on_error,
            });
            if error.is_some() && !step.continue_on_error {
                break;
            }
            continue;
        }

        let step_start = Instant::now();
        let render_before = if render_trace_state.enabled && attached {
            inspector.capture_all_safe()
        } else {
            None
        };
        if playbook.config.verbose {
            switchy_process::eprint!(
                "[{}/{}] {}...",
                step_position + 1,
                total_steps,
                step.action.name()
            );
        }
        let mut playbook_deadline_expired = false;
        let result = switchy_async::select! {
            result = execute_step_paced(
            step,
            &mut client,
            &mut inspector,
            &mut session_id,
            &mut attached,
            &mut events_subscribed,
            &mut attach_runtime,
            &playbook.config.viewport.cols,
            &playbook.config.viewport.rows,
            &mut snapshots,
            deadline,
            &mut display_track,
            &mut runtime_vars,
            &mut visual_interactive,
            real_attach_runtime.as_ref(),
            step_position,
            total_steps,
            managed.as_ref(),
            options.playback_speed,
            &pacing_credit,
        ) => result,
            () = super::pacing::deadline(playbook_start + playbook.config.timeout, &pacing_credit) => {
                playbook_deadline_expired = true;
                Err(bmux_error::err!("playbook deadline exceeded"))
            },
            () = super::managed::cancellation(managed.as_ref()) => Err(bmux_error::err!("managed playbook stopped")),
        };

        #[allow(clippy::cast_possible_truncation)]
        let elapsed_ms = step_start.elapsed().as_millis() as u64;

        match result {
            Ok(detail) => {
                info!(
                    "step {}: {} — pass ({}ms)",
                    step.index,
                    step.action.name(),
                    elapsed_ms
                );
                if (managed.is_some()
                    || matches!(playbook.config.driver, PlaybookDriver::RealAttach))
                    && real_attach_runtime.is_none()
                    && matches!(step.action, Action::NewSession { .. })
                    && let Some(sid) = session_id
                {
                    match start_real_attach_playbook_runtime(
                        host.as_ref(),
                        sandbox.as_ref(),
                        sid,
                        current_context_playbook(&mut client)
                            .await
                            .ok()
                            .flatten()
                            .map(|context| context.id),
                        (playbook.config.viewport.cols, playbook.config.viewport.rows),
                        managed.as_ref().map(super::managed::ManagedRun::export),
                    )
                    .await
                    {
                        Ok(runtime) => real_attach_runtime = Some(runtime),
                        Err(error) if managed.is_some() => {
                            return Err(error.context("failed starting owned managed attach"));
                        }
                        Err(error) => warn!(%error, "failed starting real-attach playbook runtime"),
                    }
                }
                if let Some(runtime) = real_attach_runtime.as_ref() {
                    runtime.record_pending_output(&mut display_track);
                }
                let detail_for_visual = detail.clone();
                let render_after = inspector.capture_all_safe();
                let render_summary = render_trace_state
                    .record_delta(
                        PlaybookRenderRecordContext {
                            client: &mut client,
                            inspector: &inspector,
                            session_id,
                            attached,
                            viewport: (
                                playbook.config.viewport.cols,
                                playbook.config.viewport.rows,
                            ),
                        },
                        render_before.as_deref(),
                        render_after.as_deref(),
                    )
                    .await;
                step_results.push(StepResult {
                    index: step.index,
                    action: step.action.name().to_string(),
                    status: StepStatus::Pass,
                    elapsed_ms,
                    detail,
                    expected: None,
                    actual: None,
                    failure_captures: None,
                    render_summary,
                    continue_on_error: step.continue_on_error,
                });
                if let Some(state) = visual_interactive.as_mut() {
                    state.mark_step_result(
                        step_position,
                        step.action.name(),
                        StepStatus::Pass,
                        u128::from(elapsed_ms),
                        detail_for_visual.as_deref(),
                    );
                    state
                        .maybe_refresh_and_render(
                            &mut client,
                            &mut inspector,
                            session_id,
                            attached,
                            true,
                        )
                        .await?;
                }
            }
            Err(err) => {
                let unresolved_input = err
                    .downcast_ref::<super::pacing::UnresolvedInput>()
                    .is_some();
                if err.downcast_ref::<InteractiveAbort>().is_some() {
                    interactive_abort_from_step = Some(step_position);
                    let msg = format!(
                        "interactive run aborted during step {} ({})",
                        step.index,
                        step.action.name()
                    );
                    error_msg = Some(msg.clone());
                    if let Some(state) = visual_interactive.as_mut() {
                        state.mark_status(msg);
                        state
                            .maybe_refresh_and_render(
                                &mut client,
                                &mut inspector,
                                session_id,
                                attached,
                                true,
                            )
                            .await?;
                    }
                    break;
                }

                if playbook.config.verbose {
                    switchy_process::eprintln!(" FAIL ({elapsed_ms}ms)");
                }
                warn!(
                    "step {}: {} — fail: {err:#} ({}ms)",
                    step.index,
                    step.action.name(),
                    elapsed_ms
                );

                // Try to extract structured failure info if the error is a StepFailure.
                let (msg, expected, actual) = err.downcast_ref::<StepFailure>().map_or_else(
                    || (format!("{err:#}"), None, None),
                    |sf| (sf.message.clone(), sf.expected.clone(), sf.actual.clone()),
                );

                // Auto-capture all pane states at the time of failure.
                let failure_captures = if attached {
                    inspector.capture_all_safe()
                } else {
                    None
                };

                step_results.push(StepResult {
                    index: step.index,
                    action: step.action.name().to_string(),
                    status: StepStatus::Fail,
                    elapsed_ms,
                    detail: Some(msg.clone()),
                    expected,
                    actual,
                    failure_captures,
                    render_summary: None,
                    continue_on_error: step.continue_on_error,
                });
                if let Some(state) = visual_interactive.as_mut() {
                    state.mark_step_result(
                        step_position,
                        step.action.name(),
                        StepStatus::Fail,
                        u128::from(elapsed_ms),
                        Some(msg.as_str()),
                    );
                    state
                        .maybe_refresh_and_render(
                            &mut client,
                            &mut inspector,
                            session_id,
                            attached,
                            true,
                        )
                        .await?;
                }
                if playbook_deadline_expired {
                    for remaining in playbook.steps.iter().skip(step_position + 1) {
                        step_results.push(StepResult {
                            index: remaining.index,
                            action: remaining.action.name().to_string(),
                            status: StepStatus::Skip,
                            elapsed_ms: 0,
                            detail: Some("skipped: playbook timeout".to_string()),
                            expected: None,
                            actual: None,
                            failure_captures: None,
                            render_summary: None,
                            continue_on_error: remaining.continue_on_error,
                        });
                    }
                    error_msg = Some(msg);
                    break;
                }
                if step.continue_on_error && !unresolved_input {
                    // Record the failure but keep going.
                    warn!(
                        "step {} failed but continue_on_error is set, continuing",
                        step.index
                    );
                } else {
                    error_msg = Some(msg);
                    break; // Stop on first failure
                }
            }
        }
    }

    if let Some(control) = managed.as_ref() {
        control.publish(
            "script-complete",
            total_steps,
            session_id,
            false,
            error_msg.as_deref(),
        )?;
        if error_msg.is_none() {
            control.hold().await?;
        }
        control.publish(
            "stopping",
            total_steps,
            session_id,
            false,
            error_msg.as_deref(),
        )?;
    }

    if let Some(abort_start_index) = interactive_abort_from_step {
        for skipped_step in playbook.steps.iter().skip(abort_start_index) {
            step_results.push(StepResult {
                index: skipped_step.index,
                action: skipped_step.action.name().to_string(),
                status: StepStatus::Skip,
                elapsed_ms: 0,
                detail: Some("skipped: aborted by interactive operator".to_string()),
                expected: None,
                actual: None,
                failure_captures: None,
                render_summary: None,
                continue_on_error: skipped_step.continue_on_error,
            });
        }
    }

    if let Some(runtime) = real_attach_runtime.take() {
        runtime.record_pending_output(&mut display_track);
        runtime.detach().await;
    }

    // Finish display track before stopping the recording.
    if let Some(ref mut dt) = display_track
        && let Err(e) = dt.finish()
    {
        warn!("failed to finish display track: {e:#}");
    }

    // Stop recording before sandbox shutdown so the server finalizes files.
    let mut recording_path: Option<std::path::PathBuf> = None;
    if let Some(rid) = recording_id {
        match recording_commands::client::stop(&mut client, Some(rid)).await {
            Ok(Ok(stopped_id)) => {
                info!("recording stopped: {stopped_id}");
            }
            Ok(Err(error)) => {
                let error = recording_plugin_error(error);
                warn!("failed to stop recording: {error}");
            }
            Err(error) => {
                warn!("failed to stop recording: {error}");
            }
        }

        if let Some(sb) = &sandbox {
            // Copy recording dir from sandbox to user recordings dir.
            let src_dir = sb.paths().recordings_dir().join(rid.to_string());
            let dest_dir = if managed.is_some() {
                // Managed recordings remain under the explicitly owned attempt.
                src_dir.clone()
            } else {
                host.selected_runtime()?
                    .map_or_else(bmux_config::ConfigPaths::default, |(_, paths)| paths)
                    .recordings_dir()
                    .join(rid.to_string())
            };

            if managed.is_some() {
                recording_path = Some(src_dir);
            } else if src_dir.exists() {
                if let Err(e) = copy_dir_recursive(&src_dir, &dest_dir) {
                    warn!("failed to copy recording to user dir: {e:#}");
                } else {
                    info!("recording copied to {}", dest_dir.display());
                    recording_path = Some(dest_dir);
                }
            }
        }
    }

    restore_playbook_perf_recording_level(&mut client, previous_perf_settings).await;

    #[allow(clippy::cast_possible_truncation)]
    let total_elapsed_ms = started.elapsed().as_millis() as u64;
    let pass = error_msg.is_none() && !step_results.iter().any(|s| s.status == StepStatus::Fail);

    // Capture sandbox root before shutdown (for inclusion in failed results).
    let sandbox_root = sandbox
        .as_ref()
        .map(|sb| sb.root_dir().to_string_lossy().to_string());

    bmux_plugin_sdk::perf_telemetry::flush();
    if let Some(ref sb) = sandbox {
        forward_sandbox_phase_timing(sb);
    }

    // Shutdown sandbox if we created one.
    if let Some(sb) = sandbox
        && let Err(error) = sb.shutdown(!pass || managed.is_some()).await
    {
        if let Some(control) = managed.as_ref() {
            let diagnostic = format!("sandbox cleanup unacknowledged: {error:#}");
            control.publish(
                "cleanup-failed",
                total_steps,
                session_id,
                false,
                Some(&diagnostic),
            )?;
        }
        return Err(error.context("sandbox cleanup unacknowledged"));
    }
    if let Some(control) = managed.as_ref() {
        control.publish(
            "settled",
            total_steps,
            session_id,
            true,
            error_msg.as_deref(),
        )?;
    }

    Ok(PlaybookResult {
        playbook_name,
        pass,
        steps: step_results,
        snapshots,
        recording_id,
        recording_path: recording_path.map(|p| p.to_string_lossy().to_string()),
        total_elapsed_ms,
        error: error_msg,
        sandbox_root: if pass { None } else { sandbox_root },
    })
}

fn forward_sandbox_phase_timing(sandbox: &SandboxServer) {
    if std::env::var_os("BMUX_PLAYBOOK_FORWARD_SANDBOX_PHASE_TIMING").is_none() {
        return;
    }
    let Ok(contents) = std::fs::read_to_string(sandbox.stderr_log_path()) else {
        return;
    };
    for line in contents.lines() {
        if ALL_PHASE_CHANNELS
            .iter()
            .any(|channel| line.contains(channel.marker()))
        {
            switchy_process::eprintln!("{line}");
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InteractivePromptCommand {
    RunNextStep,
    ContinueRemaining,
    AbortRun,
    ShowScreen,
    RunDsl(String),
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InteractivePromptDecision {
    RunNextStep,
    ContinueRemaining,
    AbortRun,
}

fn parse_interactive_prompt_command(raw: &str) -> Result<InteractivePromptCommand> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(trimmed, "n" | "next") {
        return Ok(InteractivePromptCommand::RunNextStep);
    }
    if matches!(trimmed, "c" | "continue" | "l" | "live") {
        return Ok(InteractivePromptCommand::ContinueRemaining);
    }
    if matches!(trimmed, "q" | "quit" | "abort") {
        return Ok(InteractivePromptCommand::AbortRun);
    }
    if matches!(trimmed, "s" | "screen") {
        return Ok(InteractivePromptCommand::ShowScreen);
    }
    if matches!(trimmed, "h" | "help" | "?") {
        return Ok(InteractivePromptCommand::Help);
    }
    if let Some(rest) = trimmed.strip_prefix(':') {
        let dsl = rest.trim();
        if dsl.is_empty() {
            bail!("missing DSL command after ':'")
        }
        return Ok(InteractivePromptCommand::RunDsl(dsl.to_string()));
    }

    bail!("unknown interactive command '{trimmed}' (expected n/c/l/s/:<dsl>/q/help)")
}

fn read_interactive_prompt_line() -> Result<Option<String>> {
    let line = crate::visual_terminal::read_line()?;
    let read = line.len();
    if read == 0 {
        return Ok(None);
    }
    Ok(Some(line))
}

fn print_interactive_prompt_help() {
    switchy_process::eprintln!("interactive commands:");
    switchy_process::eprintln!("  n / <enter>   run next playbook step");
    switchy_process::eprintln!("  c / l         continue remaining steps without pausing");
    switchy_process::eprintln!("  s             show current pane screen capture");
    switchy_process::eprintln!("  :<dsl>        run ad-hoc DSL command in this session");
    switchy_process::eprintln!("  q             abort run (remaining steps become skipped)");
}

#[allow(clippy::too_many_arguments)]
async fn run_visual_dsl_command(
    dsl: &str,
    step_index: usize,
    step_position: usize,
    total_steps: usize,
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: &mut Option<Uuid>,
    attached: &mut bool,
    events_subscribed: &mut bool,
    attach_runtime: &mut Option<AttachInputRuntime>,
    viewport_cols: &u16,
    viewport_rows: &u16,
    snapshots: &mut Vec<SnapshotCapture>,
    deadline: Instant,
    display_track: &mut Option<super::display_track::PlaybookDisplayTrackWriter>,
    runtime_vars: &mut RuntimeVars,
) -> Result<String> {
    let action = match parse_action_line(dsl) {
        Ok(action) => action,
        Err(err) => {
            return Ok(format!("DSL parse failed: {err:#}"));
        }
    };

    let action_name = action.name().to_string();
    let command_step = Step {
        index: step_index,
        action,
        continue_on_error: false,
    };
    let started = Instant::now();
    let mut no_visual = None;

    match execute_step(
        &command_step,
        client,
        inspector,
        session_id,
        attached,
        events_subscribed,
        attach_runtime,
        viewport_cols,
        viewport_rows,
        snapshots,
        deadline,
        display_track,
        runtime_vars,
        &mut no_visual,
        None,
        step_position,
        total_steps,
    )
    .await
    {
        Ok(detail) => {
            let elapsed_ms = started.elapsed().as_millis();
            detail.map_or_else(
                || {
                    Ok(format!(
                        "interactive command ok: {action_name} ({elapsed_ms}ms)"
                    ))
                },
                |detail| {
                    Ok(format!(
                        "interactive command ok: {action_name} ({elapsed_ms}ms) - {detail}"
                    ))
                },
            )
        }
        Err(err) => {
            if err.downcast_ref::<InteractiveAbort>().is_some() {
                Ok("interactive command aborted".to_string())
            } else {
                Ok(format!("interactive command failed: {err:#}"))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn visual_wait_for_step_permission(
    visual_state: &mut VisualInteractiveState,
    step: &Step,
    step_position: usize,
    total_steps: usize,
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: &mut Option<Uuid>,
    attached: &mut bool,
    events_subscribed: &mut bool,
    attach_runtime: &mut Option<AttachInputRuntime>,
    viewport_cols: &u16,
    viewport_rows: &u16,
    snapshots: &mut Vec<SnapshotCapture>,
    deadline: Instant,
    display_track: &mut Option<super::display_track::PlaybookDisplayTrackWriter>,
    runtime_vars: &mut RuntimeVars,
) -> Result<InteractivePromptDecision> {
    visual_state.set_current_step(step_position, step);

    loop {
        visual_state
            .maybe_refresh_and_render(client, inspector, *session_id, *attached, false)
            .await?;

        while let Some(action) = visual_state.parse_next_control_action()? {
            let needs_dsl_prompt =
                visual_state.apply_control_action(action, VisualCheckpointPhase::BeforeStep);
            if needs_dsl_prompt {
                let Some(dsl) = visual_state.prompt_for_dsl_command()? else {
                    visual_state.mark_status("DSL prompt cancelled");
                    continue;
                };
                let status = run_visual_dsl_command(
                    &dsl,
                    step.index,
                    step_position,
                    total_steps,
                    client,
                    inspector,
                    session_id,
                    attached,
                    events_subscribed,
                    attach_runtime,
                    viewport_cols,
                    viewport_rows,
                    snapshots,
                    deadline,
                    display_track,
                    runtime_vars,
                )
                .await?;
                visual_state.mark_status(status);
            }
        }

        if visual_state.abort_requested {
            return Ok(InteractivePromptDecision::AbortRun);
        }

        if visual_state.step_once_requested {
            visual_state.step_once_requested = false;
            visual_state.single_step_inflight = true;
            visual_state.paused = false;
            visual_state.mark_status("running single-step");
            return Ok(InteractivePromptDecision::RunNextStep);
        }

        if !visual_state.paused {
            return Ok(InteractivePromptDecision::RunNextStep);
        }

        crate::rt::sleep(VISUAL_PAUSE_POLL_INTERVAL).await;
    }
}

async fn visual_checkpoint_during_step(
    visual_interactive: &mut Option<VisualInteractiveState>,
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: Option<Uuid>,
    attached: bool,
) -> Result<()> {
    let Some(visual_state) = visual_interactive.as_mut() else {
        return Ok(());
    };

    loop {
        visual_state
            .maybe_refresh_and_render(client, inspector, session_id, attached, false)
            .await?;

        while let Some(action) = visual_state.parse_next_control_action()? {
            let needs_dsl_prompt =
                visual_state.apply_control_action(action, VisualCheckpointPhase::InStep);
            if needs_dsl_prompt {
                visual_state.mark_status("pause at step boundary to run ':<dsl>' command");
            }
        }

        if visual_state.abort_requested {
            return Err(InteractiveAbort.into());
        }

        if !visual_state.paused {
            return Ok(());
        }

        crate::rt::sleep(VISUAL_PAUSE_POLL_INTERVAL).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn interactive_step_prompt(
    step: &Step,
    step_position: usize,
    total_steps: usize,
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: &mut Option<Uuid>,
    attached: &mut bool,
    events_subscribed: &mut bool,
    attach_runtime: &mut Option<AttachInputRuntime>,
    viewport_cols: &u16,
    viewport_rows: &u16,
    snapshots: &mut Vec<SnapshotCapture>,
    deadline: Instant,
    display_track: &mut Option<super::display_track::PlaybookDisplayTrackWriter>,
    runtime_vars: &mut RuntimeVars,
    visual_interactive: &mut Option<VisualInteractiveState>,
) -> Result<InteractivePromptDecision> {
    loop {
        {
            let mut stderr = switchy_process::stderr().lock();
            writeln!(
                stderr,
                "[step {}/{}] {}",
                step_position + 1,
                total_steps,
                step.to_dsl()
            )
            .context("failed writing interactive prompt")?;
            write!(stderr, "playbook> ").context("failed writing interactive prompt")?;
            stderr
                .flush()
                .context("failed flushing interactive prompt")?;
        }

        let Some(raw_line) = read_interactive_prompt_line()? else {
            switchy_process::eprintln!("interactive stdin closed; aborting run");
            return Ok(InteractivePromptDecision::AbortRun);
        };

        match parse_interactive_prompt_command(&raw_line) {
            Ok(InteractivePromptCommand::RunNextStep) => {
                return Ok(InteractivePromptDecision::RunNextStep);
            }
            Ok(InteractivePromptCommand::ContinueRemaining) => {
                return Ok(InteractivePromptDecision::ContinueRemaining);
            }
            Ok(InteractivePromptCommand::AbortRun) => {
                return Ok(InteractivePromptDecision::AbortRun);
            }
            Ok(InteractivePromptCommand::ShowScreen) => {
                print_interactive_screen_snapshot(client, inspector, *session_id, *attached)
                    .await?;
            }
            Ok(InteractivePromptCommand::RunDsl(dsl)) => {
                run_interactive_dsl_command(
                    &dsl,
                    step.index,
                    step_position,
                    total_steps,
                    client,
                    inspector,
                    session_id,
                    attached,
                    events_subscribed,
                    attach_runtime,
                    viewport_cols,
                    viewport_rows,
                    snapshots,
                    deadline,
                    display_track,
                    runtime_vars,
                    visual_interactive,
                )
                .await?;
            }
            Ok(InteractivePromptCommand::Help) => {
                print_interactive_prompt_help();
            }
            Err(err) => {
                switchy_process::eprintln!("interactive command error: {err}");
            }
        }
    }
}

async fn print_interactive_screen_snapshot(
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: Option<Uuid>,
    attached: bool,
) -> Result<()> {
    if !attached {
        switchy_process::eprintln!("screen unavailable: not attached to a session yet");
        return Ok(());
    }
    let Some(sid) = session_id else {
        switchy_process::eprintln!("screen unavailable: no session context");
        return Ok(());
    };

    if let Err(err) = inspector.refresh(client, sid).await {
        switchy_process::eprintln!("failed to refresh screen: {err:#}");
        return Ok(());
    }

    let Some(panes) = inspector.capture_all_safe() else {
        switchy_process::eprintln!("screen unavailable: capture failed");
        return Ok(());
    };

    if panes.is_empty() {
        switchy_process::eprintln!("screen unavailable: no panes captured");
        return Ok(());
    }

    for pane in panes {
        let focus_marker = if pane.focused { " (focused)" } else { "" };
        switchy_process::eprintln!("--- pane {}{} ---", pane.index, focus_marker);
        switchy_process::eprintln!("cursor: row={} col={}", pane.cursor_row, pane.cursor_col);
        switchy_process::eprintln!("{}", pane.screen_text);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_interactive_dsl_command(
    dsl: &str,
    step_index: usize,
    step_position: usize,
    total_steps: usize,
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: &mut Option<Uuid>,
    attached: &mut bool,
    events_subscribed: &mut bool,
    attach_runtime: &mut Option<AttachInputRuntime>,
    viewport_cols: &u16,
    viewport_rows: &u16,
    snapshots: &mut Vec<SnapshotCapture>,
    deadline: Instant,
    display_track: &mut Option<super::display_track::PlaybookDisplayTrackWriter>,
    runtime_vars: &mut RuntimeVars,
    visual_interactive: &mut Option<VisualInteractiveState>,
) -> Result<()> {
    let action = match parse_action_line(dsl) {
        Ok(action) => action,
        Err(err) => {
            switchy_process::eprintln!("interactive DSL parse failed: {err:#}");
            return Ok(());
        }
    };

    let action_name = action.name().to_string();
    let command_step = Step {
        index: step_index,
        action,
        continue_on_error: false,
    };
    let started = Instant::now();

    match execute_step(
        &command_step,
        client,
        inspector,
        session_id,
        attached,
        events_subscribed,
        attach_runtime,
        viewport_cols,
        viewport_rows,
        snapshots,
        deadline,
        display_track,
        runtime_vars,
        visual_interactive,
        None,
        step_position,
        total_steps,
    )
    .await
    {
        Ok(detail) => {
            let elapsed_ms = started.elapsed().as_millis();
            if let Some(detail) = detail {
                switchy_process::eprintln!(
                    "interactive command ok: {action_name} ({elapsed_ms}ms) - {detail}"
                );
            } else {
                switchy_process::eprintln!(
                    "interactive command ok: {action_name} ({elapsed_ms}ms)"
                );
            }
        }
        Err(err) => {
            switchy_process::eprintln!("interactive command failed: {err:#}");
        }
    }

    Ok(())
}

/// A split's share for its first pane, as a percentage.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within 0..=100.
fn split_ratio_percent(ratio: f64) -> u32 {
    (ratio * 100.0).round().clamp(0.0, 100.0) as u32
}

fn playbook_recording_event_kinds() -> Vec<RecordingEventKind> {
    vec![
        RecordingEventKind::PaneInputRaw,
        RecordingEventKind::PaneOutputRaw,
        RecordingEventKind::ProtocolReplyRaw,
        RecordingEventKind::PaneImage,
        RecordingEventKind::ServerEvent,
        RecordingEventKind::Custom,
    ]
}

fn playbook_perf_window_ms_from_env() -> Option<u64> {
    let raw = std::env::var("BMUX_PLAYBOOK_PERF_WINDOW_MS").ok()?;
    match raw.trim().parse::<u64>() {
        Ok(value) if value > 0 => Some(value),
        _ => {
            warn!("ignoring invalid BMUX_PLAYBOOK_PERF_WINDOW_MS={raw:?}");
            None
        }
    }
}

fn playbook_perf_recording_level_from_env() -> Option<PerformanceRecordingLevel> {
    let raw = std::env::var("BMUX_PLAYBOOK_PERF_RECORDING_LEVEL").ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "default" | "inherit" => None,
        "off" => Some(PerformanceRecordingLevel::Off),
        "basic" => Some(PerformanceRecordingLevel::Basic),
        "detailed" | "detail" => Some(PerformanceRecordingLevel::Detailed),
        "trace" => Some(PerformanceRecordingLevel::Trace),
        other => {
            warn!("ignoring invalid BMUX_PLAYBOOK_PERF_RECORDING_LEVEL={other:?}");
            None
        }
    }
}

async fn set_playbook_perf_recording_level(
    client: &mut BmuxClient,
) -> Option<PerformanceRuntimeSettings> {
    let level = playbook_perf_recording_level_from_env()?;
    let Ok(current_plugin_settings) = performance_state::client::get_settings(client).await else {
        warn!("failed to read performance settings; playbook perf telemetry level not changed");
        return None;
    };
    let current: PerformanceRuntimeSettings = current_plugin_settings.into();
    let requested_window_ms = playbook_perf_window_ms_from_env();
    if current.recording_level == level
        && requested_window_ms.is_none_or(|window_ms| current.window_ms == window_ms)
    {
        return Some(current);
    }
    let mut updated = current.clone();
    updated.recording_level = level;
    if let Some(window_ms) = requested_window_ms {
        updated.window_ms = window_ms;
    }
    match performance_commands::client::set_settings(client, updated.into()).await {
        Ok(_) => Some(current),
        Err(error) => {
            warn!(%error, "failed to set playbook performance recording level");
            None
        }
    }
}

async fn restore_playbook_perf_recording_level(
    client: &mut BmuxClient,
    previous: Option<PerformanceRuntimeSettings>,
) {
    let Some(previous) = previous else {
        return;
    };
    if let Err(error) = performance_commands::client::set_settings(client, previous.into()).await {
        warn!(%error, "failed to restore playbook performance recording level");
    }
}

pub fn recording_plugin_error(error: RecordingError) -> bmux_error::Error {
    match error {
        RecordingError::NoActive => bmux_error::err!("no active recording"),
        RecordingError::Unavailable => bmux_error::err!("recording runtime unavailable"),
        RecordingError::Failed { reason } => bmux_error::Error::msg(reason),
    }
}

/// Admit one recording start within the original run budget. A timeout is an
/// uncertain mutation, not permission to retry or execute the DSL unrecorded.
async fn requested_recording_start(
    deadline: Instant,
    start: impl std::future::Future<Output = Result<Uuid>>,
) -> Result<Uuid> {
    ensure!(
        Instant::now() < deadline,
        "requested recording could not start: playbook deadline exceeded before recording admission"
    );
    crate::rt::timeout_at(deadline, start)
        .await
        .map_err(|_| {
            bmux_error::err!(
                "requested recording could not start: playbook deadline exceeded; recording start outcome is uncertain and was not retried"
            )
        })?
        .context("requested recording could not start")
}

fn recording_setup_skipped_steps(steps: &[Step], error: &str) -> Vec<StepResult> {
    steps
        .iter()
        .map(|step| StepResult {
            index: step.index,
            action: step.action.name().to_owned(),
            status: StepStatus::Skip,
            elapsed_ms: 0,
            detail: Some(format!("skipped: {error}")),
            expected: None,
            actual: None,
            failure_captures: None,
            render_summary: None,
            continue_on_error: step.continue_on_error,
        })
        .collect()
}

/// Start a recording on the server, optionally filtered to a specific session.
pub async fn start_recording(client: &mut BmuxClient, session_id: Option<Uuid>) -> Result<Uuid> {
    let summary: RecordingSummary = recording_commands::client::start(
        client,
        session_id,
        true, // capture_input
        None, // name
        None, // profile: server default (Functional)
        Some(playbook_recording_event_kinds()),
    )
    .await?
    .map(Into::into)
    .map_err(recording_plugin_error)
    .map_err(|e| bmux_error::err!("recording start failed: {e}"))?;
    Ok(summary.id)
}

async fn start_real_attach_playbook_runtime(
    host: &dyn HostAdapter,
    sandbox: Option<&SandboxServer>,
    session_id: Uuid,
    context_id: Option<Uuid>,
    viewport: (u16, u16),
    export: Option<ManagedExport>,
) -> Result<RealAttachPlaybookRuntime> {
    let runtime = host
        .start_real_attach(RealAttachRequest {
            session_id,
            context_id,
            sandbox: sandbox.map(|sandbox| Roots::from(sandbox.paths())),
            viewport,
            export,
        })
        .await?;
    Ok(RealAttachPlaybookRuntime(runtime))
}

/// Execute a single step.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
pub async fn execute_step(
    step: &Step,
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: &mut Option<Uuid>,
    attached: &mut bool,
    events_subscribed: &mut bool,
    attach_runtime: &mut Option<AttachInputRuntime>,
    viewport_cols: &u16,
    viewport_rows: &u16,
    snapshots: &mut Vec<SnapshotCapture>,
    deadline: Instant,
    display_track: &mut Option<super::display_track::PlaybookDisplayTrackWriter>,
    runtime_vars: &mut RuntimeVars,
    visual_interactive: &mut Option<VisualInteractiveState>,
    real_attach_runtime: Option<&RealAttachPlaybookRuntime>,
    step_position: usize,
    total_steps: usize,
) -> Result<Option<String>> {
    execute_step_paced(
        step,
        client,
        inspector,
        session_id,
        attached,
        events_subscribed,
        attach_runtime,
        viewport_cols,
        viewport_rows,
        snapshots,
        deadline,
        display_track,
        runtime_vars,
        visual_interactive,
        real_attach_runtime,
        step_position,
        total_steps,
        None,
        crate::PlaybackSpeed::Instant,
        &std::sync::atomic::AtomicU64::new(0),
    )
    .await
}

/// Run a step, then let the programs of `start-program` finish what it made
/// them do. The next step finds their panes final, however busy the machine is.
#[allow(clippy::too_many_arguments)] // Those of `dispatch_step`.
async fn execute_step_paced(
    step: &Step,
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: &mut Option<Uuid>,
    attached: &mut bool,
    events_subscribed: &mut bool,
    attach_runtime: &mut Option<AttachInputRuntime>,
    viewport_cols: &u16,
    viewport_rows: &u16,
    snapshots: &mut Vec<SnapshotCapture>,
    deadline: Instant,
    display_track: &mut Option<super::display_track::PlaybookDisplayTrackWriter>,
    runtime_vars: &mut RuntimeVars,
    visual_interactive: &mut Option<VisualInteractiveState>,
    real_attach_runtime: Option<&RealAttachPlaybookRuntime>,
    step_position: usize,
    total_steps: usize,
    managed: Option<&super::managed::ManagedRun>,
    playback_speed: crate::PlaybackSpeed,
    pacing_credit: &std::sync::atomic::AtomicU64,
) -> Result<Option<String>> {
    let result = dispatch_step(
        step,
        client,
        inspector,
        session_id,
        attached,
        events_subscribed,
        attach_runtime,
        viewport_cols,
        viewport_rows,
        snapshots,
        deadline,
        display_track,
        runtime_vars,
        visual_interactive,
        real_attach_runtime,
        step_position,
        total_steps,
        managed,
        playback_speed,
        pacing_credit,
    )
    .await?;
    if !inspector.programs.is_empty() && reaches_programs(&step.action) {
        if let Some(runtime) = real_attach_runtime
            && is_attach_input(&step.action)
        {
            // The attachment sends a pane's input without waiting for an answer.
            // A round trip on its connection comes after what it sent.
            let (cols, rows) = inspector.viewport_size();
            runtime.resize(cols, rows, deadline).await?;
        }
        crate::program::settle(client, inspector, *session_id).await?;
    }
    Ok(result)
}

/// Whether an action goes through the attachment rather than to the server.
const fn is_attach_input(action: &Action) -> bool {
    matches!(
        action,
        Action::SendAttach { .. }
            | Action::PrefixKey { .. }
            | Action::AttachCommand { .. }
            | Action::PasteAttach { .. }
            | Action::TerminalEvent(_)
    )
}

/// Whether an action can give a program input, a size or an end.
const fn reaches_programs(action: &Action) -> bool {
    is_attach_input(action)
        || matches!(
            action,
            Action::NewSession { .. }
                | Action::KillSession { .. }
                | Action::SplitPane { .. }
                | Action::FocusPane { .. }
                | Action::ClosePane { .. }
                | Action::SendKeys { .. }
                | Action::SendBytes { .. }
                | Action::ResizeViewport { .. }
                | Action::InvokeService { .. }
                | Action::Program(_)
        )
}

// The same dispatcher is used by automated, interactive and managed execution.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::cast_possible_truncation
)]
async fn dispatch_step(
    step: &Step,
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: &mut Option<Uuid>,
    attached: &mut bool,
    events_subscribed: &mut bool,
    attach_runtime: &mut Option<AttachInputRuntime>,
    viewport_cols: &u16,
    viewport_rows: &u16,
    snapshots: &mut Vec<SnapshotCapture>,
    deadline: Instant,
    display_track: &mut Option<super::display_track::PlaybookDisplayTrackWriter>,
    runtime_vars: &mut RuntimeVars,
    visual_interactive: &mut Option<VisualInteractiveState>,
    real_attach_runtime: Option<&RealAttachPlaybookRuntime>,
    _step_position: usize,
    _total_steps: usize,
    managed: Option<&super::managed::ManagedRun>,
    playback_speed: crate::PlaybackSpeed,
    pacing_credit: &std::sync::atomic::AtomicU64,
) -> Result<Option<String>> {
    if let Some(runtime) = real_attach_runtime {
        // An uncertain delivery fences every later action, including direct
        // pane input and new-session, not just the next attach keystroke.
        runtime.ensure_input_resolved()?;
    }
    if let Some(runtime) = real_attach_runtime
        && let Some(observed) = runtime.0.attached_session_id()?
        && Some(observed) != *session_id
    {
        reconcile_real_attach_target(observed, client, session_id, runtime_vars).await?;
    }
    visual_checkpoint_during_step(
        visual_interactive,
        client,
        inspector,
        *session_id,
        *attached,
    )
    .await?;

    let result = match &step.action {
        Action::NewSession { name } => {
            let resolved_name = name.as_ref().map(|n| runtime_vars.resolve_opt(n));
            if let Some(runtime) = real_attach_runtime {
                let mut action = "plugin:bmux.workspaces:new-session".to_owned();
                if let Some(name) = &resolved_name {
                    action.push_str(" --name ");
                    action.push_str(&serde_json::to_string(name)?);
                }
                let target = runtime.0.send_action(action, deadline).await?;
                reconcile_real_attach_target(target, client, session_id, runtime_vars).await?;
                runtime_vars.session_name = resolved_name;
                return Ok(Some(format!("session_id={target}")));
            }
            let (sid, initial_context) = if managed.is_some() {
                // Session allocation deliberately does not create a tab. The
                // managed attach must start from a real context so subsequent
                // tabs can navigate back to this original shell.
                let context = bmux_contexts_plugin_api::contexts_commands::client::create_context(
                    client,
                    resolved_name.clone(),
                    BTreeMap::from([("workspace".to_owned(), "default".to_owned())]),
                )
                .await
                .context("managed initial context creation failed")?
                .map_err(|error| {
                    bmux_error::err!("managed initial context creation failed: {error:?}")
                })?;
                (
                    context
                        .session_id
                        .context("created context has no session")?,
                    Some(context.id),
                )
            } else {
                (
                    typed_new_session_playbook(client, resolved_name.clone()).await?,
                    None,
                )
            };
            debug!("created session {sid}");

            // Update runtime vars
            runtime_vars.session_id = Some(sid);
            runtime_vars.session_name = resolved_name;
            runtime_vars.pane_count = 1;
            runtime_vars.focused_pane = 1;

            // Attach to the session
            let grant = if let Some(context_id) = initial_context {
                client
                    .attach_context_grant(bmux_context_state::ContextSelector::ById(context_id))
                    .await
            } else {
                client.attach_grant(SessionSelector::ById(sid)).await
            }
            .map_err(|e| bmux_error::err!("attach grant failed: {e}"))?;
            let attach_info = client
                .open_attach_stream_info(&grant)
                .await
                .map_err(|e| bmux_error::err!("attach open failed: {e}"))?;
            client
                .attach_set_viewport(sid, *viewport_cols, *viewport_rows)
                .await
                .map_err(|e| bmux_error::err!("set viewport failed: {e}"))?;

            *session_id = Some(sid);
            *attached = true;
            // A new session changes the input target, not the lifetime of the
            // runner's navigation history. Replacing this runtime discarded all
            // previously created contexts, leaving next/previous tab with only
            // the newest context to navigate.
            if let Some(runtime) = attach_runtime.as_mut() {
                runtime.select_attachment(&attach_info)?;
            } else {
                *attach_runtime =
                    Some(AttachInputRuntime::new(attach_info, client.host().clone())?);
            }
            let current_context_id = current_context_playbook(client)
                .await
                .ok()
                .flatten()
                .map(|context| context.id);
            if let Some(runtime) = attach_runtime.as_mut() {
                runtime.state.attached_id = sid;
                runtime.state.attached_context_id = current_context_id.or(grant.context_id);
                if let Some(context_id) = runtime.state.attached_context_id
                    && !runtime.state.window_context_ids.contains(&context_id)
                {
                    runtime.state.window_context_ids.push(context_id);
                }
                runtime.state.scrollback_active = false;
                runtime.state.scrollback_offset = 0;
                runtime.processor.set_scroll_mode(false)?;
            }

            // Drain initial output to let the shell start up
            drain_output_until_idle(
                client,
                inspector,
                sid,
                Duration::from_millis(500),
                display_track,
                visual_interactive,
                *attached,
            )
            .await?;

            Ok(Some(format!("session_id={sid}")))
        }

        Action::KillSession { name } => {
            let selector = SessionSelector::ByName(name.clone());
            let killed_id = typed_kill_session_playbook(client, selector).await?;
            // Only clear state if we killed the session we were attached to.
            if *session_id == Some(killed_id) {
                *session_id = None;
                *attached = false;
                *attach_runtime = None;
            }
            Ok(None)
        }

        Action::SplitPane { direction, ratio } => {
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;
            let ipc_dir = match direction {
                SplitDirection::Vertical => PaneSplitDirection::Vertical,
                SplitDirection::Horizontal => PaneSplitDirection::Horizontal,
            };
            let ack = tabs_commands::client::split_pane(
                client,
                Some(ipc_to_windows_selector(SessionSelector::ById(sid))),
                None,
                ipc_split_to_windows_direction(ipc_dir),
                ratio.map(split_ratio_percent),
            )
            .await
            .map_err(|e| bmux_error::err!("split-pane transport failed: {e}"))?
            .map_err(|e| bmux_error::err!("split-pane failed: {e:?}"))?;
            let pane_id = ack
                .pane_id
                .ok_or_else(|| bmux_error::err!("split-pane returned no pane id"))?;

            // Let the new pane shell start
            drain_output_until_idle(
                client,
                inspector,
                sid,
                Duration::from_millis(300),
                display_track,
                visual_interactive,
                *attached,
            )
            .await?;

            runtime_vars.pane_count += 1;

            Ok(Some(format!("pane_id={pane_id}")))
        }

        Action::FocusPane { target } => {
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;
            let selector = pane_to_windows_selector(&PaneSelector::ByIndex(*target));
            tabs_commands::client::focus_pane_by_selector(
                client,
                Some(ipc_to_windows_selector(SessionSelector::ById(sid))),
                selector,
            )
            .await
            .map_err(|e| bmux_error::err!("focus-pane transport failed: {e}"))?
            .map_err(|e| bmux_error::err!("focus-pane failed: {e:?}"))?;
            runtime_vars.focused_pane = *target;
            Ok(None)
        }

        Action::ClosePane { target } => {
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;
            let selector = target.as_ref().map_or_else(
                || pane_to_windows_selector(&PaneSelector::Active),
                |idx| pane_to_windows_selector(&PaneSelector::ByIndex(*idx)),
            );
            tabs_commands::client::close_pane_by_selector(
                client,
                Some(ipc_to_windows_selector(SessionSelector::ById(sid))),
                selector,
            )
            .await
            .map_err(|e| bmux_error::err!("close-pane transport failed: {e}"))?
            .map_err(|e| bmux_error::err!("close-pane failed: {e:?}"))?;
            runtime_vars.pane_count = runtime_vars.pane_count.saturating_sub(1);
            Ok(None)
        }

        Action::SendKeys { keys, pane } => {
            if let Some(real_attach) = real_attach_runtime {
                real_attach.ensure_input_resolved()?;
            }
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;
            if pane.is_none()
                && attach_runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.state.scrollback_active)
            {
                bail!(
                    "send-keys targets pane input while attach scrollback is active; use send-attach key='<chord>' for UI-mode key handling"
                );
            }
            let resolved_keys = runtime_vars.resolve_bytes(keys);

            let speed = managed.map_or(Ok(playback_speed), super::managed::ManagedRun::speed)?;
            if speed != crate::PlaybackSpeed::Instant {
                // Resolve once, even for the active pane. Focus changes while
                // paused never retarget a partially entered command.
                let layout = client
                    .attach_layout(sid)
                    .await
                    .map_err(|e| bmux_error::err!("layout for paced input failed: {e}"))?;
                let pane_id = layout
                    .panes
                    .iter()
                    .find(|p| pane.map_or(p.focused, |index| p.index == index))
                    .map(|p| p.id)
                    .ok_or_else(|| bmux_error::err!("paced input target unavailable"))?;
                let chunks = super::pacing::chunks(&resolved_keys);
                if let Some(control) = managed {
                    control.typing_progress(0, chunks.len())?;
                }
                for (position, chunk) in chunks.iter().enumerate() {
                    if position > 0 {
                        super::pacing::wait(managed, playback_speed, true, pacing_credit).await?;
                    }
                    super::pacing::checkpoint(managed).await?;
                    if let Some(real_attach) = real_attach_runtime {
                        real_attach
                            .ensure_input_resolved()
                            .map_err(|_| bmux_error::Error::new(super::pacing::UnresolvedInput))?;
                    }
                    let accepted = client
                        .pane_direct_input(sid, pane_id, chunk.to_vec())
                        .await
                        .map_err(|_| bmux_error::Error::new(super::pacing::UnresolvedInput))?;
                    if accepted != chunk.len() {
                        return Err(bmux_error::Error::new(super::pacing::UnresolvedInput));
                    }
                    if let Some(control) = managed {
                        control.typing_progress(position + 1, chunks.len())?;
                    }
                }
            } else if let Some(target_index) = pane {
                // Pane-targeted send: resolve the pane index to a UUID and use
                // PaneDirectInput to write bytes directly without focus changes.
                let layout = client
                    .attach_layout(sid)
                    .await
                    .map_err(|e| bmux_error::err!("layout for pane lookup failed: {e}"))?;
                let pane_id = layout
                    .panes
                    .iter()
                    .find(|p| p.index == *target_index)
                    .map(|p| p.id)
                    .ok_or_else(|| bmux_error::err!("pane index {target_index} not found"))?;

                client
                    .pane_direct_input(sid, pane_id, resolved_keys.clone())
                    .await
                    .map_err(|e| {
                        bmux_error::err!("send-keys to pane {target_index} failed: {e}")
                    })?;
            } else {
                client
                    .attach_input(sid, resolved_keys)
                    .await
                    .map_err(|e| bmux_error::err!("send-keys failed: {e}"))?;
            }
            if let Some(dt) = display_track.as_mut() {
                let _ = dt.record_activity(DisplayActivityKind::Input);
            }
            Ok(None)
        }

        Action::SendBytes { hex } => {
            if let Some(real_attach) = real_attach_runtime {
                real_attach.ensure_input_resolved()?;
            }
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;
            client
                .attach_input(sid, hex.clone())
                .await
                .map_err(|e| bmux_error::err!("send-bytes failed: {e}"))?;
            if let Some(dt) = display_track.as_mut() {
                let _ = dt.record_activity(DisplayActivityKind::Input);
            }
            Ok(None)
        }

        Action::Sleep { duration } => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let sleep_dur = (*duration).min(remaining);
            let sleep_start = Instant::now();
            while sleep_start.elapsed() < sleep_dur {
                visual_checkpoint_during_step(
                    visual_interactive,
                    client,
                    inspector,
                    *session_id,
                    *attached,
                )
                .await?;
                let remaining_chunk = sleep_dur.saturating_sub(sleep_start.elapsed());
                let chunk = remaining_chunk.min(Duration::from_millis(50));
                if chunk.is_zero() {
                    break;
                }
                crate::rt::sleep(chunk).await;
                if let Some(real_attach) = real_attach_runtime {
                    real_attach.record_pending_output(display_track);
                }
            }
            Ok(None)
        }

        Action::WaitFor {
            pattern,
            pane,
            timeout,
            retry,
        } => {
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;

            // Resolve variables in the pattern before compiling the regex.
            let resolved_pattern = runtime_vars.resolve_opt(pattern);

            // Compile regex once, not on every poll iteration.
            let re = switchy_regex::Regex::new(&resolved_pattern)
                .with_context(|| format!("invalid regex: {resolved_pattern}"))?;

            let max_attempts = (*retry).max(1);
            let mut last_err = None;

            for attempt in 0..max_attempts {
                if attempt > 0 {
                    // Brief drain between retry attempts.
                    drain_output_until_idle(
                        client,
                        inspector,
                        sid,
                        Duration::from_millis(200),
                        display_track,
                        visual_interactive,
                        *attached,
                    )
                    .await?;
                }

                let wait_deadline = Instant::now()
                    + (*timeout).min(deadline.saturating_duration_since(Instant::now()));
                let mut poll_delay = Duration::from_millis(10);

                let result = loop {
                    visual_checkpoint_during_step(
                        visual_interactive,
                        client,
                        inspector,
                        *session_id,
                        *attached,
                    )
                    .await?;

                    // Drain any pending output (lower threshold for WaitFor's retry loop)
                    drain_output_with_threshold(
                        client,
                        inspector,
                        sid,
                        Duration::from_millis(100),
                        display_track,
                        visual_interactive,
                        *attached,
                        3,
                    )
                    .await?;

                    // Refresh screen state
                    let snapshot = inspector.refresh(client, sid).await?;
                    let pane_idx = inspector.resolve_pane_index(*pane, &snapshot)?;

                    if inspector.pane_matches_compiled(pane_idx, &re) {
                        break Ok(Some(format!("matched pattern '{resolved_pattern}'")));
                    }

                    if Instant::now() >= wait_deadline {
                        let screen_text = inspector
                            .pane_text(pane_idx)
                            .unwrap_or_else(|| "<no text>".to_string());
                        break Err(StepFailure::assertion(
                            format!(
                                "wait-for timed out after {}ms on pane {} waiting for pattern '{resolved_pattern}' (attempt {}/{})",
                                timeout.as_millis(),
                                pane_idx,
                                attempt + 1,
                                max_attempts,
                            ),
                            resolved_pattern.clone(),
                            screen_text,
                        ));
                    }

                    visual_checkpoint_during_step(
                        visual_interactive,
                        client,
                        inspector,
                        *session_id,
                        *attached,
                    )
                    .await?;
                    crate::rt::sleep(poll_delay).await;
                    poll_delay = (poll_delay * 2).min(Duration::from_millis(200));
                };

                match result {
                    Ok(detail) => return Ok(detail),
                    Err(err) => {
                        if attempt + 1 < max_attempts {
                            info!(
                                "wait-for attempt {}/{} failed, retrying",
                                attempt + 1,
                                max_attempts
                            );
                        }
                        last_err = Some(err);
                    }
                }
            }

            // All attempts exhausted.
            Err(last_err.unwrap().into())
        }

        Action::Snapshot { id } => {
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;

            drain_output_until_idle(
                client,
                inspector,
                sid,
                Duration::from_millis(200),
                display_track,
                visual_interactive,
                *attached,
            )
            .await?;
            let _snapshot = inspector.refresh(client, sid).await?;
            let panes = inspector.capture_all();

            snapshots.push(SnapshotCapture {
                id: id.clone(),
                panes,
            });

            Ok(Some(format!("snapshot '{id}' captured")))
        }

        Action::AssertScreen {
            pane,
            contains,
            not_contains,
            matches,
            equals,
            resource,
            scrollback,
        } => {
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;

            drain_output_until_idle(
                client,
                inspector,
                sid,
                Duration::from_millis(200),
                display_track,
                visual_interactive,
                *attached,
            )
            .await?;
            let snapshot = inspector.refresh(client, sid).await?;
            let pane_idx = inspector.resolve_pane_index(*pane, &snapshot)?;
            let text = if *scrollback {
                inspector.pane_scrollback_text(pane_idx)
            } else {
                inspector.pane_text(pane_idx)
            }
            .unwrap_or_else(|| "<no text>".to_string());

            if let Some(needle) = contains {
                let resolved = runtime_vars.resolve_opt(needle);
                if !text.contains(&resolved) {
                    return Err(StepFailure::assertion(
                        format!("assert-screen: pane {pane_idx} does not contain '{resolved}'"),
                        resolved,
                        text,
                    )
                    .into());
                }
            }

            if let Some(needle) = not_contains {
                let resolved = runtime_vars.resolve_opt(needle);
                if text.contains(&resolved) {
                    return Err(StepFailure::assertion(
                        format!(
                            "assert-screen: pane {pane_idx} unexpectedly contains '{resolved}'"
                        ),
                        format!("not '{resolved}'"),
                        text,
                    )
                    .into());
                }
            }

            if let Some(pattern) = matches {
                let resolved = runtime_vars.resolve_opt(pattern);
                let re =
                    Regex::new(&resolved).with_context(|| format!("invalid regex: {resolved}"))?;
                if !re.is_match(&text) {
                    return Err(StepFailure::assertion(
                        format!("assert-screen: pane {pane_idx} does not match '{resolved}'"),
                        resolved,
                        text,
                    )
                    .into());
                }
            }

            if let Some(expected) = equals {
                let resolved = runtime_vars.resolve_opt(expected);
                if !same_text(&resolved, &text) {
                    return Err(StepFailure::assertion(
                        format!("assert-screen: pane {pane_idx} does not equal the given text"),
                        resolved,
                        text,
                    )
                    .into());
                }
            }

            if let Some(name) = resource {
                let expected = inspector.programs.read_resource(name)?;
                let snapshot = inspector
                    .pane_snapshot(pane_idx)
                    .context("the pane's screen is not available")?;
                let actual = crate::program::screen_file::write(&snapshot);
                if let Some((wanted, shown)) =
                    crate::program::screen_file::first_difference(&expected, &actual)
                {
                    return Err(StepFailure::assertion(
                        format!(
                            "assert-screen: pane {pane_idx} is not as in '{name}': expected '{wanted}', got '{shown}'"
                        ),
                        expected,
                        actual,
                    )
                    .into());
                }
            }

            Ok(None)
        }

        Action::Program(program) => {
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;
            if let Some(real_attach) = real_attach_runtime {
                // Its first resize must not come after the program's first screen.
                let (cols, rows) = inspector.viewport_size();
                real_attach.resize(cols, rows, deadline).await?;
            }
            crate::program::execute(program, client, inspector, sid, runtime_vars, deadline).await
        }

        Action::AssertLayout { pane_count } => {
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;

            let snapshot = inspector.refresh(client, sid).await?;
            #[allow(clippy::cast_possible_truncation)]
            let actual_count = snapshot.panes.len() as u32;

            if actual_count != *pane_count {
                return Err(StepFailure::assertion(
                    format!("assert-layout: expected {pane_count} panes, got {actual_count}"),
                    pane_count.to_string(),
                    actual_count.to_string(),
                )
                .into());
            }

            Ok(None)
        }

        Action::AssertCursor { pane, row, col } => {
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;

            let snapshot = inspector.refresh(client, sid).await?;
            let pane_idx = inspector.resolve_pane_index(*pane, &snapshot)?;

            let (actual_row, actual_col) = inspector
                .pane_cursor(pane_idx)
                .context("pane cursor not available")?;

            if actual_row != *row || actual_col != *col {
                return Err(StepFailure::assertion(
                    format!(
                        "assert-cursor: expected ({row},{col}), got ({actual_row},{actual_col})"
                    ),
                    format!("({row},{col})"),
                    format!("({actual_row},{actual_col})"),
                )
                .into());
            }

            Ok(None)
        }

        Action::ResizeViewport { cols, rows } => {
            let sid = require_session(*session_id)?;
            if *attached {
                client
                    .attach_set_viewport(sid, *cols, *rows)
                    .await
                    .map_err(|e| bmux_error::err!("resize-viewport failed: {e}"))?;
            }
            inspector.update_viewport(*cols, *rows);
            if let Some(real_attach) = real_attach_runtime {
                // Return once the attachment has taken the new size: reads
                // after this step never see a frame it rendered for the old one.
                let target = real_attach
                    .resize(*cols, *rows, deadline)
                    .await
                    .map_err(|e| bmux_error::err!("real-attach resize failed: {e}"))?;
                reconcile_real_attach_target(target, client, session_id, runtime_vars).await?;
            }
            if let Some(ref mut dt) = *display_track {
                let _ = dt.record_resize(*cols, *rows);
            }
            Ok(None)
        }

        Action::AttachCommand { action } => {
            let runtime = real_attach_runtime.context("attach-command requires an owned attach")?;
            runtime.wait_until_ready().await?;
            let target = runtime
                .0
                .send_action(runtime_vars.resolve_opt(action), deadline)
                .await?;
            reconcile_real_attach_target(target, client, session_id, runtime_vars).await?;
            Ok(Some(format!("session_id={target}")))
        }
        Action::WaitRendered { contains, timeout } => {
            let runtime = real_attach_runtime.context("wait-rendered requires an owned attach")?;
            let expected = runtime_vars.resolve_opt(contains);
            let until = deadline.min(Instant::now() + *timeout);
            loop {
                runtime.ensure_input_resolved()?;
                if runtime
                    .0
                    .rendered_text()
                    .is_ok_and(|text| text.contains(&expected))
                {
                    if let Some(target) = runtime.0.attached_session_id()? {
                        reconcile_real_attach_target(target, client, session_id, runtime_vars)
                            .await?;
                    }
                    break;
                }
                if Instant::now() >= until {
                    let text = runtime
                        .0
                        .rendered_text()
                        .unwrap_or_else(|error| format!("{error:#}"));
                    bail!("wait-rendered timed out waiting for {expected:?}:\n{text}");
                }
                crate::rt::sleep(Duration::from_millis(25)).await;
            }
            Ok(None)
        }
        Action::PasteAttach { text } => {
            let real_attach =
                real_attach_runtime.context("paste-attach requires an owned attach")?;
            real_attach
                .send_paste(text, deadline)
                .await
                .map_err(|error| bmux_error::err!("paste-attach failed: {error}"))?;
            Ok(Some(format!("pasted_bytes={}", text.len())))
        }

        Action::SendAttach { key } => {
            if let Some(real_attach) = real_attach_runtime {
                execute_real_attach_chord(
                    key,
                    real_attach,
                    client,
                    inspector,
                    session_id,
                    runtime_vars,
                    deadline,
                )
                .await
                .map_err(|e| bmux_error::err!("send-attach failed: {e}"))?;
                return Ok(Some(format!(
                    "real_attach_output_bytes={}",
                    real_attach.0.output_byte_count()?
                )));
            }

            execute_attach_chord(
                key,
                client,
                inspector,
                session_id,
                attached,
                attach_runtime,
                runtime_vars,
            )
            .await
            .map_err(|e| bmux_error::err!("send-attach failed: {e}"))?;
            let detail = attach_runtime.as_ref().map(|runtime| {
                format!(
                    "scrollback_active={} scrollback_offset={}",
                    runtime.state.scrollback_active, runtime.state.scrollback_offset
                )
            });
            Ok(detail)
        }

        Action::PrefixKey { key } => {
            let prefix = real_attach_runtime.map_or("ctrl+a", |runtime| runtime.0.prefix_chord());
            let key = format!("{prefix} {key}");
            if let Some(real_attach) = real_attach_runtime {
                execute_real_attach_chord(
                    &key,
                    real_attach,
                    client,
                    inspector,
                    session_id,
                    runtime_vars,
                    deadline,
                )
                .await
                .map_err(|e| bmux_error::err!("prefix-key failed: {e}"))?;
                return Ok(Some(format!(
                    "real_attach_output_bytes={}",
                    real_attach.0.output_byte_count()?
                )));
            }

            execute_attach_chord(
                &key,
                client,
                inspector,
                session_id,
                attached,
                attach_runtime,
                runtime_vars,
            )
            .await
            .map_err(|e| bmux_error::err!("prefix-key failed: {e}"))?;
            let detail = attach_runtime.as_ref().map(|runtime| {
                format!(
                    "scrollback_active={} scrollback_offset={}",
                    runtime.state.scrollback_active, runtime.state.scrollback_offset
                )
            });
            Ok(detail)
        }

        Action::WaitForEvent { event, timeout } => {
            let _sid = require_session(*session_id)?;

            // Subscribe to events on first use.
            if !*events_subscribed {
                client
                    .subscribe_events()
                    .await
                    .map_err(|e| bmux_error::err!("event subscription failed: {e}"))?;
                *events_subscribed = true;
            }

            let resolved_event = runtime_vars.resolve_opt(event);
            let wait_deadline =
                Instant::now() + (*timeout).min(deadline.saturating_duration_since(Instant::now()));
            let mut poll_delay = Duration::from_millis(25);

            loop {
                visual_checkpoint_during_step(
                    visual_interactive,
                    client,
                    inspector,
                    *session_id,
                    *attached,
                )
                .await?;

                let events = client
                    .poll_events(32)
                    .await
                    .map_err(|e| bmux_error::err!("poll events failed: {e}"))?;

                for evt in &events {
                    if event_matches(evt, &resolved_event) {
                        return Ok(Some(format!("matched event '{resolved_event}'")));
                    }
                }

                if Instant::now() >= wait_deadline {
                    return Err(StepFailure::msg(format!(
                        "wait-for-event timed out after {}ms waiting for '{resolved_event}'",
                        timeout.as_millis()
                    ))
                    .into());
                }

                visual_checkpoint_during_step(
                    visual_interactive,
                    client,
                    inspector,
                    *session_id,
                    *attached,
                )
                .await?;
                crate::rt::sleep(poll_delay).await;
                poll_delay = (poll_delay * 2).min(Duration::from_millis(250));
            }
        }

        Action::InvokeService {
            capability,
            kind,
            interface_id,
            operation,
            payload,
        } => {
            let resolved_payload = runtime_vars.resolve_opt(payload);
            let ipc_kind = match kind {
                ServiceKind::Query => InvokeServiceKind::Query,
                ServiceKind::Command => InvokeServiceKind::Command,
            };
            let response_bytes = client
                .invoke_service_raw(
                    capability.clone(),
                    ipc_kind,
                    interface_id.clone(),
                    operation.clone(),
                    resolved_payload.into_bytes(),
                )
                .await
                .map_err(|e| bmux_error::err!("invoke-service failed: {e}"))?;

            let detail = if response_bytes.is_empty() {
                None
            } else {
                Some(
                    String::from_utf8(response_bytes)
                        .unwrap_or_else(|e| format!("<{} bytes binary>", e.into_bytes().len())),
                )
            };
            Ok(detail)
        }

        Action::Screen => {
            let sid = require_session(*session_id)?;
            require_attached(*attached)?;
            drain_output_until_idle(
                client,
                inspector,
                sid,
                Duration::from_millis(200),
                display_track,
                visual_interactive,
                *attached,
            )
            .await?;
            let snapshot = inspector.refresh(client, sid).await?;
            let _ = snapshot; // satisfy the borrow checker
            let captures = inspector.capture_all();
            // Serialize the pane captures as JSON for inclusion in step detail.
            let json = serde_json::to_string(&captures).unwrap_or_else(|_| "[]".to_string());
            Ok(Some(json))
        }

        Action::Status => {
            let sid_detail = session_id.map_or("none".to_string(), |id| id.to_string());
            let detail = format!(
                "session_id={}, pane_count={}, focused_pane={}",
                sid_detail, runtime_vars.pane_count, runtime_vars.focused_pane,
            );
            Ok(Some(detail))
        }

        Action::AssertRendered { contains, matches } => {
            let runtime =
                real_attach_runtime.context("assert-rendered requires an attach driver")?;
            let text = runtime.0.rendered_text()?;
            if let Some(expected) = contains {
                let expected = runtime_vars.resolve_opt(expected);
                ensure!(
                    text.contains(&expected),
                    "rendered output did not contain '{expected}':\n{text}"
                );
            }
            if let Some(pattern) = matches {
                let pattern = runtime_vars.resolve_opt(pattern);
                ensure!(
                    switchy_regex::Regex::new(&pattern)?.is_match(&text),
                    "rendered output did not match '{pattern}':\n{text}"
                );
            }
            Ok(None)
        }
        Action::RenderMark { .. } | Action::AssertRender { .. } => {
            bail!("render trace actions are handled by the playbook runner")
        }
        Action::Locate { id, text } if real_attach_runtime.is_some() => {
            let runtime = real_attach_runtime.context("locate requires an attach driver")?;
            let text = runtime_vars.resolve_opt(text);
            let rendered = runtime.0.rendered_text()?;
            let location = locate_rendered_text(&rendered, &text)
                .with_context(|| format!("could not locate '{text}' in:\n{rendered}"))?;
            for (field, value) in [
                ("start_col", location.start_col),
                ("end_col", location.end_col),
                ("center_col", location.center_col),
                ("row", location.row),
            ] {
                runtime_vars
                    .static_vars
                    .insert(format!("{id}.{field}"), value.to_string());
            }
            Ok(Some(format!(
                "{id}: cols {}-{} row {}",
                location.start_col, location.end_col, location.row
            )))
        }
        Action::TerminalEvent(event) if real_attach_runtime.is_some() => {
            let runtime =
                real_attach_runtime.context("terminal-event requires an attach driver")?;
            let input = AttachInput::Mouse(playbook_mouse_event(event, runtime_vars)?);
            runtime.wait_until_ready().await?;
            let target = runtime
                .send_input(input, deadline)
                .await
                .map_err(|e| bmux_error::err!("terminal-event failed: {e}"))?;
            reconcile_real_attach_target(target, client, session_id, runtime_vars).await?;
            Ok(Some(format!(
                "real_attach_output_bytes={}",
                runtime.0.output_byte_count()?
            )))
        }
        Action::SeedTabList { .. }
        | Action::SeedPaneText { .. }
        | Action::SeedPaneLayout { .. }
        | Action::Render
        | Action::Locate { .. }
        | Action::TerminalEvent(_)
        | Action::AssertEffect { .. }
        | Action::AssertNoEffect { .. }
        | Action::AssertState { .. }
        | Action::SetConfig { .. } => {
            bail!(
                "attach simulation actions require @driver attach-sim (locate and terminal-event also run with @driver real-attach)"
            )
        }
    };
    if result.is_ok()
        && matches!(
            &step.action,
            Action::NewSession { .. }
                | Action::SendKeys { .. }
                | Action::SendBytes { .. }
                | Action::SplitPane { .. }
                | Action::FocusPane { .. }
                | Action::ClosePane { .. }
        )
    {
        super::pacing::wait(managed, playback_speed, false, pacing_credit).await?;
    }
    result
}

/// Whether a screen shows this text, blanks at the ends of rows and rows at the
/// end aside: a terminal does not tell them from cells that nothing wrote.
fn same_text(expected: &str, actual: &str) -> bool {
    fn rows(text: &str) -> Vec<&str> {
        text.trim_end().lines().map(str::trim_end).collect()
    }
    rows(expected) == rows(actual)
}

pub async fn reconcile_real_attach_target(
    observed: Uuid,
    client: &mut BmuxClient,
    session_id: &mut Option<Uuid>,
    runtime_vars: &mut RuntimeVars,
) -> Result<()> {
    if Some(observed) == *session_id {
        return Ok(());
    }
    let grant = client
        .attach_grant(SessionSelector::ById(observed))
        .await
        .context("playbook retarget grant failed")?;
    client
        .open_attach_stream_info(&grant)
        .await
        .context("playbook retarget open failed")?;
    // Publish the local target only after the control stream has opened.
    debug!(previous_target = ?session_id, target = %observed, "playbook control target reconciled");
    *session_id = Some(observed);
    runtime_vars.session_id = Some(observed);
    Ok(())
}

async fn execute_real_attach_chord(
    chord: &str,
    real_attach: &RealAttachPlaybookRuntime,
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: &mut Option<Uuid>,
    runtime_vars: &mut RuntimeVars,
    deadline: Instant,
) -> Result<()> {
    require_session(*session_id)?;
    // Establish the initial attachment before sending input: None -> initial
    // target is startup, not completion of a retarget requested by this chord.
    real_attach.wait_until_ready().await?;

    let committed_target = real_attach
        .send_chord(client.host().as_ref(), chord, deadline)
        .await?;
    reconcile_real_attach_target(committed_target, client, session_id, runtime_vars).await?;
    let sid = require_session(*session_id)?;
    let snapshot = inspector.refresh(client, sid).await?;
    runtime_vars.pane_count = u32::try_from(snapshot.panes.len()).unwrap_or(u32::MAX);
    if let Some(focused) = snapshot.panes.iter().find(|pane| pane.focused) {
        runtime_vars.focused_pane = focused.index;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::cast_possible_truncation)]
async fn execute_attach_chord(
    chord: &str,
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: &mut Option<Uuid>,
    attached: &mut bool,
    attach_runtime: &mut Option<AttachInputRuntime>,
    runtime_vars: &mut RuntimeVars,
) -> Result<()> {
    let sid = require_session(*session_id)?;
    require_attached(*attached)?;
    let runtime = attach_runtime
        .as_mut()
        .context("attach input runtime not initialized; create a session first")?;

    runtime.state.attached_id = sid;
    runtime
        .processor
        .set_scroll_mode(runtime.state.scrollback_active)?;

    let strokes = runtime
        .host
        .parse_key_chord(chord)
        .map_err(|e| bmux_error::err!("invalid attach key chord '{chord}': {e}"))?;
    for stroke in &strokes {
        let actions = runtime.processor.process_stroke(*stroke)?;
        apply_attach_runtime_actions(actions, client, sid, inspector, runtime).await?;
    }

    let trailing_actions = runtime.processor.flush()?;
    apply_attach_runtime_actions(trailing_actions, client, sid, inspector, runtime).await?;

    *session_id = Some(runtime.state.attached_id);
    *attached = true;

    let snapshot = inspector.refresh(client, runtime.state.attached_id).await?;
    runtime_vars.pane_count = snapshot.panes.len() as u32;
    if let Some(focused) = snapshot.panes.iter().find(|pane| pane.focused) {
        runtime_vars.focused_pane = focused.index;
    }

    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn apply_attach_runtime_actions(
    actions: Vec<bmux_keybind::RuntimeAction>,
    client: &mut BmuxClient,
    sid: Uuid,
    inspector: &ScreenInspector,
    runtime: &mut AttachInputRuntime,
) -> Result<()> {
    for runtime_action in actions {
        match runtime_action {
            bmux_keybind::RuntimeAction::ForwardToPane(bytes)
            | bmux_keybind::RuntimeAction::ForwardUntyped(bytes) => {
                client
                    .attach_input(sid, bytes)
                    .await
                    .map_err(|e| bmux_error::err!("attach input failed: {e}"))?;
            }
            bmux_keybind::RuntimeAction::Detach => {
                bail!("attach input requested detach; unsupported inside playbook step")
            }
            bmux_keybind::RuntimeAction::EnterScrollMode => {
                runtime.state.scrollback_active = true;
            }
            bmux_keybind::RuntimeAction::ExitScrollMode
            | bmux_keybind::RuntimeAction::ConfirmScrollback => {
                runtime.state.scrollback_active = false;
                runtime.state.scrollback_offset = 0;
            }
            bmux_keybind::RuntimeAction::ScrollUpLine => {
                if runtime.state.scrollback_active {
                    runtime.state.scrollback_offset =
                        runtime.state.scrollback_offset.saturating_add(1);
                }
            }
            bmux_keybind::RuntimeAction::ScrollDownLine => {
                if runtime.state.scrollback_active {
                    runtime.state.scrollback_offset =
                        runtime.state.scrollback_offset.saturating_sub(1);
                }
            }
            bmux_keybind::RuntimeAction::ScrollUpPage => {
                if runtime.state.scrollback_active {
                    runtime.state.scrollback_offset =
                        runtime.state.scrollback_offset.saturating_add(20);
                }
            }
            bmux_keybind::RuntimeAction::ScrollDownPage => {
                if runtime.state.scrollback_active {
                    runtime.state.scrollback_offset =
                        runtime.state.scrollback_offset.saturating_sub(20);
                }
            }
            bmux_keybind::RuntimeAction::ScrollUpHalfPage => {
                if runtime.state.scrollback_active {
                    runtime.state.scrollback_offset =
                        runtime.state.scrollback_offset.saturating_add(10);
                }
            }
            bmux_keybind::RuntimeAction::ScrollDownHalfPage => {
                if runtime.state.scrollback_active {
                    runtime.state.scrollback_offset =
                        runtime.state.scrollback_offset.saturating_sub(10);
                }
            }
            bmux_keybind::RuntimeAction::ScrollTop => {
                if runtime.state.scrollback_active {
                    runtime.state.scrollback_offset = usize::MAX / 2;
                }
            }
            bmux_keybind::RuntimeAction::ScrollBottom => {
                if runtime.state.scrollback_active {
                    runtime.state.scrollback_offset = 0;
                }
            }
            bmux_keybind::RuntimeAction::PluginCommand {
                plugin_id,
                command_name,
                args,
            } => {
                let total_started = Instant::now();
                let before_session_id = runtime.state.attached_id;
                let before_context_started = Instant::now();
                let before_context_id = if plugin_id == "bmux.tabs" {
                    if runtime.state.attached_context_id.is_some() {
                        runtime.state.attached_context_id
                    } else {
                        current_context_playbook(client)
                            .await
                            .ok()
                            .flatten()
                            .map(|context| context.id)
                    }
                } else {
                    None
                };
                let before_context_us = before_context_started.elapsed().as_micros();
                if let Some(context_id) = before_context_id {
                    runtime.state.attached_context_id = Some(context_id);
                    if !runtime.state.window_context_ids.contains(&context_id) {
                        runtime.state.window_context_ids.push(context_id);
                    }
                }
                let run_started = Instant::now();
                let mut selected_context_id = None;
                let mut window_cycle_timing = None;
                let use_production_pipeline =
                    PlaybookAttachCommandExecution::should_use_production_for(&command_name);
                let response = if !use_production_pipeline
                    && plugin_id == "bmux.tabs"
                    && command_name == "next-tab"
                {
                    let (context_id, timing) =
                        cycle_known_window_playbook(client, runtime, false).await?;
                    selected_context_id = Some(context_id);
                    window_cycle_timing = Some(timing);
                    PluginCliCommandResponse::new(0)
                } else if !use_production_pipeline
                    && plugin_id == "bmux.tabs"
                    && command_name == "prev-tab"
                {
                    let (context_id, timing) =
                        cycle_known_window_playbook(client, runtime, true).await?;
                    selected_context_id = Some(context_id);
                    window_cycle_timing = Some(timing);
                    PluginCliCommandResponse::new(0)
                } else if !use_production_pipeline
                    && plugin_id == "bmux.tabs"
                    && command_name == "goto-tab"
                {
                    let (context_id, timing) =
                        goto_known_window_playbook(client, runtime, &args).await?;
                    selected_context_id = Some(context_id);
                    window_cycle_timing = Some(timing);
                    PluginCliCommandResponse::new(0)
                } else if use_production_pipeline {
                    let execution = run_plugin_command_pipeline_playbook(
                        client,
                        &plugin_id,
                        &command_name,
                        args,
                    )
                    .await?;
                    selected_context_id = execution.selected_context_id;
                    execution.response
                } else {
                    run_plugin_command_playbook(client, &plugin_id, &command_name, args)
                        .await?
                        .response
                };
                let run_us = run_started.elapsed().as_micros();
                if let Some(timing) = window_cycle_timing {
                    emit_attach_phase_timing(&serde_json::json!({
                        "phase": "attach.window_cycle",
                        "plugin_id": plugin_id,
                        "command_name": command_name,
                        "known_contexts": timing.known_contexts,
                        "before_context_us": before_context_us,
                        "resolve_us": timing.resolve_us,
                        "invoke_us": timing.invoke_us,
                        "fallback_us": timing.fallback_us,
                        "total_us": timing.total_us,
                    }));
                }
                if let Some(error) = response.error {
                    emit_attach_phase_timing(&serde_json::json!({
                        "phase": "attach.plugin_command",
                        "plugin_id": plugin_id,
                        "command_name": command_name,
                        "status": "run_error",
                        "before_session_id": before_session_id,
                        "attached_session_id": runtime.state.attached_id,
                        "before_context_us": before_context_us,
                        "run_us": run_us,
                        "retarget_us": 0_u128,
                        "total_us": total_started.elapsed().as_micros(),
                    }));
                    bail!(
                        "plugin command {plugin_id}:{command_name} failed: {error} (exit_code={})",
                        response.exit_code
                    );
                }
                if response.exit_code != 0 {
                    emit_attach_phase_timing(&serde_json::json!({
                        "phase": "attach.plugin_command",
                        "plugin_id": plugin_id,
                        "command_name": command_name,
                        "status": "nonzero",
                        "before_session_id": before_session_id,
                        "attached_session_id": runtime.state.attached_id,
                        "before_context_us": before_context_us,
                        "run_us": run_us,
                        "retarget_us": 0_u128,
                        "total_us": total_started.elapsed().as_micros(),
                    }));
                    bail!(
                        "plugin command {plugin_id}:{command_name} exited with status {}",
                        response.exit_code
                    );
                }
                let retarget_started = Instant::now();
                if let Some(context_id) = selected_context_id {
                    retarget_attach_to_context_playbook(
                        client,
                        inspector,
                        runtime,
                        context_id,
                        0,
                        Some(&plugin_id),
                        Some(&command_name),
                    )
                    .await?;
                } else {
                    retarget_attach_to_current_context_playbook(
                        client,
                        inspector,
                        runtime,
                        Some(&plugin_id),
                        Some(&command_name),
                    )
                    .await?;
                }
                let retarget_us = retarget_started.elapsed().as_micros();
                if plugin_id == "bmux.tabs"
                    && command_name == "new-tab"
                    && let Some(context_id) = runtime.state.attached_context_id
                    && !runtime.state.window_context_ids.contains(&context_id)
                {
                    runtime.state.window_context_ids.push(context_id);
                }
                emit_attach_phase_timing(&serde_json::json!({
                    "phase": "attach.plugin_command",
                    "plugin_id": plugin_id,
                    "command_name": command_name,
                    "status": "ok",
                    "before_session_id": before_session_id,
                    "attached_session_id": runtime.state.attached_id,
                    "before_context_us": before_context_us,
                    "run_us": run_us,
                    "retarget_us": retarget_us,
                    "total_us": total_started.elapsed().as_micros(),
                }));
            }
            bmux_keybind::RuntimeAction::NoOp
            | bmux_keybind::RuntimeAction::Quit
            | bmux_keybind::RuntimeAction::ShowHelp
            | bmux_keybind::RuntimeAction::BeginSelection
            | bmux_keybind::RuntimeAction::MoveCursorLeft
            | bmux_keybind::RuntimeAction::MoveCursorRight
            | bmux_keybind::RuntimeAction::MoveCursorUp
            | bmux_keybind::RuntimeAction::MoveCursorDown
            | bmux_keybind::RuntimeAction::MoveCursorLineStart
            | bmux_keybind::RuntimeAction::MoveCursorLineEnd
            | bmux_keybind::RuntimeAction::MoveCursorNextWord
            | bmux_keybind::RuntimeAction::MoveCursorPreviousWord
            | bmux_keybind::RuntimeAction::MoveCursorWordEnd
            | bmux_keybind::RuntimeAction::BeginLineSelection
            | bmux_keybind::RuntimeAction::BeginBlockSelection
            | bmux_keybind::RuntimeAction::SearchForward
            | bmux_keybind::RuntimeAction::SearchBackward
            | bmux_keybind::RuntimeAction::SearchNext
            | bmux_keybind::RuntimeAction::SearchPrevious
            | bmux_keybind::RuntimeAction::CopyScrollback
            | bmux_keybind::RuntimeAction::ExitMode
            | bmux_keybind::RuntimeAction::EnterMode(_)
            | bmux_keybind::RuntimeAction::SwitchProfile(_) => {}
        }
        runtime
            .processor
            .set_scroll_mode(runtime.state.scrollback_active)
            .unwrap();
    }
    Ok(())
}

pub fn require_session(session_id: Option<Uuid>) -> Result<Uuid> {
    session_id.context("no session — use new-session first")
}

pub fn require_attached(attached: bool) -> Result<()> {
    if !attached {
        bail!("not attached to a session");
    }
    Ok(())
}

/// Drain output from the attached session until idle.
///
/// "Idle" is defined as `idle_threshold` consecutive empty reads separated by
/// 25ms gaps. The default threshold is 5 consecutive empty reads (125ms of
/// silence). For the `wait-for` polling loop, a lower threshold of 3 is
/// acceptable since the outer loop will re-drain on the next iteration.
///
/// Optionally captures output bytes to a display track writer for GIF export.
pub async fn drain_output_until_idle(
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: Uuid,
    max_wait: Duration,
    display_track: &mut Option<super::display_track::PlaybookDisplayTrackWriter>,
    visual_interactive: &mut Option<VisualInteractiveState>,
    attached: bool,
) -> Result<()> {
    drain_output_with_threshold(
        client,
        inspector,
        session_id,
        max_wait,
        display_track,
        visual_interactive,
        attached,
        5,
    )
    .await
}

/// Same as `drain_output_until_idle` but with a configurable idle threshold.
#[allow(clippy::too_many_arguments)]
pub async fn drain_output_with_threshold(
    client: &mut BmuxClient,
    inspector: &mut ScreenInspector,
    session_id: Uuid,
    max_wait: Duration,
    display_track: &mut Option<super::display_track::PlaybookDisplayTrackWriter>,
    visual_interactive: &mut Option<VisualInteractiveState>,
    attached: bool,
    idle_threshold: u8,
) -> Result<()> {
    let started = Instant::now();
    let mut idle_polls = 0u8;

    while started.elapsed() < max_wait {
        visual_checkpoint_during_step(
            visual_interactive,
            client,
            inspector,
            Some(session_id),
            attached,
        )
        .await?;

        let drain = inspector
            .drain_incremental_output(client, session_id, ATTACH_OUTPUT_MAX_BYTES)
            .await
            .map_err(|e| bmux_error::err!("drain output failed: {e}"))?;

        if !drain.focused_output.is_empty()
            && let Some(ref mut dt) = *display_track
        {
            let _ = dt.record_frame_bytes(&drain.focused_output);
        }

        if !drain.output_still_pending && inspector.is_settled() {
            break;
        }
        if drain.had_activity {
            idle_polls = 0;
            crate::rt::sleep(Duration::from_millis(10)).await;
        } else if !drain.output_still_pending && !drain.any_sync_update_active {
            idle_polls += 1;
            if idle_polls >= idle_threshold {
                break;
            }
            crate::rt::sleep(Duration::from_millis(25)).await;
        } else {
            idle_polls = 0;
            crate::rt::sleep(Duration::from_millis(10)).await;
        }
    }

    Ok(())
}

/// Recursively copy a directory and its contents.
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("failed creating {}", dst.display()))?;
    for entry in
        std::fs::read_dir(src).with_context(|| format!("failed reading {}", src.display()))?
    {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path).with_context(|| {
                format!(
                    "failed copying {} -> {}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Match a server event against a user-specified event name string.
fn event_matches(event: &bmux_ipc::Event, name: &str) -> bool {
    matches!(
        (event, name),
        (bmux_ipc::Event::ServerStarted, "server_started")
            | (bmux_ipc::Event::ServerStopping, "server_stopping")
    ) || plugin_bus_event_matches(event, name)
}

fn plugin_bus_event_matches(event: &bmux_ipc::Event, name: &str) -> bool {
    let bmux_ipc::Event::PluginBusEvent { kind, payload } = event else {
        return false;
    };
    if kind == bmux_pane_runtime_plugin_api::pane_runtime_events::EVENT_KIND.as_str() {
        return pane_runtime_plugin_bus_event_matches(payload, name);
    }
    if kind == bmux_recording_plugin_api::recording_events::EVENT_KIND.as_str() {
        return recording_plugin_bus_event_matches(payload, name);
    }
    if kind != bmux_clients_plugin_api::clients_events::EVENT_KIND.as_str() {
        return session_plugin_bus_event_matches(kind, payload, name);
    }
    serde_json::from_slice::<bmux_clients_plugin_api::clients_events::ClientEvent>(payload).is_ok_and(
        |event| {
            matches!(
                (event, name),
                (
                    bmux_clients_plugin_api::clients_events::ClientEvent::Attached { .. },
                    "client_attached"
                ) | (
                    bmux_clients_plugin_api::clients_events::ClientEvent::Detached { .. },
                    "client_detached"
                ) | (
                    bmux_clients_plugin_api::clients_events::ClientEvent::FollowStarted { .. },
                    "follow_started"
                ) | (
                    bmux_clients_plugin_api::clients_events::ClientEvent::FollowStopped { .. },
                    "follow_stopped"
                ) | (
                    bmux_clients_plugin_api::clients_events::ClientEvent::FollowTargetGone { .. },
                    "follow_target_gone"
                ) | (
                    bmux_clients_plugin_api::clients_events::ClientEvent::FollowTargetChanged { .. },
                    "follow_target_changed"
                )
            )
        },
    )
}

fn pane_runtime_plugin_bus_event_matches(payload: &[u8], name: &str) -> bool {
    serde_json::from_slice::<bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent>(payload)
        .is_ok_and(|event| {
            matches!(
                (event, name),
                (
                    bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent::ClientAttached { .. },
                    "client_attached"
                ) | (
                    bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent::ClientDetached { .. },
                    "client_detached"
                ) | (
                    bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent::Exited { .. },
                    "pane_exited"
                ) | (
                    bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent::Restarted { .. },
                    "pane_restarted"
                ) | (
                    bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent::OutputAvailable { .. },
                    "pane_output_available"
                ) | (
                    bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent::ImageAvailable { .. },
                    "pane_image_available"
                ) | (
                    bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent::AttachViewChanged { .. },
                    "attach_view_changed"
                )
            )
        })
}

fn recording_plugin_bus_event_matches(payload: &[u8], name: &str) -> bool {
    serde_json::from_slice::<bmux_recording_plugin_api::recording_events::RecordingEvent>(payload)
        .is_ok_and(|event| {
            matches!(
                (event, name),
                (
                    bmux_recording_plugin_api::recording_events::RecordingEvent::Started { .. },
                    "recording_started"
                ) | (
                    bmux_recording_plugin_api::recording_events::RecordingEvent::Stopped { .. },
                    "recording_stopped"
                )
            )
        })
}

fn session_plugin_bus_event_matches(kind: &str, payload: &[u8], name: &str) -> bool {
    if kind != bmux_sessions_plugin_api::sessions_events::EVENT_KIND.as_str() {
        return false;
    }
    serde_json::from_slice::<bmux_sessions_plugin_api::sessions_events::SessionEvent>(payload)
        .is_ok_and(|event| {
            matches!(
                (event, name),
                (
                    bmux_sessions_plugin_api::sessions_events::SessionEvent::Created { .. },
                    "session_created"
                ) | (
                    bmux_sessions_plugin_api::sessions_events::SessionEvent::Removed { .. },
                    "session_removed"
                )
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_counts_cells_by_character_on_the_matching_row() {
        let rendered = "top\n│ ╭ <idle:alpha> │ <active:gamma>";
        let gamma = locate_rendered_text(rendered, "<active:gamma>").unwrap();
        assert_eq!(
            (gamma.start_col, gamma.end_col, gamma.center_col, gamma.row),
            (19, 32, 25, 1)
        );
        assert!(locate_rendered_text(rendered, "missing").is_none());
    }

    #[test]
    fn mouse_terminal_events_carry_the_decoded_report() {
        use crate::host::{MouseButton, MouseEvent, MousePhase};
        use crate::terminal_input::terminal_event_from_mouse;
        use bmux_terminal::event::{MouseButton as Button, MouseEventKind};
        let event = |phase, button| MouseEvent {
            phase,
            button,
            col: 4,
            row: 7,
        };
        let TermEvent::Mouse(drag) =
            terminal_event_from_mouse(event(MousePhase::Drag, Some(MouseButton::Left))).unwrap()
        else {
            panic!("a mouse event");
        };
        assert_eq!(drag.kind, MouseEventKind::Drag(Button::Left));
        assert_eq!((drag.column, drag.row), (4, 7));
        assert!(terminal_event_from_mouse(event(MousePhase::Up, None)).is_err());
        assert!(terminal_event_from_mouse(event(MousePhase::ScrollUp, None)).is_ok());
    }

    #[switchy_async::test]
    async fn requested_recording_preserves_provider_id_and_starts_once() {
        let id = Uuid::new_v4();
        let starts = std::sync::atomic::AtomicUsize::new(0);
        let actual = requested_recording_start(Instant::now() + Duration::from_secs(1), async {
            starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(id)
        })
        .await
        .unwrap();
        assert_eq!(actual, id);
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[switchy_async::test]
    async fn requested_recording_errors_are_not_success_or_retried() {
        for reason in [
            "NotFound: no provider for recording-commands/start",
            "recording runtime unavailable",
            "corrupt recording response",
        ] {
            let starts = std::sync::atomic::AtomicUsize::new(0);
            let error = requested_recording_start(Instant::now() + Duration::from_secs(1), async {
                starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(bmux_error::Error::msg(reason))
            })
            .await
            .unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("requested recording could not start"));
            assert!(message.contains(reason));
            assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    // Not in simulator builds: the engine's deadlines are on the real clock.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test]
    async fn requested_recording_timeout_is_uncertain_and_never_replayed() {
        let starts = std::sync::atomic::AtomicUsize::new(0);
        let error = requested_recording_start(Instant::now() + Duration::from_millis(20), async {
            starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<Result<Uuid>>().await
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("outcome is uncertain"));
        assert!(error.to_string().contains("was not retried"));
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[switchy_async::test]
    async fn requested_recording_expired_budget_does_not_admit_start() {
        let starts = std::sync::atomic::AtomicUsize::new(0);
        let error = requested_recording_start(Instant::now(), async {
            starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Uuid::new_v4())
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("before recording admission"));
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn recording_setup_failure_skips_original_actions_without_assertion_metadata() {
        let (mut playbook, _) = super::super::parse_dsl::parse_dsl(
            "new-session\nsend-keys keys='echo must-not-run'\nassert-screen contains='must-not-run'\n",
        )
        .unwrap();
        playbook.steps[0].continue_on_error = true;
        let results = recording_setup_skipped_steps(&playbook.steps, "recording start failed");
        assert_eq!(results.len(), playbook.steps.len());
        for (result, step) in results.iter().zip(&playbook.steps) {
            assert_eq!(result.index, step.index);
            assert_eq!(result.action, step.action.name());
            assert_eq!(result.status, StepStatus::Skip);
            assert_eq!(result.continue_on_error, step.continue_on_error);
            assert_eq!(result.elapsed_ms, 0);
            assert!(result.expected.is_none());
            assert!(result.actual.is_none());
            assert!(result.failure_captures.is_none());
            assert!(
                result
                    .detail
                    .as_deref()
                    .unwrap()
                    .contains("recording start failed")
            );
        }
    }

    #[test]
    fn selecting_attachment_preserves_navigation_order_and_resets_scrollback() {
        let first_context = Uuid::new_v4();
        let second_context = Uuid::new_v4();
        let first_session = Uuid::new_v4();
        let second_session = Uuid::new_v4();
        let mut state = AttachInputState {
            attached_id: first_session,
            attached_context_id: Some(first_context),
            window_context_ids: vec![first_context],
            scrollback_active: true,
            scrollback_offset: 42,
        };

        state.select_target(second_session, Some(second_context));
        assert_eq!(state.attached_id, second_session);
        assert_eq!(state.attached_context_id, Some(second_context));
        assert_eq!(
            state.window_context_ids,
            vec![first_context, second_context]
        );
        assert!(!state.scrollback_active);
        assert_eq!(state.scrollback_offset, 0);

        state.select_target(first_session, Some(first_context));
        assert_eq!(
            state.window_context_ids,
            vec![first_context, second_context]
        );
        state.select_target(second_session, None);
        assert_eq!(state.attached_context_id, None);
        assert_eq!(
            state.window_context_ids,
            vec![first_context, second_context]
        );
    }
    fn pane_capture(index: u32, screen_text: &str) -> PaneCapture {
        PaneCapture {
            index,
            focused: index == 1,
            screen_text: screen_text.to_string(),
            cursor_row: 0,
            cursor_col: 0,
        }
    }

    #[test]
    fn render_delta_records_semantic_trace_ops() {
        let before = vec![pane_capture(1, "prompt> old\nsame")];
        let after = vec![pane_capture(1, "prompt> new\nsame")];

        let summary = summarize_playbook_render_delta(Some(&before), Some(&after));

        assert_eq!(summary.frames, 1);
        assert_eq!(summary.full_frame_frames, 0);
        assert_eq!(
            summary.trace_ops,
            vec![PlaybookRenderTraceOp::PaneRowSegment {
                pane: 1,
                row: 0,
                start_col: 8,
                cells: 3,
            }]
        );
        validate_render_assertion(
            "mark",
            &summary,
            &RenderAssertion {
                expected_trace_ops: Some(summary.trace_ops.clone()),
                ..RenderAssertion::default()
            },
        )
        .expect("matching semantic trace should pass");
    }

    #[test]
    fn render_delta_records_full_frame_trace_op() {
        let after = vec![pane_capture(1, "prompt>")];

        let summary = summarize_playbook_render_delta(None, Some(&after));

        assert_eq!(summary.frames, 1);
        assert_eq!(summary.full_frame_frames, 1);
        assert_eq!(
            summary.trace_ops,
            vec![
                PlaybookRenderTraceOp::FullFrame,
                PlaybookRenderTraceOp::PaneRowSegment {
                    pane: 1,
                    row: 0,
                    start_col: 0,
                    cells: 7,
                },
            ]
        );
    }

    #[test]
    fn render_assertion_reports_trace_snapshot_mismatch() {
        let summary = PlaybookRenderSummary {
            frames: 1,
            trace_ops: vec![PlaybookRenderTraceOp::PaneRowSegment {
                pane: 1,
                row: 0,
                start_col: 0,
                cells: 4,
            }],
            ..PlaybookRenderSummary::default()
        };

        let error = validate_render_assertion(
            "mark",
            &summary,
            &RenderAssertion {
                expected_trace_ops: Some(vec![PlaybookRenderTraceOp::PaneRowSegment {
                    pane: 1,
                    row: 0,
                    start_col: 0,
                    cells: 3,
                }]),
                ..RenderAssertion::default()
            },
        )
        .expect_err("mismatched semantic trace should fail");

        assert!(
            error.to_string().contains("expected_trace_ops expected"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn attach_trace_summary_records_actual_semantic_ops() {
        let mut trace = AttachRenderTrace::new();
        trace.push(AttachTraceOp::StatusLine { row: 23, cells: 80 });
        trace.push(AttachTraceOp::PaneRowFull {
            surface_index: 0,
            row: 2,
            cells: 6,
        });
        trace.push(AttachTraceOp::ExtensionOps {
            surface_index: 2,
            regions: 1,
            full_surface: false,
        });
        trace.push(AttachTraceOp::HelpOverlay {
            rows: 3,
            cells: 120,
        });
        trace.push(AttachTraceOp::Cursor {
            surface_index: 0,
            visible: true,
        });
        let mut surface_panes = BTreeMap::new();
        surface_panes.insert(0, 1);
        let facts = PlaybookAttachRenderFrameFacts {
            scene_render: AttachSceneRenderStats {
                pane_rows_emitted: 1,
                pane_cells_emitted: 6,
                extension_cache_hits: 1,
                ..AttachSceneRenderStats::default()
            },
            frame_bytes: 256,
            damage_rects: 2,
            damage_area_cells: 12,
            full_surface_fallbacks: 1,
            ..PlaybookAttachRenderFrameFacts::default()
        };
        let summary = summarize_attach_render_trace(&trace, &facts, &surface_panes);

        assert_eq!(summary.frames, 1);
        assert_eq!(summary.row_segments_emitted, 1);
        assert_eq!(summary.cells_emitted, 6);
        assert_eq!(summary.frame_bytes, 256);
        assert_eq!(summary.damage_rects, 2);
        assert_eq!(summary.damage_area_cells, 12);
        assert_eq!(summary.full_surface_fallbacks, 1);
        assert_eq!(summary.status_rendered_frames, 1);
        assert_eq!(summary.overlay_rendered_frames, 1);
        assert_eq!(
            summary.emitted_row_segments,
            vec![PlaybookRenderRowSegmentRef {
                pane: 1,
                row: 2,
                start_col: 0,
                cells: 6,
            }]
        );
        assert_eq!(
            summary.trace_ops,
            vec![
                PlaybookRenderTraceOp::StatusLine,
                PlaybookRenderTraceOp::PaneRowFull {
                    pane: 1,
                    row: 2,
                    cells: 6,
                },
                PlaybookRenderTraceOp::ExtensionOps {
                    surface: 2,
                    regions: 1,
                    full_surface: false,
                },
                PlaybookRenderTraceOp::HelpOverlay,
                PlaybookRenderTraceOp::Cursor {
                    pane: 1,
                    visible: true,
                },
            ]
        );
    }

    #[test]
    fn parse_interactive_prompt_command_supports_shortcuts_and_defaults() {
        assert_eq!(
            parse_interactive_prompt_command("").expect("empty means next"),
            InteractivePromptCommand::RunNextStep
        );
        assert_eq!(
            parse_interactive_prompt_command("n").expect("n should parse"),
            InteractivePromptCommand::RunNextStep
        );
        assert_eq!(
            parse_interactive_prompt_command("c").expect("c should parse"),
            InteractivePromptCommand::ContinueRemaining
        );
        assert_eq!(
            parse_interactive_prompt_command("l").expect("l should parse"),
            InteractivePromptCommand::ContinueRemaining
        );
        assert_eq!(
            parse_interactive_prompt_command("s").expect("s should parse"),
            InteractivePromptCommand::ShowScreen
        );
        assert_eq!(
            parse_interactive_prompt_command("q").expect("q should parse"),
            InteractivePromptCommand::AbortRun
        );
    }

    #[test]
    fn parse_interactive_prompt_command_parses_inline_dsl() {
        let command = parse_interactive_prompt_command(": send-keys keys='echo hi\\r'")
            .expect("dsl should parse");
        assert_eq!(
            command,
            InteractivePromptCommand::RunDsl("send-keys keys='echo hi\\r'".to_string())
        );
    }

    #[test]
    fn parse_interactive_prompt_command_rejects_unknown_input() {
        let error = parse_interactive_prompt_command("mystery").expect_err("should fail");
        assert!(
            error
                .to_string()
                .contains("unknown interactive command 'mystery'"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn resolve_interactive_mode_prefers_visual_for_tty() {
        assert_eq!(
            resolve_interactive_mode(true, true, true),
            PlaybookInteractiveMode::Visual
        );
        assert_eq!(
            resolve_interactive_mode(true, true, false),
            PlaybookInteractiveMode::Prompt
        );
        assert_eq!(
            resolve_interactive_mode(false, true, true),
            PlaybookInteractiveMode::Disabled
        );
    }

    #[test]
    fn parse_visual_control_action_maps_live_controls() {
        let make_key = |code, modifiers| KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: bmux_terminal::event::KeyEventState::NONE,
            alternates: bmux_terminal::event::KeyAlternates::default(),
        };

        assert_eq!(
            parse_visual_control_action(make_key(TermKeyCode::Char(' '), KeyModifiers::NONE)),
            Some(VisualControlAction::TogglePause)
        );
        assert_eq!(
            parse_visual_control_action(make_key(TermKeyCode::Char('l'), KeyModifiers::NONE)),
            Some(VisualControlAction::ContinueLive)
        );
        assert_eq!(
            parse_visual_control_action(make_key(TermKeyCode::Char('n'), KeyModifiers::NONE)),
            Some(VisualControlAction::StepOnce)
        );
        assert_eq!(
            parse_visual_control_action(make_key(TermKeyCode::Char(':'), KeyModifiers::NONE)),
            Some(VisualControlAction::PromptDsl)
        );
        assert_eq!(
            parse_visual_control_action(make_key(TermKeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(VisualControlAction::Abort)
        );
    }
}
