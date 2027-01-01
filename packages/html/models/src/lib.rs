//! Engine-neutral data for HTML pages laid out on a terminal cell grid.
//!
//! These types cross every seam of `bmux_html`: backends produce them and
//! consumers (such as `bmux_html_view`) read them. No engine, terminal, or
//! renderer type appears here.
//!
//! Geometry is in *document cells*: column and row offsets from the top-left of
//! the laid-out document, where one cell is one terminal column wide and one
//! terminal row tall. Text widths come from BMUX cell geometry, never from byte
//! or character counts.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

/// Identity of one node in a document.
///
/// Ids are opaque and never reused within a document: a removed node's id never
/// names a later node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NodeId(pub u64);

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "n{}", self.0)
    }
}

/// A nested browsing context's document (an `<iframe>`'s) among its page's frames: 0 is the
/// top-level document.
///
/// Snapshots of a page show its frames' content with the frames' node and island ids
/// namespaced: the frame id sits in the top [`FrameId::BITS`] bits of the id
/// ([`NodeId::in_frame`]), which a document's own ids never use, so ids stay stable and a
/// frame's node is told from the page's by a shift.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FrameId(pub u16);

impl FrameId {
    /// The top-level document.
    pub const TOP: Self = Self(0);
    /// Bits of an id that hold its frame.
    pub const BITS: u32 = 12;
    /// The largest frame id.
    pub const MAX: u16 = (1 << Self::BITS) - 1;
    /// Where the frame bits start.
    const SHIFT: u32 = 64 - Self::BITS;
    /// The id bits a document's own ids use.
    const LOCAL: u64 = (1 << Self::SHIFT) - 1;

    /// Whether this is the top-level document.
    #[must_use]
    pub const fn is_top(self) -> bool {
        self.0 == 0
    }

    const fn of(bits: u64) -> Self {
        #[allow(clippy::cast_possible_truncation)]
        // The top 12 bits.
        Self((bits >> Self::SHIFT) as u16)
    }

    const fn tag(self, bits: u64) -> u64 {
        if Self::of(bits).is_top() {
            bits | ((self.0 as u64 & Self::MAX as u64) << Self::SHIFT)
        } else {
            bits
        }
    }
}

impl NodeId {
    /// A frame document's node as its page's snapshots name it. Ids already in a frame (a
    /// frame's own frames) keep theirs.
    #[must_use]
    pub const fn in_frame(self, frame: FrameId) -> Self {
        Self(frame.tag(self.0))
    }

    /// The frame whose document the node is in ([`FrameId::TOP`] for the page's own).
    #[must_use]
    pub const fn frame(self) -> FrameId {
        FrameId::of(self.0)
    }

    /// The node's id in its own document.
    #[must_use]
    pub const fn local(self) -> Self {
        Self(self.0 & FrameId::LOCAL)
    }
}

/// Identity of one raster island within a snapshot's document.
///
/// The same element keeps the same island id across layouts of one document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct IslandId(pub u64);

impl fmt::Display for IslandId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "i{}", self.0)
    }
}

impl IslandId {
    /// A frame document's island as its page's snapshots name it (see [`NodeId::in_frame`]).
    #[must_use]
    pub const fn in_frame(self, frame: FrameId) -> Self {
        Self(frame.tag(self.0))
    }

    /// The frame whose document the island is in.
    #[must_use]
    pub const fn frame(self) -> FrameId {
        FrameId::of(self.0)
    }

    /// The island's id in its own document.
    #[must_use]
    pub const fn local(self) -> Self {
        Self(self.0 & FrameId::LOCAL)
    }
}

/// Pixel dimensions of one terminal cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CellPixels {
    /// Width of one column in pixels.
    pub width: u16,
    /// Height of one row in pixels.
    pub height: u16,
}

impl CellPixels {
    /// The grid used when a host does not know its terminal's cell size.
    pub const DEFAULT: Self = Self {
        width: 8,
        height: 16,
    };

    /// Create cell pixel dimensions. Zero dimensions are raised to one pixel.
    #[must_use]
    pub const fn new(width: u16, height: u16) -> Self {
        Self {
            width: if width == 0 { 1 } else { width },
            height: if height == 0 { 1 } else { height },
        }
    }
}

impl Default for CellPixels {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The host's color scheme, which pages see as `prefers-color-scheme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ColorScheme {
    /// Dark text on a light background.
    #[default]
    Light,
    /// Light text on a dark background.
    Dark,
}

/// The area a document is laid out into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Viewport {
    /// Available width in terminal columns.
    pub cols: u16,
    /// Visible height in terminal rows (documents may be taller).
    pub rows: u16,
    /// Pixel size of one cell: the virtual grid author pixel lengths map onto,
    /// and the scale raster islands are drawn at.
    pub cell_px: CellPixels,
    /// The host's color scheme. Text and backgrounds the page leaves unstyled
    /// keep the host's own colors whatever the scheme.
    pub color_scheme: ColorScheme,
}

impl Viewport {
    /// Create a viewport with the default cell pixel size.
    #[must_use]
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols,
            rows,
            cell_px: CellPixels::DEFAULT,
            color_scheme: ColorScheme::Light,
        }
    }

    /// Replace the color scheme.
    #[must_use]
    pub const fn with_color_scheme(mut self, color_scheme: ColorScheme) -> Self {
        self.color_scheme = color_scheme;
        self
    }

    /// Replace the cell pixel size.
    #[must_use]
    pub const fn with_cell_px(mut self, cell_px: CellPixels) -> Self {
        self.cell_px = cell_px;
        self
    }
}

/// A position in document cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CellPoint {
    /// Column from the document's left edge.
    pub col: u32,
    /// Row from the document's top edge.
    pub row: u32,
}

impl CellPoint {
    /// Create a point.
    #[must_use]
    pub const fn new(col: u32, row: u32) -> Self {
        Self { col, row }
    }
}

/// A rectangle in document cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CellRect {
    /// Left column.
    pub col: u32,
    /// Top row.
    pub row: u32,
    /// Width in columns.
    pub width: u32,
    /// Height in rows.
    pub height: u32,
}

impl CellRect {
    /// Create a rectangle.
    #[must_use]
    pub const fn new(col: u32, row: u32, width: u32, height: u32) -> Self {
        Self {
            col,
            row,
            width,
            height,
        }
    }

    /// The column just past the right edge.
    #[must_use]
    pub const fn right(&self) -> u32 {
        self.col.saturating_add(self.width)
    }

    /// The row just past the bottom edge.
    #[must_use]
    pub const fn bottom(&self) -> u32 {
        self.row.saturating_add(self.height)
    }

    /// Whether the rectangle covers no cell.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Whether `point` lies inside the rectangle.
    #[must_use]
    pub const fn contains(&self, point: CellPoint) -> bool {
        point.col >= self.col
            && point.col < self.right()
            && point.row >= self.row
            && point.row < self.bottom()
    }

