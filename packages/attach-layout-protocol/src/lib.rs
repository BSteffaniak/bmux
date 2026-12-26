//! Typed attach-layout state-channel protocol.
//!
//! The attach runtime publishes an [`attach_layout_protocol::AttachLayoutSnapshot`]
//! whenever surfaces, visibility, or geometry change. Plugins that
//! consume layout state (decoration renderers, overlay managers) subscribe
//! via `EventBus::subscribe_state::<AttachLayoutSnapshot>` and see the
//! current snapshot on subscribe plus live updates as the layout shifts.
//!
//! The protocol is domain-agnostic: no decoration, overlay, or other
//! plugin is named. Each consumer decides how to react.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AttachLayer {
    Pane,
    Overlay,
    FloatingPane,
    Tooltip,
    Cursor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachFocusTarget {
    None,
    Pane { pane_id: ::switchy_uuid::Uuid },
    Surface { surface_id: ::switchy_uuid::Uuid },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachSurfaceKind {
    Pane,
    FloatingPane,
    Modal,
    Overlay,
    Tooltip,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[allow(clippy::struct_excessive_bools)] // Wire DTO mirrors independent surface flags.
pub struct AttachSurface {
    pub id: ::switchy_uuid::Uuid,
    pub kind: AttachSurfaceKind,
    pub layer: AttachLayer,
    pub z: i32,
    pub rect: AttachRect,
    /// Region within `rect` where the pane's PTY content lives. Authoritative;
    /// consumers (renderer, PTY sizer, mouse hit-tester, image compositor) must
    /// read this rather than subtracting borders from `rect`. Scene producers
    /// fill this in based on whatever decoration is applied; when no
    /// decoration is present, `content_rect == rect`.
    pub content_rect: AttachRect,
    /// Named sub-rectangles of `rect` that belong to a plugin-owned surface
    /// decoration. Hit-testing routes clicks on these regions to the owning
    /// plugin as `SurfaceRegionMouseEvent`s. Must not overlap `content_rect`
    /// or each other.
    #[serde(default)]
    pub interactive_regions: Vec<InteractiveRegion>,
    pub opaque: bool,
    pub visible: bool,
    pub accepts_input: bool,
    pub cursor_owner: bool,
    pub pane_id: Option<::switchy_uuid::Uuid>,
}

/// Named rectangular region within an `AttachSurface` that routes mouse
/// input to a plugin. The region is rendered by the plugin that declared
/// it; core only hit-tests and dispatches events.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InteractiveRegion {
    /// Absolute terminal coordinates of this region.
    pub rect: AttachRect,
    /// Plugin-chosen identifier, unique within the owning surface.
    pub region_id: String,
    /// Plugin id that owns this region. Mouse events on this region are
    /// dispatched to this plugin.
    pub owning_plugin_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachScene {
    pub session_id: ::switchy_uuid::Uuid,
    pub focus: AttachFocusTarget,
    pub surfaces: Vec<AttachSurface>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachPaneChunk {
    pub pane_id: ::switchy_uuid::Uuid,
    #[serde(with = "bmux_codec::serde_bytes_vec")]
    pub data: Vec<u8>,
    /// Inclusive start offset (in pane output stream bytes) for `data`.
    ///
    /// This is monotonic per pane/output stream and allows clients to verify
    /// continuity when feeding persistent terminal parsers.
    #[serde(default)]
    pub stream_start: u64,
    /// Exclusive end offset (in pane output stream bytes) for `data`.
    #[serde(default)]
    pub stream_end: u64,
    /// True when bytes were dropped before `stream_start` for this client
    /// (cursor fell behind ring-buffer retention and was clamped). Clients
    /// must treat this as a continuity break and resync state.
    #[serde(default)]
    pub stream_gap: bool,
    /// True when the inner application is inside a DEC mode 2026
    /// synchronized update - the server's PTY reader has seen
    /// `\x1b[?2026h` but not yet `\x1b[?2026l` for this pane.
    #[serde(default)]
    pub sync_update_active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AttachMouseProtocolMode {
    #[default]
    None,
    Press,
    PressRelease,
    ButtonMotion,
    AnyMotion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AttachMouseProtocolEncoding {
    #[default]
    Default,
    Utf8,
    Sgr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub struct AttachMouseProtocolState {
    #[serde(default)]
    pub mode: AttachMouseProtocolMode,
    #[serde(default)]
    pub encoding: AttachMouseProtocolEncoding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachPaneMouseProtocol {
    pub pane_id: ::switchy_uuid::Uuid,
    #[serde(default)]
    pub protocol: AttachMouseProtocolState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub struct AttachInputModeState {
    #[serde(default)]
    pub application_cursor: bool,
    #[serde(default)]
    pub application_keypad: bool,
    #[serde(default)]
    pub bracketed_paste: bool,
    /// The kitty keyboard flags the pane's program pushed for its active screen (0 when it
    /// never did, and from peers that predate the keyboard protocol).
    #[serde(default)]
    pub keyboard_flags: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachPaneInputMode {
    pub pane_id: ::switchy_uuid::Uuid,
    #[serde(default)]
    pub mode: AttachInputModeState,
}

/// Pane selector accepted by pane-runtime commands and protocol helpers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PaneSelector {
    ById(::switchy_uuid::Uuid),
    ByIndex(u32),
    Active,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneSplitDirection {
    Vertical,
    Horizontal,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PaneLaunchCommand {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: ::std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneFocusDirection {
    /// The next pane in order, after the last the first.
    Next,
    /// The previous pane in order, before the first the last.
    Prev,
    /// The pane beside the focused one on this side, if there is one.
    Left,
    Right,
    Up,
    Down,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneLayoutNode {
    Leaf {
        pane_id: ::switchy_uuid::Uuid,
    },
    Split {
        direction: PaneSplitDirection,
        ratio_percent: u8,
        first: Box<Self>,
        second: Box<Self>,
    },
}

/// Summary returned when listing panes in the active session runtime.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PaneSummary {
    pub id: ::switchy_uuid::Uuid,
    pub index: u32,
    pub name: Option<String>,
    pub focused: bool,
    #[serde(default)]
    pub state: PaneState,
    #[serde(default)]
    pub state_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PaneState {
    #[default]
    Running,
    Exited,
}

bmux_plugin_schema_macros::schema! {
    source: "bpdl/attach-layout-protocol.bpdl",
    export: export_schema,
    imports: {
        scene: {
            schema: ::bmux_scene_protocol::export_schema,
            crate_path: ::bmux_scene_protocol,
        },
    },
}

#[cfg(test)]
mod tests {
    use super::AttachInputModeState;
    use serde::Serialize;

    #[derive(Serialize)]
    struct LegacyAttachInputModeState {
        application_cursor: bool,
        application_keypad: bool,
    }

    #[test]
    fn attach_input_mode_decodes_legacy_payload_without_bracketed_paste() {
        let bytes = bmux_codec::to_vec(&LegacyAttachInputModeState {
            application_cursor: true,
            application_keypad: false,
        })
        .expect("legacy input mode should encode");
        let decoded: AttachInputModeState =
            bmux_codec::from_bytes(&bytes).expect("legacy input mode should decode");

        assert!(decoded.application_cursor);
        assert!(!decoded.application_keypad);
        assert!(!decoded.bracketed_paste);
    }
}
