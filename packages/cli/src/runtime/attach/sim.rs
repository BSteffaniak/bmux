use super::adapters::{AttachClock, FixedAttachClock};
use super::input::{TerminalGeometry, TerminalMouseEvent};
#[cfg(test)]
use super::prompt_ui::AttachInternalPromptAction;
use super::prompt_ui::PromptKeyDisposition;
use super::runtime::{
    AttachPointerContinuation, attach_key_event_actions, attach_mouse_forward_bytes_for_target,
    build_attach_help_lines, continue_attach_builtin_pointer_owner, handle_attach_ui_action_at,
    maybe_begin_attach_mouse_selection_drag, reduce_attach_mouse_floating_drag_event,
    reduce_attach_mouse_resize_event,
};
use super::state::{AttachPointerOwner, AttachUiEffect, AttachViewState, PaneRenderBuffer};
use crate::input::{InputProcessor, RuntimeAction};
#[cfg(test)]
use crate::runtime::prompt::PromptRequest;
use bmux_attach_layout_protocol::{
    AttachFocusTarget, AttachLayer, AttachRect, AttachScene, AttachSurface, AttachSurfaceKind,
    PaneLayoutNode, PaneState, PaneSummary,
};
use bmux_client::{AttachLayoutState, AttachOpenInfo};
use bmux_config::BmuxConfig;
use bmux_error::{Result, bail};
use bmux_keyboard::{KeyCode as BmuxKeyCode, KeyStroke};
use bmux_terminal::event::{
    Event as TermEvent, KeyCode as TermKeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers,
};
use switchy_uuid::Uuid;

#[cfg_attr(
    not(feature = "playbook-host"),
    expect(
        dead_code,
        reason = "the playbook engine queries simulated screens; tests only render them"
    )
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachSimLocatedText {
    pub start_col: u16,
    pub end_col: u16,
    pub center_col: u16,
    pub row: u16,
}

pub struct AttachSimHarness {
    geometry: TerminalGeometry,
    rendered_status: String,
    view_state: AttachViewState,
    input_processor: InputProcessor,
    effects: Vec<AttachUiEffect>,
    forwarded_bytes: Vec<Vec<u8>>,
    clock: FixedAttachClock,
}

#[cfg_attr(
    not(feature = "playbook-host"),
    expect(
        dead_code,
        reason = "the playbook engine queries simulated screens; tests only render them"
    )
)]
impl AttachSimHarness {
    pub fn new(cols: u16, rows: u16) -> Self {
        let session_id = Uuid::from_u128(1);
        let view_state = AttachViewState::new(AttachOpenInfo {
            context_id: None,
            session_id,
            can_write: true,
        });
        Self {
            geometry: TerminalGeometry { cols, rows },
            rendered_status: String::new(),
            view_state,
            input_processor: InputProcessor::new(crate::input::Keymap::default_runtime(), false),
            effects: Vec::new(),
            forwarded_bytes: Vec::new(),
            clock: FixedAttachClock::new(switchy_time::instant_now()),
        }
    }

    pub fn resize_viewport(&mut self, cols: u16, rows: u16) {
        self.geometry = TerminalGeometry { cols, rows };
        self.render();
    }

    pub fn render(&mut self) -> &str {
        self.rendered_status = if self.view_state.help_open() {
            "HELP".to_string()
        } else if self.view_state.prompt.is_active() {
            "PROMPT".to_string()
        } else {
            String::new()
        };
        &self.rendered_status
    }

    #[cfg(test)]
    pub const fn set_clock(&mut self, now: std::time::Instant) {
        self.clock.set_now(now);
    }

    #[cfg(test)]
    pub fn advance_clock(&mut self, duration: std::time::Duration) {
        self.clock.advance(duration);
    }

    pub fn send_mouse(&mut self, event: TerminalMouseEvent) {
        if !self.view_state.mouse.config.enabled
            || self.view_state.help_open()
            || self.view_state.prompt.is_active()
        {
            self.view_state.mouse.clear_pointer_gestures();
            return;
        }
        if !self.view_state.can_write {
            self.view_state.mouse.clear_mutation_pointer_gestures();
        }

        let mut reduction = match self.view_state.mouse.pointer_owner() {
            Some(AttachPointerOwner::Plugin) => return,
            _ => match continue_attach_builtin_pointer_owner(
                &mut self.view_state,
                event,
                self.clock.now(),
                self.geometry,
            ) {
                AttachPointerContinuation::Owned(reduction) => reduction,
                AttachPointerContinuation::Unowned => super::state::AttachUiReduction::ignored(),
            },
        };
        if !reduction.consumed {
            if self.try_forward_mouse(event) {
                return;
            }
            if !self.view_state.can_write {
                return;
            }
            reduction =
                reduce_attach_mouse_resize_event(&mut self.view_state, event, self.clock.now());
        }
        if !reduction.consumed {
            reduction = reduce_attach_mouse_floating_drag_event(&mut self.view_state, event);
        }
        if !reduction.consumed
            && matches!(
                (event.phase, event.button),
                (
                    super::input::TerminalMousePhase::Down,
                    Some(super::input::TerminalMouseButton::Left)
                )
            )
            && let Some(mouse_event) = event.to_terminal()
        {
            let target = self.mouse_content_target(event);
            if maybe_begin_attach_mouse_selection_drag(&mut self.view_state, target, mouse_event) {
                reduction = super::state::AttachUiReduction::consumed();
            }
        }
        if !reduction.consumed {
            return;
        }
        for effect in reduction.effects {
            self.apply_effect(effect);
        }
        self.render();
    }