    /// The rows the rectangle covers.
    #[must_use]
    pub const fn rows(&self) -> Range<u32> {
        self.row..self.bottom()
    }

    /// The overlap of two rectangles, empty when they do not overlap.
    #[must_use]
    pub fn intersection(&self, other: &Self) -> Self {
        let col = self.col.max(other.col);
        let row = self.row.max(other.row);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= col || bottom <= row {
            return Self::new(col, row, 0, 0);
        }
        Self::new(col, row, right - col, bottom - row)
    }
}

/// Pixel dimensions of an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PixelSize {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl PixelSize {
    /// Create a pixel size.
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Number of pixels.
    #[must_use]
    pub const fn area(&self) -> u64 {
        self.width as u64 * self.height as u64
    }
}

/// An sRGB color with straight alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Rgba {
    /// Red.
    pub r: u8,
    /// Green.
    pub g: u8,
    /// Blue.
    pub b: u8,
    /// Alpha; 255 is opaque.
    pub a: u8,
}

impl Rgba {
    /// Create a color.
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Create an opaque color.
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self::new(r, g, b, 255)
    }

    /// Whether the color paints nothing.
    #[must_use]
    pub const fn is_transparent(&self) -> bool {
        self.a == 0
    }
}

/// Whether a page may run JavaScript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ScriptPolicy {
    /// Scripts run when a script backend is available.
    #[default]
    On,
    /// Scripts never run; the page renders statically.
    Off,
}

/// Which absolute URLs a page may request.
///
/// The engine never opens connections itself: every permitted request goes to
/// the host's asset resolver, which decides how (or whether) to fetch it.
/// Relative URLs and `data:` URLs are not network requests.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum NetworkPolicy {
    /// No absolute URL with a network scheme is requested.
    #[default]
    Deny,
    /// Absolute URLs whose host is listed are requested; an empty list permits
    /// every host.
    Allow {
        /// Permitted host names, compared case-insensitively.
        hosts: BTreeSet<String>,
    },
}

impl NetworkPolicy {
    /// Whether a request to `host` is permitted.
    #[must_use]
    pub fn permits_host(&self, host: &str) -> bool {
        match self {
            Self::Deny => false,
            Self::Allow { hosts } => {
                hosts.is_empty()
                    || hosts
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(host))
            }
        }
    }
}

/// Resource bounds. These bound work and memory; they are not content caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ResourceLimits {
    /// Largest number of pixels one raster island is drawn with. Larger
    /// requests are scaled down to fit, preserving aspect ratio.
    pub island_max_px: u64,
    /// Largest asset, in bytes, accepted from the resolver.
    pub max_asset_bytes: u64,
    /// Largest heap, in bytes, a page's script runtime may allocate. A page
    /// that exceeds it stops running scripts; its last render stays.
    pub script_memory_bytes: u64,
    /// Most bytes a page (with its frames) may hold outside its script heap: elements, text
    /// and attributes, canvases, decoded images, blobs. Scripts of a page past it stop and
    /// markup past it is left out; what it shows stays.
    pub page_memory_bytes: u64,
    /// Longest CPU time, in milliseconds, one script turn may run: one
    /// script element, one timer or animation frame, or one event's
    /// listeners. The turn is interrupted; later turns still run.
    pub script_turn_ms: u64,
    /// Largest `localStorage` content, in bytes (keys and values).
    pub storage_bytes: u64,
}

impl ResourceLimits {
    /// The default island pixel bound (2048 × 2048).
    pub const DEFAULT_ISLAND_MAX_PX: u64 = 4_194_304;
    /// The default asset size bound (32 MiB).
    pub const DEFAULT_MAX_ASSET_BYTES: u64 = 32 * 1024 * 1024;
    /// The default script heap bound (256 MiB).
    pub const DEFAULT_SCRIPT_MEMORY_BYTES: u64 = 256 * 1024 * 1024;
    /// The default page memory bound (256 MiB).
    pub const DEFAULT_PAGE_MEMORY_BYTES: u64 = 256 * 1024 * 1024;
    /// The default CPU time of one script turn (10 s). Large libraries take
    /// seconds to evaluate the first time; later loads use cached bytecode.
    pub const DEFAULT_SCRIPT_TURN_MS: u64 = 10_000;
    /// The default `localStorage` bound (5 MiB).
    pub const DEFAULT_STORAGE_BYTES: u64 = 5 * 1024 * 1024;
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            island_max_px: Self::DEFAULT_ISLAND_MAX_PX,
            max_asset_bytes: Self::DEFAULT_MAX_ASSET_BYTES,
            script_memory_bytes: Self::DEFAULT_SCRIPT_MEMORY_BYTES,
            page_memory_bytes: Self::DEFAULT_PAGE_MEMORY_BYTES,
            script_turn_ms: Self::DEFAULT_SCRIPT_TURN_MS,
            storage_bytes: Self::DEFAULT_STORAGE_BYTES,
        }
    }
}

/// What a page may do.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PagePolicy {
    /// Whether scripts run.
    pub script: ScriptPolicy,
    /// Which network requests reach the resolver.
    pub network: NetworkPolicy,
    /// Resource bounds.
    pub limits: ResourceLimits,
}

/// Keyboard modifiers held during an input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
// Independent keys that combine freely, not states of one machine.
#[allow(clippy::struct_excessive_bools)]
pub struct Modifiers {
    /// Shift.
    pub shift: bool,
    /// Control.
    pub ctrl: bool,
    /// Alt (Option).
    pub alt: bool,
    /// Meta (Command, Super).
    pub meta: bool,
}

/// Why an element is in the top layer, over the rest of the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TopLayerKind {
    /// A modal dialog.
    Modal,
    /// A popover that closes with a click elsewhere, and when another opens.
    Auto,
    /// As `Auto`, but it leaves `Auto` ones open.
    Hint,
    /// A popover that closes only when told to.
    Manual,
}

impl TopLayerKind {
    /// The value of the `popover` attribute for it (`modal` for a dialog).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Modal => "modal",
            Self::Auto => "auto",
            Self::Hint => "hint",
            Self::Manual => "manual",
        }
    }

    /// The kind with that [`Self::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Modal, Self::Auto, Self::Hint, Self::Manual]
            .into_iter()
            .find(|kind| kind.name() == name)
    }
}

