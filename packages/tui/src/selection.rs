//! Hierarchical logical content-selection primitives.
//!
//! Selection is modeled independently from pointer hit routing. A committed
//! [`SelectionScene`] maps visible terminal geometry to caller-owned logical
//! content while [`SelectionController`] retains the logical gesture state.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::event::{MouseButton, MouseEvent, MouseEventKind};
use crate::geometry::{Point, Rect};
use crate::style::Style;

/// Stable caller-owned identifier for a selection scope.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SelectionScopeId(String);

impl SelectionScopeId {
    /// Create a scope identifier.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Return the identifier text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for SelectionScopeId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for SelectionScopeId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// Stable caller-owned identifier for logical selectable content.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SelectionContentId(String);

impl SelectionContentId {
    /// Create a content identifier.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Return the identifier text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for SelectionContentId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for SelectionContentId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// Stable caller-owned identifier for one rendered selection fragment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SelectionFragmentId(String);

impl SelectionFragmentId {
    /// Create a fragment identifier.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Return the identifier text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for SelectionFragmentId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for SelectionFragmentId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// Whether pointer-down inside a scope may lock that scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SelectionCapture {
    /// Lock this scope when it is the deepest eligible scope.
    #[default]
    Capture,
    /// Delegate initiation to the nearest capturing ancestor.
    Delegate,
    /// Do not initiate selection in this scope or its ancestors through this area.
    Disabled,
}

/// Axis used by an edge-autoscroll request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionScrollAxis {
    /// Horizontal scrolling.
    Horizontal,
    /// Vertical scrolling.
    Vertical,
}

/// Direction used by an edge-autoscroll request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionScrollDirection {
    /// Toward smaller logical coordinates.
    Backward,
    /// Toward larger logical coordinates.
    Forward,
}

/// Generic edge-autoscroll policy for one scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SelectionAutoScrollPolicy {
    /// Whether edge autoscroll is enabled.
    pub enabled: bool,
    /// Number of cells inside an edge that activate autoscroll.
    pub edge_threshold: u16,
}

impl SelectionAutoScrollPolicy {
    /// Default enabled edge-autoscroll policy.
    #[must_use]
    pub const fn enabled() -> Self {
        Self {
            enabled: true,
            edge_threshold: 1,
        }
    }

    /// Disabled edge-autoscroll policy.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            edge_threshold: 0,
        }
    }
}

impl Default for SelectionAutoScrollPolicy {
    fn default() -> Self {
        Self::enabled()
    }
}

/// One hierarchical selection scope in a committed scene.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SelectionScope {
    /// Stable scope identity.
    pub id: SelectionScopeId,
    /// Optional parent scope.
    pub parent: Option<SelectionScopeId>,
    /// Visible scope bounds.
    pub area: Rect,
    /// Area in which a gesture can initiate for this scope.
    pub initiation_area: Rect,
    /// Pointer-down capture behavior.
    pub capture: SelectionCapture,
    /// Deterministic order among siblings.
    pub order: u64,
    /// Caller-owned logical revision.
    pub revision: u64,
    /// Generic edge-autoscroll behavior.
    pub auto_scroll: SelectionAutoScrollPolicy,
}

impl SelectionScope {
    /// Create a root selection scope.
    #[must_use]
    pub fn new(id: impl Into<SelectionScopeId>, area: Rect) -> Self {
        Self {
            id: id.into(),
            parent: None,
            area,
            initiation_area: area,
            capture: SelectionCapture::Capture,
            order: 0,
            revision: 0,
            auto_scroll: SelectionAutoScrollPolicy::default(),
        }
    }

    /// Set the parent scope.
    #[must_use]
    pub fn parent(mut self, parent: impl Into<SelectionScopeId>) -> Self {
        self.parent = Some(parent.into());
        self
    }

    /// Set the pointer initiation area.
    #[must_use]
    pub const fn initiation_area(mut self, area: Rect) -> Self {
        self.initiation_area = area;
        self
    }

    /// Set capture behavior.
    #[must_use]
    pub const fn capture(mut self, capture: SelectionCapture) -> Self {
        self.capture = capture;
        self
    }

    /// Set sibling order.
    #[must_use]
    pub const fn order(mut self, order: u64) -> Self {
        self.order = order;
        self
    }

    /// Set logical revision.
    #[must_use]
    pub const fn revision(mut self, revision: u64) -> Self {
        self.revision = revision;
        self
    }

    /// Set edge-autoscroll behavior.
    #[must_use]
    pub const fn auto_scroll(mut self, policy: SelectionAutoScrollPolicy) -> Self {
        self.auto_scroll = policy;
        self
    }
}

/// Logical selection expansion applied while resolving pointer endpoints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SelectionGranularity {
    /// Select individual rendered grapheme or semantic fragments.
    #[default]
    Grapheme,
    /// Expand endpoints to caller-provided word boundaries.
    Word,
    /// Expand endpoints to caller-provided logical line boundaries.
    Line,
    /// Expand endpoints across all registered fragments for one content item.
    Item,
    /// Expand endpoints to the first or last fragment in the locked scope.
    Scope,
}

/// One visible grapheme or semantic visual unit mapped to source bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SelectionFragment {
    /// Stable fragment identity within the rendered content revision.
    pub id: SelectionFragmentId,
    /// Scope directly owning this fragment.
    pub scope_id: SelectionScopeId,
    /// Stable logical content identity.
    pub content_id: SelectionContentId,
    /// Visible terminal geometry.
    pub area: Rect,
    /// Deterministic content order within an ancestor selection scope.
    pub order: u64,
    /// Source byte range represented by the complete visual unit.
    pub source_range: Range<usize>,
    /// Optional caller-provided word boundary containing this fragment.
    pub word_range: Option<Range<usize>>,
    /// Optional caller-provided logical line boundary containing this fragment.
    pub line_range: Option<Range<usize>>,
    /// Caller-owned content revision.
    pub revision: u64,
}

impl SelectionFragment {
    /// Check source and optional expansion ranges against complete UTF-8 graphemes.
    /// Callers must bound source size/work before using this linear-time check.
    #[must_use]
    pub fn source_is_grapheme_aligned(&self, text: &str) -> bool {
        let boundary = |offset| {
            offset == text.len()
                || bmux_unicode_segmentation::grapheme_indices(text)
                    .any(|(start, _)| start == offset)
        };
        let valid = |range: &Range<usize>| {
            range.start <= range.end
                && range.end <= text.len()
                && boundary(range.start)
                && boundary(range.end)
        };
        valid(&self.source_range)
            && self.word_range.as_ref().is_none_or(|range| {
                valid(range)
                    && range.start <= self.source_range.start
                    && range.end >= self.source_range.end
            })
            && self.line_range.as_ref().is_none_or(|range| {
                valid(range)
                    && range.start <= self.source_range.start
                    && range.end >= self.source_range.end
            })
    }

    /// Create a visible selection fragment.
    #[must_use]
    pub fn new(
        scope_id: impl Into<SelectionScopeId>,
        content_id: impl Into<SelectionContentId>,
        area: Rect,
        order: u64,
        source_range: Range<usize>,
    ) -> Self {
        let scope_id = scope_id.into();
        let content_id = content_id.into();
        Self {
            id: SelectionFragmentId::new(format!(
                "{}:{order}:{}:{}",
                content_id.as_str(),
                source_range.start,
                source_range.end
            )),
            scope_id,
            content_id,
            area,
            order,
            source_range,
            word_range: None,
            line_range: None,
            revision: 0,
        }
    }

    /// Set the stable fragment identity.
    #[must_use]
    pub fn id(mut self, id: impl Into<SelectionFragmentId>) -> Self {
        self.id = id.into();
        self
    }

    /// Set the word boundary represented by this fragment.
    #[must_use]
    pub const fn word_range(mut self, range: Range<usize>) -> Self {
        self.word_range = Some(range);
        self
    }

    /// Set the logical line boundary represented by this fragment.
    #[must_use]
    pub const fn line_range(mut self, range: Range<usize>) -> Self {
        self.line_range = Some(range);
        self
    }

    /// Set the content revision.
    #[must_use]
    pub const fn revision(mut self, revision: u64) -> Self {
        self.revision = revision;
        self
    }
}

/// One visual unit of a [`SelectionTextRun`]: cells at a column offset from
/// the run's origin, mapped to the source bytes they paint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SelectionCell {
    /// Column of the unit's first cell, relative to the run's origin.
    pub x: u16,
    /// Cells occupied by the unit.
    pub width: u16,
    /// First source byte represented by the complete unit.
    pub start: usize,
    /// Byte after the last source byte represented by the unit.
    pub end: usize,
}

impl SelectionCell {
    /// Create a unit of `width` cells at column `x` representing `source`.
    #[must_use]
    pub const fn new(x: u16, width: u16, source: Range<usize>) -> Self {
        Self {
            x,
            width,
            start: source.start,
            end: source.end,
        }
    }

    /// Source byte range represented by the unit.
    #[must_use]
    pub const fn source_range(&self) -> Range<usize> {
        self.start..self.end
    }
}

/// One row of selectable text registered as a whole and materialized into
/// per-unit [`SelectionFragment`]s only when the scene is queried.
///
/// Registering a run costs one value per row instead of one fragment per
/// grapheme, so painting stays cheap whether or not a selection controller
/// reads the scene, and a scene that is queried materializes its fragments
/// once. The cell table is shared (`Arc`), so callers can build it once per
/// laid-out row and register clones of the run on every frame.
///
/// A run materializes exactly the fragments that registering one fragment per
/// cell would: cells partially outside the registering context's clip are
/// omitted, cells of zero width contribute nothing, and fragment identities,
/// order, and revision are those of [`SelectionFragment::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionTextRun {
    /// Scope directly owning the run's fragments.
    pub scope_id: SelectionScopeId,
    /// Stable logical content identity.
    pub content_id: SelectionContentId,
    /// Deterministic content order within an ancestor selection scope.
    pub order: u64,
    /// Caller-owned content revision.
    pub revision: u64,
    /// Column of the run's origin: local before registration through a paint
    /// context, terminal afterwards.
    x: i32,
    /// Row of the run.
    y: u16,
    /// Cell offsets, relative to `x`, within which units are materialized.
    visible: Range<i32>,
    cells: std::sync::Arc<[SelectionCell]>,
}