    fn mouse_content_target(&self, event: TerminalMouseEvent) -> Option<Uuid> {
        self.view_state
            .cached_layout_state
            .as_ref()
            .and_then(|layout| {
                layout
                    .scene
                    .surfaces
                    .iter()
                    .rev()
                    .find(|surface| {
                        surface.visible
                            && surface.accepts_input
                            && event.col >= surface.rect.x
                            && event.col < surface.rect.x.saturating_add(surface.rect.w)
                            && event.row >= surface.rect.y
                            && event.row < surface.rect.y.saturating_add(surface.rect.h)
                    })
                    .filter(|surface| {
                        event.col >= surface.content_rect.x
                            && event.col
                                < surface
                                    .content_rect
                                    .x
                                    .saturating_add(surface.content_rect.w)
                            && event.row >= surface.content_rect.y
                            && event.row
                                < surface
                                    .content_rect
                                    .y
                                    .saturating_add(surface.content_rect.h)
                    })
                    .and_then(|surface| surface.pane_id)
            })
    }

    fn try_forward_mouse(&mut self, event: TerminalMouseEvent) -> bool {
        if self.view_state.mouse.pointer_owner().is_some() {
            return false;
        }
        let Some(mouse_event) = event.to_terminal() else {
            return false;
        };
        let target = self.mouse_content_target(event);
        let Some(bytes) = attach_mouse_forward_bytes_for_target(
            &self.view_state,
            mouse_event,
            target,
            target.is_some(),
        ) else {
            return false;
        };
        self.forwarded_bytes.push(bytes);
        true
    }

    #[cfg(test)]
    pub fn pointer_owner(&self) -> Option<AttachPointerOwner> {
        self.view_state.mouse.pointer_owner()
    }

    #[cfg(test)]
    pub const fn set_outer_paste_capture_enabled(&mut self, enabled: bool) {
        self.view_state.outer_paste_capture_enabled = enabled;
    }

    #[cfg(test)]
    pub fn set_pane_bracketed_paste(&mut self, pane_id: Uuid, enabled: bool) {
        self.view_state.pane_input_mode_hints.insert(
            pane_id,
            bmux_attach_layout_protocol::AttachInputModeState {
                bracketed_paste: enabled,
                ..bmux_attach_layout_protocol::AttachInputModeState::default()
            },
        );
    }

    #[cfg(test)]
    pub fn focus_pane(&mut self, pane_id: Uuid) {
        self.apply_effect(AttachUiEffect::Focus { pane_id });
    }

    #[cfg(test)]
    pub fn send_paste(&mut self, text: &str) -> bool {
        let Some(bytes) = super::runtime::pane_paste_bytes(&self.view_state, text) else {
            return false;
        };
        self.forwarded_bytes.push(bytes);
        true
    }

    #[cfg(test)]
    pub fn forwarded_mouse_bytes(&self) -> &[Vec<u8>] {
        &self.forwarded_bytes
    }

    #[cfg(test)]
    pub fn open_text_prompt(&mut self) {
        self.view_state.prompt.enqueue_internal(
            PromptRequest::text_input("Value"),
            AttachInternalPromptAction::QuitSession,
        );
    }

    #[cfg(test)]
    pub fn paste_into_prompt(&mut self, text: &str) -> PromptKeyDisposition {
        let disposition = self.view_state.prompt.handle_paste(text);
        if matches!(disposition, PromptKeyDisposition::Consumed) {
            self.view_state
                .dirty
                .mark_overlay_dirty(super::state::AttachDirtySource::PromptOverlay);
        }
        disposition
    }

    #[cfg(test)]
    pub const fn prompt_overlay_dirty(&self) -> bool {
        self.view_state.dirty.overlay_needs_redraw
    }

    #[cfg(test)]
    pub fn open_help_overlay(&mut self) {
        self.view_state.set_help_open(true);
    }

    #[cfg(test)]
    pub fn set_can_write(&mut self, can_write: bool) {
        self.view_state.can_write = can_write;
        if !can_write {
            self.view_state.mouse.clear_mutation_pointer_gestures();
        }
    }

    #[cfg(test)]
    pub fn disable_mouse(&mut self) {
        self.view_state.mouse.config.enabled = false;
        self.view_state.mouse.clear_pointer_gestures();
    }

    #[cfg(test)]
    pub fn enable_pane_mouse_reporting(&mut self) {
        let Some(layout) = self.view_state.cached_layout_state.as_ref() else {
            return;
        };
        for pane in &layout.panes {
            self.view_state.pane_mouse_protocol_hints.insert(
                pane.id,
                bmux_attach_layout_protocol::AttachMouseProtocolState {
                    mode: bmux_attach_layout_protocol::AttachMouseProtocolMode::AnyMotion,
                    encoding: bmux_attach_layout_protocol::AttachMouseProtocolEncoding::Sgr,
                },
            );
        }
    }