/// Details of a DOM event the document dispatches to scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EventDetail {
    /// A plain event (`submit`, `change`, `toggle`, ...).
    Plain,
    /// A mouse or pointer event, at a point in CSS pixels relative to the
    /// viewport.
    Mouse {
        /// Horizontal position in CSS pixels.
        client_x: i64,
        /// Vertical position in CSS pixels.
        client_y: i64,
        /// The button.
        button: PointerButton,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// A wheel event, at a point in CSS pixels relative to the viewport.
    Wheel {
        /// Horizontal position in CSS pixels.
        client_x: i64,
        /// Vertical position in CSS pixels.
        client_y: i64,
        /// Horizontal scroll in CSS pixels.
        delta_x: i64,
        /// Vertical scroll in CSS pixels.
        delta_y: i64,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// A keyboard event.
    Key {
        /// The DOM key value.
        key: String,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// An `input` or `beforeinput` event.
    Input {
        /// The inserted text, if any.
        data: Option<String>,
        /// The DOM input type (`insertText`, `deleteContentBackward`, ...).
        input_type: String,
    },
    /// A focus event.
    Focus {
        /// The element losing or gaining focus in exchange.
        related: Option<NodeId>,
    },
    /// A `securitypolicyviolation` event (CSP 3): a `SecurityPolicyViolationEvent`.
    SecurityPolicyViolation(Box<ViolationDetail>),
    /// A `contentvisibilityautostatechange` event (CSS Contain 2 §4.1): a
    /// `ContentVisibilityAutoStateChangeEvent`.
    ContentVisibilityAutoStateChange {
        /// Whether the element now skips its contents.
        skipped: bool,
    },
    /// A `toggle` or `beforetoggle` event of a popover, a dialog or a disclosure: a
    /// `ToggleEvent`.
    Toggle {
        /// Whether it opens (it closes otherwise).
        opens: bool,
    },
    /// A `command` event (HTML `command` / `commandfor`): a `CommandEvent`.
    Command {
        /// The command.
        command: String,
        /// The button it comes from.
        source: NodeId,
    },
}

/// The fields of a `SecurityPolicyViolationEvent` (CSP 3 section 5.1), as its report carries
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ViolationDetail {
    /// `documentURI`.
    pub document_uri: String,
    /// `referrer`.
    pub referrer: String,
    /// `blockedURI`.
    pub blocked_uri: String,
    /// `effectiveDirective` (also `violatedDirective`).
    pub effective_directive: String,
    /// `originalPolicy`.
    pub original_policy: String,
    /// `sourceFile`.
    pub source_file: String,
    /// `sample`.
    pub sample: String,
    /// `disposition`: `enforce` or `report`.
    pub disposition: String,
    /// `statusCode`.
    pub status_code: u16,
    /// `lineNumber`.
    pub line_number: u32,
    /// `columnNumber`.
    pub column_number: u32,
}

/// A DOM event the document dispatches to scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DomEvent {
    /// The event type (`click`, `keydown`, ...).
    pub kind: String,
    /// The target node.
    pub target: NodeId,
    /// Whether it bubbles.
    pub bubbles: bool,
    /// Whether listeners may cancel its default action.
    pub cancelable: bool,
    /// Type-specific details.
    pub detail: EventDetail,
}

impl DomEvent {
    /// A plain event.
    #[must_use]
    pub fn plain(kind: &str, target: NodeId, bubbles: bool, cancelable: bool) -> Self {
        Self {
            kind: kind.to_string(),
            target,
            bubbles,
            cancelable,
            detail: EventDetail::Plain,
        }
    }
}

/// An event target in a document's own event dispatch: a node, or the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EventTargetId {
    /// A node.
    Node(NodeId),
    /// The window.
    Window,
}

/// What a new node of a kind that markup in HTML hardly has is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeInit<'a> {
    /// A document type.
    Doctype {
        /// Its name.
        name: &'a str,
        /// Its public identifier.
        public_id: &'a str,
        /// Its system identifier.
        system_id: &'a str,
    },
    /// A processing instruction.
    ProcessingInstruction {
        /// Its target.
        target: &'a str,
        /// Its data.
        data: &'a str,
    },
    /// A CDATA section.
    CData(&'a str),
}

/// An attribute with its namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct QualifiedAttribute {
    /// Its name, with the prefix.
    pub name: String,
    /// Its namespace URI (empty: none).
    pub namespace: String,
    /// Its value.
    pub value: String,
}

/// `addEventListener` options for a document that keeps listener lists itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ListenOptions {
    /// `capture`.
    pub capture: bool,
    /// `once`.
    pub once: bool,
    /// `passive`; `None` takes the default passive value (scroll-blocking events on the
    /// window, document and body are passive).
    pub passive: Option<bool>,
}

/// An event a script engine asks the document to dispatch through its own listener lists.
// The Event constructor's independent flags, as `EventInit` has them.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DispatchInit {
    /// The event type.
    pub event_type: String,
    /// `bubbles`.
    pub bubbles: bool,
    /// `cancelable`.
    pub cancelable: bool,
    /// `composed` (crosses shadow boundaries).
    pub composed: bool,
    /// Whether the user agent (not a script) dispatches it.
    pub trusted: bool,
    /// The related target (`relatedTarget`), retargeted per listener.
    pub related: Option<EventTargetId>,
}

/// The propagation state a script engine reports between listener calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DispatchFlags {
    /// `stopPropagation()` was called.
    pub stop: bool,
    /// `stopImmediatePropagation()` was called.
    pub stop_immediate: bool,
    /// The event was canceled (`preventDefault()` outside passive listeners).
    pub canceled: bool,
}

/// One listener call of a dispatch: who to call and what the event looks like to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DispatchStep {
    /// `currentTarget`.
    pub current: EventTargetId,
    /// `target`, retargeted for the current target (`None` when hidden).
    pub target: Option<EventTargetId>,
    /// `relatedTarget`, retargeted.
    pub related: Option<EventTargetId>,
    /// `eventPhase` (1 capturing, 2 at target, 3 bubbling).
    pub phase: u8,
    /// The callback the listener was registered with.
    pub callback: u64,
    /// Whether the listener is passive.
    pub passive: bool,
}

/// A pointer button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PointerButton {
    /// The primary (usually left) button.
    #[default]
    Primary,
    /// The auxiliary (usually middle) button.
    Auxiliary,
    /// The secondary (usually right) button.
    Secondary,
}

/// What a pointer did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PointerAction {
    /// A button was pressed.
    Down,
    /// A button was released.
    Up,
    /// The pointer moved.
    Move,
}