impl SelectionTextRun {
    /// Create a run whose cells are placed relative to `origin`.
    #[must_use]
    pub fn new(
        scope_id: impl Into<SelectionScopeId>,
        content_id: impl Into<SelectionContentId>,
        origin: Point,
        order: u64,
        cells: std::sync::Arc<[SelectionCell]>,
    ) -> Self {
        Self {
            scope_id: scope_id.into(),
            content_id: content_id.into(),
            order,
            revision: 0,
            x: i32::from(origin.x),
            y: origin.y,
            visible: 0..i32::from(u16::MAX),
            cells,
        }
    }

    /// Create a run for one unwrapped row of painted text, with the units
    /// produced by [`painted_text_cells`] for `area.width` cells.
    #[must_use]
    pub fn painted_text(
        scope_id: impl Into<SelectionScopeId>,
        content_id: impl Into<SelectionContentId>,
        area: Rect,
        order: u64,
        source: &str,
        source_offset: usize,
    ) -> Self {
        Self::new(
            scope_id,
            content_id,
            Point::new(area.x, area.y),
            order,
            painted_text_cells(source, source_offset, area.width).into(),
        )
    }

    /// Set the content revision.
    #[must_use]
    pub const fn revision(mut self, revision: u64) -> Self {
        self.revision = revision;
        self
    }

    /// The run's units.
    #[must_use]
    pub fn cells(&self) -> &[SelectionCell] {
        &self.cells
    }

    /// Visible fragments this run represents, in cell order.
    pub fn fragments(&self) -> impl Iterator<Item = SelectionFragment> + '_ {
        self.visible_cells().filter_map(move |(x, cell)| {
            Some(
                SelectionFragment::new(
                    self.scope_id.clone(),
                    self.content_id.clone(),
                    Rect::new(u16::try_from(x).ok()?, self.y, cell.width, 1),
                    self.order,
                    cell.source_range(),
                )
                .revision(self.revision),
            )
        })
    }

    /// Visible units with their absolute column.
    fn visible_cells(&self) -> impl Iterator<Item = (i32, &SelectionCell)> + '_ {
        self.cells.iter().filter_map(move |cell| {
            let start = i32::from(cell.x);
            let end = start + i32::from(cell.width);
            let x = self.x.checked_add(start)?;
            (cell.width > 0
                && start >= self.visible.start
                && end <= self.visible.end
                && x >= 0
                && x.checked_add(i32::from(cell.width))? <= i32::from(u16::MAX))
            .then_some((x, cell))
        })
    }

    /// The run's origin column (terminal once registered) and row.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) const fn origin(&self) -> (i32, u16) {
        (self.x, self.y)
    }

    /// Cell offsets, relative to the origin, within which units are materialized.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn visible_offsets(&self) -> std::ops::Range<i32> {
        self.visible.clone()
    }

    /// Smallest rectangle covering every visible unit.
    #[must_use]
    pub fn visible_area(&self) -> Option<Rect> {
        let mut cells = self.visible_cells();
        let (first, cell) = cells.next()?;
        let mut left = first;
        let mut right = first + i32::from(cell.width);
        for (x, cell) in cells {
            left = left.min(x);
            right = right.max(x + i32::from(cell.width));
        }
        Some(Rect::new(
            u16::try_from(left).ok()?,
            self.y,
            u16::try_from(right - left).ok()?,
            1,
        ))
    }

    /// Translate a locally placed run by `origin` and restrict it to `clip`
    /// (terminal coordinates). Returns `None` when its row is clipped away.
    pub(crate) fn translate_and_clip(
        mut self,
        origin_x: i32,
        origin_y: i64,
        clip: Rect,
    ) -> Option<Self> {
        let y = origin_y.checked_add(i64::from(self.y))?;
        if y < i64::from(clip.y) || y >= i64::from(clip.bottom()) {
            return None;
        }
        self.y = u16::try_from(y).ok()?;
        self.x = self.x.checked_add(origin_x)?;
        let left = i32::from(clip.x).saturating_sub(self.x);
        let right = i32::from(clip.right()).saturating_sub(self.x);
        self.visible = self.visible.start.max(left)..self.visible.end.min(right);
        (self.visible.start < self.visible.end).then_some(self)
    }
}

/// Logical affinity at a visual-unit boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionAffinity {
    /// Boundary before the visual unit.
    Before,
    /// Boundary after the visual unit.
    After,
}

/// One logical endpoint in caller-owned content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionEndpoint {
    /// Scope locked for the gesture.
    pub scope_id: SelectionScopeId,
    /// Logical content containing the endpoint.
    pub content_id: SelectionContentId,
    /// Source byte boundary.
    pub offset: usize,
    /// Deterministic content order in the locked scope.
    pub order: u64,
    /// Boundary affinity.
    pub affinity: SelectionAffinity,
    /// Content revision observed when resolved.
    pub revision: u64,
}

impl SelectionEndpoint {
    fn compare_position(&self, other: &Self) -> Ordering {
        self.order
            .cmp(&other.order)
            .then_with(|| self.content_id.cmp(&other.content_id))
            .then_with(|| self.offset.cmp(&other.offset))
            .then_with(|| affinity_order(self.affinity).cmp(&affinity_order(other.affinity)))
    }
}

const fn affinity_order(affinity: SelectionAffinity) -> u8 {
    match affinity {
        SelectionAffinity::Before => 0,
        SelectionAffinity::After => 1,
    }
}

/// One selected source range in a logical content item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionSlice {
    /// Selected logical content.
    pub content_id: SelectionContentId,
    /// Selected source byte range.
    pub source_range: Range<usize>,
    /// Content revision used by the selection.
    pub revision: u64,
}

/// Immutable consumer-facing selection description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionSnapshot {
    /// Scope locked by the originating gesture.
    pub scope_id: SelectionScopeId,
    /// Original anchor endpoint.
    pub anchor: SelectionEndpoint,
    /// Current focus endpoint.
    pub focus: SelectionEndpoint,
    /// Whether focus precedes anchor.
    pub reversed: bool,
    /// Ordered selected source slices.
    pub slices: Vec<SelectionSlice>,
    /// Visible highlight rectangles in the current scene.
    pub visible_highlights: Vec<Rect>,
}

/// One generic request for the owning viewport to scroll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionAutoScrollRequest {
    /// Locked scope requesting scroll.
    pub scope_id: SelectionScopeId,
    /// Scroll axis.
    pub axis: SelectionScrollAxis,
    /// Scroll direction.
    pub direction: SelectionScrollDirection,
    /// One-based proximity/intensity in cells.
    pub intensity: u16,
}

/// Gesture phase retained by the selection controller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SelectionGesturePhase {
    /// No pointer gesture is active.
    #[default]
    Idle,
    /// Pointer is down but has not selected a non-empty logical range.
    Armed,
    /// Pointer movement promoted the gesture to selection.
    Dragging,
    /// A completed logical selection remains active.
    Complete,
}

/// Policy applied when an overlay, modal, or focus trap obscures selectable content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SelectionObscurationPolicy {
    /// Preserve a completed logical selection for restoration after the surface closes.
    #[default]
    PreserveCompleted,
    /// Clear every selection when the obscuring surface opens.
    Clear,
}

/// Bounded, allocation-free selection state suitable for diagnostics and status surfaces.
///
/// This intentionally excludes scope/content identifiers, source text, geometry, and offsets so
/// callers cannot accidentally emit high-cardinality or sensitive selection data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionDiagnostics {
    /// Current gesture phase.
    pub phase: SelectionGesturePhase,
    /// Configured endpoint expansion.
    pub granularity: SelectionGranularity,
    /// Whether interaction and painting are suppressed by an obscuring surface.
    pub obscured: bool,
    /// Whether logical endpoints are retained.
    pub has_selection: bool,
}

/// Result of handling one pointer event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionOutcome {
    /// Event did not affect selection.
    Ignored,
    /// A possible selection gesture was armed.
    Armed,
    /// Gesture changed the selected logical range.
    Changed {
        /// Optional viewport scroll request.
        auto_scroll: Option<SelectionAutoScrollRequest>,
    },
    /// Drag selection completed and remains active.
    Completed,
    /// Pointer gesture remained a click; ordinary activation may proceed.
    Click,
    /// Existing selection was cleared.
    Cleared,
    /// Existing endpoints no longer resolve in the scene.
    Invalidated,
}

/// Validation failure for a selection scene.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionSceneError {
    /// Scope references a missing parent.
    MissingParent {
        /// Invalid scope.
        scope_id: SelectionScopeId,
        /// Missing parent.
        parent_id: SelectionScopeId,
    },
    /// Scope ancestry contains a cycle.
    ScopeCycle(SelectionScopeId),
    /// Fragment references a missing scope.
    MissingFragmentScope {
        /// Fragment content.
        content_id: SelectionContentId,
        /// Missing scope.
        scope_id: SelectionScopeId,
    },
    /// Fragment has empty visual geometry.
    EmptyFragment(SelectionContentId),
    /// Fragment has a reversed source range.
    ReversedSourceRange(SelectionContentId),
}

impl std::fmt::Display for SelectionSceneError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingParent {
                scope_id,
                parent_id,
            } => write!(
                formatter,
                "selection scope '{}' references missing parent '{}'",
                scope_id.as_str(),
                parent_id.as_str()
            ),
            Self::ScopeCycle(scope_id) => {
                write!(
                    formatter,
                    "selection scope '{}' forms a cycle",
                    scope_id.as_str()
                )
            }
            Self::MissingFragmentScope {
                content_id,
                scope_id,
            } => write!(
                formatter,
                "selection content '{}' references missing scope '{}'",
                content_id.as_str(),
                scope_id.as_str()
            ),
            Self::EmptyFragment(content_id) => write!(
                formatter,
                "selection content '{}' has empty visual geometry",
                content_id.as_str()
            ),
            Self::ReversedSourceRange(content_id) => write!(
                formatter,
                "selection content '{}' has a reversed source range",
                content_id.as_str()
            ),
        }
    }
}

impl std::error::Error for SelectionSceneError {}

/// Hierarchical selectable geometry belonging to one rendered frame.
///
/// Content is registered as individual [`SelectionFragment`]s or as whole
/// [`SelectionTextRun`]s; [`Self::fragments`] presents both as fragments in
/// registration order, materializing runs once on first access.
#[derive(Debug, Clone, Default)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(into = "SelectionSceneWire", from = "SelectionSceneWire")
)]
pub struct SelectionScene {
    scopes: Vec<SelectionScope>,
    fragments: Vec<SelectionFragment>,
    /// Runs with the number of `fragments` registered before each.
    runs: Vec<(usize, SelectionTextRun)>,
    /// `fragments` and materialized `runs` in registration order, when runs exist.
    materialized: std::sync::OnceLock<Vec<SelectionFragment>>,
}