    pub fn seed_vertical_split_panes(&mut self) {
        let left_pane = Uuid::from_u128(21);
        let right_pane = Uuid::from_u128(22);
        let height = self.geometry.rows.saturating_sub(1).max(4);
        self.view_state.cached_layout_state = Some(AttachLayoutState {
            context_id: self.view_state.attached_context_id,
            session_id: self.view_state.attached_id,
            focused_pane_id: left_pane,
            panes: vec![
                PaneSummary {
                    id: left_pane,
                    index: 1,
                    name: Some("left".to_string()),
                    focused: true,
                    state: PaneState::Running,
                    state_reason: None,
                },
                PaneSummary {
                    id: right_pane,
                    index: 2,
                    name: Some("right".to_string()),
                    focused: false,
                    state: PaneState::Running,
                    state_reason: None,
                },
            ],
            layout_root: PaneLayoutNode::Split {
                direction: bmux_attach_layout_protocol::PaneSplitDirection::Vertical,
                ratio_percent: 50,
                first: Box::new(PaneLayoutNode::Leaf { pane_id: left_pane }),
                second: Box::new(PaneLayoutNode::Leaf {
                    pane_id: right_pane,
                }),
            },
            scene: AttachScene {
                session_id: self.view_state.attached_id,
                focus: AttachFocusTarget::Pane { pane_id: left_pane },
                surfaces: vec![
                    AttachSurface {
                        id: Uuid::from_u128(23),
                        kind: AttachSurfaceKind::Pane,
                        layer: AttachLayer::Pane,
                        z: 0,
                        pane_id: Some(left_pane),
                        rect: AttachRect {
                            x: 0,
                            y: 0,
                            w: 10,
                            h: height,
                        },
                        content_rect: AttachRect {
                            x: 1,
                            y: 1,
                            w: 8,
                            h: height.saturating_sub(2).max(1),
                        },
                        interactive_regions: Vec::new(),
                        opaque: true,
                        visible: true,
                        accepts_input: true,
                        cursor_owner: true,
                    },
                    AttachSurface {
                        id: Uuid::from_u128(24),
                        kind: AttachSurfaceKind::Pane,
                        layer: AttachLayer::Pane,
                        z: 0,
                        pane_id: Some(right_pane),
                        rect: AttachRect {
                            x: 10,
                            y: 0,
                            w: 10,
                            h: height,
                        },
                        content_rect: AttachRect {
                            x: 11,
                            y: 1,
                            w: 8,
                            h: height.saturating_sub(2).max(1),
                        },
                        interactive_regions: Vec::new(),
                        opaque: true,
                        visible: true,
                        accepts_input: true,
                        cursor_owner: false,
                    },
                ],
            },
            zoomed: false,
        });
    }

    pub fn seed_floating_pane_layout(&mut self) {
        let tiled_pane = Uuid::from_u128(31);
        let floating_pane = Uuid::from_u128(32);
        let height = self.geometry.rows.saturating_sub(1).max(8);
        self.view_state.cached_layout_state = Some(AttachLayoutState {
            context_id: self.view_state.attached_context_id,
            session_id: self.view_state.attached_id,
            focused_pane_id: tiled_pane,
            panes: vec![
                PaneSummary {
                    id: tiled_pane,
                    index: 1,
                    name: Some("tiled".to_string()),
                    focused: true,
                    state: PaneState::Running,
                    state_reason: None,
                },
                PaneSummary {
                    id: floating_pane,
                    index: 2,
                    name: Some("float".to_string()),
                    focused: false,
                    state: PaneState::Running,
                    state_reason: None,
                },
            ],
            layout_root: PaneLayoutNode::Leaf {
                pane_id: tiled_pane,
            },
            scene: AttachScene {
                session_id: self.view_state.attached_id,
                focus: AttachFocusTarget::Pane {
                    pane_id: tiled_pane,
                },
                surfaces: vec![
                    AttachSurface {
                        id: Uuid::from_u128(33),
                        kind: AttachSurfaceKind::Pane,
                        layer: AttachLayer::Pane,
                        z: 0,
                        pane_id: Some(tiled_pane),
                        rect: AttachRect {
                            x: 0,
                            y: 0,
                            w: 40,
                            h: height,
                        },
                        content_rect: AttachRect {
                            x: 1,
                            y: 1,
                            w: 38,
                            h: height.saturating_sub(2).max(1),
                        },
                        interactive_regions: Vec::new(),
                        opaque: true,
                        visible: true,
                        accepts_input: true,
                        cursor_owner: true,
                    },
                    AttachSurface {
                        id: Uuid::from_u128(34),
                        kind: AttachSurfaceKind::FloatingPane,
                        layer: AttachLayer::FloatingPane,
                        z: 10,
                        pane_id: Some(floating_pane),
                        rect: AttachRect {
                            x: 2,
                            y: 2,
                            w: 10,
                            h: 6,
                        },
                        content_rect: AttachRect {
                            x: 3,
                            y: 3,
                            w: 8,
                            h: 4,
                        },
                        interactive_regions: Vec::new(),
                        opaque: true,
                        visible: true,
                        accepts_input: true,
                        cursor_owner: false,
                    },
                ],
            },
            zoomed: false,
        });
    }