/// Input delivered to a document, in document coordinates.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum InputEvent {
    /// A primary-button click (press and release) at a document cell.
    Click {
        /// The clicked cell.
        point: CellPoint,
    },
    /// One pointer action at a document cell. A `Down` followed by an `Up`
    /// on the same element also clicks it.
    Pointer {
        /// What the pointer did.
        action: PointerAction,
        /// Where.
        point: CellPoint,
        /// Which button (ignored for `Move`).
        button: PointerButton,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// A wheel turn over a document cell: `wheel` fires at the element there. Unless a
    /// listener cancels it, the nearest scroll container around that element that can
    /// move that way scrolls (chaining outwards at the edges); what none takes comes back
    /// as [`DispatchOutcome::unconsumed_scroll`]. Deltas count cells (positive scrolls
    /// right and down).
    Wheel {
        /// Where.
        point: CellPoint,
        /// Columns scrolled.
        delta_cols: i32,
        /// Rows scrolled.
        delta_rows: i32,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// A key press delivered to the focused element (or the document body).
    ///
    /// `key` uses DOM key values: a printable character (`"a"`, `"A"`,
    /// `" "`), or a named key such as `"Enter"`, `"Backspace"`, `"Escape"`,
    /// `"ArrowUp"`, `"ArrowDown"`, `"ArrowLeft"`, `"ArrowRight"`, `"Home"`,
    /// `"End"`, or `"Delete"`. Printable keys insert text into a focused text
    /// control unless a listener prevents it.
    Key {
        /// The DOM key value.
        key: String,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// Text committed outside key presses (paste, input methods), inserted into
    /// the focused text control.
    Text {
        /// The text.
        text: String,
    },
    /// Keyboard activation (Enter or Space) of a node, usually the focused one.
    Activate {
        /// The activated node.
        node: NodeId,
    },
    /// Move focus to a node, or clear it. A focused element inside scroll containers is
    /// scrolled into view ([`DispatchOutcome::reveal`] carries the document part).
    Focus {
        /// The node to focus, or `None` to clear focus.
        node: Option<NodeId>,
    },
    /// Sequential focus navigation (Tab, Shift+Tab): move focus to the next focus target
    /// in tab order after the focused one (the previous with `backwards`), anywhere in
    /// the document (scroll containers may have scrolled it away; snapshots list only
    /// what they show), wrapping around, and scroll it into view like [`Self::Focus`].
    FocusStep {
        /// Move to the previous target instead.
        backwards: bool,
    },
    /// Keyboard-style scrolling (a host's `j` / `k`, Space, Page Down, `g` / `G`).
    ///
    /// It scrolls the scroll container under `point` (and its ancestors when it cannot move
    /// that way), or without a point the focused element's scroll containers, then the
    /// document's *main scroller*: when the document itself does not overflow the
    /// viewport, the largest visible scroll container that can move that way. What no
    /// scroll container takes comes back as [`DispatchOutcome::unconsumed_scroll`] for the
    /// host to scroll the document by.
    Scroll {
        /// The cell whose scroll containers scroll, or `None` for focus / the main
        /// scroller.
        point: Option<CellPoint>,
        /// Columns to scroll (positive scrolls right), in `granularity` units.
        delta_cols: i32,
        /// Rows to scroll (positive scrolls down), in `granularity` units.
        delta_rows: i32,
        /// What one unit of the deltas is.
        granularity: ScrollGranularity,
    },
}

/// The unit of a scroll delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ScrollGranularity {
    /// One cell (a column or a row).
    #[default]
    Line,
    /// One page: the scrollport less two rows (or columns) of overlap, at least one.
    Page,
    /// The whole way: to the start (negative deltas) or the end (positive deltas).
    Document,
}

/// Scrolling a document did not consume: the host scrolls its own view of the document
/// (the root scroller) by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ScrollRequest {
    /// Columns (positive scrolls right), in `granularity` units.
    pub delta_cols: i32,
    /// Rows (positive scrolls down), in `granularity` units.
    pub delta_rows: i32,
    /// What one unit of the deltas is.
    pub granularity: ScrollGranularity,
}

/// A scroll container (an element with `overflow` other than `visible` / `clip`) the
/// document scrolls itself, as of a layout.
///
/// The host scrolls the document (the root scroller); the document scrolls these. Hosts
/// can draw scrollbars from them and route wheel turns over them (see
/// [`InputEvent::Wheel`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ScrollContainer {
    /// The element.
    pub node: NodeId,
    /// Its scrollport (padding box) in document cells.
    pub rect: CellRect,
    /// The clip from ancestor scroll containers, if any.
    pub clip: Option<CellRect>,
    /// How far it is scrolled, in cells (columns, rows).
    pub offset: CellPoint,
    /// The size of its scrollable overflow in cells (at least the scrollport's).
    pub extent: CellPoint,
    /// Whether the user may scroll it horizontally (`overflow-x: auto | scroll`; `hidden`
    /// scrolls only from scripts).
    pub scrolls_x: bool,
    /// Whether the user may scroll it vertically.
    pub scrolls_y: bool,
}

impl ScrollContainer {
    /// The largest offset in cells (columns, rows).
    #[must_use]
    pub const fn max_offset(&self) -> CellPoint {
        CellPoint::new(
            self.extent.col.saturating_sub(self.rect.width),
            self.extent.row.saturating_sub(self.rect.height),
        )
    }

    /// Whether it can scroll at all (its overflow exceeds its scrollport).
    #[must_use]
    pub const fn overflows(&self) -> bool {
        self.extent.col > self.rect.width || self.extent.row > self.rect.height
    }
}

/// How far a document's own scripts are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptProgress {
    /// They all ran, and `load` was fired.
    Done,
    /// The next one waits for the network.
    Waiting,
    /// The next one can run, but the time was up.
    More,
}

/// What changed since the last layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Dirty {
    /// The document must be laid out again: geometry may have changed.
    pub layout: bool,
    /// Only painted content changed (for example focus or raster pixels).
    pub paint: bool,
}

impl Dirty {
    /// Nothing changed.
    pub const CLEAN: Self = Self {
        layout: false,
        paint: false,
    };
    /// Geometry changed.
    pub const LAYOUT: Self = Self {
        layout: true,
        paint: true,
    };
    /// Only paint changed.
    pub const PAINT: Self = Self {
        layout: false,
        paint: true,
    };

    /// Whether nothing changed.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        !self.layout && !self.paint
    }

    /// Combine two change sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self {
            layout: self.layout || other.layout,
            paint: self.paint || other.paint,
        }
    }
}