/// Serialized form of a [`SelectionScene`]: runs travel as their fragments.
#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
struct SelectionSceneWire {
    scopes: Vec<SelectionScope>,
    fragments: Vec<SelectionFragment>,
}

#[cfg(feature = "serde")]
impl From<SelectionScene> for SelectionSceneWire {
    fn from(scene: SelectionScene) -> Self {
        let fragments = scene.fragments().to_vec();
        Self {
            scopes: scene.scopes,
            fragments,
        }
    }
}

#[cfg(feature = "serde")]
impl From<SelectionSceneWire> for SelectionScene {
    fn from(wire: SelectionSceneWire) -> Self {
        Self {
            scopes: wire.scopes,
            fragments: wire.fragments,
            runs: Vec::new(),
            materialized: std::sync::OnceLock::new(),
        }
    }
}

/// Scenes are equal when they present the same scopes and fragments, however
/// their content was registered.
impl PartialEq for SelectionScene {
    fn eq(&self, other: &Self) -> bool {
        self.scopes == other.scopes && self.fragments() == other.fragments()
    }
}

impl Eq for SelectionScene {}

/// How [`SelectionScene::extend_filtered`] treats a run.
enum RunFilter {
    /// Keep the run whole.
    Keep,
    /// Drop the run.
    Drop,
    /// Keep the run's fragments that pass the fragment filter.
    Split,
}

impl SelectionScene {
    /// Create an empty scene.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            scopes: Vec::new(),
            fragments: Vec::new(),
            runs: Vec::new(),
            materialized: std::sync::OnceLock::new(),
        }
    }

    /// Return registered scopes in render order.
    #[must_use]
    pub fn scopes(&self) -> &[SelectionScope] {
        &self.scopes
    }

    /// Return registered visible fragments in render order, including the
    /// fragments of registered text runs.
    #[must_use]
    pub fn fragments(&self) -> &[SelectionFragment] {
        if self.runs.is_empty() {
            return &self.fragments;
        }
        self.materialized.get_or_init(|| {
            let mut output = Vec::with_capacity(self.fragments.len());
            let mut next = 0;
            for (position, run) in &self.runs {
                output.extend_from_slice(&self.fragments[next..*position]);
                next = *position;
                output.extend(run.fragments());
            }
            output.extend_from_slice(&self.fragments[next..]);
            output
        })
    }

    /// Add or replace a scope with the same stable ID.
    pub fn push_scope(&mut self, scope: SelectionScope) {
        if let Some(existing) = self.scopes.iter_mut().find(|item| item.id == scope.id) {
            *existing = scope;
        } else {
            self.scopes.push(scope);
        }
    }

    /// Add one visible fragment.
    pub fn push_fragment(&mut self, fragment: SelectionFragment) {
        self.fragments.push(fragment);
        self.materialized.take();
    }

    /// Add one text run in terminal coordinates; its fragments are
    /// materialized when the scene is first queried.
    pub fn push_text_run(&mut self, run: SelectionTextRun) {
        self.runs.push((self.fragments.len(), run));
        self.materialized.take();
    }

    /// Eagerly registered fragments, without the fragments of text runs.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn eager_fragments(&self) -> &[SelectionFragment] {
        &self.fragments
    }

    /// Registered text runs, each with the number of eager fragments registered before it.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn text_runs(&self) -> &[(usize, SelectionTextRun)] {
        &self.runs
    }

    /// Mutable access to the registered scopes (identities must stay unique).
    pub(crate) fn scopes_mut(&mut self) -> &mut [SelectionScope] {
        &mut self.scopes
    }

    /// Append `source`'s content that passes the filters, keeping
    /// registration order. Runs marked [`RunFilter::Split`] contribute their
    /// fragments that pass `keep`.
    fn extend_filtered(
        &mut self,
        source: &Self,
        keep: impl Fn(&SelectionFragment) -> bool,
        run_filter: impl Fn(&SelectionTextRun) -> RunFilter,
    ) {
        self.materialized.take();
        let mut next = 0;
        let eager = |fragments: &[SelectionFragment], output: &mut Vec<SelectionFragment>| {
            output.extend(fragments.iter().filter(|fragment| keep(fragment)).cloned());
        };
        for (position, run) in &source.runs {
            eager(&source.fragments[next..*position], &mut self.fragments);
            next = *position;
            match run_filter(run) {
                RunFilter::Keep => self.runs.push((self.fragments.len(), run.clone())),
                RunFilter::Drop => {}
                RunFilter::Split => {
                    let fragments = run.fragments().collect::<Vec<_>>();
                    eager(&fragments, &mut self.fragments);
                }
            }
        }
        eager(&source.fragments[next..], &mut self.fragments);
    }

    /// Remove content intersecting `area`. Runs crossing it are split into
    /// their fragments that do not.
    pub(crate) fn remove_content_in(&mut self, area: Rect) {
        let mut source = std::mem::take(self);
        self.scopes = std::mem::take(&mut source.scopes);
        self.extend_filtered(
            &source,
            |fragment| fragment.area.intersection(area).is_empty(),
            |run| match run.visible_area() {
                None => RunFilter::Drop,
                Some(visible) if visible.intersection(area).is_empty() => RunFilter::Keep,
                Some(_) => RunFilter::Split,
            },
        );
    }

    /// Validate hierarchy and fragment references.
    ///
    /// # Errors
    ///
    /// Returns the first invalid hierarchy or fragment reference.
    pub fn validate(&self) -> Result<(), SelectionSceneError> {
        // Indexed once: lookups per scope and fragment stay logarithmic.
        let mut scopes = BTreeMap::new();
        for scope in &self.scopes {
            scopes.entry(&scope.id).or_insert(scope);
        }
        for scope in &self.scopes {
            if let Some(parent) = scope.parent.as_ref()
                && !scopes.contains_key(parent)
            {
                return Err(SelectionSceneError::MissingParent {
                    scope_id: scope.id.clone(),
                    parent_id: parent.clone(),
                });
            }
            let mut visited = BTreeSet::new();
            let mut cursor = Some(&scope.id);
            while let Some(id) = cursor {
                if !visited.insert(id.clone()) {
                    return Err(SelectionSceneError::ScopeCycle(scope.id.clone()));
                }
                cursor = scopes.get(id).and_then(|item| item.parent.as_ref());
            }
        }
        for fragment in self.fragments() {
            if !scopes.contains_key(&fragment.scope_id) {
                return Err(SelectionSceneError::MissingFragmentScope {
                    content_id: fragment.content_id.clone(),
                    scope_id: fragment.scope_id.clone(),
                });
            }
            if fragment.area.is_empty() {
                return Err(SelectionSceneError::EmptyFragment(
                    fragment.content_id.clone(),
                ));
            }
            if fragment.source_range.start > fragment.source_range.end {
                return Err(SelectionSceneError::ReversedSourceRange(
                    fragment.content_id.clone(),
                ));
            }
        }
        Ok(())
    }

    /// Merge metadata emitted by a regional render over a committed scene.
    #[must_use]
    pub fn merge_regions(&self, emitted: &Self, regions: &[Rect]) -> Self {
        let emitted_scope_ids = emitted
            .scopes
            .iter()
            .map(|scope| scope.id.clone())
            .collect::<BTreeSet<_>>();
        let touches = |area: Rect| {
            regions
                .iter()
                .any(|region| !area.intersection(*region).is_empty())
        };
        let mut merged = Self {
            scopes: self
                .scopes
                .iter()
                .filter(|scope| !emitted_scope_ids.contains(&scope.id))
                .cloned()
                .collect(),
            ..Self::new()
        };
        merged.extend_filtered(
            self,
            |fragment| !touches(fragment.area),
            |run| match run.visible_area() {
                None => RunFilter::Drop,
                Some(visible) if !touches(visible) => RunFilter::Keep,
                Some(_) => RunFilter::Split,
            },
        );
        merged.scopes.extend(emitted.scopes.iter().cloned());
        merged.extend_filtered(
            emitted,
            |fragment| touches(fragment.area),
            |run| match run.visible_area() {
                Some(visible)
                    if regions
                        .iter()
                        .any(|region| region.intersection(visible) == visible) =>
                {
                    RunFilter::Keep
                }
                Some(visible) if touches(visible) => RunFilter::Split,
                _ => RunFilter::Drop,
            },
        );
        merged
    }

    /// Whether any registered content belongs to `scope_id` or a descendant,
    /// without materializing runs.
    fn has_content_in(&self, scope_id: &SelectionScopeId) -> bool {
        self.fragments
            .iter()
            .any(|fragment| self.scope_belongs_to(&fragment.scope_id, scope_id))
            || self.runs.iter().any(|(_, run)| {
                run.visible_area().is_some() && self.scope_belongs_to(&run.scope_id, scope_id)
            })
    }

    /// Resolve the deepest capturing scope under `point`.
    #[must_use]
    pub fn initiation_scope(&self, point: Point) -> Option<&SelectionScope> {
        let mut candidates = self
            .scopes
            .iter()
            .enumerate()
            .filter(|(_, scope)| {
                scope.capture != SelectionCapture::Disabled
                    && scope.initiation_area.contains(point)
                    && self.has_content_in(&scope.id)
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(index, scope)| (self.scope_depth(&scope.id), *index));
        let (_, deepest) = candidates.pop()?;
        match deepest.capture {
            SelectionCapture::Capture => Some(deepest),
            SelectionCapture::Delegate => self.capturing_ancestor(deepest),
            SelectionCapture::Disabled => None,
        }
    }

    /// Resolve a logical endpoint at configurable granularity within `scope_id`.
    #[must_use]
    pub fn endpoint_at_granularity(
        &self,
        scope_id: &SelectionScopeId,
        point: Point,
        affinity: SelectionAffinity,
        granularity: SelectionGranularity,
    ) -> Option<SelectionEndpoint> {
        let fragments = self.ordered_fragments(scope_id);
        let fragment = fragments
            .iter()
            .copied()
            .rev()
            .find(|fragment| fragment.area.contains(point))
            .or_else(|| nearest_fragment(&fragments, point))?;
        let range = match granularity {
            SelectionGranularity::Grapheme => &fragment.source_range,
            SelectionGranularity::Word => fragment.word_range.as_ref()?,
            SelectionGranularity::Line => fragment.line_range.as_ref()?,
            SelectionGranularity::Item => {
                let matching = fragments
                    .iter()
                    .copied()
                    .filter(|candidate| candidate.content_id == fragment.content_id)
                    .collect::<Vec<_>>();
                let first = matching.first()?;
                let last = matching.last()?;
                return Some(endpoint_from_fragment(
                    scope_id,
                    if affinity == SelectionAffinity::Before {
                        first
                    } else {
                        last
                    },
                    affinity,
                    first.source_range.start..last.source_range.end,
                ));
            }
            SelectionGranularity::Scope => {
                let first = fragments.first()?;
                let last = fragments.last()?;
                return Some(endpoint_from_fragment(
                    scope_id,
                    if affinity == SelectionAffinity::Before {
                        first
                    } else {
                        last
                    },
                    affinity,
                    first.source_range.start..last.source_range.end,
                ));
            }
        };
        Some(endpoint_from_fragment(
            scope_id,
            fragment,
            affinity,
            range.clone(),
        ))
    }

    /// Resolve a logical endpoint within `scope_id`, clamping outside geometry.
    #[must_use]
    pub fn endpoint_at(
        &self,
        scope_id: &SelectionScopeId,
        point: Point,
        affinity: SelectionAffinity,
    ) -> Option<SelectionEndpoint> {
        self.endpoint_at_granularity(scope_id, point, affinity, SelectionGranularity::Grapheme)
    }

    /// Rebuild a snapshot against this scene.
    #[must_use]
    pub fn snapshot(
        &self,
        anchor: &SelectionEndpoint,
        focus: &SelectionEndpoint,
    ) -> Option<SelectionSnapshot> {
        if anchor.scope_id != focus.scope_id {
            return None;
        }
        let fragments = self.ordered_fragments(&anchor.scope_id);
        if !endpoint_resolves(anchor, &fragments) || !endpoint_resolves(focus, &fragments) {
            return None;
        }
        let reversed = focus.compare_position(anchor).is_lt();
        let (start, end) = if reversed {
            (focus, anchor)
        } else {
            (anchor, focus)
        };
        let mut slices = Vec::<SelectionSlice>::new();
        let mut highlights = Vec::new();
        for fragment in fragments {
            let selected = selected_range_in_fragment(fragment, start, end);
            let Some(selected) = selected else {
                continue;
            };
            if selected.start < selected.end {
                append_slice(
                    &mut slices,
                    SelectionSlice {
                        content_id: fragment.content_id.clone(),
                        source_range: selected,
                        revision: fragment.revision,
                    },
                );
                highlights.push(fragment.area);
            }
        }
        if slices.is_empty() {
            return None;
        }
        Some(SelectionSnapshot {
            scope_id: anchor.scope_id.clone(),
            anchor: anchor.clone(),
            focus: focus.clone(),
            reversed,
            slices,
            visible_highlights: coalesce_highlights(highlights),
        })
    }

    fn scope(&self, id: &SelectionScopeId) -> Option<&SelectionScope> {
        self.scopes.iter().find(|scope| &scope.id == id)
    }

    fn scope_depth(&self, id: &SelectionScopeId) -> usize {
        let mut depth = 0_usize;
        let mut cursor = self.scope(id).and_then(|scope| scope.parent.as_ref());
        while let Some(parent) = cursor {
            depth = depth.saturating_add(1);
            cursor = self.scope(parent).and_then(|scope| scope.parent.as_ref());
        }
        depth
    }

    fn capturing_ancestor(&self, scope: &SelectionScope) -> Option<&SelectionScope> {
        let mut parent = scope.parent.as_ref();
        while let Some(parent_id) = parent {
            let scope = self.scope(parent_id)?;
            match scope.capture {
                SelectionCapture::Capture => return Some(scope),
                SelectionCapture::Delegate => parent = scope.parent.as_ref(),
                SelectionCapture::Disabled => return None,
            }
        }
        None
    }

    fn scope_belongs_to(&self, scope_id: &SelectionScopeId, ancestor: &SelectionScopeId) -> bool {
        if scope_id == ancestor {
            return true;
        }
        let mut parent = self.scope(scope_id).and_then(|scope| scope.parent.as_ref());
        while let Some(parent_id) = parent {
            if parent_id == ancestor {
                return true;
            }
            parent = self
                .scope(parent_id)
                .and_then(|scope| scope.parent.as_ref());
        }
        false
    }

    fn ordered_fragments(&self, scope_id: &SelectionScopeId) -> Vec<&SelectionFragment> {
        let mut fragments = self
            .fragments()
            .iter()
            .enumerate()
            .filter(|(_, fragment)| self.scope_belongs_to(&fragment.scope_id, scope_id))
            .collect::<Vec<_>>();
        fragments.sort_by(|(left_index, left), (right_index, right)| {
            left.order
                .cmp(&right.order)
                .then_with(|| left.source_range.start.cmp(&right.source_range.start))
                .then_with(|| left_index.cmp(right_index))
        });
        fragments
            .into_iter()
            .map(|(_, fragment)| fragment)
            .collect()
    }

    fn auto_scroll_request(
        &self,
        scope_id: &SelectionScopeId,
        point: Point,
    ) -> Option<SelectionAutoScrollRequest> {
        let scope = self.scope(scope_id)?;
        let policy = scope.auto_scroll;
        if !policy.enabled || scope.area.is_empty() {
            return None;
        }
        let threshold = policy.edge_threshold.max(1);
        if point.y < scope.area.y.saturating_add(threshold) {
            return Some(SelectionAutoScrollRequest {
                scope_id: scope_id.clone(),
                axis: SelectionScrollAxis::Vertical,
                direction: SelectionScrollDirection::Backward,
                intensity: scope
                    .area
                    .y
                    .saturating_add(threshold)
                    .saturating_sub(point.y),
            });
        }
        if point.y >= scope.area.bottom().saturating_sub(threshold) {
            return Some(SelectionAutoScrollRequest {
                scope_id: scope_id.clone(),
                axis: SelectionScrollAxis::Vertical,
                direction: SelectionScrollDirection::Forward,
                intensity: point
                    .y
                    .saturating_sub(scope.area.bottom().saturating_sub(threshold))
                    .saturating_add(1),
            });
        }
        if point.x < scope.area.x.saturating_add(threshold) {
            return Some(SelectionAutoScrollRequest {
                scope_id: scope_id.clone(),
                axis: SelectionScrollAxis::Horizontal,
                direction: SelectionScrollDirection::Backward,
                intensity: scope
                    .area
                    .x
                    .saturating_add(threshold)
                    .saturating_sub(point.x),
            });
        }
        (point.x >= scope.area.right().saturating_sub(threshold)).then(|| {
            SelectionAutoScrollRequest {
                scope_id: scope_id.clone(),
                axis: SelectionScrollAxis::Horizontal,
                direction: SelectionScrollDirection::Forward,
                intensity: point
                    .x
                    .saturating_sub(scope.area.right().saturating_sub(threshold))
                    .saturating_add(1),
            }
        })
    }
}