    pub fn seed_pane_lines(&mut self, lines: &[&str], cursor_row: u16, cursor_col: u16) {
        let pane_id = Uuid::from_u128(10);
        let content_width = lines
            .iter()
            .map(|line| u16::try_from(line.chars().count()).unwrap_or(u16::MAX))
            .max()
            .unwrap_or(1)
            .max(1);
        let content_height = u16::try_from(lines.len()).unwrap_or(u16::MAX).max(1);
        let outer_width = content_width
            .saturating_add(2)
            .min(self.geometry.cols.max(2));
        let outer_height = content_height
            .saturating_add(2)
            .min(self.geometry.rows.max(2));
        self.view_state.cached_layout_state = Some(AttachLayoutState {
            context_id: self.view_state.attached_context_id,
            session_id: self.view_state.attached_id,
            focused_pane_id: pane_id,
            panes: vec![PaneSummary {
                id: pane_id,
                index: 1,
                name: None,
                focused: true,
                state: PaneState::Running,
                state_reason: None,
            }],
            layout_root: PaneLayoutNode::Leaf { pane_id },
            scene: AttachScene {
                session_id: self.view_state.attached_id,
                focus: AttachFocusTarget::Pane { pane_id },
                surfaces: vec![AttachSurface {
                    id: Uuid::from_u128(11),
                    kind: AttachSurfaceKind::Pane,
                    layer: AttachLayer::Pane,
                    z: 0,
                    pane_id: Some(pane_id),
                    rect: AttachRect {
                        x: 0,
                        y: 0,
                        w: outer_width,
                        h: outer_height,
                    },
                    content_rect: AttachRect {
                        x: 1,
                        y: 1,
                        w: outer_width.saturating_sub(2).max(1),
                        h: outer_height.saturating_sub(2).max(1),
                    },
                    interactive_regions: Vec::new(),
                    opaque: true,
                    visible: true,
                    accepts_input: true,
                    cursor_owner: true,
                }],
            },
            zoomed: false,
        });
        let buffer = self.view_state.pane_buffers.entry(pane_id).or_default();
        buffer.set_terminal_grid(
            bmux_terminal_grid::TerminalGridStream::new(
                content_width,
                content_height,
                bmux_terminal_grid::GridLimits::default(),
            )
            .expect("attach-sim pane grid dimensions are valid"),
        );
        buffer.visual_row_fingerprints.clear();
        let mut bytes = lines.join("\r\n").into_bytes();
        bytes.extend_from_slice(format!("\x1b[{cursor_row};{cursor_col}H").as_bytes());
        append_sim_pane_output(buffer, &bytes);
        // Reseeding one pane's content invalidates only that pane's view.
        self.view_state.exit_scrollback_for(pane_id);
    }

    pub fn send_attach_chord(&mut self, chord: &str) -> Result<Vec<String>> {
        self.input_processor
            .set_scroll_mode(self.view_state.scrollback_active());
        let strokes = crate::input::parse_key_chord(chord)
            .map_err(|error| bmux_error::err!("invalid attach key chord '{chord}': {error}"))?;
        let mut emitted = Vec::new();
        for stroke in strokes {
            let event = terminal_event_from_stroke(stroke);
            let TermEvent::Key(key) = event else {
                continue;
            };
            if self.view_state.prompt.is_active() {
                match self.view_state.prompt.handle_key_event(&key) {
                    PromptKeyDisposition::Completed(_) => {
                        emitted.push("prompt:completed".to_string());
                    }
                    PromptKeyDisposition::Consumed => emitted.push("prompt:consumed".to_string()),
                    PromptKeyDisposition::NotActive => {}
                }
                continue;
            }
            if self.view_state.help_open() {
                // As the attach client does: help holds the keyboard.
                let help_lines = build_attach_help_lines(&BmuxConfig::default());
                self.view_state.host_views.sync_help(
                    &help_lines,
                    self.geometry,
                    &bmux_tui_components::theme::ComponentTheme::default(),
                );
                if let Some(name) = super::runtime::help_key_name(&key)
                    && self.view_state.host_views.help_key(&name)
                {
                    emitted.push("help:handled".to_string());
                    continue;
                }
            }
            for action in
                attach_key_event_actions(&key, &mut self.input_processor, self.view_state.ui_mode)?
            {
                self.apply_attach_event_action(action, &mut emitted)?;
            }
        }
        let trailing = self.input_processor.process_stream_bytes(&[]);
        for ui_action in trailing {
            emitted.push(format!("ui:{ui_action:?}"));
            self.apply_ui_action(&ui_action);
        }
        self.render();
        Ok(emitted)
    }