/// A host-visible effect of dispatching input.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Activation {
    /// A link was followed. The document does not navigate; the host decides.
    Link {
        /// The link element.
        node: NodeId,
        /// The `href`, resolved against the document base when possible.
        href: String,
    },
    /// A disclosure (`<details>`) opened or closed.
    Toggled {
        /// The toggled element.
        node: NodeId,
        /// Whether it is now open.
        open: bool,
    },
    /// A form was submitted and no script prevented it. The document does not
    /// navigate; the host decides what submitting means.
    Submit {
        /// The form element.
        form: NodeId,
        /// The `action`, resolved against the document base, when present.
        action: Option<String>,
        /// The lower-case `method` (`get` when absent).
        method: String,
        /// Successful controls' names and values, in document order.
        fields: Vec<(String, String)>,
    },
    /// A script asked to navigate (`location.assign`, `location.href = ...`,
    /// `window.open`). The document does not navigate; the host decides.
    Navigate {
        /// The URL, resolved against the document base when possible.
        href: String,
        /// Whether the new document takes the place of this one in the session history
        /// (`location.replace`, or before this one was all there), so that going back does not
        /// lead here.
        replace: bool,
    },
    /// A script asked to go further in the session history than the document's own entries
    /// (`history.back()` on a page that has gone nowhere): `delta` entries from the current one.
    /// The host decides.
    Traverse {
        /// How many entries; negative is back.
        delta: i32,
    },
    /// A link with a `target` other than this document (`_blank`, or a name no frame of
    /// the page has), or `window.open`, asked for a new top-level browsing context: a
    /// new tab. The document does not open it; the host decides.
    OpenWindow {
        /// The URL, resolved against the document base when possible (empty: `about:blank`).
        href: String,
        /// The target name (`_blank` for an unnamed one); a host may reuse the tab it
        /// opened under the same name.
        target: String,
        /// The new context gets no `opener` (`noopener` / `noreferrer`, and `_blank` links
        /// by default).
        noopener: bool,
        /// The page's handle for the new context's window (`window.open`'s result; 0 when
        /// the page keeps none): its [`Activation::PostMessage`] and
        /// [`Activation::CloseWindow`] name it, and [`WindowEvent`]s it receives carry it.
        handle: u64,
    },
    /// A script posted a message to the window of another top-level context
    /// (`postMessage` on `window.open`'s result, or on `window.opener`): the host delivers it
    /// to that page ([`WindowEvent::Message`]).
    PostMessage {
        /// The window's handle (0: this page's opener).
        handle: u64,
        /// The message, serialized (the receiving page deserializes it).
        data: String,
        /// The target origin (`*`, or the origin the receiving page must have).
        target_origin: String,
    },
    /// A script closed a window it opened (`close()` on `window.open`'s result).
    CloseWindow {
        /// The window's handle.
        handle: u64,
    },
    /// A script called a method of a host bridge object.
    HostMessage {
        /// The bridge's global name (for example `bridge` for
        /// `window.bridge.send(...)`).
        bridge: String,
        /// The bridge method (for example `send`).
        method: String,
        /// The argument serialized as JSON (`null` when absent).
        payload: String,
    },
}

/// What a host tells a page about another top-level context it is linked with: the page
/// that opened it, or one it opened (see [`Activation::OpenWindow`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum WindowEvent {
    /// The page was opened by another (`window.opener` becomes a window for it, handle 0).
    Opened,
    /// A message from the linked page's `postMessage`.
    Message {
        /// The sending window's handle in this page (0: the opener).
        handle: u64,
        /// The serialized message ([`Activation::PostMessage`]'s `data`).
        data: String,
        /// The sender's origin.
        origin: String,
        /// The target origin the sender required (`*`, or an origin this page must have).
        target_origin: String,
    },
    /// The linked page's context closed.
    Closed {
        /// Its window's handle in this page (0: the opener).
        handle: u64,
    },
}

/// The severity of a console message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ConsoleLevel {
    /// `console.debug`.
    Debug,
    /// `console.log` and `console.info`.
    Info,
    /// `console.warn`.
    Warn,
    /// `console.error`, uncaught exceptions, and engine diagnostics such as
    /// exceeded script bounds.
    Error,
}

/// One message a page's scripts (or the engine on their behalf) logged.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ConsoleMessage {
    /// Severity.
    pub level: ConsoleLevel,
    /// The formatted message.
    pub text: String,
    /// Where in the page's scripts it comes from, if that is known.
    #[cfg_attr(feature = "serde", serde(default))]
    pub source: Option<ScriptPlace>,
}

/// A line of a script.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ScriptPlace {
    /// The address of the script, or of the document it is in.
    pub url: String,
    /// Counted from 1: in the document for a script in its source, in the script for others.
    pub line: u32,
}

/// The result of dispatching one input event.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DispatchOutcome {
    /// What the event activated, then what scripts requested while handling
    /// it (and since the last dispatch or [`Activation`] drain), in order.
    pub activations: Vec<Activation>,
    /// The focused node after the event.
    pub focus: Option<NodeId>,
    /// What must be redone.
    pub dirty: Dirty,
    /// Scrolling no scroll container took ([`InputEvent::Wheel`] and
    /// [`InputEvent::Scroll`]): the host scrolls the document by it.
    #[cfg_attr(feature = "serde", serde(default))]
    pub unconsumed_scroll: Option<ScrollRequest>,
    /// A document rectangle (after the event's scrolling of scroll containers) the host
    /// should scroll its view of the document to show: the root scroller's part of
    /// scrolling an element into view (focus moves, fragment navigation,
    /// `scrollIntoView`).
    #[cfg_attr(feature = "serde", serde(default))]
    pub reveal: Option<CellRect>,
}

/// Text attributes of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
// Independent CSS text attributes that combine freely, not states of one machine.
#[allow(clippy::struct_excessive_bools)]
pub struct TextStyle {
    /// Foreground color; `None` keeps the host's default.
    pub color: Option<Rgba>,
    /// Bold (font weight 600 or more).
    pub bold: bool,
    /// Italic or oblique.
    pub italic: bool,
    /// Underlined.
    pub underline: bool,
    /// Struck through.
    pub strikethrough: bool,
    /// Overlined.
    pub overline: bool,
    /// Monospace font family requested (headings and code keep their meaning
    /// as styling because every font occupies one cell per column).
    pub monospace: bool,
}

/// Line style of one border edge or rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LineStyle {
    /// No line.
    #[default]
    None,
    /// A single line (also used for groove, ridge, inset, and outset).
    Solid,
    /// A heavy line (`border-width` of `thick` or wider than 2px).
    Heavy,
    /// A double line.
    Double,
    /// A dashed line.
    Dashed,
    /// A dotted line.
    Dotted,
}

/// One border edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BorderEdge {
    /// Line style; `None` when the edge has no visible border.
    pub line: LineStyle,
    /// Line color; `None` keeps the host's default.
    pub color: Option<Rgba>,
}

impl BorderEdge {
    /// Whether the edge paints a line.
    #[must_use]
    pub const fn is_visible(&self) -> bool {
        !matches!(self.line, LineStyle::None)
    }
}

/// The four border edges and corner rounding of a box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Borders {
    /// Top edge.
    pub top: BorderEdge,
    /// Right edge.
    pub right: BorderEdge,
    /// Bottom edge.
    pub bottom: BorderEdge,
    /// Left edge.
    pub left: BorderEdge,
    /// Whether each corner has a radius: top-left, top-right, bottom-right,
    /// bottom-left. Corners degrade to a rounded glyph where both adjoining
    /// edges are one-cell lines.
    pub rounded: [bool; 4],
}

impl Borders {
    /// Whether any edge paints a line.
    #[must_use]
    pub const fn any_visible(&self) -> bool {
        self.top.is_visible()
            || self.right.is_visible()
            || self.bottom.is_visible()
            || self.left.is_visible()
    }
}

/// Whether a box is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Visibility {
    /// Drawn.
    #[default]
    Visible,
    /// Occupies space but is not drawn.
    Hidden,
}

/// How content outside a box is treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Overflow {
    /// Content may paint outside.
    #[default]
    Visible,
    /// Content is clipped to the padding box.
    Hidden,
    /// Content is clipped without a scroll container.
    Clip,
    /// Content is clipped and scrollable.
    Scroll,
    /// Content is clipped and scrollable when it overflows.
    Auto,
}