/// Caller-owned hierarchical selection gesture state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionController {
    phase: SelectionGesturePhase,
    anchor: Option<SelectionEndpoint>,
    focus: Option<SelectionEndpoint>,
    anchor_point: Option<Point>,
    granularity: SelectionGranularity,
    obscured: bool,
}

impl SelectionController {
    /// Create empty selection state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            phase: SelectionGesturePhase::Idle,
            anchor: None,
            focus: None,
            anchor_point: None,
            granularity: SelectionGranularity::Grapheme,
            obscured: false,
        }
    }

    /// Configure expansion for subsequently resolved gesture endpoints.
    #[must_use]
    pub const fn with_granularity(mut self, granularity: SelectionGranularity) -> Self {
        self.granularity = granularity;
        self
    }

    /// Set expansion for subsequently resolved gesture endpoints.
    pub const fn set_granularity(&mut self, granularity: SelectionGranularity) {
        self.granularity = granularity;
    }

    /// Return the configured endpoint expansion.
    #[must_use]
    pub const fn granularity(&self) -> SelectionGranularity {
        self.granularity
    }

    /// Return bounded, low-cardinality state for optional diagnostics.
    #[must_use]
    pub const fn diagnostics(&self) -> SelectionDiagnostics {
        SelectionDiagnostics {
            phase: self.phase,
            granularity: self.granularity,
            obscured: self.obscured,
            has_selection: self.anchor.is_some(),
        }
    }

    /// Return whether an overlay or focus trap currently suppresses interaction and painting.
    #[must_use]
    pub const fn is_obscured(&self) -> bool {
        self.obscured
    }

    /// Apply overlay/modal activation policy.
    ///
    /// Active pointer gestures are always cancelled because their capture scene is no longer
    /// current. Completed logical selections may be preserved while obscured and become visible
    /// again after deactivation.
    pub fn set_obscured(
        &mut self,
        obscured: bool,
        policy: SelectionObscurationPolicy,
    ) -> SelectionOutcome {
        if self.obscured == obscured {
            return SelectionOutcome::Ignored;
        }
        self.obscured = obscured;
        if !obscured {
            return SelectionOutcome::Ignored;
        }
        if policy == SelectionObscurationPolicy::Clear
            || matches!(
                self.phase,
                SelectionGesturePhase::Armed | SelectionGesturePhase::Dragging
            )
        {
            return self.clear();
        }
        SelectionOutcome::Ignored
    }

    /// Return the current gesture phase.
    #[must_use]
    pub const fn phase(&self) -> SelectionGesturePhase {
        self.phase
    }

    /// Return the locked scope, if any.
    #[must_use]
    pub fn scope_id(&self) -> Option<&SelectionScopeId> {
        self.anchor.as_ref().map(|anchor| &anchor.scope_id)
    }

    /// Clear active and completed selection.
    pub fn clear(&mut self) -> SelectionOutcome {
        if self.anchor.is_none() {
            return SelectionOutcome::Ignored;
        }
        self.phase = SelectionGesturePhase::Idle;
        self.anchor = None;
        self.focus = None;
        self.anchor_point = None;
        SelectionOutcome::Cleared
    }

    /// Return the current selection snapshot in `scene`.
    #[must_use]
    pub fn snapshot(&self, scene: &SelectionScene) -> Option<SelectionSnapshot> {
        if self.obscured {
            return None;
        }
        scene.snapshot(self.anchor.as_ref()?, self.focus.as_ref()?)
    }

    /// Reconcile retained endpoints against a newly committed scene.
    pub fn reconcile(&mut self, scene: &SelectionScene) -> SelectionOutcome {
        if self.anchor.is_none() {
            return SelectionOutcome::Ignored;
        }
        if self.obscured {
            let retained_resolves = self
                .anchor
                .as_ref()
                .zip(self.focus.as_ref())
                .is_some_and(|(anchor, focus)| scene.snapshot(anchor, focus).is_some());
            if self.phase == SelectionGesturePhase::Complete && retained_resolves {
                return SelectionOutcome::Ignored;
            }
            self.phase = SelectionGesturePhase::Idle;
            self.anchor = None;
            self.focus = None;
            self.anchor_point = None;
            return SelectionOutcome::Invalidated;
        }
        if self.snapshot(scene).is_some() || self.phase == SelectionGesturePhase::Armed {
            SelectionOutcome::Ignored
        } else {
            self.phase = SelectionGesturePhase::Idle;
            self.anchor = None;
            self.focus = None;
            self.anchor_point = None;
            SelectionOutcome::Invalidated
        }
    }

    /// Handle one terminal mouse event against a committed scene.
    pub fn handle_mouse(&mut self, scene: &SelectionScene, mouse: MouseEvent) -> SelectionOutcome {
        if self.obscured {
            return SelectionOutcome::Ignored;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => self.arm(scene, mouse.position),
            MouseEventKind::Drag(MouseButton::Left) => self.drag(scene, mouse.position),
            MouseEventKind::Up(MouseButton::Left) => self.release(scene, mouse.position),
            MouseEventKind::Down(_)
            | MouseEventKind::Up(_)
            | MouseEventKind::Drag(_)
            | MouseEventKind::Move
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => SelectionOutcome::Ignored,
        }
    }

    fn arm(&mut self, scene: &SelectionScene, point: Point) -> SelectionOutcome {
        let Some(scope) = scene.initiation_scope(point) else {
            return SelectionOutcome::Ignored;
        };
        let Some(endpoint) = scene.endpoint_at_granularity(
            &scope.id,
            point,
            SelectionAffinity::Before,
            self.granularity,
        ) else {
            return SelectionOutcome::Ignored;
        };
        self.phase = SelectionGesturePhase::Armed;
        self.anchor = Some(endpoint.clone());
        self.focus = Some(endpoint);
        self.anchor_point = Some(point);
        SelectionOutcome::Armed
    }

    fn drag(&mut self, scene: &SelectionScene, point: Point) -> SelectionOutcome {
        if !matches!(
            self.phase,
            SelectionGesturePhase::Armed | SelectionGesturePhase::Dragging
        ) {
            return SelectionOutcome::Ignored;
        }
        let Some(anchor) = self.anchor.as_ref() else {
            return SelectionOutcome::Ignored;
        };
        let affinity = if self
            .anchor_point
            .is_some_and(|origin| (point.y, point.x) < (origin.y, origin.x))
        {
            SelectionAffinity::Before
        } else {
            SelectionAffinity::After
        };
        let Some(endpoint) =
            scene.endpoint_at_granularity(&anchor.scope_id, point, affinity, self.granularity)
        else {
            return SelectionOutcome::Ignored;
        };
        if endpoint.compare_position(anchor).is_eq() {
            return SelectionOutcome::Armed;
        }
        self.focus = Some(endpoint);
        self.phase = SelectionGesturePhase::Dragging;
        SelectionOutcome::Changed {
            auto_scroll: scene.auto_scroll_request(&anchor.scope_id, point),
        }
    }

    fn release(&mut self, scene: &SelectionScene, point: Point) -> SelectionOutcome {
        match self.phase {
            SelectionGesturePhase::Armed => {
                self.phase = SelectionGesturePhase::Idle;
                self.anchor = None;
                self.focus = None;
                self.anchor_point = None;
                SelectionOutcome::Click
            }
            SelectionGesturePhase::Dragging => {
                let _ = self.drag(scene, point);
                self.phase = SelectionGesturePhase::Complete;
                self.anchor_point = None;
                SelectionOutcome::Completed
            }
            SelectionGesturePhase::Idle | SelectionGesturePhase::Complete => {
                SelectionOutcome::Ignored
            }
        }
    }
}