    fn apply_attach_event_action(
        &mut self,
        action: super::state::AttachEventAction,
        emitted: &mut Vec<String>,
    ) -> Result<()> {
        match action {
            super::state::AttachEventAction::Ui(ui_action) => {
                emitted.push(format!("ui:{ui_action:?}"));
                self.apply_ui_action(&ui_action);
            }
            super::state::AttachEventAction::Send(bytes)
            | super::state::AttachEventAction::SendUntyped(bytes) => {
                emitted.push("send".to_string());
                self.forwarded_bytes.push(bytes);
            }
            super::state::AttachEventAction::Paste(text) => {
                emitted.push("paste".to_string());
                if let Some(bytes) = super::runtime::pane_paste_bytes(&self.view_state, &text) {
                    self.forwarded_bytes.push(bytes);
                }
            }
            super::state::AttachEventAction::KeptFromPane => {
                emitted.push("kept-from-pane".to_string());
            }
            super::state::AttachEventAction::Ignore => {
                emitted.push("ignore".to_string());
            }
            super::state::AttachEventAction::Detach => {
                bail!("attach-sim send-attach emitted detach");
            }
            super::state::AttachEventAction::PluginCommand {
                plugin_id,
                command_name,
                ..
            } => {
                bail!(
                    "attach-sim send-attach emitted unsupported plugin command {plugin_id}:{command_name}"
                );
            }
            super::state::AttachEventAction::Mouse(_) | super::state::AttachEventAction::Redraw => {
            }
        }
        Ok(())
    }

    fn apply_ui_action(&mut self, ui_action: &RuntimeAction) {
        if matches!(ui_action, RuntimeAction::ShowHelp) {
            let open = !self.view_state.help_open();
            self.view_state.set_help_open(open);
        } else {
            handle_attach_ui_action_at(ui_action, &mut self.view_state, self.clock.now());
        }
    }

    pub fn rendered(&self) -> &str {
        &self.rendered_status
    }

    pub fn effects(&self) -> &[AttachUiEffect] {
        &self.effects
    }

    pub fn scrollback_active(&self) -> bool {
        self.view_state.scrollback_active()
    }

    pub fn selection_active(&self) -> bool {
        self.view_state.selection_active()
    }

    pub fn help_overlay_open(&self) -> bool {
        self.view_state.help_open()
    }

    pub fn help_overlay_scroll(&self) -> usize {
        self.view_state.host_views.help_scroll()
    }

    pub const fn prompt_active(&self) -> bool {
        self.view_state.prompt.is_active()
    }

    pub fn selected_text(&mut self) -> Option<String> {
        super::runtime::selected_attach_text(&mut self.view_state)
    }

    pub fn scrollback_cursor(&self) -> Option<(usize, usize)> {
        self.view_state
            .focused_scrollback()
            .map(|view| (view.cursor.row, view.cursor.col))
    }

    pub fn locate_text(&self, text: &str) -> Option<AttachSimLocatedText> {
        let rendered = self.rendered();
        let start = rendered.find(text)?;
        let end = start.checked_add(text.len())?.checked_sub(1)?;
        let start_col = u16::try_from(start).ok()?;
        let end_col = u16::try_from(end).ok()?;
        Some(AttachSimLocatedText {
            start_col,
            end_col,
            center_col: start_col.saturating_add(end_col.saturating_sub(start_col) / 2),
            row: 0,
        })
    }

    fn place_floating(&mut self, pane_id: Uuid, place: impl Fn(AttachRect) -> AttachRect) {
        let Some(layout_state) = &mut self.view_state.cached_layout_state else {
            return;
        };
        for surface in &mut layout_state.scene.surfaces {
            if surface.pane_id == Some(pane_id) && surface.kind == AttachSurfaceKind::FloatingPane {
                let (from, content) = (surface.rect, surface.content_rect);
                let to = place(from);
                surface.rect = to;
                surface.content_rect = AttachRect {
                    x: to.x + (content.x - from.x),
                    y: to.y + (content.y - from.y),
                    w: to.w - (from.w - content.w),
                    h: to.h - (from.h - content.h),
                };
            }
        }
    }

    fn apply_effect(&mut self, effect: AttachUiEffect) {
        match effect.clone() {
            AttachUiEffect::Resize { .. } => {}
            AttachUiEffect::Focus { pane_id } => {
                if let Some(layout_state) = &mut self.view_state.cached_layout_state {
                    layout_state.focused_pane_id = pane_id;
                    layout_state.scene.focus = AttachFocusTarget::Pane { pane_id };
                    for pane in &mut layout_state.panes {
                        pane.focused = pane.id == pane_id;
                    }
                }
                self.view_state.mouse.last_focused_pane_id = Some(pane_id);
            }
            AttachUiEffect::MoveFloating { pane_id, x, y } => {
                self.place_floating(pane_id, |rect| AttachRect { x, y, ..rect });
            }
            AttachUiEffect::ResizeFloating {
                pane_id,
                horizontal,
                vertical,
            } => self.place_floating(pane_id, |rect| {
                let (x, w) = horizontal.unwrap_or((rect.x, rect.w));
                let (y, h) = vertical.unwrap_or((rect.y, rect.h));
                AttachRect { x, y, w, h }
            }),
        }
        self.effects.push(effect);
    }
}

fn append_sim_pane_output(buffer: &mut PaneRenderBuffer, bytes: &[u8]) {
    let was_alternate = buffer.protocol_tracker.alternate_screen();
    let previous_content_revision = buffer.terminal_grid.grid().content_revision();
    let _ = buffer.protocol_tracker.process(bytes);
    buffer.terminal_grid.process(bytes);
    if buffer.terminal_grid.grid().content_revision() != previous_content_revision {
        buffer.visual_row_fingerprints.clear();
    }
    if was_alternate != buffer.protocol_tracker.alternate_screen() {
        buffer.forget_drawn_rows();
    }
}