impl Overflow {
    /// Whether content outside the box is clipped.
    #[must_use]
    pub const fn clips(&self) -> bool {
        !matches!(self, Self::Visible)
    }
}

/// The computed style subset the terminal can express.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ComputedStyle {
    /// Text attributes.
    pub text: TextStyle,
    /// Background color, when not transparent.
    pub background: Option<Rgba>,
    /// Borders.
    pub borders: Borders,
    /// Visibility.
    pub visibility: Visibility,
    /// Horizontal overflow.
    pub overflow_x: Overflow,
    /// Vertical overflow.
    pub overflow_y: Overflow,
    /// Stacking order; 0 for `auto`.
    pub z_index: i32,
    /// Opacity in thousandths (1000 is opaque).
    pub opacity_milli: u16,
}

/// A laid-out element box.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LayoutBox {
    /// The element.
    pub node: NodeId,
    /// Border-box rectangle.
    pub rect: CellRect,
    /// The style subset used to paint it.
    pub style: ComputedStyle,
    /// The rectangle ancestors' overflow clips this box to, if any.
    pub clip: Option<CellRect>,
}

/// Orientation of a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RuleAxis {
    /// Along a row.
    Horizontal,
    /// Along a column.
    Vertical,
}

/// A line not attached to one box, such as a collapsed table border drawn in
/// the gap between cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Rule {
    /// Orientation.
    pub axis: RuleAxis,
    /// The starting cell.
    pub start: CellPoint,
    /// Length in cells along the axis.
    pub length: u32,
    /// Line style and color.
    pub edge: BorderEdge,
    /// The rectangle ancestors' overflow clips the rule to, if any.
    pub clip: Option<CellRect>,
}

/// One grapheme cluster of a text run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TextCluster {
    /// Column offset from the run's start column.
    pub offset: u32,
    /// Columns occupied: 0, 1, or 2.
    pub width: u8,
    /// Byte range of the cluster in the run's `text`.
    pub text: Range<u32>,
}

/// Whether a run is document text or generated content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TextRunKind {
    /// Text from the document.
    #[default]
    Content,
    /// A list marker generated by the engine.
    Marker,
    /// The value, placeholder, or state of a form control, generated by the
    /// engine (for example `[x]` for a checked checkbox).
    Control,
}

/// A horizontal run of text on one row.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TextRun {
    /// The element whose style the run uses.
    pub node: NodeId,
    /// The block whose inline content the run belongs to; `source` offsets are
    /// into that block's text.
    pub context: NodeId,
    /// Starting cell.
    pub origin: CellPoint,
    /// The run's text.
    pub text: String,
    /// Grapheme clusters in visual order, with their cell offsets and widths.
    pub clusters: Vec<TextCluster>,
    /// Byte range of the run within its context's text.
    pub source: Range<u32>,
    /// Text attributes.
    pub style: TextStyle,
    /// Background painted behind the run's cells (inline element backgrounds).
    pub background: Option<Rgba>,
    /// Index of the link (into [`LayoutSnapshot::links`]) the run belongs to.
    pub link: Option<u32>,
    /// Content or marker.
    pub kind: TextRunKind,
    /// The rectangle ancestors' overflow clips the run to, if any.
    pub clip: Option<CellRect>,
}

impl TextRun {
    /// Columns the run occupies.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.clusters
            .last()
            .map_or(0, |last| last.offset + u32::from(last.width))
    }

    /// The run's rectangle (one row tall).
    #[must_use]
    pub fn rect(&self) -> CellRect {
        CellRect::new(self.origin.col, self.origin.row, self.width(), 1)
    }

    /// The text of one cluster.
    #[must_use]
    pub fn cluster_text(&self, cluster: &TextCluster) -> &str {
        self.text
            .get(cluster.text.start as usize..cluster.text.end as usize)
            .unwrap_or("")
    }
}

/// What produces an island's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum IslandKind {
    /// Inline `<svg>` or an SVG image.
    Svg,
    /// A raster image (`<img>`).
    Image,
    /// A `<canvas>`.
    Canvas,
}

/// Decoded straight-alpha RGBA pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RasterImage {
    /// Pixel dimensions.
    pub size: PixelSize,
    /// `size.width * size.height * 4` bytes, row-major.
    pub rgba: Arc<[u8]>,
}

/// How a consumer obtains an island's pixels.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum IslandSource {
    /// Request pixels from the document at the size the consumer will show.
    Lazy,
    /// No pixels are available; show the textual fallback.
    Unavailable {
        /// Why, for diagnostics.
        reason: String,
    },
}

/// Content that needs pixels: inline SVG, images, and canvases.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RasterIsland {
    /// Stable island id.
    pub id: IslandId,
    /// The element.
    pub node: NodeId,
    /// Content-box rectangle.
    pub rect: CellRect,
    /// What kind of content it is.
    pub kind: IslandKind,
    /// Alternative text (`alt`, `aria-label`, or an SVG `<title>`).
    pub alt: Option<String>,
    /// The caption of an enclosing `<figure>`.
    pub caption: Option<String>,
    /// The content's natural pixel size, when known.
    pub intrinsic: Option<PixelSize>,
    /// Where pixels come from.
    pub source: IslandSource,
    /// Index of the link the island belongs to.
    pub link: Option<u32>,
    /// The rectangle ancestors' overflow clips the island to, if any.
    pub clip: Option<CellRect>,
}

impl RasterIsland {
    /// The text shown in place of the island's pixels.
    #[must_use]
    pub fn fallback_label(&self) -> &str {
        self.alt
            .as_deref()
            .or(self.caption.as_deref())
            .unwrap_or(match self.kind {
                IslandKind::Svg => "diagram",
                IslandKind::Image => "image",
                IslandKind::Canvas => "canvas",
            })
    }
}

/// A link and the cells it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LinkRegion {
    /// The link element.
    pub node: NodeId,
    /// The `href`, resolved against the document base when possible (shared: snapshots of
    /// the same document hand out the same string).
    pub href: Arc<str>,
    /// The cells covered by the link's content.
    pub rects: Vec<CellRect>,
}

/// The kind of a focus target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum FocusRole {
    /// A link.
    Link,
    /// A button.
    Button,
    /// A form control.
    Input,
    /// A disclosure summary.
    Summary,
    /// Any element with a non-negative `tabindex`.
    Other,
}

/// A focus target in tab order.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Focusable {
    /// The element.
    pub node: NodeId,
    /// Its border box.
    pub rect: CellRect,
    /// Its role.
    pub role: FocusRole,
    /// Explicit `tabindex`, 0 when absent.
    pub tab_index: i32,
}

/// A focusable's place in sequential focus navigation (HTML 6.6.3).
///
/// Sort by it before tree order: positive `tabindex` values first in ascending order, then `tabindex` 0,
/// then negative values (focusable by click, skipped by Tab).
#[must_use]
pub const fn tab_order_class(tab_index: i32) -> (u8, i32) {
    if tab_index > 0 {
        (0, tab_index)
    } else if tab_index == 0 {
        (1, 0)
    } else {
        (2, 0)
    }
}