/// Produce visible grapheme fragments for one unwrapped source row.
///
/// `area.x` and `area.y` identify the first rendered cell. Fragments are clipped
/// to `area.width`; source offsets remain UTF-8 byte boundaries. Tabs map to
/// their original source byte while occupying cells through the next tab stop.
/// An empty source row contributes one zero-width logical boundary painted over
/// the available row so blank lines can participate in multi-line selection.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn plain_text_fragments_with_tabs(
    scope_id: impl Into<SelectionScopeId>,
    content_id: impl Into<SelectionContentId>,
    area: Rect,
    order: u64,
    source: &str,
    source_offset: usize,
    revision: u64,
    tab_width: u16,
) -> Vec<SelectionFragment> {
    let scope_id = scope_id.into();
    let content_id = content_id.into();
    if source.is_empty() {
        return (!area.is_empty())
            .then(|| {
                SelectionFragment::new(
                    scope_id,
                    content_id,
                    Rect::new(area.x, area.y, area.width.max(1), 1),
                    order,
                    source_offset..source_offset,
                )
                .revision(revision)
            })
            .into_iter()
            .collect();
    }
    let tab_width = tab_width.max(1);
    let mut x = area.x;
    let mut output = Vec::new();
    for (byte_offset, grapheme) in bmux_unicode_segmentation::grapheme_indices(source) {
        let width = if grapheme == "\t" {
            let used = x.saturating_sub(area.x) % tab_width;
            tab_width.saturating_sub(used)
        } else {
            u16::try_from(bmux_cell_geometry::grapheme_width(grapheme)).unwrap_or(2)
        };
        if width == 0 {
            continue;
        }
        if x >= area.right() || x.saturating_add(width) > area.right() {
            break;
        }
        let start = source_offset.saturating_add(byte_offset);
        let end = start.saturating_add(grapheme.len());
        output.push(
            SelectionFragment::new(
                scope_id.clone(),
                content_id.clone(),
                Rect::new(x, area.y, width, 1),
                order,
                start..end,
            )
            .revision(revision),
        );
        x = x.saturating_add(width);
    }
    output
}

/// Produce visible grapheme fragments using eight-cell tab stops.
#[must_use]
pub fn plain_text_fragments(
    scope_id: impl Into<SelectionScopeId>,
    content_id: impl Into<SelectionContentId>,
    area: Rect,
    order: u64,
    source: &str,
    source_offset: usize,
    revision: u64,
) -> Vec<SelectionFragment> {
    plain_text_fragments_with_tabs(
        scope_id,
        content_id,
        area,
        order,
        source,
        source_offset,
        revision,
        8,
    )
}

/// Produce visible grapheme fragments occupying exactly the cells that
/// [`crate::buffer::Buffer::write_line`] paints for one unwrapped source row.
///
/// Unlike [`plain_text_fragments`], which expands tabs to tab stops and gives
/// every grapheme at least one cell, this follows the buffer's own advance:
/// zero-width graphemes (such as U+200B or U+FEFF) paint no cell, and a tab or
/// any other control-containing grapheme paints one replacement cell. A
/// zero-width grapheme's bytes join the preceding fragment (or the following
/// one at the start of the row), so every source byte stays selectable and
/// fragments, hits and highlights agree with the painted cells.
///
/// `source` is the row's plain text as painted, written as one
/// grapheme-aligned line (as [`crate::composition::TextBlock`] rows are).
/// `area.x` and `area.y` identify the first painted cell; fragments are
/// clipped to `area.width`, and a wide grapheme that does not fit ends the row
/// (the buffer paints a blank there). An empty or all-zero-width row
/// contributes one boundary fragment over the available row, like
/// [`plain_text_fragments`].
#[must_use]
pub fn painted_text_fragments(
    scope_id: impl Into<SelectionScopeId>,
    content_id: impl Into<SelectionContentId>,
    area: Rect,
    order: u64,
    source: &str,
    source_offset: usize,
    revision: u64,
) -> Vec<SelectionFragment> {
    let scope_id = scope_id.into();
    let content_id = content_id.into();
    painted_text_cells(source, source_offset, area.width)
        .into_iter()
        .map(|cell| {
            SelectionFragment::new(
                scope_id.clone(),
                content_id.clone(),
                Rect::new(area.x.saturating_add(cell.x), area.y, cell.width, 1),
                order,
                cell.source_range(),
            )
            .revision(revision)
        })
        .collect()
}

/// Units occupying exactly the cells that [`crate::buffer::Buffer::write_line`]
/// paints for one unwrapped source row within `width` cells, with columns
/// relative to the row's first painted cell.
///
/// These are the units of [`painted_text_fragments`] (which places them at
/// its `area`) and of [`SelectionTextRun::painted_text`]: zero-width
/// graphemes join the preceding unit (or the following one at the start of
/// the row), a wide grapheme that does not fit ends the row, and an empty or
/// all-zero-width row contributes one boundary unit over the available row.
#[must_use]
pub fn painted_text_cells(source: &str, source_offset: usize, width: u16) -> Vec<SelectionCell> {
    let mut x = 0_u16;
    let mut output: Vec<SelectionCell> = Vec::new();
    // Start of leading zero-width bytes not yet attached to a unit.
    let mut leading: Option<usize> = None;
    for (byte_offset, grapheme) in bmux_unicode_segmentation::grapheme_indices(source) {
        let start = source_offset.saturating_add(byte_offset);
        let end = start.saturating_add(grapheme.len());
        let cells = crate::buffer::grapheme_width(grapheme);
        if cells == 0 {
            match output.last_mut() {
                Some(previous) => previous.end = end,
                None => {
                    leading.get_or_insert(start);
                }
            }
            continue;
        }
        if x >= width || x.saturating_add(cells) > width {
            break;
        }
        output.push(SelectionCell::new(
            x,
            cells,
            leading.take().unwrap_or(start)..end,
        ));
        x = x.saturating_add(cells);
    }
    // No painted grapheme: an empty row, or one of zero-width graphemes only.
    let unpainted = source.is_empty() || leading.is_some();
    if output.is_empty() && unpainted && width > 0 {
        let start = leading.unwrap_or(source_offset);
        output.push(SelectionCell::new(
            0,
            width,
            start..source_offset.saturating_add(source.len()),
        ));
    }
    output
}