fn terminal_event_from_stroke(stroke: KeyStroke) -> TermEvent {
    let code = match stroke.key {
        BmuxKeyCode::Char(value) => TermKeyCode::Char(value),
        BmuxKeyCode::Enter => TermKeyCode::Enter,
        BmuxKeyCode::Tab => TermKeyCode::Tab,
        BmuxKeyCode::Backspace => TermKeyCode::Backspace,
        BmuxKeyCode::Delete => TermKeyCode::Delete,
        BmuxKeyCode::Escape => TermKeyCode::Esc,
        BmuxKeyCode::Space => TermKeyCode::Char(' '),
        BmuxKeyCode::Up => TermKeyCode::Up,
        BmuxKeyCode::Down => TermKeyCode::Down,
        BmuxKeyCode::Left => TermKeyCode::Left,
        BmuxKeyCode::Right => TermKeyCode::Right,
        BmuxKeyCode::Home => TermKeyCode::Home,
        BmuxKeyCode::End => TermKeyCode::End,
        BmuxKeyCode::PageUp => TermKeyCode::PageUp,
        BmuxKeyCode::PageDown => TermKeyCode::PageDown,
        BmuxKeyCode::Insert => TermKeyCode::Insert,
        BmuxKeyCode::F(value) => TermKeyCode::F(value),
    };

    let mut modifiers = KeyModifiers::NONE;
    if stroke.modifiers.ctrl {
        modifiers |= KeyModifiers::CONTROL;
    }
    if stroke.modifiers.alt {
        modifiers |= KeyModifiers::ALT;
    }
    if stroke.modifiers.shift {
        modifiers |= KeyModifiers::SHIFT;
    }
    if stroke.modifiers.super_key {
        modifiers |= KeyModifiers::SUPER;
    }
    if stroke.modifiers.hyper {
        modifiers |= KeyModifiers::HYPER;
    }
    if stroke.modifiers.meta {
        modifiers |= KeyModifiers::META;
    }

    TermEvent::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
        alternates: bmux_terminal::event::KeyAlternates::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::AttachSimHarness;
    use crate::runtime::attach::input::{
        TerminalModifiers, TerminalMouseButton, TerminalMouseEvent, TerminalMousePhase,
    };
    use crate::runtime::attach::state::{AttachPointerOwner, AttachUiEffect};
    use bmux_attach_layout_protocol::AttachFocusTarget;
    use std::time::Duration;
    use switchy_uuid::Uuid;

    const fn left_mouse(phase: TerminalMousePhase, col: u16, row: u16) -> TerminalMouseEvent {
        TerminalMouseEvent {
            phase,
            button: Some(TerminalMouseButton::Left),
            col,
            row,
            modifiers: TerminalModifiers {
                shift: false,
                control: false,
                alt: false,
                super_key: false,
                hyper: false,
                meta: false,
            },
        }
    }

    #[test]
    fn attach_sim_active_prompt_consumes_paste_and_marks_redraw() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_vertical_split_panes();
        sim.set_outer_paste_capture_enabled(true);
        sim.open_text_prompt();

        assert!(matches!(
            sim.paste_into_prompt("prompt text"),
            crate::runtime::attach::prompt_ui::PromptKeyDisposition::Consumed
        ));
        assert!(sim.prompt_overlay_dirty());
        assert!(!sim.send_paste("must not reach pane"));
        assert_eq!(sim.forwarded_mouse_bytes(), [] as [Vec<u8>; 0]);
    }

    #[test]
    fn attach_sim_routes_paste_by_focused_pane_mode_and_transitions() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_vertical_split_panes();
        sim.set_outer_paste_capture_enabled(true);
        let layout = sim
            .view_state
            .cached_layout_state
            .as_ref()
            .expect("split layout");
        let left = layout.panes[0].id;
        let right = layout.panes[1].id;
        sim.set_pane_bracketed_paste(left, false);
        sim.set_pane_bracketed_paste(right, true);

        assert!(sim.send_paste("left"));
        sim.focus_pane(right);
        assert!(sim.send_paste("right"));
        sim.set_pane_bracketed_paste(right, false);
        assert!(sim.send_paste("reset"));

        assert_eq!(
            sim.forwarded_mouse_bytes(),
            &[
                b"left".to_vec(),
                b"\x1b[200~right\x1b[201~".to_vec(),
                b"reset".to_vec(),
            ]
        );
    }

    #[test]
    fn attach_sim_paste_respects_capability_permissions_and_overlays() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_vertical_split_panes();
        sim.set_outer_paste_capture_enabled(false);
        assert!(sim.send_paste("capture-disabled"));

        sim.set_outer_paste_capture_enabled(true);
        sim.set_can_write(false);
        assert!(!sim.send_paste("read-only"));

        sim.set_can_write(true);
        assert!(sim.send_paste("writable-again"));
        sim.open_help_overlay();
        assert!(!sim.send_paste("overlay"));
        assert_eq!(
            sim.forwarded_mouse_bytes(),
            &[b"capture-disabled".to_vec(), b"writable-again".to_vec()]
        );
    }

    #[test]
    fn semantic_paste_delivery_is_independent_of_outer_capture() {
        let text = "one\ntwo\r\n世界\0\u{3}";
        for configured in [false, true] {
            for requested in [false, true] {
                let mut sim = AttachSimHarness::new(100, 24);
                sim.seed_vertical_split_panes();
                sim.set_outer_paste_capture_enabled(
                    super::super::runtime::outer_paste_capture_enabled(configured),
                );
                let AttachFocusTarget::Pane { pane_id: pane } = sim
                    .view_state
                    .cached_layout_state
                    .as_ref()
                    .unwrap()
                    .scene
                    .focus
                else {
                    panic!("expected pane focus");
                };
                sim.set_pane_bracketed_paste(pane, requested);
                assert!(sim.send_paste(text));
                let expected = super::super::runtime::encode_bracketed_paste(text, requested);
                assert_eq!(sim.forwarded_mouse_bytes(), &[expected]);
            }
        }
    }

    #[test]
    fn attach_sim_paste_payload_is_opaque_for_edge_cases() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_vertical_split_panes();
        sim.set_outer_paste_capture_enabled(true);
        let pane = match sim
            .view_state
            .cached_layout_state
            .as_ref()
            .expect("split layout")
            .scene
            .focus
        {
            AttachFocusTarget::Pane { pane_id } => pane_id,
            AttachFocusTarget::Surface { .. } | AttachFocusTarget::None => {
                panic!("expected pane focus")
            }
        };
        sim.set_pane_bracketed_paste(pane, true);
        let large = "x".repeat(128 * 1024);
        let payloads = [
            String::new(),
            "one\ntwo\r\n世界\0\x03".to_string(),
            "\x1b[200~nested\x1b[201~".to_string(),
            large,
        ];

        for payload in &payloads {
            assert!(sim.send_paste(payload));
        }
        for (sent, payload) in sim.forwarded_mouse_bytes().iter().zip(&payloads) {
            assert!(sent.starts_with(b"\x1b[200~"));
            assert!(sent.ends_with(b"\x1b[201~"));
            // Controls that could end the paste early are dropped.
            assert_eq!(
                &sent[6..sent.len() - 6],
                bmux_keyboard::paste::sanitize_bracketed_paste(payload.as_bytes())
            );
        }
        assert_eq!(
            bmux_keyboard::paste::sanitize_bracketed_paste(payloads[2].as_bytes()),
            b"[200~nested[201~"
        );
    }

    #[test]
    fn attach_sim_uses_fixed_clock_adapter() {
        let start = switchy_time::instant_now();
        let mut sim = AttachSimHarness::new(100, 24);
        sim.set_clock(start);
        sim.advance_clock(Duration::from_millis(10));
        sim.seed_vertical_split_panes();

        sim.send_mouse(left_mouse(TerminalMousePhase::Down, 10, 5));

        assert_eq!(sim.effects(), []);
    }

    #[test]
    fn attach_sim_send_attach_drives_scrollback_selection() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_pane_lines(&["one", "  four", "     five", "  six"], 4, 3);

        sim.send_attach_chord("ctrl+a [").expect("enter scrollback");
        assert!(sim.scrollback_active());
        assert_eq!(sim.scrollback_cursor(), Some((3, 2)));

        sim.send_attach_chord("v").expect("begin selection");
        sim.send_attach_chord("k").expect("move cursor");

        assert!(sim.selection_active());
        assert_eq!(sim.scrollback_cursor(), Some((2, 2)));
        // Selection runs from the anchor at row 3 col 2 up to row 2 col 2, so it
        // covers `     five` from col 2 and `  six` through col 2.
        assert_eq!(sim.selected_text(), Some("   five\n  s".to_string()));
    }

    #[test]
    fn attach_sim_mouse_selection_remains_owned_outside_initial_content() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_pane_lines(&["abc", "def"], 1, 1);

        sim.send_mouse(left_mouse(TerminalMousePhase::Down, 1, 1));
        assert_eq!(sim.pointer_owner(), Some(AttachPointerOwner::Selection));
        sim.send_mouse(left_mouse(TerminalMousePhase::Drag, 50, 20));
        assert_eq!(sim.pointer_owner(), Some(AttachPointerOwner::Selection));
        sim.send_mouse(left_mouse(TerminalMousePhase::Up, 50, 20));

        assert!(sim.selection_active());
        assert_eq!(sim.pointer_owner(), None);
    }

    #[test]
    fn attach_sim_cancellation_policies_clear_resize_owner() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_vertical_split_panes();
        sim.send_mouse(left_mouse(TerminalMousePhase::Down, 9, 3));
        assert_eq!(sim.pointer_owner(), Some(AttachPointerOwner::Resize));
        sim.open_help_overlay();
        assert_eq!(sim.pointer_owner(), None);

        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_vertical_split_panes();
        sim.send_mouse(left_mouse(TerminalMousePhase::Down, 9, 3));
        sim.disable_mouse();
        assert_eq!(sim.pointer_owner(), None);

        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_vertical_split_panes();
        sim.send_mouse(left_mouse(TerminalMousePhase::Down, 9, 3));
        sim.set_can_write(false);
        assert_eq!(sim.pointer_owner(), None);
        sim.send_mouse(left_mouse(TerminalMousePhase::Drag, 12, 3));
        sim.send_mouse(left_mouse(TerminalMousePhase::Up, 12, 3));
        assert!(
            !sim.effects()
                .iter()
                .any(|effect| matches!(effect, AttachUiEffect::Resize { .. }))
        );
    }

    #[test]
    fn attach_sim_mouse_resize_emits_resize_pane_effect() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_vertical_split_panes();

        sim.send_mouse(left_mouse(TerminalMousePhase::Down, 9, 3));
        sim.send_mouse(left_mouse(TerminalMousePhase::Drag, 12, 3));
        sim.send_mouse(left_mouse(TerminalMousePhase::Up, 12, 3));

        assert!(sim.effects().iter().any(|effect| {
            matches!(
                effect,
                AttachUiEffect::Resize {
                    direction: bmux_tabs_plugin_api::tabs_commands::PaneResizeDirection::Right,
                    cells: 3,
                    ..
                }
            )
        }));
    }

    #[test]
    fn attach_sim_mouse_resize_retains_owner_inside_mouse_aware_pane() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_vertical_split_panes();
        sim.enable_pane_mouse_reporting();

        sim.send_mouse(left_mouse(TerminalMousePhase::Down, 9, 3));
        assert_eq!(sim.pointer_owner(), Some(AttachPointerOwner::Resize));
        sim.send_mouse(left_mouse(TerminalMousePhase::Drag, 12, 3));
        sim.send_mouse(left_mouse(TerminalMousePhase::Up, 12, 3));

        assert!(sim.effects().iter().any(|effect| {
            matches!(
                effect,
                AttachUiEffect::Resize {
                    direction: bmux_tabs_plugin_api::tabs_commands::PaneResizeDirection::Right,
                    cells: 3,
                    ..
                }
            )
        }));
        assert_eq!(sim.forwarded_mouse_bytes(), [] as [Vec<u8>; 0]);
        assert_eq!(sim.pointer_owner(), None);
    }

    #[test]
    fn attach_sim_unowned_mouse_aware_pane_event_still_forwards() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_vertical_split_panes();
        sim.enable_pane_mouse_reporting();

        sim.send_mouse(left_mouse(TerminalMousePhase::Down, 3, 3));
        sim.send_mouse(left_mouse(TerminalMousePhase::Drag, 4, 3));
        sim.send_mouse(left_mouse(TerminalMousePhase::Up, 4, 3));

        assert_eq!(sim.pointer_owner(), None);
        assert_eq!(sim.forwarded_mouse_bytes().len(), 3);
    }

    #[test]
    fn attach_sim_mouse_floating_drag_remains_owned_across_pane_content() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_floating_pane_layout();
        sim.enable_pane_mouse_reporting();

        sim.send_mouse(left_mouse(TerminalMousePhase::Down, 2, 2));
        assert_eq!(sim.pointer_owner(), Some(AttachPointerOwner::Floating));
        sim.send_mouse(left_mouse(TerminalMousePhase::Drag, 15, 8));
        sim.send_mouse(left_mouse(TerminalMousePhase::Up, 15, 8));

        assert!(sim.effects().iter().any(|effect| {
            matches!(effect, AttachUiEffect::MoveFloating { pane_id, .. } if *pane_id == Uuid::from_u128(32))
        }));
        assert_eq!(sim.forwarded_mouse_bytes(), [] as [Vec<u8>; 0]);
        assert_eq!(sim.pointer_owner(), None);
    }

    #[test]
    fn attach_sim_mouse_floating_drag_emits_move_effect() {
        let mut sim = AttachSimHarness::new(100, 24);
        sim.seed_floating_pane_layout();

        sim.send_mouse(left_mouse(TerminalMousePhase::Down, 2, 2));
        sim.send_mouse(left_mouse(TerminalMousePhase::Drag, 6, 4));
        sim.send_mouse(left_mouse(TerminalMousePhase::Up, 6, 4));

        assert!(sim.effects().iter().any(|effect| {
            matches!(
                effect,
                AttachUiEffect::MoveFloating {
                    pane_id,
                    x: 6,
                    y: 4,
                } if *pane_id == Uuid::from_u128(32)
            )
        }));
    }

    #[test]
    fn attach_sim_mouse_floating_edges_resize() {
        let floating = Uuid::from_u128(32);
        // The pane covers columns 2 to 11 and rows 2 to 7 of 40 by 23.
        for (from, to, horizontal, vertical) in [
            ((11, 4), (15, 9), Some((2, 14)), None),
            ((2, 4), (0, 4), Some((0, 12)), None),
            ((2, 4), (30, 4), Some((8, 4)), None),
            ((5, 7), (5, 3), None, Some((2, 3))),
            ((11, 7), (90, 90), Some((2, 38)), Some((2, 21))),
            ((2, 7), (4, 8), Some((4, 8)), Some((2, 7))),
        ] {
            let mut sim = AttachSimHarness::new(100, 24);
            sim.seed_floating_pane_layout();
            sim.send_mouse(left_mouse(TerminalMousePhase::Down, from.0, from.1));
            sim.send_mouse(left_mouse(TerminalMousePhase::Drag, to.0, to.1));
            sim.send_mouse(left_mouse(TerminalMousePhase::Up, to.0, to.1));
            assert_eq!(
                sim.effects()[1..],
                [AttachUiEffect::ResizeFloating {
                    pane_id: floating,
                    horizontal,
                    vertical,
                }],
                "{from:?} to {to:?}"
            );
        }
    }
}