/// An element that can be scrolled to by fragment (`id` or `<a name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Anchor {
    /// The fragment name (shared across snapshots of the same document).
    pub name: Arc<str>,
    /// The element.
    pub node: NodeId,
    /// Its border box.
    pub rect: CellRect,
}

/// A horizontal slice of the document and the items that touch it.
///
/// Items spanning several bands are listed in each; painting a band clipped
/// to its rows paints each item's share exactly once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Band {
    /// The rows the band covers.
    pub rows: Range<u32>,
    /// Indexes into [`LayoutSnapshot::boxes`], in paint order.
    pub boxes: Vec<u32>,
    /// Indexes into [`LayoutSnapshot::rules`].
    pub rules: Vec<u32>,
    /// Indexes into [`LayoutSnapshot::runs`].
    pub runs: Vec<u32>,
    /// Indexes into [`LayoutSnapshot::islands`].
    pub islands: Vec<u32>,
    /// Hash of everything painted in the band: its rows and the boxes, rules, runs and
    /// islands it lists. Equal signatures in two snapshots mean the band paints the same, so
    /// a host can skip work for it (see [`LayoutSnapshot::changed_bands`]).
    pub signature: u64,
}

/// Why a snapshot holds no (or only partial) content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ErrorKind {
    /// The source could not be loaded.
    Load,
    /// Layout failed.
    Layout,
    /// The engine panicked; the document no longer runs.
    Crashed,
    /// A raster request failed.
    Raster,
    /// The requested item does not exist.
    NotFound,
    /// A resource bound was exceeded.
    Limit,
}

/// An engine error.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HtmlError {
    /// The error category.
    pub kind: ErrorKind,
    /// A human-readable description.
    pub message: String,
}

impl HtmlError {
    /// Create an error.
    #[must_use]
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for HtmlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for HtmlError {}

/// A document laid out on the cell grid: the single geometry source for
/// painting, clipping, hit testing, focus, and scrolling.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LayoutSnapshot {
    /// The viewport the document was laid out for.
    pub viewport: Option<Viewport>,
    /// Document width in columns (may exceed the viewport when content
    /// overflows horizontally).
    pub cols: u32,
    /// Document height in rows.
    pub rows: u32,
    /// The document title.
    pub title: Option<String>,
    /// Element boxes in paint order.
    pub boxes: Vec<LayoutBox>,
    /// Lines not attached to one box.
    pub rules: Vec<Rule>,
    /// Text runs.
    pub runs: Vec<TextRun>,
    /// Raster islands.
    pub islands: Vec<RasterIsland>,
    /// Links.
    ///
    /// Like the painted items, the links, focus targets and anchors are those of what the
    /// scroll containers' scrollports show (with a margin): content a scroll container has
    /// scrolled away adds none (the document's root content always does). Whole-document
    /// needs go through the engine's queries (`bmux_html::Document::focus_step`, `anchor`,
    /// `focus_target`, `links_in`, `snapshot` with a [`SnapshotRequest`]).
    pub links: Vec<LinkRegion>,
    /// Focus targets in tab order (see [`Self::links`] for which).
    pub focusables: Vec<Focusable>,
    /// Fragment targets (see [`Self::links`] for which).
    pub anchors: Vec<Anchor>,
    /// Row bands covering `0..rows`, in order.
    pub bands: Vec<Band>,
    /// Set when the snapshot stands in for a failed layout.
    pub error: Option<HtmlError>,
    /// Whether the snapshot is of a document whose source is still arriving (no scripts ran,
    /// and the content may change with the next update).
    #[cfg_attr(feature = "serde", serde(default))]
    pub streaming: bool,
    /// The scroll containers the document scrolls itself, outermost first. `rows` and
    /// `cols` cover only the root scroller's overflow: content these clip does not extend
    /// the document.
    #[cfg_attr(feature = "serde", serde(default))]
    pub scroll_containers: Vec<ScrollContainer>,
    /// The document rows whose root content the snapshot lists, when the host asked for a
    /// window of them (`Document::set_root_window`, with a margin): items, links, focus
    /// targets and anchors of root content outside are left out. `None`: every row.
    #[cfg_attr(feature = "serde", serde(default))]
    pub root_rows: Option<Range<u32>>,
    /// Whether layout stopped below what the root window shows and goes on (progressive
    /// layout): what is listed is exact, but `rows` and the rest of the document grow when
    /// a later layout finishes it (`Document::tick` reports it dirty until then).
    #[cfg_attr(feature = "serde", serde(default))]
    pub pending: bool,
}

/// A laid-out document as a host shows it: its layout snapshot and the pixels of the islands
/// it rasterized (none where the host shows no images).
///
/// Equality is identity: two renderings are equal when they share the same snapshot and
/// rasters, so a host can tell an accepted rendering from a new one without comparing layouts.
#[derive(Debug, Clone, Default)]
pub struct Rendering {
    /// The layout snapshot.
    pub snapshot: Arc<LayoutSnapshot>,
    /// Rasterized islands by island.
    pub rasters: Arc<BTreeMap<IslandId, RasterImage>>,
}

impl Rendering {
    /// A rendering of `snapshot` without rasters.
    #[must_use]
    pub fn of(snapshot: Arc<LayoutSnapshot>) -> Self {
        Self {
            snapshot,
            rasters: Arc::default(),
        }
    }
}

impl PartialEq for Rendering {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.snapshot, &other.snapshot) && Arc::ptr_eq(&self.rasters, &other.rasters)
    }
}

impl Eq for Rendering {}

/// Where the scroll containers are in a whole-document snapshot ([`SnapshotRequest`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SnapshotOffsets {
    /// Scrolled as they are: the snapshot matches the layout snapshot, hidden items
    /// included.
    #[default]
    Current,
    /// Every scroll container at offset zero: nothing is scrolled above or left of the
    /// canvas, so every item the document paints is there. Positions are those of the
    /// unscrolled document (subtract the containers' offsets to place them); the
    /// snapshot's `scroll_containers` still report the current offsets.
    Origin,
}

/// Which painted text a whole-document snapshot holds ([`SnapshotRequest::text`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum SnapshotText {
    /// Everything painted (boxes, rules, runs, islands) on the requested rows.
    #[default]
    All,
    /// The text runs of every block whose text may contain this text (ASCII
    /// case-insensitive): at least the runs of every block where it occurs, each block's
    /// runs all or none, so a search over them finds every match. Nothing else is painted.
    Containing(String),
    /// The list marker runs on the requested rows, and nothing else painted.
    Markers,
    /// Nothing painted: metadata only.
    Nothing,
}