/// Patch a style over every cell intersecting visible selection highlights.
pub fn paint_selection_highlights(
    buffer: &mut crate::buffer::Buffer,
    highlights: &[Rect],
    style: Style,
) {
    for highlight in highlights {
        let clipped = highlight.intersection(buffer.area());
        for y in clipped.y..clipped.bottom() {
            for x in clipped.x..clipped.right() {
                if let Some(cell) = buffer.get_mut(Point::new(x, y)) {
                    cell.style = cell.style.patch(style);
                }
            }
        }
    }
}

fn endpoint_from_fragment(
    scope_id: &SelectionScopeId,
    fragment: &SelectionFragment,
    affinity: SelectionAffinity,
    range: Range<usize>,
) -> SelectionEndpoint {
    SelectionEndpoint {
        scope_id: scope_id.clone(),
        content_id: fragment.content_id.clone(),
        offset: match affinity {
            SelectionAffinity::Before => range.start,
            SelectionAffinity::After => range.end,
        },
        order: fragment.order,
        affinity,
        revision: fragment.revision,
    }
}

fn nearest_fragment<'a>(
    fragments: &[&'a SelectionFragment],
    point: Point,
) -> Option<&'a SelectionFragment> {
    fragments.iter().copied().min_by_key(|fragment| {
        let x_distance = if point.x < fragment.area.x {
            fragment.area.x - point.x
        } else if point.x >= fragment.area.right() {
            point
                .x
                .saturating_sub(fragment.area.right())
                .saturating_add(1)
        } else {
            0
        };
        let y_distance = if point.y < fragment.area.y {
            fragment.area.y - point.y
        } else if point.y >= fragment.area.bottom() {
            point
                .y
                .saturating_sub(fragment.area.bottom())
                .saturating_add(1)
        } else {
            0
        };
        (
            y_distance,
            x_distance,
            fragment.order,
            fragment.source_range.start,
        )
    })
}

fn endpoint_resolves(endpoint: &SelectionEndpoint, fragments: &[&SelectionFragment]) -> bool {
    fragments.iter().any(|fragment| {
        fragment.content_id == endpoint.content_id
            && fragment.order == endpoint.order
            && fragment.revision == endpoint.revision
            && fragment.source_range.start <= endpoint.offset
            && endpoint.offset <= fragment.source_range.end
    })
}

fn selected_range_in_fragment(
    fragment: &SelectionFragment,
    start: &SelectionEndpoint,
    end: &SelectionEndpoint,
) -> Option<Range<usize>> {
    if fragment.order < start.order || fragment.order > end.order {
        return None;
    }
    if fragment.order == start.order && fragment.content_id < start.content_id {
        return None;
    }
    if fragment.order == end.order && fragment.content_id > end.content_id {
        return None;
    }
    let start_offset = if fragment.content_id == start.content_id && fragment.order == start.order {
        fragment.source_range.start.max(start.offset)
    } else {
        fragment.source_range.start
    };
    let end_offset = if fragment.content_id == end.content_id && fragment.order == end.order {
        fragment.source_range.end.min(end.offset)
    } else {
        fragment.source_range.end
    };
    (start_offset < end_offset).then_some(start_offset..end_offset)
}

fn append_slice(slices: &mut Vec<SelectionSlice>, next: SelectionSlice) {
    let contiguous = slices.last().is_some_and(|last| {
        let same_content = last.content_id == next.content_id;
        let same_revision = last.revision == next.revision;
        let adjacent_ranges = last.source_range.end == next.source_range.start;
        same_content && same_revision && adjacent_ranges
    });
    if contiguous {
        let last = slices.last_mut().expect("contiguous slice exists");
        last.source_range.end = next.source_range.end;
        return;
    }
    slices.push(next);
}