/// What a whole-document snapshot covers (`bmux_html`'s `LayoutEngine::snapshot` and
/// `Document::snapshot`), where the layout snapshot holds only what the root window and
/// the clips show.
///
/// Requests evolve by new fields with defaults and new [`SnapshotText`] variants (both are
/// non-exhaustive), so a backend that predates a field answers with its default.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub struct SnapshotRequest {
    /// The document rows (at [`Self::offsets`]) whose painted items to include: items with
    /// a row in common with them, hidden by clips or not. `None`: every row.
    #[cfg_attr(feature = "serde", serde(default))]
    pub rows: Option<Range<u32>>,
    /// Where the scroll containers are.
    #[cfg_attr(feature = "serde", serde(default))]
    pub offsets: SnapshotOffsets,
    /// Which painted items to include.
    #[cfg_attr(feature = "serde", serde(default))]
    pub text: SnapshotText,
    /// Whether to include the links, anchors and focus targets of the whole document
    /// (whatever the rows), in tab order.
    #[cfg_attr(feature = "serde", serde(default))]
    pub metadata: bool,
}

impl SnapshotRequest {
    /// The version of the request model: bumped with each new field or variant.
    pub const VERSION: u32 = 1;

    /// The whole document painted at `offsets`, with its metadata.
    #[must_use]
    pub const fn whole(offsets: SnapshotOffsets) -> Self {
        Self {
            rows: None,
            offsets,
            text: SnapshotText::All,
            metadata: true,
        }
    }

    /// What the document paints on `rows` at `offsets` (no metadata).
    #[must_use]
    pub const fn band(rows: Range<u32>, offsets: SnapshotOffsets) -> Self {
        Self {
            rows: Some(rows),
            offsets,
            text: SnapshotText::All,
            metadata: false,
        }
    }

    /// The whole document's links, anchors and focus targets at `offsets`, nothing painted.
    #[must_use]
    pub const fn metadata(offsets: SnapshotOffsets) -> Self {
        Self {
            rows: None,
            offsets,
            text: SnapshotText::Nothing,
            metadata: true,
        }
    }

    /// The runs of the blocks whose text may contain `query` (see
    /// [`SnapshotText::Containing`]) at `offsets`, no metadata.
    #[must_use]
    pub fn containing(query: &str, offsets: SnapshotOffsets) -> Self {
        Self {
            rows: None,
            offsets,
            text: SnapshotText::Containing(query.to_string()),
            metadata: false,
        }
    }

    /// The whole document's list marker runs at `offsets`, no metadata.
    #[must_use]
    pub const fn markers(offsets: SnapshotOffsets) -> Self {
        Self {
            rows: None,
            offsets,
            text: SnapshotText::Markers,
            metadata: false,
        }
    }

    /// The same request with metadata (`true`) or without.
    #[must_use]
    pub const fn with_metadata(mut self, metadata: bool) -> Self {
        self.metadata = metadata;
        self
    }
}

impl LayoutSnapshot {
    /// A snapshot that reports `error` and draws nothing else.
    #[must_use]
    pub fn from_error(error: HtmlError) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }

    /// The rows of the bands that paint differently from `previous`: bands whose signature
    /// changed, and every band past the end of the shorter snapshot.
    #[must_use]
    pub fn changed_bands(&self, previous: &Self) -> Vec<Range<u32>> {
        self.bands
            .iter()
            .enumerate()
            .filter(|(index, band)| {
                previous
                    .bands
                    .get(*index)
                    .is_none_or(|old| old.rows != band.rows || old.signature != band.signature)
            })
            .map(|(_, band)| band.rows.clone())
            .collect()
    }

    /// The bands that intersect `rows`, in order.
    pub fn bands_in(&self, rows: Range<u32>) -> impl Iterator<Item = &Band> {
        self.bands
            .iter()
            .filter(move |band| band.rows.start < rows.end && rows.start < band.rows.end)
    }
}

#[cfg(all(test, feature = "serde"))]
mod tests {
    use super::*;

    #[test]
    fn scroll_models_round_trip() {
        let outcome = DispatchOutcome {
            unconsumed_scroll: Some(ScrollRequest {
                delta_cols: 0,
                delta_rows: -1,
                granularity: ScrollGranularity::Page,
            }),
            reveal: Some(CellRect::new(1, 2, 3, 4)),
            ..DispatchOutcome::default()
        };
        let json = serde_json::to_string(&outcome).unwrap();
        assert_eq!(
            serde_json::from_str::<DispatchOutcome>(&json).unwrap(),
            outcome
        );
        let event = InputEvent::Scroll {
            point: Some(CellPoint::new(3, 4)),
            delta_cols: 0,
            delta_rows: 5,
            granularity: ScrollGranularity::Document,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<InputEvent>(&json).unwrap(), event);
        let snapshot = LayoutSnapshot {
            rows: 10,
            scroll_containers: vec![ScrollContainer {
                node: NodeId(7),
                rect: CellRect::new(0, 1, 20, 8),
                clip: None,
                offset: CellPoint::new(0, 3),
                extent: CellPoint::new(20, 40),
                scrolls_x: false,
                scrolls_y: true,
            }],
            ..LayoutSnapshot::default()
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        assert_eq!(
            serde_json::from_str::<LayoutSnapshot>(&json).unwrap(),
            snapshot
        );
    }

    #[test]
    fn older_payloads_without_scroll_fields_still_decode() {
        let outcome: DispatchOutcome = serde_json::from_str(
            r#"{"activations":[],"focus":null,"dirty":{"layout":false,"paint":true}}"#,
        )
        .unwrap();
        assert_eq!(outcome.unconsumed_scroll, None);
        assert_eq!(outcome.reveal, None);
        let mut value = serde_json::to_value(LayoutSnapshot::default()).unwrap();
        value.as_object_mut().unwrap().remove("scroll_containers");
        let snapshot: LayoutSnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(snapshot.scroll_containers, Vec::new());
    }

    #[test]
    fn scroll_container_ranges() {
        let container = ScrollContainer {
            node: NodeId(1),
            rect: CellRect::new(0, 0, 10, 5),
            clip: None,
            offset: CellPoint::default(),
            extent: CellPoint::new(10, 25),
            scrolls_x: false,
            scrolls_y: true,
        };
        assert_eq!(container.max_offset(), CellPoint::new(0, 20));
        assert!(container.overflows());
    }

    #[test]
    fn snapshot_requests_round_trip_and_default_missing_fields() {
        for request in [
            SnapshotRequest::whole(SnapshotOffsets::Origin),
            SnapshotRequest::band(3..9, SnapshotOffsets::Current),
            SnapshotRequest::metadata(SnapshotOffsets::Origin),
            SnapshotRequest::containing("needle", SnapshotOffsets::Origin).with_metadata(true),
            SnapshotRequest::markers(SnapshotOffsets::Current),
        ] {
            let json = serde_json::to_string(&request).unwrap();
            assert_eq!(
                serde_json::from_str::<SnapshotRequest>(&json).unwrap(),
                request
            );
        }
        // A request from before a field existed takes its default.
        assert_eq!(
            serde_json::from_str::<SnapshotRequest>("{\"metadata\":true}").unwrap(),
            SnapshotRequest::whole(SnapshotOffsets::Current)
        );
    }
}