fn coalesce_highlights(highlights: Vec<Rect>) -> Vec<Rect> {
    let mut output: Vec<Rect> = Vec::new();
    for next in highlights {
        if let Some(last) = output.last_mut()
            && last.y == next.y
            && last.height == next.height
            && last.right() == next.x
        {
            last.width = last.width.saturating_add(next.width);
        } else {
            output.push(next);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::MouseEvent;
    use crate::style::{Color, Modifier};
    use std::time::Instant;

    fn two_child_scene() -> SelectionScene {
        let mut scene = SelectionScene::new();
        scene.push_scope(SelectionScope::new("root", Rect::new(0, 0, 12, 3)));
        scene.push_scope(
            SelectionScope::new("left", Rect::new(0, 1, 5, 1))
                .parent("root")
                .order(0),
        );
        scene.push_scope(
            SelectionScope::new("right", Rect::new(7, 1, 5, 1))
                .parent("root")
                .order(1),
        );
        for fragment in plain_text_fragments(
            "left",
            "left-content",
            Rect::new(0, 1, 5, 1),
            0,
            "left",
            0,
            1,
        ) {
            scene.push_fragment(fragment);
        }
        for fragment in plain_text_fragments(
            "right",
            "right-content",
            Rect::new(7, 1, 5, 1),
            1,
            "right",
            0,
            1,
        ) {
            scene.push_fragment(fragment);
        }
        scene
    }

    #[test]
    fn diagnostics_expose_only_bounded_controller_state() {
        let scene = two_child_scene();
        let mut controller =
            SelectionController::new().with_granularity(SelectionGranularity::Word);
        assert_eq!(
            controller.diagnostics(),
            SelectionDiagnostics {
                phase: SelectionGesturePhase::Idle,
                granularity: SelectionGranularity::Word,
                obscured: false,
                has_selection: false,
            }
        );
        let _ = controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(0, 1)),
        );
        assert_eq!(
            controller.diagnostics(),
            SelectionDiagnostics {
                phase: SelectionGesturePhase::Idle,
                granularity: SelectionGranularity::Word,
                obscured: false,
                has_selection: false,
            }
        );
        controller.set_granularity(SelectionGranularity::Grapheme);
        let _ = controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(0, 1)),
        );
        assert_eq!(
            controller.diagnostics(),
            SelectionDiagnostics {
                phase: SelectionGesturePhase::Armed,
                granularity: SelectionGranularity::Grapheme,
                obscured: false,
                has_selection: true,
            }
        );
    }

    #[test]
    fn obscuring_focus_surface_suppresses_and_restores_completed_selection() {
        let scene = two_child_scene();
        let mut controller = SelectionController::new();
        assert_eq!(
            controller.handle_mouse(
                &scene,
                MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(0, 1)),
            ),
            SelectionOutcome::Armed
        );
        assert!(matches!(
            controller.handle_mouse(
                &scene,
                MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(4, 1)),
            ),
            SelectionOutcome::Changed { .. }
        ));
        assert_eq!(
            controller.handle_mouse(
                &scene,
                MouseEvent::new(MouseEventKind::Up(MouseButton::Left), Point::new(4, 1)),
            ),
            SelectionOutcome::Completed
        );
        let retained = controller.snapshot(&scene).expect("completed selection");

        assert_eq!(
            controller.set_obscured(true, SelectionObscurationPolicy::PreserveCompleted),
            SelectionOutcome::Ignored
        );
        assert!(controller.is_obscured());
        assert!(controller.snapshot(&scene).is_none());
        assert_eq!(controller.reconcile(&scene), SelectionOutcome::Ignored);
        assert_eq!(
            controller.handle_mouse(
                &scene,
                MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(7, 1)),
            ),
            SelectionOutcome::Ignored
        );
        assert_eq!(
            controller.set_obscured(false, SelectionObscurationPolicy::PreserveCompleted),
            SelectionOutcome::Ignored
        );
        assert_eq!(controller.snapshot(&scene), Some(retained));
    }

    #[test]
    fn obscuring_modal_clears_active_gesture_or_completed_selection_by_policy() {
        let scene = two_child_scene();
        let mut active = SelectionController::new();
        let _ = active.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(0, 1)),
        );
        assert_eq!(
            active.set_obscured(true, SelectionObscurationPolicy::PreserveCompleted),
            SelectionOutcome::Cleared
        );
        assert_eq!(active.phase(), SelectionGesturePhase::Idle);

        let mut completed = SelectionController::new();
        let _ = completed.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(0, 1)),
        );
        let _ = completed.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(4, 1)),
        );
        let _ = completed.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Up(MouseButton::Left), Point::new(4, 1)),
        );
        assert_eq!(
            completed.set_obscured(true, SelectionObscurationPolicy::Clear),
            SelectionOutcome::Cleared
        );
        let _ = completed.set_obscured(false, SelectionObscurationPolicy::Clear);
        assert!(completed.snapshot(&scene).is_none());
    }

    #[test]
    fn configurable_granularity_expands_to_declared_semantic_boundaries() {
        let mut scene = SelectionScene::new();
        scene.push_scope(SelectionScope::new("document", Rect::new(0, 0, 11, 2)));
        for (index, grapheme) in plain_text_fragments(
            "document",
            "first",
            Rect::new(0, 0, 11, 1),
            0,
            "hello world",
            0,
            1,
        )
        .into_iter()
        .enumerate()
        {
            let word = if index < 5 { 0..5 } else { 6..11 };
            scene.push_fragment(grapheme.word_range(word).line_range(0..11));
        }
        for fragment in
            plain_text_fragments("document", "second", Rect::new(0, 1, 3, 1), 1, "bye", 0, 1)
        {
            scene.push_fragment(fragment.word_range(0..3).line_range(0..3));
        }
        let scope = SelectionScopeId::new("document");

        let word = scene
            .endpoint_at_granularity(
                &scope,
                Point::new(7, 0),
                SelectionAffinity::Before,
                SelectionGranularity::Word,
            )
            .expect("word endpoint");
        assert_eq!(word.offset, 6);
        let line = scene
            .endpoint_at_granularity(
                &scope,
                Point::new(7, 0),
                SelectionAffinity::After,
                SelectionGranularity::Line,
            )
            .expect("line endpoint");
        assert_eq!(line.offset, 11);
        let item = scene
            .endpoint_at_granularity(
                &scope,
                Point::new(7, 0),
                SelectionAffinity::Before,
                SelectionGranularity::Item,
            )
            .expect("item endpoint");
        assert_eq!(item.offset, 0);
        assert_eq!(item.content_id.as_str(), "first");
        let whole_scope = scene
            .endpoint_at_granularity(
                &scope,
                Point::new(1, 0),
                SelectionAffinity::After,
                SelectionGranularity::Scope,
            )
            .expect("scope endpoint");
        assert_eq!(whole_scope.content_id.as_str(), "second");
        assert_eq!(whole_scope.offset, 3);
    }

    #[test]
    fn unsupported_semantic_granularity_refuses_to_guess_boundaries() {
        let scene = two_child_scene();
        assert!(
            scene
                .endpoint_at_granularity(
                    &SelectionScopeId::new("left"),
                    Point::new(1, 1),
                    SelectionAffinity::Before,
                    SelectionGranularity::Word,
                )
                .is_none()
        );
    }

    #[test]
    fn large_scene_routing_and_highlight_projection_remain_bounded() {
        const ROWS: usize = 2_000;
        const COLUMNS: usize = 80;
        let columns = u16::try_from(COLUMNS).expect("test columns fit u16");
        let rows = u16::try_from(ROWS).expect("test rows fit u16");
        let mut scene = SelectionScene::new();
        scene.push_scope(SelectionScope::new(
            "document",
            Rect::new(0, 0, columns, rows),
        ));
        let row = "x".repeat(COLUMNS);
        for index in 0..ROWS {
            for fragment in plain_text_fragments(
                "document",
                "content",
                Rect::new(
                    0,
                    u16::try_from(index).expect("test row fits u16"),
                    columns,
                    1,
                ),
                u64::try_from(index).expect("test row fits u64"),
                &row,
                index.saturating_mul(COLUMNS),
                1,
            ) {
                scene.push_fragment(fragment);
            }
        }

        let started = Instant::now();
        let anchor = scene
            .endpoint_at(
                &SelectionScopeId::new("document"),
                Point::new(0, 0),
                SelectionAffinity::Before,
            )
            .expect("anchor");
        let focus = scene
            .endpoint_at(
                &SelectionScopeId::new("document"),
                Point::new(columns.saturating_sub(1), rows.saturating_sub(1)),
                SelectionAffinity::After,
            )
            .expect("focus");
        let snapshot = scene.snapshot(&anchor, &focus).expect("snapshot");

        assert_eq!(snapshot.slices.len(), 1);
        assert_eq!(snapshot.slices[0].source_range, 0..ROWS * COLUMNS);
        assert_eq!(snapshot.visible_highlights.len(), ROWS);
        bmux_test_support::wait::latency_budget(
            "endpoints and snapshot over a large document",
            started.elapsed(),
            std::time::Duration::from_secs(10),
        );
    }

    #[test]
    fn later_overlay_scope_prevents_background_scope_initiation() {
        let mut scene = SelectionScene::new();
        let area = Rect::new(0, 0, 8, 3);
        scene.push_scope(SelectionScope::new("background", area));
        for fragment in plain_text_fragments(
            "background",
            "background-content",
            Rect::new(0, 1, 8, 1),
            0,
            "behind!!",
            0,
            1,
        ) {
            scene.push_fragment(fragment);
        }
        scene.push_scope(SelectionScope::new("overlay", area));
        for fragment in plain_text_fragments(
            "overlay",
            "overlay-content",
            Rect::new(0, 1, 8, 1),
            0,
            "visible!",
            0,
            1,
        ) {
            scene.push_fragment(fragment);
        }

        let scope = scene
            .initiation_scope(Point::new(1, 1))
            .expect("overlay scope");
        assert_eq!(scope.id.as_str(), "overlay");

        let mut controller = SelectionController::new();
        assert_eq!(
            controller.handle_mouse(
                &scene,
                MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(1, 1)),
            ),
            SelectionOutcome::Armed
        );
        assert!(matches!(
            controller.handle_mouse(
                &scene,
                MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(5, 1)),
            ),
            SelectionOutcome::Changed { .. }
        ));
        let snapshot = controller.snapshot(&scene).expect("overlay selection");
        assert!(
            snapshot
                .slices
                .iter()
                .all(|slice| slice.content_id.as_str() == "overlay-content")
        );
    }

    #[test]
    fn child_gesture_locks_and_clamps_to_child() {
        let scene = two_child_scene();
        let mut controller = SelectionController::new();

        assert_eq!(
            controller.handle_mouse(
                &scene,
                MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(1, 1)),
            ),
            SelectionOutcome::Armed
        );
        assert!(matches!(
            controller.handle_mouse(
                &scene,
                MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(10, 1)),
            ),
            SelectionOutcome::Changed { .. }
        ));
        assert_eq!(controller.scope_id(), Some(&SelectionScopeId::new("left")));
        let snapshot = controller.snapshot(&scene).expect("selection");
        assert_eq!(snapshot.slices.len(), 1);
        assert_eq!(snapshot.slices[0].content_id.as_str(), "left-content");
    }

    #[test]
    fn delegated_child_initiation_selects_across_siblings() {
        let mut scene = two_child_scene();
        scene.push_scope(
            SelectionScope::new("left", Rect::new(0, 1, 5, 1))
                .parent("root")
                .capture(SelectionCapture::Delegate),
        );
        scene.push_scope(
            SelectionScope::new("right", Rect::new(7, 1, 5, 1))
                .parent("root")
                .capture(SelectionCapture::Delegate),
        );
        let mut controller = SelectionController::new();
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(1, 1)),
        );
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(10, 1)),
        );

        assert_eq!(controller.scope_id(), Some(&SelectionScopeId::new("root")));
        let snapshot = controller.snapshot(&scene).expect("cross-child selection");
        assert_eq!(snapshot.slices.len(), 2);
        assert_eq!(snapshot.slices[0].content_id.as_str(), "left-content");
        assert_eq!(snapshot.slices[1].content_id.as_str(), "right-content");
    }

    #[test]
    fn reverse_selection_retains_direction_and_canonical_slices() {
        let mut scene = two_child_scene();
        scene.push_scope(
            SelectionScope::new("left", Rect::new(0, 1, 5, 1))
                .parent("root")
                .capture(SelectionCapture::Delegate),
        );
        scene.push_scope(
            SelectionScope::new("right", Rect::new(7, 1, 5, 1))
                .parent("root")
                .capture(SelectionCapture::Delegate),
        );
        let mut controller = SelectionController::new();
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(10, 1)),
        );
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(1, 1)),
        );

        let snapshot = controller.snapshot(&scene).expect("reverse selection");
        assert!(snapshot.reversed);
        assert_eq!(snapshot.slices[0].content_id.as_str(), "left-content");
        assert_eq!(snapshot.slices[1].content_id.as_str(), "right-content");
    }

    #[test]
    fn click_does_not_leave_selection() {
        let scene = two_child_scene();
        let mut controller = SelectionController::new();
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(1, 1)),
        );

        assert_eq!(
            controller.handle_mouse(
                &scene,
                MouseEvent::new(MouseEventKind::Up(MouseButton::Left), Point::new(1, 1)),
            ),
            SelectionOutcome::Click
        );
        assert_eq!(controller.phase(), SelectionGesturePhase::Idle);
    }

    #[test]
    fn autoscroll_respects_disabled_policy_and_stops_outside_edge_threshold() {
        let mut disabled = two_child_scene();
        disabled.push_scope(
            SelectionScope::new("left", Rect::new(0, 1, 5, 3))
                .parent("root")
                .auto_scroll(SelectionAutoScrollPolicy::disabled()),
        );
        let mut controller = SelectionController::new();
        controller.handle_mouse(
            &disabled,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(1, 1)),
        );
        assert!(matches!(
            controller.handle_mouse(
                &disabled,
                MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(4, 1)),
            ),
            SelectionOutcome::Changed { auto_scroll: None }
        ));

        let mut away_from_edge = two_child_scene();
        away_from_edge.push_scope(
            SelectionScope::new("left", Rect::new(0, 0, 5, 5))
                .parent("root")
                .auto_scroll(SelectionAutoScrollPolicy {
                    enabled: true,
                    edge_threshold: 1,
                }),
        );
        let mut controller = SelectionController::new();
        controller.handle_mouse(
            &away_from_edge,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(1, 1)),
        );
        assert!(matches!(
            controller.handle_mouse(
                &away_from_edge,
                MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(3, 2)),
            ),
            SelectionOutcome::Changed { auto_scroll: None }
        ));
    }

    #[test]
    fn reverse_drag_during_autoscroll_preserves_direction_and_canonical_order() {
        let mut scene = two_child_scene();
        scene.push_scope(
            SelectionScope::new("left", Rect::new(0, 1, 5, 1))
                .parent("root")
                .capture(SelectionCapture::Delegate),
        );
        scene.push_scope(
            SelectionScope::new("right", Rect::new(7, 1, 5, 1))
                .parent("root")
                .capture(SelectionCapture::Delegate),
        );
        let mut controller = SelectionController::new();
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(10, 1)),
        );
        let outcome = controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(0, 1)),
        );
        assert!(matches!(
            outcome,
            SelectionOutcome::Changed {
                auto_scroll: Some(_)
            }
        ));
        let snapshot = controller.snapshot(&scene).expect("selection");
        assert!(snapshot.reversed);
        assert_eq!(snapshot.slices[0].content_id.as_str(), "left-content");
        assert_eq!(snapshot.slices[1].content_id.as_str(), "right-content");
    }

    #[test]
    fn large_scene_routing_and_snapshot_remain_bounded() {
        let mut scene = SelectionScene::new();
        scene.push_scope(SelectionScope::new("root", Rect::new(0, 0, 120, 40)));
        for index in 0..10_000_u64 {
            let x = u16::try_from(index % 100).expect("x");
            let y = u16::try_from((index / 100) % 40).expect("y");
            scene.push_fragment(SelectionFragment::new(
                "root",
                format!("content-{index}"),
                Rect::new(x, y, 1, 1),
                index,
                0..1,
            ));
        }
        let started = Instant::now();
        let endpoint = scene
            .endpoint_at(
                &SelectionScopeId::new("root"),
                Point::new(99, 39),
                SelectionAffinity::After,
            )
            .expect("endpoint");
        let elapsed = started.elapsed();

        assert!(endpoint.order < 10_000);
        bmux_test_support::wait::latency_budget(
            "endpoint routing over 10000 fragments",
            elapsed,
            std::time::Duration::from_millis(500),
        );
    }

    #[test]
    fn edge_drag_requests_default_autoscroll() {
        let scene = two_child_scene();
        let mut controller = SelectionController::new();
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(1, 1)),
        );
        let outcome = controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(4, 1)),
        );

        assert!(matches!(
            outcome,
            SelectionOutcome::Changed {
                auto_scroll: Some(SelectionAutoScrollRequest {
                    axis: SelectionScrollAxis::Vertical,
                    direction: SelectionScrollDirection::Backward,
                    ..
                })
            }
        ));
    }

    #[test]
    fn source_validation_rejects_partial_utf8_and_combining_graphemes() {
        let fragment = SelectionFragment::new("scope", "text", Rect::new(0, 0, 2, 1), 0, 0..3);
        assert!(fragment.source_is_grapheme_aligned("e\u{301}界"));
        let mut invalid = fragment;
        invalid.source_range = 0..1;
        assert!(!invalid.source_is_grapheme_aligned("e\u{301}界"));
        invalid.source_range = 3..5;
        assert!(!invalid.source_is_grapheme_aligned("e\u{301}界"));
        invalid.source_range = 3..6;
        assert!(invalid.source_is_grapheme_aligned("e\u{301}界"));
        invalid.word_range = Some(4..6);
        assert!(!invalid.source_is_grapheme_aligned("e\u{301}界"));
    }

    #[test]
    fn unicode_helper_keeps_wide_and_combining_graphemes_atomic() {
        let fragments = plain_text_fragments(
            "scope",
            "content",
            Rect::new(0, 0, 8, 1),
            0,
            "e\u{301}界👨‍👩‍👧‍👦",
            0,
            0,
        );

        assert_eq!(fragments.len(), 3);
        assert_eq!(fragments[0].source_range, 0..3);
        assert_eq!(fragments[0].area.width, 1);
        assert_eq!(fragments[1].area.width, 2);
        assert_eq!(fragments[2].area.width, 2);
    }

    #[test]
    fn tab_and_blank_rows_preserve_source_boundaries() {
        let tabbed = plain_text_fragments_with_tabs(
            "scope",
            "tabbed",
            Rect::new(2, 0, 10, 1),
            0,
            "a\tb",
            4,
            1,
            4,
        );
        assert_eq!(tabbed.len(), 3);
        assert_eq!(tabbed[1].area, Rect::new(3, 0, 3, 1));
        assert_eq!(tabbed[1].source_range, 5..6);
        assert_eq!(tabbed[2].source_range, 6..7);

        let blank = plain_text_fragments("scope", "blank", Rect::new(0, 1, 6, 1), 1, "", 7, 2);
        assert_eq!(blank.len(), 1);
        assert_eq!(blank[0].source_range, 7..7);
        assert_eq!(blank[0].area, Rect::new(0, 1, 6, 1));
    }

    #[test]
    fn paint_highlights_patches_existing_style() {
        let mut buffer = crate::buffer::Buffer::empty(Rect::new(0, 0, 3, 1));
        buffer.fill(
            buffer.area(),
            "x",
            Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
        );
        paint_selection_highlights(
            &mut buffer,
            &[Rect::new(1, 0, 1, 1)],
            Style::new().bg(Color::Blue),
        );

        let selected = buffer.get(Point::new(1, 0)).expect("selected cell");
        assert_eq!(selected.style.fg, Some(Color::Green));
        assert_eq!(selected.style.bg, Some(Color::Blue));
        assert!(selected.style.modifiers.contains(Modifier::BOLD));
    }

    #[test]
    fn resize_reprojects_highlights_without_changing_logical_endpoints() {
        let scene = two_child_scene();
        let mut controller = SelectionController::new();
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(1, 1)),
        );
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(4, 1)),
        );
        let before = controller.snapshot(&scene).expect("selection");
        let mut resized = SelectionScene::new();
        resized.push_scope(SelectionScope::new("root", Rect::new(0, 0, 30, 10)));
        resized.push_scope(
            SelectionScope::new("left", Rect::new(3, 4, 10, 1))
                .parent("root")
                .order(0),
        );
        for fragment in plain_text_fragments(
            "left",
            "left-content",
            Rect::new(3, 4, 10, 1),
            0,
            "left",
            0,
            1,
        ) {
            resized.push_fragment(fragment);
        }
        assert_eq!(controller.reconcile(&resized), SelectionOutcome::Ignored);
        let after = controller
            .snapshot(&resized)
            .expect("reprojected selection");

        assert_eq!(before.anchor.offset, after.anchor.offset);
        assert_eq!(before.focus.offset, after.focus.offset);
        assert_ne!(before.visible_highlights, after.visible_highlights);
    }

    #[test]
    fn deletion_and_revision_replacement_invalidate_retained_selection() {
        let scene = two_child_scene();
        let mut controller = SelectionController::new();
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(1, 1)),
        );
        controller.handle_mouse(
            &scene,
            MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(4, 1)),
        );
        let mut replaced = SelectionScene::new();
        replaced.push_scope(SelectionScope::new("root", Rect::new(0, 0, 12, 3)));
        replaced.push_scope(
            SelectionScope::new("left", Rect::new(0, 1, 5, 1))
                .parent("root")
                .revision(2),
        );
        for fragment in plain_text_fragments(
            "left",
            "replacement",
            Rect::new(0, 1, 5, 1),
            0,
            "other",
            0,
            2,
        ) {
            replaced.push_fragment(fragment);
        }

        assert_eq!(
            controller.reconcile(&replaced),
            SelectionOutcome::Invalidated
        );
        assert!(controller.snapshot(&replaced).is_none());
    }

    #[test]
    fn scene_validation_rejects_missing_parent() {
        let mut scene = SelectionScene::new();
        scene.push_scope(SelectionScope::new("child", Rect::new(0, 0, 1, 1)).parent("missing"));

        assert!(matches!(
            scene.validate(),
            Err(SelectionSceneError::MissingParent { .. })
        ));
    }

    #[test]
    fn regional_merge_replaces_damaged_fragments_and_stable_scopes() {
        let scene = two_child_scene();
        let mut emitted = SelectionScene::new();
        emitted.push_scope(
            SelectionScope::new("left", Rect::new(0, 1, 5, 1))
                .parent("root")
                .revision(2),
        );
        emitted.push_fragment(SelectionFragment::new(
            "left",
            "replacement",
            Rect::new(0, 1, 1, 1),
            0,
            0..1,
        ));

        let merged = scene.merge_regions(&emitted, &[Rect::new(0, 1, 5, 1)]);

        assert!(
            merged
                .fragments()
                .iter()
                .any(|fragment| fragment.content_id.as_str() == "replacement")
        );
        assert!(
            merged
                .fragments()
                .iter()
                .any(|fragment| fragment.content_id.as_str() == "right-content")
        );
        assert_eq!(
            merged
                .scopes()
                .iter()
                .find(|scope| scope.id.as_str() == "left")
                .map(|scope| scope.revision),
            Some(2)
        );
    }

    /// Painted cells of `source` written by the buffer, as (x, symbol) for every
    /// non-continuation cell that is not blank padding.
    fn painted_cells(source: &str, width: u16) -> Vec<(u16, String)> {
        let mut buffer = crate::buffer::Buffer::empty(Rect::new(0, 0, width, 1));
        buffer.write_line(Rect::new(0, 0, width, 1), &crate::text::Line::raw(source));
        (0..width)
            .filter_map(|x| {
                let cell = buffer.get(Point::new(x, 0))?;
                (!cell.is_wide_continuation()).then(|| (x, cell.symbol.to_string()))
            })
            .collect()
    }

    #[test]
    fn painted_fragments_occupy_the_cells_the_buffer_paints() {
        for source in [
            "plain ascii",
            "\u{FEFF}abc\tdef\u{200B}ghi 界x",
            "a\u{200B}bc",
            "e\u{301}t\u{e9} 👍🏽 ok",
            "界界界",
            "\r\u{85}x",
        ] {
            let width = 40;
            let fragments =
                painted_text_fragments("s", "c", Rect::new(0, 0, width, 1), 0, source, 10, 0);
            let cells = painted_cells(source, width);
            let mut covered = 0;
            for fragment in &fragments {
                let range = fragment.source_range.start - 10..fragment.source_range.end - 10;
                assert_eq!(range.start, covered, "{source:?}: contiguous source");
                covered = range.end;
                let (_, symbol) = cells
                    .iter()
                    .find(|(x, _)| *x == fragment.area.x)
                    .expect("a painted cell at the fragment");
                let text = &source[range];
                let painted = text.trim_matches(|c: char| {
                    bmux_cell_geometry::scalar_width(c) == 0 && !c.is_control()
                });
                if !painted.chars().any(char::is_control) {
                    assert!(
                        text.contains(symbol.as_str()),
                        "{source:?}: fragment {text:?} at {} paints {symbol:?}",
                        fragment.area.x
                    );
                }
                let wide = buffer_width(painted);
                assert_eq!(fragment.area.width, wide, "{source:?}: width of {text:?}");
            }
            assert_eq!(
                covered,
                source.len(),
                "{source:?}: every byte is selectable"
            );
            let painted_right = fragments.last().map_or(0, |f| f.area.right());
            let text_right = cells
                .iter()
                .filter(|(_, symbol)| symbol != " ")
                .map(|(x, symbol)| x + buffer_width(symbol))
                .max()
                .unwrap_or(0);
            assert!(
                painted_right >= text_right,
                "{source:?}: no painted cell is left out"
            );
        }
    }

    fn buffer_width(text: &str) -> u16 {
        bmux_unicode_segmentation::graphemes(text)
            .map(crate::buffer::grapheme_width)
            .sum()
    }

    #[test]
    fn painted_fragments_attach_zero_width_bytes_and_clip_wide_graphemes() {
        let fragments =
            painted_text_fragments("s", "c", Rect::new(2, 3, 3, 1), 0, "\u{200B}a\tb界", 0, 0);
        let spans = fragments
            .iter()
            .map(|fragment| {
                (
                    fragment.area.x,
                    fragment.area.width,
                    fragment.source_range.clone(),
                )
            })
            .collect::<Vec<_>>();
        // The leading ZWSP joins 'a'; the tab paints one cell; the wide grapheme does not fit.
        assert_eq!(spans, vec![(2, 1, 0..4), (3, 1, 4..5), (4, 1, 5..6)]);

        let only_zero_width =
            painted_text_fragments("s", "c", Rect::new(0, 0, 4, 1), 0, "\u{200B}", 5, 0);
        assert_eq!(only_zero_width.len(), 1);
        assert_eq!(only_zero_width[0].source_range, 5..8);
        assert_eq!(
            painted_text_fragments("s", "c", Rect::new(0, 0, 4, 1), 0, "", 5, 0)[0].source_range,
            5..5
        );
    }
}

#[cfg(test)]
mod text_run_tests;
