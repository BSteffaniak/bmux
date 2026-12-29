//! Owned, backend-neutral preparation and transactional presentation.
//!
//! This is the retained terminal composition path, shared by all output backends.
//! A prepared value is inspectable, but cannot commit itself. Only
//! successful output through [`PresentationState::present`] advances authority.

pub use crate::grid_fragment::{
    GridTransform, PreparedGridFragment, PreparedGridOverlay, UnsupportedGridFragments,
};

use std::sync::Arc;

use crate::buffer::Buffer;
use crate::damage::Damage;
use crate::focus::{FocusScopeId, FocusTrap, ModalFocus, modal_transition};
use crate::frame::{Cursor, Frame, SurfaceMetadataAvailability, WrittenSpans};
use crate::geometry::Rect;
use crate::hit::HitMap;
use crate::image::{ImageContribution, ImageKey, ImagePayload};
use crate::image_scene::{ImageScene, ImageSceneDelta};
use crate::paint::PaintCx;
use crate::selection::SelectionScene;
use crate::semantic::SemanticScene;
use crate::style::Style;

/// Fixed diagnostic boundaries.
///
/// `TerminalOutputTotal` includes compositor,
/// ANSI (encoding plus writer writes), and flush phases; never sum it with them.
/// Other phases are disjoint on the synchronous presentation path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationPhase {
    /// Grid allocation or retained-grid copy.
    BufferAlloc,
    /// Producer paint callback.
    Paint,
    /// Metadata extraction after paint; excludes frame construction/teardown.
    MetadataExtract,
    /// Repair retained cell spans.
    RetainedCellRepair,
    /// Copy the committed image scene for staging.
    ImageSceneClone,
    /// Reconcile staged image contributions and occlusions.
    ImageReconcile,
    /// Finalize focus and owned prepared metadata.
    FocusFinalize,
    /// Install successfully delivered staging, including retired state drops.
    TerminalCommit,
    /// Stage an image compositor copy.
    CompositorClone,
    /// Configure prepared output.
    Configure,
    /// Prepare image protocol output.
    CompositorPrepareOutput,
    /// Apply image scene delta.
    CompositorApplyDelta,
    /// Render image protocol output, including writer calls.
    CompositorRender,
    /// ANSI encoding including synchronous writer calls, not flush.
    AnsiEncode,
    /// Flush writer (not necessarily terminal acknowledgement).
    WriterFlush,
    /// Inclusive output transaction, excluding authority commit.
    TerminalOutputTotal,
}

/// One version-1 diagnostic record; no payload or terminal content.
#[derive(Debug, Clone, Copy)]
pub struct PresentationTiming {
    /// Caller-selected frame/attempt identity.
    pub attempt: u64,
    /// Measured boundary.
    pub phase: PresentationPhase,
    /// Monotonic duration in nanoseconds.
    pub elapsed_ns: u128,
    /// False on error or unwinding.
    pub success: bool,
}

type Observer = (u64, std::rc::Rc<dyn Fn(PresentationTiming)>);
// simulation-safe: set for one call, and restored after it
thread_local! {
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static OBSERVER: std::cell::RefCell<Option<Observer>> = const { std::cell::RefCell::new(None) };
}

/// Observe synchronous work on this thread only.
///
/// Nested scopes restore their
/// predecessor, including on unwind. Callbacks should collect bounded records;
/// they should not panic or perform timed/logging work. Callback panics are
/// contained so diagnostics cannot fail delivery. No clocks or allocations
/// are used by instrumentation when no observer is installed.
pub fn with_presentation_observer<R>(
    attempt: u64,
    observer: impl Fn(PresentationTiming) + 'static,
    run: impl FnOnce() -> R,
) -> R {
    struct Restore(Option<Observer>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OBSERVER.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let _restore =
        Restore(OBSERVER.with(|slot| slot.replace(Some((attempt, std::rc::Rc::new(observer))))));
    run()
}

impl PresentationPhase {
    /// Measure a boundary; the predicate identifies success without changing its
    /// result. Unwinding reports failure. Disabled instrumentation calls only `run`.
    pub fn measure<R>(self, run: impl FnOnce() -> R, success: impl FnOnce(&R) -> bool) -> R {
        // simulation-safe: only an observer, which measures real time, has this made
        struct Record(Observer, PresentationPhase, std::time::Instant, bool);
        impl Drop for Record {
            fn drop(&mut self) {
                let timing = PresentationTiming {
                    attempt: self.0.0,
                    phase: self.1,
                    elapsed_ns: self.2.elapsed().as_nanos(),
                    success: self.3,
                };
                // Diagnostics must never interrupt delivery or double-panic on unwind.
                let _ =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.0.1)(timing)));
            }
        }
        let observer = OBSERVER.with(|slot| slot.borrow().clone());
        let Some(observer) = observer else {
            return run();
        };
        // simulation-safe: only an observer, which measures real time, has this made
        let mut record = Record(observer, self, std::time::Instant::now(), false);
        let result = run();
        record.3 = success(&result);
        result
    }
}

/// Exact compositor-projected metadata carried with one prepared snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectedMetadata {
    /// Complete visible selection units keyed by stable fragment identity.
    pub selection: std::collections::BTreeMap<
        crate::selection::SelectionFragmentId,
        crate::semantic::ProjectedBounds,
    >,
    /// Visible semantic strips keyed by stable projected region identity.
    pub semantics: std::collections::BTreeMap<String, crate::semantic::ProjectedBounds>,
}

/// The logical text selection fragments refer to, by its source.
pub type SelectionText = std::collections::BTreeMap<crate::selection::SelectionContentId, String>;

/// Complete owned output of the authoritative paint/retention path.
///
/// Cell coordinates and all metadata share the same clipped paint geometry.
/// Transport envelopes project its primitives; this authority has no serde API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedPresentation {
    grid_fragments: Vec<PreparedGridFragment>,
    /// Shared, so a frame handed to an observer and kept as the committed cells is one grid.
    buffer: Arc<Buffer>,
    /// The bytes of the cells' text, counted once: a frame is checked against its limits after
    /// every piece of metadata staged on it, and its cells do not change after preparation.
    symbol_bytes: SymbolBytes,
    cursor: Option<Cursor>,
    hits: HitMap,
    focus_scope: Option<FocusScopeId>,
    focus: FocusTrap,
    modal_origin: FocusTrap,
    modal_focus: Vec<ModalFocus>,
    images: Vec<ImageContribution>,
    image_scene: ImageScene,
    image_delta: ImageSceneDelta,
    selection: SelectionScene,
    /// Shared with the producer, which keeps it from frame to frame; `None` when empty.
    selection_text: Option<Arc<SelectionText>>,
    semantics: SemanticScene,
    /// The targets of the hyperlinks the cells name.
    links: Arc<crate::link::LinkTable>,
    /// Shared with the producer, like `selection_text`.
    projected_metadata: Option<Arc<ProjectedMetadata>>,
    metadata_availability: Vec<SurfaceMetadataAvailability>,
    damage: Damage,
    scroll_hints: Vec<(Rect, i64)>,
    moves: Vec<(Rect, i64)>,
    /// Regions painted (not only moved) in a frame painted over the last one with moves, or in
    /// a repaired frame (see [`PresentationState::prepare_repaired_bounded`]), whose cells differ
    /// from the committed ones only by its moves and these regions.
    painted: Option<Vec<Rect>>,
    /// Producer occlusion geometry; visible images are already reconciled. A boxed slice (its
    /// length is final), which leaves room for `native_draws` without growing a frame.
    occluded_regions: Box<[Rect]>,
    /// Projected pictures the presenter draws itself, over their fallback cells; `None` (one
    /// word, no allocation) for a frame with none, as every cell presenter's frame is.
    native_draws: Option<Box<NativeDraws>>,
    /// Colors in place of the presenter's own (see [`Self::default_colors`]).
    default_colors: Option<Arc<crate::capabilities::DefaultColors>>,
}

/// What the presenter of a prepared frame draws itself (see
/// [`PreparedPresentation::native_pictures`] and [`PreparedPresentation::gpu_layers`]).
#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeDraws {
    pictures: Vec<crate::native_picture::NativePicture>,
    layers: Vec<crate::gpu_layer::PreparedLayer>,
}

impl PreparedPresentation {
    /// What the presenter draws cells in that name no color or an ANSI one, in place of its own
    /// colors; `None` leaves them.
    #[must_use]
    pub fn default_colors(&self) -> Option<&crate::capabilities::DefaultColors> {
        self.default_colors.as_deref()
    }

    /// Have the presenter draw `colors` in place of its own.
    pub fn set_default_colors(&mut self, colors: Option<Arc<crate::capabilities::DefaultColors>>) {
        self.default_colors = colors;
    }

    /// Projected pictures for the presenter to draw itself, in paint order, when it declared
    /// [`crate::native_picture::PictureCapabilities`] covering them (see
    /// [`PresentationState::set_picture_capabilities`]). The cells hold each one's resampled
    /// fallback either way; empty for a cell presenter.
    #[must_use]
    pub fn native_pictures(&self) -> &[crate::native_picture::NativePicture] {
        self.native_draws
            .as_deref()
            .map_or(&[], |native| native.pictures.as_slice())
    }

    /// Textures of the presenter's own GPU context to show, in drawing order, when it declared
    /// that context ([`crate::native_picture::PictureCapabilities::shared_gpu`]). Whatever
    /// copies this frame elsewhere leaves them out: [`Self::images`] and the cells hold their
    /// fallbacks.
    #[must_use]
    pub fn gpu_layers(&self) -> &[crate::gpu_layer::PreparedLayer] {
        self.native_draws
            .as_deref()
            .map_or(&[], |native| native.layers.as_slice())
    }

    /// The largest scroll reported while painting this frame (see
    /// [`crate::paint::PaintCx::hint_scroll`]), relative to the previous frame.
    #[must_use]
    pub fn scroll_hint(&self) -> Option<(Rect, i64)> {
        self.scroll_hints.first().copied()
    }

    /// Every scroll reported while painting this frame, largest first; no two overlap.
    #[must_use]
    pub fn scroll_hints(&self) -> &[(Rect, i64)] {
        &self.scroll_hints
    }

    /// The cell moves painted in this frame, in order: scroll hints known to be exact.
    #[must_use]
    pub fn moves(&self) -> &[(Rect, i64)] {
        &self.moves
    }

    /// For a frame painted over the last one with cell moves, the regions painted: every other
    /// cell is the last frame's, moved. `None` otherwise.
    #[must_use]
    pub fn painted(&self) -> Option<&[Rect]> {
        self.painted.as_deref()
    }

    /// Exact metadata installed with this immutable output snapshot. `None` means
    /// no projection metadata was supplied, not an empty transformed scene.
    #[must_use]
    pub fn projected_metadata(&self) -> Option<&ProjectedMetadata> {
        self.projected_metadata.as_deref()
    }

    /// Attach complete projection bounds to their matching prepared scenes.
    /// # Errors
    /// Rejects partial ID sets, invalid bounds, non-full output, or excess budget.
    pub fn set_projected_metadata(
        &mut self,
        metadata: impl Into<Arc<ProjectedMetadata>>,
        limits: PresentationLimits,
    ) -> Result<(), PresentationLimitError> {
        let metadata = metadata.into();
        let area = self.buffer.area();
        let valid = |bounds: &crate::semantic::ProjectedBounds| {
            bounds.pixel_cover([1.0, 1.0]).is_some()
                && bounds.min[0] >= f64::from(area.x)
                && bounds.min[1] >= f64::from(area.y)
                && bounds.max[0] <= f64::from(area.right())
                && bounds.max[1] <= f64::from(area.bottom())
        };
        if !matches!(self.damage, Damage::Full)
            || metadata.selection.len() != self.selection.fragments().len()
            || metadata.semantics.len() != self.semantics.regions().len()
            || self.selection.fragments().iter().any(|fragment| {
                metadata
                    .selection
                    .get(&fragment.id)
                    .is_none_or(|bounds| !valid(bounds) || bounds.cell_cover() != fragment.area)
            })
            || self.semantics.regions().iter().any(|region| {
                metadata
                    .semantics
                    .get(&region.id)
                    .is_none_or(|bounds| !valid(bounds) || bounds.cell_cover() != region.area)
            })
        {
            return Err(PresentationLimitError::Entries);
        }
        let previous = self.projected_metadata.replace(metadata);
        if let Err(error) = self.validate_limits(limits) {
            self.projected_metadata = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Fractional visible cursor bounds for IME placement. Grid cursors must have
    /// already passed the compositor's focus/modal admission before installation.
    /// Returns no partial cursor when an occluder cuts its visual unit.
    #[must_use]
    pub fn ime_cursor_bounds(&self) -> Option<crate::semantic::ProjectedBounds> {
        use crate::semantic::ProjectedBounds;
        if let Some(cursor) = self.cursor.filter(|cursor| cursor.visible) {
            return ProjectedBounds::new(
                Rect::new(cursor.position.x, cursor.position.y, 1, 1),
                crate::grid_fragment::GridTransform::new(crate::geometry::Point::new(0, 0), 1000)?,
            );
        }
        let mut cursors = self.grid_fragments.iter().filter_map(|fragment| {
            let cursor = fragment.cursor().filter(|cursor| cursor.visible)?;
            let bounds = ProjectedBounds::new(
                Rect::new(cursor.position.x, cursor.position.y, 1, 1),
                fragment.transform(),
            )?;
            let covered: f64 = fragment
                .visible_clips()
                .iter()
                .filter_map(|clip| bounds.clipped(*clip))
                .map(|clip| (clip.max[0] - clip.min[0]) * (clip.max[1] - clip.min[1]))
                .sum();
            let total = (bounds.max[0] - bounds.min[0]) * (bounds.max[1] - bounds.min[1]);
            ((covered - total).abs() <= total * f64::EPSILON * 8.0).then_some(bounds)
        });
        let cursor = cursors.next()?;
        // The compositor owns focus. Ambiguous producer cursors are not resolved
        // here by arbitrary fragment order into a second focus policy.
        cursors.next().is_none().then_some(cursor)
    }

    /// The targets of the hyperlinks the cells name ([`crate::style::Style::link`]).
    #[must_use]
    pub fn links(&self) -> &crate::link::LinkTable {
        &self.links
    }

    /// The OSC 8 hyperlink of the cell at `point` (the right half of a wide character is its
    /// left half's), for a frontend to open on a tap or click. Grid fragments are not
    /// searched: their cells are the root buffer's where links are painted.
    #[must_use]
    pub fn link_at(&self, point: crate::geometry::Point) -> Option<&crate::link::Hyperlink> {
        let mut cell = self.buffer.get(point)?;
        if cell.is_wide_continuation() && point.x > self.buffer.area().x {
            cell = self
                .buffer
                .get(crate::geometry::Point::new(point.x - 1, point.y))?;
        }
        self.links.get(cell.style.link?)
    }

    /// Local grids in canonical compositor visibility; no independent hit scene.
    #[must_use]
    pub fn grid_fragments(&self) -> &[PreparedGridFragment] {
        &self.grid_fragments
    }

    /// Explicit guard for backends implementing only the uniform root grid.
    /// # Errors
    /// Returns unsupported before any backend output when fragments are present.
    pub const fn require_uniform_grid(&self) -> Result<(), UnsupportedGridFragments> {
        if self.grid_fragments.is_empty() {
            Ok(())
        } else {
            Err(UnsupportedGridFragments)
        }
    }

    /// Stage a complete replacement fragment set, atomically and within limits.
    /// Clips must be compositor-winning regions, not raw surface bounds. Higher
    /// transparent paint must be supplied as original ordered sparse overlays,
    /// never reconstructed from flattened root cells or removed with clip holes.
    /// Metadata remains in this enclosing snapshot and must use these transforms.
    /// This does not infer logical source text or repair stale root metadata.
    /// # Errors
    /// Rejects duplicate identities, overlapping/out-of-root clips, non-full
    /// replacements, excessive clip work, or exceeded aggregate budgets.
    pub fn set_grid_fragments(
        &mut self,
        fragments: Vec<PreparedGridFragment>,
        limits: PresentationLimits,
    ) -> Result<(), PresentationLimitError> {
        if !matches!(self.damage, Damage::Full) || fragments.len() > 4096 {
            return Err(PresentationLimitError::Entries);
        }
        let area = self.buffer.area();
        let mut clips: Vec<Rect> = Vec::new();
        let mut work = 0_usize;
        for (index, fragment) in fragments.iter().enumerate() {
            work = work.saturating_add(index);
            if work > 1_000_000 {
                return Err(PresentationLimitError::Entries);
            }
            if fragments[..index]
                .iter()
                .any(|old| old.id() == fragment.id())
            {
                return Err(PresentationLimitError::Entries);
            }
            for overlay in fragment.overlays() {
                work = work.saturating_add(fragment.visible_clips().len().max(1));
                if work > 1_000_000 || overlay.clip().intersection(area) != overlay.clip() {
                    return Err(PresentationLimitError::Entries);
                }
            }
            for clip in fragment.visible_clips() {
                work = work.saturating_add(clips.len());
                if work > 1_000_000
                    || clip.intersection(area) != *clip
                    || clips.iter().any(|old| !old.intersection(*clip).is_empty())
                {
                    return Err(PresentationLimitError::Entries);
                }
                clips.push(*clip);
            }
        }
        let previous = std::mem::replace(&mut self.grid_fragments, fragments);
        if let Err(error) = self.validate_limits(limits) {
            self.grid_fragments = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Producer occlusion geometry, without image ordering from an earlier frame.
    #[must_use]
    pub fn occluded_regions(&self) -> &[Rect] {
        &self.occluded_regions
    }

    /// Declared modal identities in outer-to-inner order, without navigation history.
    pub fn modal_scopes(&self) -> impl ExactSizeIterator<Item = &FocusScopeId> {
        self.modal_focus.iter().map(|modal| &modal.scope)
    }

    /// Stage caller-owned modal scopes in outer-to-inner order.
    ///
    /// Returns false for repeated identities or non-full damage. Modal lifecycle
    /// changes require a full snapshot to replace background interaction metadata.
    /// Restoration is resolved against this snapshot's enabled focus targets;
    /// neither the scope chain nor focus advances until output succeeds.
    pub fn set_modal_scopes(&mut self, scopes: &[FocusScopeId]) -> bool {
        if !matches!(self.damage, Damage::Full)
            || scopes.len() > 64
            || scopes.iter().any(|scope| scope.as_str().len() > 1024)
            || scopes
                .iter()
                .enumerate()
                .any(|(index, scope)| scopes[..index].contains(scope))
        {
            return false;
        }
        let (modal_focus, focus) =
            modal_transition(&self.modal_focus, &self.modal_origin, &self.hits, scopes);
        self.modal_focus = modal_focus;
        self.focus = focus;
        self.focus_scope = scopes.last().cloned();
        if self.focus_scope.is_some() {
            // Preserve visible background metadata, but make all hit APIs obey
            // the modal exclusion, including callers using unscoped hit_mouse.
            self.hits.exclude_outside_scope(self.focus_scope.as_ref());
        }
        self.cursor = self.cursor.filter(|cursor| {
            self.focus_scope.is_none()
                || self.hits.regions().iter().any(|hit| {
                    hit.enabled
                        && hit.visible
                        && hit.focus_scope == self.focus_scope
                        && hit.area.contains(cursor.position)
                })
        });
        true
    }

    /// Caller-owned immutable logical text referenced by selection fragments.
    #[must_use]
    pub fn selection_text(&self) -> &SelectionText {
        static NONE: SelectionText = SelectionText::new();
        self.selection_text.as_deref().unwrap_or(&NONE)
    }

    /// Install bounded producer text before output, never reconstructing it from cells.
    ///
    /// # Errors
    /// Rejects oversized or invalid logical source mappings.
    pub fn set_selection_text(
        &mut self,
        text: impl Into<Arc<SelectionText>>,
    ) -> Result<(), PresentationLimitError> {
        let text = text.into();
        if text.len() > 4096
            || text
                .iter()
                .any(|(id, text)| id.as_str().len() > 1024 || text.len() > 65_536)
            || text.values().map(String::len).sum::<usize>() > 1_048_576
            || self.selection.fragments().iter().any(|fragment| {
                text.get(&fragment.content_id).is_none_or(|text| {
                    !text.is_char_boundary(fragment.source_range.start)
                        || !text.is_char_boundary(fragment.source_range.end)
                })
            })
        {
            return Err(PresentationLimitError::Bytes);
        }
        self.selection_text = (!text.is_empty()).then_some(text);
        Ok(())
    }
    /// Project an external compositor's committed active focus onto this output.
    /// This changes descriptive output only; it cannot install retained authority.
    /// Returns false when the requested target is not eligible in this prepared scene.
    pub fn project_active_focus(&mut self, active: Option<&crate::focus::FocusId>) -> bool {
        self.focus.clear_active();
        active.is_none_or(|id| self.focus.set_active(id))
    }

    /// Complete final cell grid, including retained cells outside damage.
    #[must_use]
    pub fn buffer(&self) -> &Buffer {
        &self.buffer
    }
    /// Cursor to display.
    #[must_use]
    pub const fn cursor(&self) -> Option<Cursor> {
        self.cursor
    }
    /// Final ordered hit geometry.
    #[must_use]
    pub const fn hits(&self) -> &HitMap {
        &self.hits
    }
    /// Active focus scope.
    #[must_use]
    pub const fn focus_scope(&self) -> Option<&FocusScopeId> {
        self.focus_scope.as_ref()
    }
    /// Ordered focus state derived from the same hit geometry.
    #[must_use]
    pub const fn focus(&self) -> &FocusTrap {
        &self.focus
    }
    /// Explicit latest image contributions, not the retained visible projection.
    /// Backends render `image_scene()` and `image_delta()`, not this producer log.
    #[must_use]
    pub fn images(&self) -> &[ImageContribution] {
        &self.images
    }
    /// Reconciled complete image scene.
    #[must_use]
    pub const fn image_scene(&self) -> &ImageScene {
        &self.image_scene
    }
    /// Image changes relative to the last committed output.
    #[must_use]
    pub const fn image_delta(&self) -> &ImageSceneDelta {
        &self.image_delta
    }
    /// Original caller-owned identity of a derived visibility fragment.
    /// Payload bytes and allocation are unchanged by fragment projection.
    #[must_use]
    pub fn image_source(&self, key: &ImageKey) -> Option<&ImageKey> {
        self.image_scene.source_key(key)
    }

    /// Final logical selection geometry.
    #[must_use]
    pub const fn selection(&self) -> &SelectionScene {
        &self.selection
    }
    /// Final semantic geometry.
    #[must_use]
    pub const fn semantics(&self) -> &SemanticScene {
        &self.semantics
    }
    /// Clipped regional producer metadata availability declarations.
    #[must_use]
    pub fn metadata_availability(&self) -> &[SurfaceMetadataAvailability] {
        &self.metadata_availability
    }

    /// Effective damage, expanded to include complete wide-cell spans.
    #[must_use]
    pub const fn damage(&self) -> &Damage {
        &self.damage
    }

    fn validate_semantic_limits(
        &self,
        add: &mut impl FnMut(usize, usize) -> Result<(), PresentationLimitError>,
    ) -> Result<(), PresentationLimitError> {
        for region in self.semantics.regions() {
            add(1, region.id.len())?;
            add(0, region.role.len())?;
            if let Some(accessibility) = &region.accessibility {
                for text in [
                    &accessibility.label,
                    &accessibility.description,
                    &accessibility.text,
                ]
                .into_iter()
                .flatten()
                {
                    add(0, text.len())?;
                }
                add(accessibility.actions.len(), 0)?;
            }
        }
        Ok(())
    }

    fn validate_grid_limits(
        &self,
        limits: PresentationLimits,
        add: &mut impl FnMut(usize, usize) -> Result<(), PresentationLimitError>,
    ) -> Result<(), PresentationLimitError> {
        let cells =
            self.grid_fragments
                .iter()
                .try_fold(self.buffer.cells().len(), |total, fragment| {
                    total
                        .checked_add(fragment.buffer().cells().len())
                        .and_then(|total| {
                            fragment.overlays().iter().try_fold(total, |n, overlay| {
                                n.checked_add(overlay.buffer().cells().len())
                            })
                        })
                        .ok_or(PresentationLimitError::Cells)
                })?;
        if cells > limits.max_cells {
            return Err(PresentationLimitError::Cells);
        }
        for fragment in &self.grid_fragments {
            add(1 + fragment.visible_clips().len(), fragment.id().len())?;
            add(
                0,
                fragment
                    .visible_clips()
                    .len()
                    .checked_mul(std::mem::size_of::<Rect>())
                    .ok_or(PresentationLimitError::Bytes)?,
            )?;
            add(
                0,
                fragment
                    .buffer()
                    .cells()
                    .len()
                    .checked_mul(std::mem::size_of::<crate::buffer::Cell>())
                    .ok_or(PresentationLimitError::Bytes)?,
            )?;
            for overlay in fragment.overlays() {
                add(1, std::mem::size_of_val(overlay))?;
                add(
                    0,
                    overlay
                        .buffer()
                        .cells()
                        .len()
                        .checked_mul(std::mem::size_of::<crate::buffer::Cell>())
                        .ok_or(PresentationLimitError::Bytes)?,
                )?;
                add(0, symbol_bytes(overlay.buffer()))?;
            }
            for image in fragment.images() {
                add(1, image.key.as_str().len())?;
                add(0, crate::grid_fragment::image_payload_bytes(&image.payload))?;
            }
            add(0, symbol_bytes(fragment.buffer()))?;
        }
        Ok(())
    }

    /// Recheck the complete snapshot after caller-owned metadata staging.
    ///
    /// # Errors
    /// Returns the exceeded entry or byte budget. Call after staging modal
    /// scopes and selection text when using a caller-selected admission budget.
    #[allow(clippy::too_many_lines)] // One budget walk must charge every retained payload before snapshot admission.
    pub fn validate_limits(
        &self,
        limits: PresentationLimits,
    ) -> Result<(), PresentationLimitError> {
        let mut entries = 0_usize;
        let mut bytes = 0_usize;
        let mut add = |count: usize, size: usize| -> Result<(), PresentationLimitError> {
            entries = entries
                .checked_add(count)
                .ok_or(PresentationLimitError::Entries)?;
            bytes = bytes
                .checked_add(size)
                .ok_or(PresentationLimitError::Bytes)?;
            if entries > limits.max_entries {
                return Err(PresentationLimitError::Entries);
            }
            if bytes > limits.max_bytes {
                return Err(PresentationLimitError::Bytes);
            }
            Ok(())
        };
        self.validate_grid_limits(limits, &mut add)?;
        if let Some(metadata) = &self.projected_metadata {
            for size in metadata
                .selection
                .keys()
                .map(|id| id.as_str().len())
                .chain(metadata.semantics.keys().map(String::len))
            {
                add(1, size.saturating_add(32))?;
            }
        }
        for area in &self.occluded_regions {
            add(1, std::mem::size_of_val(area))?;
        }
        // One charge for every cell's text: per-cell charging costs more than the frame's paint.
        add(
            0,
            *self
                .symbol_bytes
                .0
                .get_or_init(|| symbol_bytes(&self.buffer)),
        )?;
        for hit in self.hits.regions() {
            add(1, hit.id.as_str().len())?;
            if let Some(scope) = &hit.focus_scope {
                add(0, scope.as_str().len())?;
            }
        }
        if let Some(scope) = &self.focus_scope {
            add(0, scope.as_str().len())?;
        }
        for modal in &self.modal_focus {
            add(1, modal.scope.as_str().len())?;
            if let Some(target) = &modal.return_target {
                add(0, target.as_str().len())?;
            }
        }
        for target in self.focus.targets() {
            add(1, target.as_str().len())?;
        }
        if let Some(scope) = self.focus.active_scope() {
            add(0, scope.as_str().len())?;
        }
        for (id, text) in self.selection_text() {
            add(1, id.as_str().len().saturating_add(text.len()))?;
        }
        for scope in self.selection.scopes() {
            add(1, scope.id.as_str().len())?;
            if let Some(parent) = &scope.parent {
                add(0, parent.as_str().len())?;
            }
        }
        for fragment in self.selection.fragments() {
            add(1, fragment.id.as_str().len())?;
            add(0, fragment.scope_id.as_str().len())?;
            add(0, fragment.content_id.as_str().len())?;
        }
        self.validate_semantic_limits(&mut add)?;
        for layer in self.gpu_layers() {
            add(1, layer.key().as_str().len())?;
        }
        for contribution in &self.images {
            match contribution {
                ImageContribution::Present(placement) => {
                    add(1, placement.key.as_str().len())?;
                    add(0, payload_bytes(&placement.payload))?;
                }
                ImageContribution::Remove(key) => add(1, key.as_str().len())?,
            }
        }
        for placement in self
            .image_scene
            .placements()
            .chain(self.image_scene.source_placements())
            .chain(self.image_delta.upserted.iter())
        {
            add(1, placement.key.as_str().len())?;
            if let Some(source) = self.image_scene.source_key(&placement.key) {
                add(
                    1,
                    source
                        .as_str()
                        .len()
                        .saturating_add(placement.key.as_str().len()),
                )?;
            }
            add(0, payload_bytes(&placement.payload))?;
        }
        for target in self.modal_origin.targets() {
            add(1, target.as_str().len())?;
        }
        for key in &self.image_delta.removed {
            add(1, key.as_str().len())?;
        }
        add(self.metadata_availability.len(), 0)?;
        add(self.damage.retained_regions().len(), 0)?;
        Ok(())
    }
}

fn payload_bytes(payload: &ImagePayload) -> usize {
    match payload {
        ImagePayload::Png { bytes, .. } | ImagePayload::Pixels { bytes, .. } => bytes.len(),
    }
}

/// Caller-selected admission limits for one owned presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationLimits {
    /// Maximum physical cells; checked before allocating the staged grid.
    pub max_cells: usize,
    /// Maximum entries across the snapshot, including duplicated image contributions.
    pub max_entries: usize,
    /// Maximum string/image bytes, counting each owned payload copy separately.
    pub max_bytes: usize,
}

/// Resource whose admission limit was exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationLimitError {
    /// Viewport contains too many physical cells.
    Cells,
    /// Snapshot contains too many scene entries.
    Entries,
    /// Snapshot contains too many string or image payload bytes.
    Bytes,
}

impl std::fmt::Display for PresentationLimitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "presentation limit exceeded: {self:?}")
    }
}

impl std::error::Error for PresentationLimitError {}

/// Failure to admit or output a bounded presentation.
#[derive(Debug)]
pub enum PresentationError<E> {
    /// Backend output was not attempted because a resource limit was exceeded.
    Limit(PresentationLimitError),
    /// Backend did not accept the complete presentation.
    Output(E),
}

impl<E: std::fmt::Display> std::fmt::Display for PresentationError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Limit(error) => std::fmt::Display::fmt(error, formatter),
            Self::Output(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for PresentationError<E> {}

/// A retired cell grid kept for the next preparation to repaint in place, so
/// steady-state frames allocate no cells. Clones start empty: the spare is a
/// cache, not state.
///
/// A spare retired by a regional frame also records the regions where it may differ from the
/// cells that frame committed, so the next regional frame brings it up to date by copying those
/// regions instead of every cell.
///
/// A retired grid still shared when its frame is committed (an observer, or a native window's
/// presenter, still holds the frame it was) is kept as lent, and becomes the spare once every
/// other holder lets it go: a presenter that keeps its last frame no longer makes every frame
/// allocate its grid.
#[derive(Debug, Default)]
// simulation-safe: one state's, held only to take or put back a grid
struct SpareBuffer(std::sync::Mutex<Spares>);

/// A [`SpareBuffer`]'s grids.
#[derive(Debug, Default)]
struct Spares {
    /// Ready to paint into.
    ready: Option<Spare>,
    /// Retired while still shared, oldest first, each with how it differs from the committed
    /// cells.
    lent: Vec<(Arc<Buffer>, Stale)>,
}

/// Retired grids kept while shared: a holder lets its frame go when it takes the next.
const MAX_LENT_SPARES: usize = 2;
/// Regions a stale spare records before it is taken as stale anywhere.
const MAX_STALE_REGIONS: usize = 64;

/// The picture cache prepared frames are painted with ([`crate::picture::cache`]), or none.
/// Lent to each prepared frame and taken back after its paint; clones start empty with the same
/// configuration: the cache is derived, not state. It is built when first lent, so a state whose
/// frames are never lent it (painted over their committed cells, or never prepared) costs nothing.
#[derive(Debug)]
struct PictureCacheSlot {
    config: Option<crate::picture::cache::PictureCacheConfig>,
    // simulation-safe: one state's, held only to take or put back the cache
    cache: std::sync::Mutex<CacheState>,
}

/// Where a [`PictureCacheSlot`]'s cache is.
#[derive(Debug)]
enum CacheState {
    /// Not built yet: no frame was lent it.
    Unbuilt,
    /// Here, between frames.
    Ready(Box<crate::picture::cache::PictureCache>),
    /// Lent to a frame being painted.
    Lent,
}

impl PictureCacheSlot {
    const fn new(config: Option<crate::picture::cache::PictureCacheConfig>) -> Self {
        Self {
            config,
            // simulation-safe: as above
            cache: std::sync::Mutex::new(CacheState::Unbuilt),
        }
    }

    fn take(&self) -> Option<Box<crate::picture::cache::PictureCache>> {
        let config = self.config?;
        let mut state = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match std::mem::replace(&mut *state, CacheState::Lent) {
            CacheState::Unbuilt => Some(Box::new(
                crate::picture::cache::PictureCache::with_config(config),
            )),
            CacheState::Ready(cache) => Some(cache),
            CacheState::Lent => None,
        }
    }

    fn put(&self, cache: Box<crate::picture::cache::PictureCache>) {
        *self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = CacheState::Ready(cache);
    }

    fn stats(&self) -> Option<crate::picture::cache::PictureCacheStats> {
        self.config?;
        match &*self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            CacheState::Unbuilt => Some(crate::picture::cache::PictureCacheStats::default()),
            CacheState::Ready(cache) => Some(cache.stats()),
            CacheState::Lent => None,
        }
    }
}

impl Clone for PictureCacheSlot {
    fn clone(&self) -> Self {
        Self::new(self.config)
    }
}

/// What a prepared frame's cells start as before painting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Start {
    /// Blank in the damaged regions (all of a full frame), the committed cells elsewhere.
    Blank,
    /// The committed cells, painted over, with the damage given.
    Repair,
    /// The committed cells, painted over, with the painted cells as the damage.
    Over,
}

/// A cache of [`symbol_bytes`] for a prepared frame's cells, which are part of its value; the
/// cache is not.
#[derive(Debug, Clone, Default)]
struct SymbolBytes(std::sync::OnceLock<usize>);

impl PartialEq for SymbolBytes {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for SymbolBytes {}

/// The bytes of every cell's text in `buffer`, saturating.
fn symbol_bytes(buffer: &Buffer) -> usize {
    buffer.symbol_bytes()
}

/// A spare grid and how it differs from the committed cells.
type Spare = (Buffer, Stale);

/// How a spare grid differs from the committed cells.
#[derive(Debug)]
enum Stale {
    /// Anywhere.
    Unknown,
    /// Only inside these regions.
    Regions(Vec<Rect>),
    /// By these cell moves, in order, then the cells of these painted regions.
    Moved {
        moves: Vec<(Rect, i64)>,
        painted: Vec<Rect>,
    },
}

impl Stale {
    /// How a grid that differed from the committed cells as `self` says differs from them once
    /// `next` changed them again.
    fn then(&mut self, next: &Self) {
        *self = match (std::mem::replace(self, Self::Unknown), next) {
            (Self::Regions(mut regions), Self::Regions(next))
                if regions.len() + next.len() <= MAX_STALE_REGIONS =>
            {
                regions.extend_from_slice(next);
                Self::Regions(regions)
            }
            // Moving the grid's rows then copying every region painted since from the
            // committed cells brings it up to date.
            (Self::Moved { moves, mut painted }, Self::Regions(next))
                if painted.len() + next.len() <= MAX_STALE_REGIONS =>
            {
                painted.extend_from_slice(next);
                Self::Moved { moves, painted }
            }
            _ => Self::Unknown,
        };
    }
}

impl Clone for SpareBuffer {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl SpareBuffer {
    fn lock(&self) -> std::sync::MutexGuard<'_, Spares> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The spare to paint into: the ready one, or a lent one nothing else holds any more.
    fn take(&self) -> Option<Spare> {
        let mut spares = self.lock();
        if let Some(spare) = spares.ready.take() {
            return Some(spare);
        }
        let index = spares
            .lent
            .iter()
            .position(|(buffer, _)| Arc::strong_count(buffer) == 1)?;
        let (buffer, stale) = spares.lent.remove(index);
        match Arc::try_unwrap(buffer) {
            Ok(buffer) => Some((buffer, stale)),
            Err(buffer) => {
                spares.lent.insert(index, (buffer, stale));
                None
            }
        }
    }

    fn put_spare(&self, spare: Spare) {
        self.lock().ready = Some(spare);
    }

    /// The committed cells changed by `changed` and `retired` were the cells before: keep it
    /// as the spare, or as lent while its frame is still held elsewhere.
    fn retire(&self, retired: Arc<Buffer>, changed: Stale) {
        let mut spares = self.lock();
        for (_, stale) in &mut spares.lent {
            stale.then(&changed);
        }
        match Arc::try_unwrap(retired) {
            Ok(buffer) => spares.ready = Some((buffer, changed)),
            Err(shared) => {
                if spares.lent.len() >= MAX_LENT_SPARES {
                    spares.lent.remove(0);
                }
                spares.lent.push((shared, changed));
            }
        }
    }

    /// The committed cells changed in a way no spare records: every spare is stale anywhere.
    fn invalidate(&self) {
        let mut spares = self.lock();
        let Spares { ready, lent } = &mut *spares;
        for (_, stale) in ready.iter_mut() {
            *stale = Stale::Unknown;
        }
        for (_, stale) in lent.iter_mut() {
            *stale = Stale::Unknown;
        }
        drop(spares);
    }
}

/// Retained presentation authority, independent of output transport.
///
/// Preparation does not mutate this state. Output failure preserves committed
/// interactions and invalidates cell history so a retry must repaint fully.
#[derive(Debug, Clone)]
pub struct PresentationState {
    grid_fragments: Vec<PreparedGridFragment>,
    area: Rect,
    previous: Option<Arc<Buffer>>,
    spare: SpareBuffer,
    hits: HitMap,
    focus: FocusTrap,
    focus_scope: Option<FocusScopeId>,
    modal_focus: Vec<ModalFocus>,
    images: Vec<ImageContribution>,
    image_scene: ImageScene,
    image_delta: ImageSceneDelta,
    cursor: Option<Cursor>,
    selection: SelectionScene,
    selection_text: Option<Arc<SelectionText>>,
    semantics: SemanticScene,
    links: Arc<crate::link::LinkTable>,
    projected_metadata: Option<Arc<ProjectedMetadata>>,
    metadata_availability: Vec<SurfaceMetadataAvailability>,
    clock: Option<crate::clock::PresentationClock>,
    picture_cache: PictureCacheSlot,
    picture_capabilities: crate::native_picture::PictureCapabilities,
    /// The committed frame lists native draws or GPU layers: the next frame is prepared full, so none stays
    /// stale outside a region.
    native_committed: bool,
}

impl PresentationState {
    /// Links kept before those no cell names are dropped.
    const RETAINED_LINKS: usize = 1024;

    /// The committed links with those `painted` registered: cells a frame does not repaint keep
    /// naming the links they were painted with.
    fn merge_links(
        committed: &Arc<crate::link::LinkTable>,
        painted: &crate::link::LinkTable,
    ) -> Arc<crate::link::LinkTable> {
        if committed.covers(painted) {
            return Arc::clone(committed);
        }
        let mut links = crate::link::LinkTable::clone(committed);
        links.extend_from(painted);
        Arc::new(links)
    }

    /// Keep only the links `buffer`'s cells name, once there are more than
    /// [`Self::RETAINED_LINKS`] or a key names two links, which frees the key when no cell uses
    /// it. `buffer` must hold every cell of the frame, those it kept included.
    fn prune_links(links: &mut Arc<crate::link::LinkTable>, buffer: &Buffer) {
        if links.len() <= Self::RETAINED_LINKS && !links.is_ambiguous() {
            return;
        }
        let named: std::collections::BTreeSet<_> = buffer.links().collect();
        // The table is shared with the committed frame: copy it only to change it.
        if links.keys().any(|key| !named.contains(&key)) {
            Arc::make_mut(links).retain(|key| named.contains(&key));
        }
    }

    /// Create an empty authority for a caller-bounded viewport.
    #[must_use]
    pub fn new(area: Rect) -> Self {
        Self {
            grid_fragments: Vec::new(),
            area,
            previous: None,
            spare: SpareBuffer::default(),
            hits: HitMap::new(),
            focus: FocusTrap::new(),
            focus_scope: None,
            modal_focus: Vec::new(),
            images: Vec::new(),
            image_scene: ImageScene::default(),
            image_delta: ImageSceneDelta::default(),
            cursor: None,
            selection: SelectionScene::new(),
            selection_text: None,
            semantics: SemanticScene::new(),
            links: Arc::default(),
            projected_metadata: None,
            metadata_availability: Vec::new(),
            clock: None,
            picture_cache: PictureCacheSlot::new(Some(
                crate::picture::cache::PictureCacheConfig::DEFAULT,
            )),
            picture_capabilities: crate::native_picture::PictureCapabilities::CELLS_ONLY,
            native_committed: false,
        }
    }

    /// Prepare frames for a presenter declaring `capabilities` (see
    /// [`crate::native_picture`]): projected pictures they cover are listed by
    /// [`PreparedPresentation::native_pictures`] beside their resampled cells. A fresh state is
    /// [`CELLS_ONLY`](crate::native_picture::PictureCapabilities::CELLS_ONLY). Changing them
    /// invalidates the committed cells, so the next frame is full, and drops every cached
    /// picture: pictures recorded for other capabilities hold other draws, and the cache's key
    /// already never replays them, so dropping them only frees their memory and spares their
    /// identities a warm-up back-off.
    pub fn set_picture_capabilities(
        &mut self,
        capabilities: crate::native_picture::PictureCapabilities,
    ) {
        if self.picture_capabilities == capabilities {
            return;
        }
        self.picture_capabilities = capabilities;
        self.picture_cache = PictureCacheSlot::new(self.picture_cache.config);
        self.reset();
    }

    /// The capabilities frames are prepared for.
    #[must_use]
    pub const fn picture_capabilities(&self) -> crate::native_picture::PictureCapabilities {
        self.picture_capabilities
    }

    /// Paint prepared frames with a picture cache keeping pictures as `config` says, or with
    /// none (`None`). A fresh state has one with the
    /// [default configuration](crate::picture::cache::PictureCacheConfig::DEFAULT): components
    /// painted through
    /// [`PaintCx::paint_retained`](crate::paint::PaintCx::paint_retained) are drawn from their
    /// pictures while their identity, revisions, layout, size and inherited style are unchanged
    /// (see [`crate::picture::cache`]). Replacing the configuration drops every picture.
    pub fn set_picture_cache(&mut self, config: Option<crate::picture::cache::PictureCacheConfig>) {
        self.picture_cache = PictureCacheSlot::new(config);
    }

    /// The picture cache's counters, when frames are painted with one.
    #[must_use]
    pub fn picture_cache_stats(&self) -> Option<crate::picture::cache::PictureCacheStats> {
        self.picture_cache.stats()
    }

    /// Set the presentation clock given to the next prepared frames.
    ///
    /// Presentation drivers sample their clock once per frame and call this
    /// before preparing it; every layout and paint context of that frame then
    /// observes the same instant through
    /// [`PaintCx::clock`](crate::paint::PaintCx::clock). The value persists
    /// until replaced, and `None` prepares frames without a clock.
    pub const fn set_presentation_clock(&mut self, clock: Option<crate::clock::PresentationClock>) {
        self.clock = clock;
    }

    /// The presentation clock given to prepared frames.
    #[must_use]
    pub const fn presentation_clock(&self) -> Option<crate::clock::PresentationClock> {
        self.clock
    }

    /// Viewport being prepared.
    #[must_use]
    pub const fn area(&self) -> Rect {
        self.area
    }
    /// A copy of this state that takes over its retained cells and spare
    /// buffer instead of cloning them, leaving this state with the same
    /// metadata and no retained cells.
    ///
    /// Staging a frame this way costs no cell copies. Until the staged state
    /// is adopted, this state's next frame is a full repaint, which is also
    /// what a failed delivery of the staged frame requires.
    #[must_use]
    pub fn stage(&mut self) -> Self {
        let previous = self.previous.take();
        let spare = self.spare.take();
        let staged = Self {
            previous,
            ..self.clone()
        };
        if let Some(spare) = spare {
            staged.spare.put_spare(spare);
        }
        staged
    }

    /// Last committed cells, unless invalidated by reset or failed output.
    #[must_use]
    pub fn retained_buffer(&self) -> Option<&Buffer> {
        self.previous.as_deref()
    }
    /// The targets of the hyperlinks the last committed cells name.
    #[must_use]
    pub fn retained_links(&self) -> &crate::link::LinkTable {
        &self.links
    }
    /// Last successfully delivered local grids, including their transforms/clips.
    #[must_use]
    pub fn grid_fragments(&self) -> &[PreparedGridFragment] {
        &self.grid_fragments
    }

    /// Last committed cursor.
    #[must_use]
    pub const fn cursor(&self) -> Option<Cursor> {
        self.cursor
    }
    /// Last committed hit scene.
    #[must_use]
    pub const fn hits(&self) -> &HitMap {
        &self.hits
    }
    /// Last committed focus state.
    #[must_use]
    pub const fn focus(&self) -> &FocusTrap {
        &self.focus
    }
    /// Committed caller-owned modal identities, in outer-to-inner order.
    pub fn modal_scopes(&self) -> impl ExactSizeIterator<Item = &FocusScopeId> {
        self.modal_focus.iter().map(|modal| &modal.scope)
    }

    /// Route pointer input only within the committed active scope.
    ///
    /// An empty modal still excludes the background: no hit is not permission
    /// to fall through to another target. Applications must dispatch keyboard
    /// and paste to `focus().active()` only, using the committed component tree.
    #[must_use]
    pub fn hit_mouse(&self, event: crate::event::MouseEvent) -> Option<crate::hit::Hit<'_>> {
        self.hits
            .hit_mouse_in_scope(event, self.focus_scope.as_ref())
    }

    /// Navigate focus only within the committed active scope.
    pub fn handle_focus_key(
        &mut self,
        key: bmux_keyboard::KeyStroke,
    ) -> crate::focus::FocusKeyOutcome {
        self.focus.handle_key(key)
    }

    /// Set focus within the last committed scene.
    pub fn set_focused(&mut self, id: &crate::focus::FocusId) -> bool {
        self.focus.set_active(id)
    }
    /// Last committed selection geometry.
    #[must_use]
    pub const fn selection(&self) -> &SelectionScene {
        &self.selection
    }
    /// Last committed regional producer metadata declarations.
    #[must_use]
    pub fn metadata_availability(&self) -> &[SurfaceMetadataAvailability] {
        &self.metadata_availability
    }

    /// Last committed semantic geometry.
    #[must_use]
    pub const fn semantics(&self) -> &SemanticScene {
        &self.semantics
    }
    /// Last committed image scene.
    #[must_use]
    pub const fn image_scene(&self) -> &ImageScene {
        &self.image_scene
    }
    /// Last committed image changes.
    #[must_use]
    pub const fn image_delta(&self) -> &ImageSceneDelta {
        &self.image_delta
    }
    /// Original caller-owned identity of a committed visibility fragment.
    #[must_use]
    pub fn image_source(&self, key: &ImageKey) -> Option<&ImageKey> {
        self.image_scene.source_key(key)
    }

    /// Last committed image contributions.
    #[must_use]
    pub fn images(&self) -> &[ImageContribution] {
        &self.images
    }
    /// Lend the committed cells out to be painted in place; until they are returned with
    /// [`Self::install_painted_over`], no cells are committed and the next frame is a full one.
    pub(crate) fn take_retained(&mut self) -> Option<Buffer> {
        self.previous
            .take()
            .filter(|previous| previous.area() == self.area)
            .map(|previous| Arc::try_unwrap(previous).unwrap_or_else(|shared| (*shared).clone()))
    }

    /// Commit cells painted in place over the committed ones, and the cursor they show; every
    /// other piece of committed state stays as it was.
    pub(crate) fn install_painted_over(
        &mut self,
        buffer: Buffer,
        cursor: Option<Cursor>,
        links: Arc<crate::link::LinkTable>,
    ) {
        self.previous = Some(Arc::new(buffer));
        // Painted in place: no spare knows how it differs from these cells.
        self.spare.invalidate();
        self.cursor = cursor;
        self.links = links;
    }

    /// The committed links with those a frame painted over the committed cells registered,
    /// pruned to those `buffer` names ([`Self::prune_links`]).
    pub(crate) fn painted_over_links(
        &self,
        painted: &crate::link::LinkTable,
        buffer: &Buffer,
    ) -> Arc<crate::link::LinkTable> {
        let mut links = Self::merge_links(&self.links, painted);
        Self::prune_links(&mut links, buffer);
        links
    }

    /// Commit the image set a frame painted over the committed one declared, with the scene and
    /// change it reconciles to.
    pub(crate) fn install_painted_images(
        &mut self,
        images: Vec<ImageContribution>,
        image_scene: ImageScene,
        image_delta: ImageSceneDelta,
    ) {
        self.images = images;
        self.image_scene = image_scene;
        self.image_delta = image_delta;
    }

    /// The presentation clock frames paint with.
    pub(crate) const fn clock(&self) -> Option<crate::clock::PresentationClock> {
        self.clock
    }

    /// Invalidate cells without discarding interaction authority.
    pub fn reset(&mut self) {
        if let Some(previous) = self.previous.take() {
            self.spare.retire(previous, Stale::Unknown);
        }
    }
    /// Change viewport and invalidate cells when its geometry changed.
    pub fn resize(&mut self, area: Rect) {
        if self.area != area {
            self.area = area;
            self.reset();
        }
    }

    /// Prepare an owned snapshot without committing it.
    ///
    /// No damage skips rendering after an initial successful presentation.
    /// Render callbacks must paint the complete tree when using modal scopes.
    /// Regional rendering preserves committed content and metadata outside
    /// replaced regions. Opaque overlays may be repainted regionally: coverage
    /// removes underlying metadata without promoting the update to full damage.
    /// When an overlay moves or closes, callers must repaint its exposed old area.
    /// Regional callbacks must paint the complete root while local grids are
    /// committed; such updates are promoted to full replacement and the caller
    /// must reinstall current fragments before delivery.
    /// The caller must bound viewport size and render contributions; preparation
    /// retains one previous grid and stages one new grid, never a frame queue.
    #[must_use]
    #[allow(clippy::too_many_lines)] // Keep the shared staging transaction in one place.
    pub fn prepare(
        &self,
        damage: Damage,
        render: impl FnOnce(&mut PaintCx<'_, '_>),
    ) -> Option<PreparedPresentation> {
        self.prepare_from(damage, Start::Blank, render)
    }

    /// Prepare a frame painted over the committed cells: what `render` paints replaces what was
    /// shown, and every other cell stays as it is. The frame's damage is the cells painted, so
    /// its cost is what was painted, not the screen.
    ///
    /// This is how output already planned as changes (an attach client's captured operations,
    /// for example) is presented. Without committed cells the frame is a full one painted over
    /// a blank screen.
    #[must_use]
    pub fn prepare_over(
        &self,
        render: impl FnOnce(&mut PaintCx<'_, '_>),
    ) -> Option<PreparedPresentation> {
        let damage = if self.previous.is_some() {
            Damage::Regions(Vec::new())
        } else {
            Damage::Full
        };
        self.prepare_from(damage, Start::Over, render)
    }

    /// Repair committed cells with already-clipped output operations while
    /// replacing metadata completely. This produces a full snapshot without
    /// requiring the producer to emit a full repaint for an observer.
    ///
    /// # Errors
    /// Returns the exceeded admission limit without committing staged state.
    ///
    /// # Panics
    /// Panics if full-damage preparation violates its always-prepares invariant.
    pub fn prepare_repaired_bounded(
        &self,
        limits: PresentationLimits,
        render: impl FnOnce(&mut PaintCx<'_, '_>),
    ) -> Result<PreparedPresentation, PresentationLimitError> {
        if usize::from(self.area.width) * usize::from(self.area.height) > limits.max_cells {
            return Err(PresentationLimitError::Cells);
        }
        let prepared = self
            .prepare_from(Damage::Full, Start::Repair, render)
            .expect("full damage always prepares output");
        prepared.validate_limits(limits)?;
        Ok(prepared)
    }

    fn reconcile_metadata_availability(
        retained: &[SurfaceMetadataAvailability],
        frame: &Frame<'_>,
        damage: &Damage,
    ) -> Vec<SurfaceMetadataAvailability> {
        let mut declarations = if damage.is_regional() {
            let regions = damage.retained_regions();
            let mut retained = retained.to_vec();
            for region in regions {
                retained = retained
                    .into_iter()
                    .flat_map(|declaration| {
                        crate::image_scene::subtract_rect(declaration.area, *region)
                            .into_iter()
                            .map(move |area| SurfaceMetadataAvailability {
                                area,
                                ..declaration
                            })
                    })
                    .collect();
            }
            retained
        } else {
            Vec::new()
        };
        declarations.extend_from_slice(frame.metadata_availability());
        declarations
    }

    /// Replace staged hit geometry only in the requested damage regions.
    fn reconcile_staged_hits(mut hits: HitMap, staged: &HitMap, damage: &Damage) -> HitMap {
        if !damage.is_regional() {
            return staged.clone();
        }
        let regions = damage.retained_regions();
        for region in regions {
            hits.retain_outside(*region);
        }
        for hit in staged.regions() {
            if regions
                .iter()
                .any(|region| !hit.area.intersection(*region).is_empty())
            {
                hits.push(hit.clone());
            }
        }
        hits
    }

    /// Repair unchanged cells and expand regional damage to complete wide spans.
    ///
    /// With `written`, the buffer began as the retained cells and only the written spans can
    /// differ from them outside the regions, so only those are restored.
    fn restore_retained_cells(
        &self,
        buffer: &mut Buffer,
        damage: Damage,
        regions: &[Rect],
        written: Option<&WrittenSpans>,
    ) -> Damage {
        let previous = self.previous.as_deref().filter(|_| damage.is_regional());
        let retained_regions = previous.map_or_else(
            || regions.to_vec(),
            |previous| buffer.expand_regions_to_cell_spans(previous, regions),
        );
        if let Some(previous) = previous {
            match written {
                Some(written) => {
                    for (y, columns) in written.spans() {
                        buffer.restore_span_outside(previous, y, columns, &retained_regions);
                    }
                }
                None => buffer.restore_outside(previous, &retained_regions),
            }
        }
        buffer.debug_assert_valid_wide_spans();
        damage.with_regions(retained_regions)
    }

    // Keep the ordered staged transaction together; timers add boundary syntax,
    // not additional work or independently meaningful preparation stages.
    #[allow(clippy::too_many_lines)]
    fn prepare_from(
        &self,
        damage: Damage,
        start: Start,
        render: impl FnOnce(&mut PaintCx<'_, '_>),
    ) -> Option<PreparedPresentation> {
        // Local-grid contributions are full replacements. A regional caller must
        // repaint the complete root and explicitly reinstall winning fragments.
        let damage = if (!self.grid_fragments.is_empty()
            || self.projected_metadata.is_some()
            || self.native_committed)
            && !damage.is_none()
        {
            Damage::Full
        } else {
            damage
        };
        let mut damage = if self.previous.is_none() {
            Damage::Full
        } else {
            damage
        };
        if damage.is_none() {
            return None;
        }
        let mut requested_regions = damage.retained_regions().to_vec();
        // A regional frame starts from the committed cells with its regions blanked, which is
        // what painting a blank frame and restoring everything outside the regions produces,
        // at the cost of the regions instead of the screen.
        // Modal scopes turn the frame into a full one after painting, which must start blank.
        let repair = start == Start::Repair;
        let over = start == Start::Over && damage.is_regional();
        let in_place = (over
            || (start == Start::Blank && damage.is_regional() && self.modal_focus.is_empty()))
        .then_some(self.previous.as_deref())
        .flatten();
        let mut buffer = PresentationPhase::BufferAlloc.measure(
            || {
                let spare = self.spare.take();
                match (
                    in_place.or_else(|| repair.then_some(self.previous.as_deref()).flatten()),
                    spare,
                ) {
                    (Some(previous), Some((mut spare, Stale::Regions(stale))))
                        if spare.area() == previous.area() =>
                    {
                        spare.copy_regions_from(previous, &stale);
                        spare
                    }
                    (Some(previous), Some((mut spare, Stale::Moved { moves, painted })))
                        if spare.area() == previous.area() =>
                    {
                        // Moving rows costs less than copying them.
                        for (area, rows) in moves {
                            spare.move_band(area, rows);
                        }
                        spare.copy_regions_from(previous, &painted);
                        spare
                    }
                    (Some(previous), Some((mut spare, _))) => {
                        spare.clone_from(previous);
                        spare
                    }
                    (Some(previous), None) => previous.clone(),
                    (None, Some((mut spare, _))) => {
                        spare.reset(self.area);
                        spare
                    }
                    (None, None) => Buffer::empty(self.area),
                }
            },
            |_| true,
        );
        let written;
        let metadata_availability;
        let scroll_hints;
        let moves;
        let painted;
        let mut links;
        let staged_native;
        let staged_layers;
        let (
            cursor,
            hits,
            focus_scope,
            images,
            selection,
            semantics,
            occlusions,
            retained_image_count,
        ) = {
            let mut frame = Frame::new(&mut buffer);
            frame.set_clock(self.clock);
            frame.set_picture_capabilities(self.picture_capabilities);
            if let Some(cache) = self.picture_cache.take() {
                frame.lend_picture_cache(cache);
            }
            if in_place.is_some() {
                frame.track_writes();
                for region in &requested_regions {
                    frame.fill(*region, " ", Style::new());
                }
            } else if repair {
                // What the frame changes in the committed cells is all that differs from them,
                // which the next frame's start needs to know to update the spare grid.
                frame.track_writes();
                frame.paint_over_committed();
            }
            PresentationPhase::Paint.measure(|| render(&mut PaintCx::new(&mut frame)), |()| true);
            if let Some(cache) = frame.take_picture_cache() {
                self.picture_cache.put(cache);
            }
            written = frame.take_written();
            painted = frame
                .take_painted()
                .filter(|_| (over && !frame.moves().is_empty()) || repair)
                .map(|painted| {
                    painted
                        .spans()
                        .map(|(y, columns)| {
                            Rect::new(columns.start, y, columns.end - columns.start, 1)
                        })
                        .collect::<Vec<_>>()
                });
            if over {
                // What was painted is the frame's damage.
                requested_regions = written.as_ref().map_or_else(Vec::new, |written| {
                    written
                        .spans()
                        .map(|(y, columns)| {
                            Rect::new(columns.start, y, columns.end - columns.start, 1)
                        })
                        .collect()
                });
            }
            scroll_hints = frame.scroll_hints().to_vec();
            moves = frame.moves().to_vec();
            staged_native = frame.take_native_pictures();
            staged_layers = frame.take_gpu_layers();
            links = Self::merge_links(&self.links, frame.links());
            let metadata = PresentationPhase::MetadataExtract.measure(
                || {
                    // Modal transitions still replace the complete interaction tree.
                    if !self.modal_focus.is_empty() {
                        damage = Damage::Full;
                        requested_regions.clear();
                    }
                    let regional = damage.is_regional();
                    let mut retained_cursor = self.cursor;
                    // Full replacement never reads committed metadata. In particular,
                    // repaired observer snapshots retain cells, not the old interaction tree.
                    let mut retained_hits = if regional {
                        self.hits.clone()
                    } else {
                        HitMap::default()
                    };
                    let mut retained_selection = if regional {
                        self.selection.clone()
                    } else {
                        SelectionScene::default()
                    };
                    let mut retained_semantics = if regional {
                        self.semantics.clone()
                    } else {
                        SemanticScene::default()
                    };
                    let mut retained_availability = if regional {
                        self.metadata_availability.clone()
                    } else {
                        Vec::new()
                    };
                    if regional {
                        for (_, area) in frame.occlusions() {
                            // Coverage is painted in full, even if the caller only
                            // requested a smaller changed portion of the overlay.
                            if !requested_regions.contains(area) {
                                requested_regions.push(*area);
                            }
                            crate::frame::occlude_metadata(
                                *area,
                                &mut retained_cursor,
                                &mut retained_hits,
                                &mut retained_selection,
                                &mut retained_semantics,
                                &mut retained_availability,
                            );
                        }
                        damage = std::mem::replace(&mut damage, Damage::None)
                            .with_regions(requested_regions.clone());
                    }
                    let metadata_availability = Self::reconcile_metadata_availability(
                        &retained_availability,
                        &frame,
                        &damage,
                    );
                    let hits = Self::reconcile_staged_hits(retained_hits, frame.hits(), &damage);
                    let mut images = if damage.is_regional() {
                        self.image_scene.contributions_outside(&requested_regions)
                    } else {
                        Vec::new()
                    };
                    let retained_image_count = images.len();
                    images.extend_from_slice(frame.images());
                    let cursor = frame
                        .cursor()
                        .or_else(|| damage.is_regional().then_some(retained_cursor).flatten());
                    let focus_scope = frame.focus_scope().cloned().or_else(|| {
                        damage
                            .is_regional()
                            .then(|| self.focus_scope.clone())
                            .flatten()
                    });
                    let selection = if damage.is_regional() {
                        retained_selection.merge_regions(frame.selection(), &requested_regions)
                    } else {
                        frame.selection().clone()
                    };
                    let semantics = if damage.is_regional() {
                        retained_semantics.merge_regions(frame.semantics(), &requested_regions)
                    } else {
                        frame.semantics().clone()
                    };
                    let occlusions: Vec<_> = frame
                        .occlusions()
                        .iter()
                        .map(|(boundary, area)| {
                            (boundary.saturating_add(retained_image_count), *area)
                        })
                        .collect();
                    (
                        cursor,
                        hits,
                        focus_scope,
                        images,
                        selection,
                        semantics,
                        occlusions,
                        retained_image_count,
                        metadata_availability,
                    )
                },
                |_| true,
            );
            metadata_availability = metadata.8;
            (
                metadata.0, metadata.1, metadata.2, metadata.3, metadata.4, metadata.5, metadata.6,
                metadata.7,
            )
        };
        let damage = PresentationPhase::RetainedCellRepair.measure(
            || {
                self.restore_retained_cells(
                    &mut buffer,
                    damage,
                    &requested_regions,
                    written.as_ref(),
                )
            },
            |_| true,
        );
        Self::prune_links(&mut links, &buffer);
        let mut image_scene =
            PresentationPhase::ImageSceneClone.measure(|| self.image_scene.clone(), |_| true);
        let image_delta = PresentationPhase::ImageReconcile.measure(
            || {
                if damage.is_regional() {
                    image_scene.reconcile_occluded_regions(
                        &images,
                        &occlusions,
                        Some((requested_regions.as_slice(), retained_image_count)),
                    )
                } else {
                    image_scene.reconcile_occluded(&images, &occlusions)
                }
            },
            |_| true,
        );

        // Resolved against the final cells, after the retained cells are restored.
        let native_draws = (!staged_native.is_empty() || !staged_layers.is_empty()).then(|| {
            Box::new(NativeDraws {
                pictures: staged_native
                    .iter()
                    .map(|staged| staged.resolve(&buffer, &occlusions, retained_image_count))
                    .collect(),
                layers: crate::gpu_layer::resolve_all(
                    staged_layers,
                    &occlusions,
                    retained_image_count,
                ),
            })
        });
        PresentationPhase::FocusFinalize.measure(
            || {
                let focus = FocusTrap::from_hits(&hits, focus_scope.as_ref(), self.focus.active());
                Some(PreparedPresentation {
                    grid_fragments: Vec::new(),
                    buffer: Arc::new(buffer),
                    symbol_bytes: SymbolBytes::default(),
                    cursor,
                    hits,
                    focus_scope,
                    focus,
                    modal_focus: self.modal_focus.clone(),
                    modal_origin: self.focus.clone(),
                    images,
                    image_scene,
                    image_delta,
                    selection,
                    selection_text: None,
                    semantics,
                    links,
                    projected_metadata: None,
                    metadata_availability,
                    damage,
                    scroll_hints,
                    moves,
                    painted,
                    occluded_regions: occlusions.iter().map(|(_, area)| *area).collect(),
                    native_draws,
                    default_colors: None,
                })
            },
            |_| true,
        )
    }

    /// Prepare a snapshot subject to caller-selected resource admission limits.
    ///
    /// The cell cap is checked before grid allocation. Scene and payload caps
    /// are checked after painting but before output. Render callbacks must bound
    /// their own temporary allocations and contribution production.
    ///
    /// # Errors
    ///
    /// Returns the exceeded resource limit without modifying committed state.
    pub fn prepare_bounded(
        &self,
        limits: PresentationLimits,
        damage: Damage,
        render: impl FnOnce(&mut PaintCx<'_, '_>),
    ) -> Result<Option<PreparedPresentation>, PresentationLimitError> {
        if usize::from(self.area.width) * usize::from(self.area.height) > limits.max_cells {
            return Err(PresentationLimitError::Cells);
        }
        let Some(prepared) = self.prepare(damage, render) else {
            return Ok(None);
        };
        prepared.validate_limits(limits)?;
        Ok(Some(prepared))
    }

    /// Admit, output, and commit one bounded synchronous transaction.
    ///
    /// No output occurs on admission failure. Output failure invalidates cells
    /// for full repair while retaining previously committed interactions.
    ///
    /// # Errors
    ///
    /// Returns an admission or backend error without committing staged state.
    pub fn present_bounded<T, E>(
        &mut self,
        limits: PresentationLimits,
        damage: Damage,
        render: impl FnOnce(&mut PaintCx<'_, '_>),
        output: impl FnOnce(&PreparedPresentation, Option<&Buffer>) -> Result<T, E>,
    ) -> Result<Option<T>, PresentationError<E>> {
        let prepared = self
            .prepare_bounded(limits, damage, render)
            .map_err(PresentationError::Limit)?;
        self.present_prepared(prepared, output)
            .map_err(PresentationError::Output)
    }

    /// Prepare, output, and commit a single synchronous presentation transaction.
    ///
    /// The output callback must report success only after the backend has accepted
    /// the complete cells and overlays. It receives previous committed cells for
    /// differential output; other backends may ignore them and draw the full grid.
    ///
    /// # Errors
    ///
    /// Returns the backend error without committing any staged scene metadata.
    pub fn present<T, E>(
        &mut self,
        damage: Damage,
        render: impl FnOnce(&mut PaintCx<'_, '_>),
        output: impl FnOnce(&PreparedPresentation, Option<&Buffer>) -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        let prepared = self.prepare(damage, render);
        self.present_prepared(prepared, output)
    }

    /// Deliver an already prepared frame; only successful output commits it.
    ///
    /// # Errors
    /// Returns the backend error without installing staged metadata.
    pub fn present_prepared<T, E>(
        &mut self,
        prepared: Option<PreparedPresentation>,
        output: impl FnOnce(&PreparedPresentation, Option<&Buffer>) -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        let Some(prepared) = prepared else {
            return Ok(None);
        };
        let result = match PresentationPhase::TerminalOutputTotal.measure(
            || output(&prepared, self.previous.as_deref()),
            Result::is_ok,
        ) {
            Ok(result) => result,
            Err(error) => {
                self.reset();
                return Err(error);
            }
        };
        PresentationPhase::TerminalCommit.measure(
            || {
                self.grid_fragments = prepared.grid_fragments;
                // A regional frame changed only its regions, so the retired cells differ from
                // the new ones only there; a frame that moved cells and painted others differs
                // by those moves and paints.
                // A repaired frame is full, but changed only what it moved and painted.
                let changed = match (&prepared.painted, prepared.damage.is_regional()) {
                    (Some(painted), _) => Stale::Moved {
                        moves: prepared.moves.clone(),
                        painted: painted.clone(),
                    },
                    (None, true) => Stale::Regions(prepared.damage.retained_regions().to_vec()),
                    (None, false) => Stale::Unknown,
                };
                // The retired cells are reused once nothing else (an observer still holding
                // the frame) shares them.
                if let Some(retired) = self.previous.replace(prepared.buffer) {
                    self.spare.retire(retired, changed);
                }
                self.hits = prepared.hits;
                self.focus = prepared.focus;
                self.focus_scope = prepared.focus_scope;
                self.modal_focus = prepared.modal_focus;
                self.images = prepared.images;
                self.image_scene = prepared.image_scene;
                self.image_delta = prepared.image_delta;
                self.cursor = prepared.cursor;
                self.selection = prepared.selection;
                self.selection_text = prepared.selection_text;
                self.semantics = prepared.semantics;
                self.links = prepared.links;
                self.projected_metadata = prepared.projected_metadata;
                self.metadata_availability = prepared.metadata_availability;
                self.native_committed = prepared.native_draws.is_some();
            },
            |()| true,
        );
        Ok(Some(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key two links share names neither while a cell uses it, and is free again after.
    #[test]
    fn a_key_two_links_share_is_free_once_no_cell_names_it() {
        use crate::geometry::Point;
        let (first, second) = crate::link::COLLIDING;
        let link = |row: u16, uri: &'static str| {
            move |cx: &mut PaintCx<'_, '_>| {
                let key = cx.link(uri, None).unwrap();
                cx.set_cell(0, row.into(), "a", Style::new().link(key));
            }
        };
        let row = |row| Damage::Regions(vec![Rect::new(0, row, 4, 1)]);
        let mut state = PresentationState::new(Rect::new(0, 0, 4, 3));
        let mut show = |damage, paint: &dyn Fn(&mut PaintCx<'_, '_>)| {
            let prepared = state.prepare(damage, |cx| paint(cx)).unwrap();
            let shown = [0, 1, 2].map(|y| {
                prepared
                    .link_at(Point::new(0, y))
                    .map(|link| link.uri.clone())
            });
            state
                .present_prepared(Some(prepared), |_, _| Ok::<(), ()>(()))
                .unwrap();
            shown
        };
        let linked = |uri: &str| Some(uri.to_owned());
        assert_eq!(
            show(Damage::Full, &link(0, first)),
            [linked(first), None, None]
        );
        assert_eq!(show(row(1), &link(1, second)), [None, None, None]);
        // One of the two goes: which one the other cell meant is still not known. What the
        // frame paints outside its damage is not shown, and does not hide that cell's use.
        let covers_kept = |cx: &mut PaintCx<'_, '_>| cx.set_cell(0, 1, "b", Style::new());
        assert_eq!(show(row(0), &covers_kept), [None, None, None]);
        assert_eq!(show(row(2), &link(2, second)), [None, None, None]);
        assert_eq!(show(Damage::Full, &|_| {}), [None, None, None]);
        assert_eq!(show(row(1), &link(1, second)), [None, linked(second), None]);
    }

    /// A frontend asks a prepared frame which link a cell shows (a wide character's right
    /// half is its left half's); cells a later frame does not repaint keep their link.
    #[test]
    fn prepared_frames_answer_which_link_a_cell_shows() {
        use crate::geometry::Point;
        let mut state = PresentationState::new(Rect::new(0, 0, 6, 1));
        let prepared = state.prepare(Damage::Full, |cx| {
            let key = cx.link("https://example.com", None).unwrap();
            cx.set_cell(0, 0, "a", Style::new().link(key));
            cx.set_cell(1, 0, "界", Style::new().link(key));
            cx.set_cell(4, 0, "b", Style::new());
        });
        let prepared = prepared.unwrap();
        let uri = |prepared: &PreparedPresentation, x| {
            prepared
                .link_at(Point::new(x, 0))
                .map(|link| link.uri.clone())
        };
        for x in 0..3 {
            assert_eq!(
                uri(&prepared, x).as_deref(),
                Some("https://example.com"),
                "{x}"
            );
        }
        assert_eq!(uri(&prepared, 4), None);
        assert_eq!(uri(&prepared, 9), None);
        state
            .present_prepared(Some(prepared), |_, _| Ok::<(), ()>(()))
            .unwrap();
        let next = state
            .prepare(Damage::Regions(vec![Rect::new(4, 0, 1, 1)]), |cx| {
                cx.set_cell(4, 0, "c", Style::new());
            })
            .unwrap();
        assert_eq!(uri(&next, 0).as_deref(), Some("https://example.com"));
    }
    use crate::geometry::Point;
    use crate::hit::HitRegion;
    use crate::paint::LocalRect;
    use crate::style::Style;

    /// A paint operation of the in-place equivalence test.
    #[derive(Clone, Debug)]
    enum PaintOp {
        Set(i32, i64, &'static str, Style),
        Replace(i32, i64, &'static str, Style),
        Fill(LocalRect, &'static str, Style),
        Line(LocalRect, &'static str),
        Restyle(LocalRect, Style),
        Occlude(LocalRect),
        Move(LocalRect, i64),
    }

    fn apply_ops(cx: &mut PaintCx<'_, '_>, ops: &[PaintOp]) {
        for op in ops {
            match op.clone() {
                PaintOp::Set(x, y, symbol, style) => cx.set_cell(x, y, symbol, style),
                PaintOp::Replace(x, y, symbol, style) => cx.replace_cell(x, y, symbol, style),
                PaintOp::Fill(area, symbol, style) => cx.fill(area, symbol, style),
                PaintOp::Line(area, text) => cx.write_line(area, &crate::text::Line::raw(text)),
                PaintOp::Restyle(area, style) => cx.restyle(area, style),
                PaintOp::Occlude(area) => cx.occlude(area),
                PaintOp::Move(area, rows) => cx.move_cells(area, rows),
            }
        }
    }

    /// A regional frame computed over the whole screen, without written spans or a recycled
    /// spare: `canvas` (blank, or the previous cells with the requested regions blanked) is
    /// painted, and every cell outside the requested, occluded and wide-span-expanded regions is
    /// restored. Returns the frame and the regions that only wide-span expansion added.
    fn restore_outside_regions(
        previous: &Buffer,
        mut canvas: Buffer,
        regions: &[Rect],
        ops: &[PaintOp],
    ) -> (Buffer, Vec<Rect>) {
        let mut regions = regions.to_vec();
        {
            let mut frame = Frame::new(&mut canvas);
            apply_ops(&mut PaintCx::new(&mut frame), ops);
            for (_, area) in frame.occlusions() {
                if !regions.contains(area) {
                    regions.push(*area);
                }
            }
        }
        let expanded = canvas.expand_regions_to_cell_spans(previous, &regions);
        canvas.restore_outside(previous, &expanded);
        let added = expanded
            .iter()
            .flat_map(|expanded| {
                regions.iter().fold(vec![*expanded], |pieces, region| {
                    pieces
                        .into_iter()
                        .flat_map(|piece| crate::image_scene::subtract_rect(piece, *region))
                        .collect()
                })
            })
            .collect();
        (canvas, added)
    }

    /// The frame `ops` should produce over `previous`, painted over the previous cells with the
    /// requested regions blanked; the regions where that may differ from painting over a blank
    /// screen (where wide-span expansion widened past what was requested, which a blank screen
    /// erased even where nothing was painted); and that blank-screen frame, for regional damage.
    fn expected_frames(
        damage: &Damage,
        previous: Option<&Buffer>,
        area: Rect,
        ops: &[PaintOp],
    ) -> (Buffer, Vec<Rect>, Option<Buffer>) {
        if let (Damage::Regions(regions), Some(previous)) = (damage, previous) {
            let mut canvas = previous.clone();
            for region in regions {
                canvas.fill(*region, " ", Style::new());
            }
            let (expected, widened) = restore_outside_regions(previous, canvas, regions, ops);
            let (blank_screen, _) =
                restore_outside_regions(previous, Buffer::empty(area), regions, ops);
            (expected, widened, Some(blank_screen))
        } else {
            let mut buffer = Buffer::empty(area);
            apply_ops(&mut PaintCx::new(&mut Frame::new(&mut buffer)), ops);
            (buffer, Vec::new(), None)
        }
    }

    /// Up to 13 paint operations at random places, some partly outside `area`.
    fn random_ops(next: &mut dyn FnMut(u64) -> u64, area: Rect, moves: bool) -> Vec<PaintOp> {
        let symbols = ["a", "b", " ", "\u{754c}", "x"];
        let texts = [
            "hello",
            "\u{754c}\u{754c}a",
            "a\u{754c}b\u{754c}",
            "zz",
            "\u{754c}",
        ];
        let styles = [
            Style::new(),
            Style::new().fg(crate::style::Color::Red),
            Style::new().bg(crate::style::Color::Blue),
            Style::new().add_modifier(crate::style::Modifier::BOLD),
        ];
        let rect = |next: &mut dyn FnMut(u64) -> u64| {
            let x = u16::try_from(next(13)).unwrap();
            let y = u16::try_from(next(6)).unwrap();
            let width = u16::try_from(next(9)).unwrap() + 1;
            let height = u16::try_from(next(3)).unwrap() + 1;
            LocalRect::terminal(Rect::new(x, y, width, height).intersection(area))
        };
        (0..next(14))
            .map(|_| {
                let symbol = symbols[usize::try_from(next(5)).unwrap()];
                let style = styles[usize::try_from(next(4)).unwrap()];
                let x = i32::try_from(next(13)).unwrap() - 1;
                let y = i64::try_from(next(6)).unwrap();
                match next(6) {
                    0 => PaintOp::Set(x, y, symbol, style),
                    1 => PaintOp::Replace(x, y, symbol, style),
                    2 => PaintOp::Fill(rect(next), symbol, style),
                    3 => PaintOp::Line(rect(next), texts[usize::try_from(next(5)).unwrap()]),
                    4 => PaintOp::Restyle(rect(next), style),
                    5 if moves && next(2) == 0 => {
                        PaintOp::Move(rect(next), i64::try_from(next(5)).unwrap() - 2)
                    }
                    _ => PaintOp::Occlude(rect(next)),
                }
            })
            .collect()
    }

    #[test]
    fn regional_frames_painted_in_place_match_blank_and_restore() {
        let area = Rect::new(0, 0, 12, 5);
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        let mut state = PresentationState::new(area);
        for frame in 0..2_000 {
            let rect = |next: &mut dyn FnMut(u64) -> u64| {
                let x = u16::try_from(next(13)).unwrap();
                let y = u16::try_from(next(6)).unwrap();
                let width = u16::try_from(next(9)).unwrap() + 1;
                let height = u16::try_from(next(3)).unwrap() + 1;
                Rect::new(x, y, width, height).intersection(area)
            };
            let ops = random_ops(&mut next, area, false);
            let full = frame == 0 || next(10) == 0;
            let regions: Vec<Rect> = (0..=next(3))
                .map(|_| rect(&mut next))
                .filter(|rect| !rect.is_empty())
                .collect();
            let previous = state.retained_buffer().cloned();
            let damage = if full || regions.is_empty() {
                Damage::Full
            } else {
                Damage::Regions(regions.clone())
            };
            let (expected, widened, blank_screen) =
                expected_frames(&damage, previous.as_ref(), area, &ops);
            let prepared = state.prepare(damage, |cx| apply_ops(cx, &ops));
            state
                .present_prepared(prepared, |_, _| Ok::<(), ()>(()))
                .unwrap();
            let actual = state.retained_buffer().unwrap();
            let differences = |other: &Buffer, skip: &[Rect]| -> Vec<(u16, u16, String, String)> {
                actual
                    .cells()
                    .iter()
                    .zip(other.cells())
                    .zip((0..5_u16).flat_map(|y| (0..12_u16).map(move |x| (x, y))))
                    .filter(|((actual, other), (x, y))| {
                        actual != other
                            && !skip
                                .iter()
                                .any(|rect| rect.contains(crate::geometry::Point::new(*x, *y)))
                    })
                    .map(|((actual, other), (x, y))| {
                        (x, y, format!("{actual:?}"), format!("{other:?}"))
                    })
                    .collect()
            };
            let mismatched = differences(&expected, &[]);
            assert!(
                mismatched.is_empty(),
                "frame {frame}, damage {regions:?}, ops {ops:?}: {mismatched:?}"
            );
            if let Some(blank_screen) = blank_screen {
                // A wide grapheme painted over a widened cell carries its style into its other
                // half, so the cells beside the widened regions may differ too.
                let beside: Vec<Rect> = widened
                    .iter()
                    .map(|rect| {
                        let x = rect.x.saturating_sub(1);
                        Rect::new(x, rect.y, rect.right() + 1 - x, rect.height)
                    })
                    .collect();
                let mismatched = differences(&blank_screen, &beside);
                assert!(
                    mismatched.is_empty(),
                    "frame {frame} differs from a blank screen outside {beside:?}, damage \
                     {regions:?}, ops {ops:?}: {mismatched:?}"
                );
            }
        }
    }

    #[test]
    fn frames_painted_over_match_painting_over_the_committed_cells() {
        let area = Rect::new(0, 0, 12, 5);
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        let mut state = PresentationState::new(area);
        for frame in 0..2_000 {
            let ops = random_ops(&mut next, area, true);
            let expected = state.retained_buffer().map_or_else(
                || {
                    let mut buffer = Buffer::empty(area);
                    apply_ops(&mut PaintCx::new(&mut Frame::new(&mut buffer)), &ops);
                    buffer
                },
                |previous| {
                    let mut buffer = previous.clone();
                    apply_ops(&mut PaintCx::new(&mut Frame::new(&mut buffer)), &ops);
                    buffer
                },
            );
            // Now and then a full frame, so painting over follows other frames too.
            let prepared = if frame % 7 == 3 {
                state.prepare(Damage::Full, |cx| apply_ops(cx, &ops))
            } else {
                state.prepare_over(|cx| apply_ops(cx, &ops))
            };
            if frame % 7 == 3 {
                let mut buffer = Buffer::empty(area);
                apply_ops(&mut PaintCx::new(&mut Frame::new(&mut buffer)), &ops);
                state
                    .present_prepared(prepared, |_, _| Ok::<(), ()>(()))
                    .unwrap();
                assert_eq!(state.retained_buffer(), Some(&buffer), "frame {frame}");
                continue;
            }
            state
                .present_prepared(prepared, |_, _| Ok::<(), ()>(()))
                .unwrap();
            assert_eq!(
                state.retained_buffer(),
                Some(&expected),
                "frame {frame}: {ops:?}"
            );
        }
    }

    #[test]
    fn recycled_frames_match_freshly_allocated_ones() {
        let area = Rect::new(0, 0, 6, 2);
        let mut state = PresentationState::new(area);
        let mut present = |text: &'static str, damage: Damage| {
            let prepared = state.prepare(damage, |cx| {
                cx.write_line(LocalRect::new(0, 0, 6, 1), &crate::text::Line::raw(text));
            });
            state
                .present_prepared(prepared, |_, _| Ok::<(), ()>(()))
                .unwrap();
            state.retained_buffer().cloned()
        };
        for (text, damage) in [
            ("abc", Damage::Full),
            ("界x", Damage::Full),
            ("de", Damage::Full),
            ("界界界", Damage::Regions(vec![Rect::new(0, 0, 6, 1)])),
        ] {
            let retained = present(text, damage).unwrap();
            let mut fresh = Buffer::empty(area);
            fresh.write_line(Rect::new(0, 0, 6, 1), &crate::text::Line::raw(text));
            assert_eq!(retained, fresh, "{text:?}");
        }
    }

    /// A presenter that keeps the frame it shows until it takes the next (a native window)
    /// shares each retired grid at commit: the grid is reused once it lets go, brought up to
    /// date with the regions painted since, instead of a new grid per frame.
    #[test]
    fn retired_grids_still_shown_are_reused_once_let_go() {
        let area = Rect::new(0, 0, 6, 2);
        let mut state = PresentationState::new(area);
        let mut shown: Option<PreparedPresentation> = None;
        let mut present = |state: &mut PresentationState, text: &'static str, damage: Damage| {
            let prepared = state.prepare(damage, |cx| {
                cx.write_line(LocalRect::new(0, 0, 6, 1), &crate::text::Line::raw(text));
            });
            let mut taken = None;
            state
                .present_prepared(prepared, |frame, _| {
                    taken = Some(frame.clone());
                    Ok::<(), ()>(())
                })
                .unwrap();
            // The presenter lets the last frame go only once it has the new one.
            shown = taken;
            let retained = state.retained_buffer().unwrap();
            let mut fresh = Buffer::empty(area);
            fresh.write_line(Rect::new(0, 0, 6, 1), &crate::text::Line::raw(text));
            assert_eq!(retained, &fresh, "{text:?}");
            retained.storage()
        };
        let row = || Damage::Regions(vec![Rect::new(0, 0, 6, 1)]);
        let first = present(&mut state, "abc", Damage::Full);
        let second = present(&mut state, "界x", row());
        assert_ne!(first, second, "the first grid was still shown");
        assert_eq!(
            present(&mut state, "de", row()),
            first,
            "reused once let go"
        );
        assert_eq!(present(&mut state, "界界界", row()), second);
        assert_eq!(present(&mut state, "q", Damage::Full), first);
        assert!(shown.is_some(), "the presenter holds the last frame");
    }

    /// Regions painted while a grid was lent accumulate, so it is brought up to date by
    /// copying them; moves after regions (or too many regions) make it stale anywhere.
    #[test]
    fn stale_spares_compose_painted_regions() {
        let region = |x| Rect::new(x, 0, 1, 1);
        let mut stale = Stale::Regions(vec![region(0)]);
        stale.then(&Stale::Regions(vec![region(1)]));
        assert!(matches!(&stale, Stale::Regions(regions) if regions == &[region(0), region(1)]));
        let mut moved = Stale::Moved {
            moves: vec![(Rect::new(0, 0, 4, 4), 1)],
            painted: vec![region(0)],
        };
        moved.then(&Stale::Regions(vec![region(2)]));
        assert!(
            matches!(&moved, Stale::Moved { painted, .. } if painted == &[region(0), region(2)])
        );
        moved.then(&Stale::Moved {
            moves: Vec::new(),
            painted: Vec::new(),
        });
        assert!(matches!(moved, Stale::Unknown));
        let mut many = Stale::Regions(vec![region(0); MAX_STALE_REGIONS]);
        many.then(&Stale::Regions(vec![region(1)]));
        assert!(matches!(many, Stale::Unknown));
    }

    #[test]
    fn sparse_overlays_charge_cells_bytes_and_preserve_previous_frame() {
        use std::sync::Arc;
        let state = PresentationState::new(Rect::new(0, 0, 4, 2));
        let mut prepared = state.prepare(Damage::Full, |_| {}).unwrap();
        let fragment = PreparedGridFragment::new(
            "content",
            Arc::new(Buffer::empty(Rect::new(0, 0, 1, 1))),
            GridTransform::new(Point::new(0, 0), 1000).unwrap(),
            vec![Rect::new(0, 0, 2, 1)],
        )
        .unwrap()
        .with_overlays(vec![
            PreparedGridOverlay::new(
                Arc::new(Buffer::empty(Rect::new(0, 0, 2, 1))),
                Rect::new(0, 0, 2, 1),
                false,
            )
            .unwrap(),
        ])
        .unwrap();
        let limits = PresentationLimits {
            max_cells: 100,
            max_entries: 100,
            max_bytes: 10_000,
        };
        prepared
            .set_grid_fragments(vec![fragment.clone()], limits)
            .unwrap();
        assert!(
            prepared
                .set_grid_fragments(
                    vec![fragment.clone()],
                    PresentationLimits {
                        max_cells: 10,
                        ..limits
                    }
                )
                .is_err()
        );
        assert!(
            prepared
                .set_grid_fragments(
                    vec![fragment],
                    PresentationLimits {
                        max_bytes: 1,
                        ..limits
                    }
                )
                .is_err()
        );
        assert_eq!(prepared.grid_fragments()[0].overlays().len(), 1);
        assert_eq!(
            prepared.grid_fragments()[0].overlays()[0].clip(),
            Rect::new(0, 0, 2, 1)
        );
    }

    #[test]
    fn local_grids_admit_atomically_and_commit_only_with_output() {
        use std::sync::Arc;
        let limits = PresentationLimits {
            max_cells: 100,
            max_entries: 100,
            max_bytes: 10_000,
        };
        let mut state = PresentationState::new(Rect::new(0, 0, 4, 2));
        let mut prepared = state.prepare(Damage::Full, |_| {}).unwrap();
        let fragment = PreparedGridFragment::new(
            "content",
            Arc::new(Buffer::empty(Rect::new(0, 0, 2, 1))),
            GridTransform::new(Point::new(1, 0), 500).unwrap(),
            vec![Rect::new(1, 0, 1, 1)],
        )
        .unwrap();
        prepared
            .set_grid_fragments(vec![fragment.clone()], limits)
            .unwrap();
        assert!(prepared.require_uniform_grid().is_err());
        assert!(
            prepared
                .set_grid_fragments(vec![fragment.clone(), fragment.clone()], limits)
                .is_err()
        );
        assert_eq!(prepared.grid_fragments().len(), 1);
        let outside = PreparedGridFragment::new(
            "outside",
            Arc::new(Buffer::empty(Rect::new(0, 0, 1, 1))),
            GridTransform::new(Point::new(0, 0), 1000).unwrap(),
            vec![Rect::new(4, 0, 1, 1)],
        )
        .unwrap();
        assert!(prepared.set_grid_fragments(vec![outside], limits).is_err());
        let overlap = PreparedGridFragment::new(
            "overlap",
            Arc::new(Buffer::empty(Rect::new(0, 0, 1, 1))),
            GridTransform::new(Point::new(0, 0), 1000).unwrap(),
            vec![Rect::new(1, 0, 1, 1)],
        )
        .unwrap();
        assert!(
            prepared
                .set_grid_fragments(vec![fragment.clone(), overlap], limits)
                .is_err()
        );
        let tiny = PresentationLimits {
            max_cells: 8,
            ..limits
        };
        assert!(prepared.set_grid_fragments(vec![fragment], tiny).is_err());
        assert_eq!(prepared.grid_fragments().len(), 1);
        assert!(
            state
                .present_prepared(Some(prepared.clone()), |_, _| Err::<(), _>("failed"))
                .is_err()
        );
        assert_eq!(state.grid_fragments(), []);
        state
            .present_prepared(Some(prepared), |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(state.grid_fragments().len(), 1);
        let replacement = state.prepare(Damage::Full, |_| {}).unwrap();
        assert!(replacement.require_uniform_grid().is_ok());
        assert!(
            state
                .present_prepared(Some(replacement), |_, _| Err::<(), _>("failed replacement"))
                .is_err()
        );
        assert_eq!(state.grid_fragments().len(), 1);
    }

    #[test]
    fn diagnostic_scope_restores_after_nested_unwind_and_disabled_skips_predicate() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let records = Rc::new(RefCell::new(Vec::with_capacity(4)));
        let sink = Rc::clone(&records);
        with_presentation_observer(
            10,
            move |record| sink.borrow_mut().push(record),
            || {
                let inner = Rc::clone(&records);
                let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    with_presentation_observer(
                        20,
                        move |record| inner.borrow_mut().push(record),
                        || {
                            PresentationPhase::Paint.measure(|| panic!("producer"), |()| true);
                        },
                    );
                }));
                assert!(panic.is_err());
                PresentationPhase::Configure
                    .measure(|| Err::<(), _>("rejected"), Result::is_ok)
                    .unwrap_err();
            },
        );
        PresentationPhase::Paint.measure(|| (), |()| panic!("disabled predicate"));
        let records = records.borrow();
        assert_eq!(records.len(), 2);
        assert_eq!((records[0].attempt, records[0].success), (20, false));
        assert_eq!((records[1].attempt, records[1].success), (10, false));
    }

    fn paint(cx: &mut PaintCx<'_, '_>, id: &str, symbol: &str) {
        cx.fill(LocalRect::new(0, 0, 2, 1), symbol, Style::new());
        cx.push_hit(HitRegion::new(id, Rect::new(0, 0, 2, 1)).focusable(true));
        cx.set_cursor(Point::new(1, 0), true);
    }

    #[test]
    fn metadata_availability_is_clipped_occluded_and_transactional() {
        let mut state = PresentationState::new(Rect::new(0, 0, 8, 4));
        let render = |cx: &mut PaintCx<'_, '_>| {
            cx.with_child(2, 1, LocalRect::new(0, 0, 3, 2), |cx| {
                cx.declare_metadata_availability(LocalRect::new(-1, -1, 8, 8), false, false);
            });
        };
        let prepared = state.prepare(Damage::Full, render).unwrap();
        assert_eq!(
            prepared.metadata_availability(),
            &[SurfaceMetadataAvailability {
                area: Rect::new(2, 1, 3, 2),
                selection: false,
                semantics: false,
            }]
        );
        assert_eq!(
            state.present_prepared(Some(prepared), |_, _| Err::<(), _>("failed")),
            Err("failed")
        );
        assert_eq!(state.metadata_availability(), []);
        state
            .present(Damage::Full, render, |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(state.metadata_availability().len(), 1);
        let hidden = state
            .prepare(Damage::Full, |cx| {
                render(cx);
                cx.occlude(LocalRect::new(2, 1, 3, 2));
            })
            .unwrap();
        assert_eq!(hidden.metadata_availability(), []);
        assert_eq!(
            state.present_prepared(Some(hidden), |_, _| Err::<(), _>("failed hide")),
            Err("failed hide")
        );
        assert_eq!(state.metadata_availability().len(), 1);
        state
            .present(
                Damage::Full,
                |cx| {
                    render(cx);
                    cx.occlude(LocalRect::new(2, 1, 3, 2));
                },
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        assert_eq!(state.metadata_availability(), []);
    }

    #[test]
    fn regional_coverage_filters_retained_selection_and_cursor_without_hiding_foreground() {
        use crate::selection::{SelectionFragment, SelectionScope};
        let area = Rect::new(0, 0, 12, 4);
        let popup = Rect::new(4, 1, 4, 1);
        let mut state = PresentationState::new(area);
        state
            .present(
                Damage::Full,
                |cx| {
                    cx.push_selection_scope(SelectionScope::new("background", area));
                    cx.push_selection_fragment(SelectionFragment::new(
                        "background",
                        "text",
                        popup,
                        0,
                        0..4,
                    ));
                    cx.push_selection_fragment(SelectionFragment::new(
                        "background",
                        "text",
                        Rect::new(0, 3, 4, 1),
                        1,
                        4..8,
                    ));
                    cx.set_cursor(Point::new(5, 1), true);
                },
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        let prepared = state
            .prepare(Damage::Regions(vec![popup]), |cx| {
                cx.occlude(LocalRect::terminal(popup));
                cx.push_selection_scope(SelectionScope::new("foreground", popup));
                cx.push_selection_fragment(SelectionFragment::new(
                    "foreground",
                    "option",
                    popup,
                    0,
                    0..4,
                ));
            })
            .unwrap();
        assert!(matches!(prepared.damage(), Damage::Regions(_)));
        assert_eq!(prepared.cursor(), None);
        let selection = prepared.selection();
        assert_eq!(selection.fragments().len(), 2);
        assert!(
            selection
                .fragments()
                .iter()
                .any(|fragment| fragment.content_id.as_str() == "option")
        );
        assert!(
            selection
                .fragments()
                .iter()
                .any(|fragment| fragment.source_range == (4..8))
        );
        assert!(
            selection
                .initiation_scope(Point::new(5, 1))
                .is_some_and(|scope| scope.id.as_str() == "foreground")
        );
        assert!(selection.initiation_scope(Point::new(0, 3)).is_none());
        // Foreground cursor requests take precedence over covered retained cursors.
        let with_cursor = state
            .prepare(Damage::Regions(vec![popup]), |cx| {
                cx.occlude(LocalRect::terminal(popup));
                cx.set_cursor(Point::new(6, 1), true);
            })
            .unwrap();
        assert_eq!(
            with_cursor.cursor(),
            Some(Cursor::visible(Point::new(6, 1)))
        );
    }

    /// Whether no image in `scene` shows inside `area`.
    fn images_clear_of(scene: &ImageScene, area: Rect) -> bool {
        scene
            .placements()
            .all(|image| image.clip.intersection(area).is_empty())
    }

    #[test]
    fn regional_occlusion_preserves_images_and_metadata_outside_coverage_transactionally() {
        use crate::image::{ImageFit, ImageKey, ImageLifecycle, ImagePixelFormat, ImagePlacement};
        use crate::semantic::SemanticRegion;
        let area = Rect::new(0, 0, 12, 6);
        let popup = Rect::new(4, 1, 4, 2);
        let source = ImagePlacement {
            key: ImageKey::new("background"),
            payload: ImagePayload::Pixels {
                bytes: vec![1, 2, 3].into(),
                width: 1,
                height: 1,
                format: ImagePixelFormat::Rgb8,
            },
            destination: area,
            clip: area,
            lifecycle: ImageLifecycle::Frame,
            fit: ImageFit::Stretch,
            allocation: None,
            z: 0,
        };
        let background = |cx: &mut PaintCx<'_, '_>| {
            cx.push_image(ImageContribution::Present(source.clone()));
            cx.push_hit(HitRegion::new("background", area).focusable(true));
            cx.push_semantic(SemanticRegion::new("background", area, "image"));
            cx.set_cursor(Point::new(1, 5), true);
        };
        let overlay = |cx: &mut PaintCx<'_, '_>| {
            cx.occlude(LocalRect::terminal(popup));
            cx.push_hit(HitRegion::new("overlay", popup).focusable(true));
        };
        let mut state = PresentationState::new(area);
        state
            .present(Damage::Full, background, |_, _| Ok::<_, ()>(()))
            .unwrap();
        let initial_cursor = state.cursor();
        let initial_scene = state.image_scene().clone();
        let prepared = state
            .prepare(Damage::Regions(vec![Rect::new(4, 1, 1, 1)]), overlay)
            .unwrap();
        assert!(matches!(prepared.damage(), Damage::Regions(_)));
        assert_eq!(prepared.cursor(), initial_cursor);
        assert!(images_clear_of(prepared.image_scene(), popup));
        assert!(
            prepared
                .semantics()
                .regions()
                .iter()
                .all(|region| region.area.intersection(popup).is_empty())
        );
        assert_eq!(
            state.present_prepared(Some(prepared), |_, _| Err::<(), _>("failed")),
            Err("failed")
        );
        assert_eq!(state.image_scene(), &initial_scene);
        // Failed output invalidates the text baseline; recover with a complete frame.
        state
            .present(Damage::Full, background, |_, _| Ok::<_, ()>(()))
            .unwrap();
        state
            .present(
                Damage::Regions(vec![popup]),
                overlay,
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        // A later unrelated regional update must not resurrect hidden image pixels.
        state
            .present(
                Damage::Regions(vec![Rect::new(0, 5, 1, 1)]),
                |_| {},
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        assert!(images_clear_of(state.image_scene(), popup));
        assert_eq!(state.cursor(), initial_cursor);
        // Moving an overlay repaints both the old exposed footprint and new coverage.
        let moved = Rect::new(7, 2, 4, 2);
        state
            .present(
                Damage::Regions(vec![popup, moved]),
                |cx| {
                    background(cx);
                    cx.occlude(LocalRect::terminal(moved));
                },
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        assert!(images_clear_of(state.image_scene(), moved));
        assert!(state.hits().hit_test(Point::new(4, 1)).is_some());
        assert!(state.hits().hit_test(Point::new(8, 2)).is_none());
    }

    #[test]
    fn occlusion_uses_scoped_projection_and_failed_output_preserves_images() {
        use crate::image::{ImageFit, ImageKey, ImageLifecycle, ImagePixelFormat, ImagePlacement};
        let source = ImagePlacement {
            key: ImageKey::new("persistent"),
            payload: ImagePayload::Pixels {
                bytes: vec![1, 2, 3].into(),
                width: 1,
                height: 1,
                format: ImagePixelFormat::Rgb8,
            },
            destination: Rect::new(0, 0, 8, 4),
            clip: Rect::new(0, 0, 8, 4),
            lifecycle: ImageLifecycle::Persistent,
            fit: ImageFit::Stretch,
            allocation: None,
            z: 0,
        };
        let mut state = PresentationState::new(Rect::new(0, 0, 8, 4));
        state
            .present(
                Damage::Full,
                |cx| {
                    cx.push_image(ImageContribution::Present(source.clone()));
                    cx.push_hit(
                        HitRegion::new("background", Rect::new(0, 0, 8, 4)).focusable(true),
                    );
                },
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        let render = |cx: &mut PaintCx<'_, '_>| {
            cx.push_hit(HitRegion::new("background", Rect::new(0, 0, 8, 4)).focusable(true));
            cx.with_child(2, 1, LocalRect::new(0, 0, 3, 2), |cx| {
                // Oversized local occlusion must use the child clip and origin.
                cx.occlude(LocalRect::new(-1, -1, 8, 8));
            });
        };
        let prepared = state.prepare(Damage::Full, render).unwrap();
        let expected = Rect::new(2, 1, 3, 2);
        assert_eq!(prepared.image_scene().placements().len(), 4);
        for image in prepared.image_scene().placements() {
            assert!(image.clip.intersection(expected).is_empty());
            assert_eq!(prepared.image_source(&image.key), Some(&source.key));
        }
        assert!(prepared.hits().hit_test(Point::new(2, 1)).is_none());
        assert!(prepared.hits().hit_test(Point::new(1, 1)).is_some());
        assert_eq!(
            state.present_prepared(Some(prepared), |_, _| Err::<(), _>("rejected")),
            Err("rejected")
        );
        assert_eq!(state.image_scene().get(&source.key), Some(&source));
        assert!(state.hits().hit_test(Point::new(2, 1)).is_some());
        let limits = PresentationLimits {
            max_cells: 32,
            max_entries: 2,
            max_bytes: 4096,
        };
        assert!(matches!(
            state.prepare_bounded(limits, Damage::Full, render),
            Err(PresentationLimitError::Entries)
        ));
        let staged = state.prepare(Damage::Full, render).unwrap();
        state
            .present_prepared(Some(staged), |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(
            state.image_scene().source_placements().next(),
            Some(&source)
        );
        state
            .present(Damage::Full, |_| {}, |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(state.image_scene().get(&source.key), Some(&source));
    }

    #[test]
    fn modal_commit_failure_nested_restore_and_invalidated_return_target() {
        use crate::event::{MouseButton, MouseEvent, MouseEventKind};
        use bmux_keyboard::{KeyCode, KeyStroke};
        let mut state = PresentationState::new(Rect::new(0, 0, 8, 3));
        let render = |cx: &mut PaintCx<'_, '_>, scopes: &[FocusScopeId], valid: bool| {
            cx.set_focus_scope(None);
            cx.push_hit(HitRegion::new("fallback", Rect::new(0, 0, 1, 1)).focusable(true));
            if valid {
                cx.push_hit(HitRegion::new("return", Rect::new(1, 0, 1, 1)).focusable(true));
            }
            for scope in scopes {
                cx.set_focus_scope(Some(scope.clone()));
                cx.push_hit(HitRegion::new(scope.clone(), Rect::new(3, 1, 2, 1)).focusable(true));
            }
            cx.push_selection_scope(crate::selection::SelectionScope::new(
                "selection",
                Rect::new(0, 0, 8, 3),
            ));
            cx.set_cursor(Point::new(3, 1), true);
        };
        state
            .present(
                Damage::Full,
                |cx| render(cx, &[], true),
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        assert!(state.set_focused(&FocusScopeId::new("return")));
        let outer = FocusScopeId::new("outer");
        let inner = FocusScopeId::new("inner");
        let outer_scope = std::slice::from_ref(&outer);
        let mut opening = state
            .prepare(Damage::Full, |cx| render(cx, outer_scope, true))
            .unwrap();
        assert!(opening.set_modal_scopes(outer_scope));
        let old_cursor = state.cursor();
        let old_selection = state.selection().clone();
        assert_eq!(
            state.present_prepared(Some(opening), |_, _| Err::<(), _>("failed")),
            Err("failed")
        );
        assert_eq!(state.focus().active(), Some(&FocusScopeId::new("return")));
        assert_eq!(state.modal_scopes().len(), 0);
        assert_eq!(state.cursor(), old_cursor);
        assert_eq!(state.selection(), &old_selection);
        let mut opening = state
            .prepare(Damage::Full, |cx| render(cx, outer_scope, true))
            .unwrap();
        assert!(opening.set_modal_scopes(outer_scope));
        state
            .present_prepared(Some(opening), |_, _| Ok::<_, ()>(()))
            .unwrap();
        let outside = MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(0, 0));
        assert!(state.hit_mouse(outside).is_none());
        assert!(state.hits().hit_mouse(outside).is_none());
        let mut nested = state
            .prepare(Damage::Full, |cx| {
                render(cx, &[outer.clone(), inner.clone()], true);
            })
            .unwrap();
        assert!(nested.set_modal_scopes(&[outer.clone(), inner.clone()]));
        state
            .present_prepared(Some(nested), |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(state.focus().active(), Some(&inner));
        state.handle_focus_key(KeyStroke::simple(KeyCode::Tab));
        assert_eq!(state.focus().active(), Some(&inner));
        let mut closing = state
            .prepare(Damage::Full, |cx| render(cx, outer_scope, true))
            .unwrap();
        assert!(closing.set_modal_scopes(outer_scope));
        assert_eq!(
            state.present_prepared(Some(closing), |_, _| Err::<(), _>("failed close")),
            Err("failed close")
        );
        assert_eq!(state.focus().active(), Some(&inner));
        assert_eq!(state.modal_scopes().len(), 2);
        let mut closing = state
            .prepare(Damage::Full, |cx| render(cx, outer_scope, true))
            .unwrap();
        assert!(closing.set_modal_scopes(outer_scope));
        state
            .present_prepared(Some(closing), |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(state.focus().active(), Some(&outer));
        let mut dismissed = state
            .prepare(Damage::Full, |cx| render(cx, &[], false))
            .unwrap();
        assert!(dismissed.set_modal_scopes(&[]));
        state
            .present_prepared(Some(dismissed), |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(state.focus().active(), Some(&FocusScopeId::new("fallback")));
        assert_eq!(state.modal_scopes().len(), 0);
    }

    #[test]
    fn empty_modal_scope_excludes_background_and_navigation() {
        use bmux_keyboard::{KeyCode, KeyStroke};
        let mut state = PresentationState::new(Rect::new(0, 0, 2, 1));
        let mut prepared = state
            .prepare(Damage::Full, |cx| {
                paint(cx, "background", "B");
            })
            .unwrap();
        assert!(prepared.set_modal_scopes(&[FocusScopeId::new("empty")]));
        state
            .present_prepared(Some(prepared), |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert!(state.focus().active().is_none());
        assert_eq!(
            state.handle_focus_key(KeyStroke::simple(KeyCode::Tab)),
            crate::focus::FocusKeyOutcome::Ignored
        );
        assert!(state.hits().hit_test(Point::new(0, 0)).is_none());
        assert!(state.cursor().is_none());
    }

    /// Repaired frames start from the spare grid brought up to date by the last frame's moves
    /// and paints, or from a copy of the committed cells while an observer still holds them:
    /// either way each shows the committed cells with its own operations painted over them.
    #[test]
    fn repaired_frames_show_their_operations_over_the_committed_cells() {
        let area = Rect::new(0, 0, 12, 5);
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        let limits = PresentationLimits {
            max_cells: 1024,
            max_entries: 1024,
            max_bytes: 1 << 20,
        };
        let mut state = PresentationState::new(area);
        // Frames an observer still holds, with the cells each was published with.
        let mut held: Vec<(Arc<PreparedPresentation>, Buffer)> = Vec::new();
        for frame in 0..2_000 {
            let ops = random_ops(&mut next, area, true);
            let mut expected = state
                .retained_buffer()
                .cloned()
                .unwrap_or_else(|| Buffer::empty(area));
            apply_ops(&mut PaintCx::new(&mut Frame::new(&mut expected)), &ops);
            let prepared = state
                .prepare_repaired_bounded(limits, |cx| apply_ops(cx, &ops))
                .unwrap();
            let published = state
                .present_prepared(Some(prepared), |prepared, _| {
                    Ok::<_, ()>(Arc::new(prepared.clone()))
                })
                .unwrap();
            match next(3) {
                0 => held.extend(published.map(|frame| {
                    let cells = frame.buffer().clone();
                    (frame, cells)
                })),
                1 => held.clear(),
                _ => {}
            }
            assert_eq!(
                state.retained_buffer(),
                Some(&expected),
                "frame {frame}: {ops:?}"
            );
            for (published, cells) in &held {
                assert_eq!(
                    published.buffer(),
                    cells,
                    "frame {frame}: later frames changed a published one"
                );
            }
        }
    }

    #[test]
    fn repaired_snapshot_keeps_unchanged_cells_and_failed_delivery_keeps_metadata() {
        let mut state = PresentationState::new(Rect::new(0, 0, 2, 1));
        state
            .present(
                Damage::Full,
                |cx| paint(cx, "old", "A"),
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        let staged = state
            .prepare_repaired_bounded(
                PresentationLimits {
                    max_cells: 2,
                    max_entries: 100,
                    max_bytes: 4096,
                },
                |cx| {
                    cx.write_line(LocalRect::new(1, 0, 1, 1), &crate::text::Line::raw("B"));
                },
            )
            .unwrap();
        assert_eq!(staged.buffer().cells().at(0).symbol, "A");
        assert_eq!(staged.buffer().cells().at(1).symbol, "B");
        assert_eq!(staged.hits().regions(), []);
        assert_eq!(
            state.present_prepared(Some(staged), |_, _| Err::<(), _>("host rejected")),
            Err("host rejected")
        );
        assert_eq!(state.hits().regions()[0].id.as_str(), "old");
    }

    #[test]
    fn full_replacement_discards_old_metadata_only_after_success() {
        use crate::selection::{SelectionScope, plain_text_fragments};
        use crate::semantic::SemanticRegion;
        let area = Rect::new(0, 0, 2, 1);
        let mut state = PresentationState::new(area);
        state
            .present(
                Damage::Full,
                |cx| {
                    paint(cx, "old", "A");
                    cx.push_selection_scope(SelectionScope::new("scope", area));
                    for fragment in plain_text_fragments("scope", "source", area, 0, "AA", 0, 2) {
                        cx.push_selection_fragment(fragment);
                    }
                    cx.push_semantic(SemanticRegion::new("old", area, "text"));
                    cx.declare_metadata_availability(LocalRect::new(0, 0, 2, 1), true, true);
                },
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        assert_ne!(state.selection.scopes().len(), 0);
        assert_ne!(state.semantics.regions().len(), 0);
        assert_ne!(state.metadata_availability().len(), 0);
        let empty = state.prepare(Damage::Full, |_| {}).unwrap();
        assert_eq!(empty.hits().regions().len(), 0);
        assert_eq!(empty.selection().scopes().len(), 0);
        assert_eq!(empty.semantics().regions().len(), 0);
        assert_eq!(empty.metadata_availability().len(), 0);
        assert!(
            state
                .present_prepared(Some(empty), |_, _| Err::<(), _>("rejected"))
                .is_err()
        );
        assert_eq!(state.hits().regions()[0].id.as_str(), "old");
        assert_ne!(state.selection.scopes().len(), 0);
        assert_ne!(state.semantics.regions().len(), 0);
        assert_ne!(state.metadata_availability().len(), 0);
        state
            .present(Damage::Full, |_| {}, |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(state.hits().regions().len(), 0);
        assert_eq!(state.selection.scopes().len(), 0);
        assert_eq!(state.semantics.regions().len(), 0);
        assert_eq!(state.metadata_availability().len(), 0);
    }

    #[test]
    fn prepared_source_text_commits_only_after_successful_delivery() {
        use crate::selection::{SelectionScope, plain_text_fragments};
        let mut state = PresentationState::new(Rect::new(0, 0, 2, 1));
        let mut prepared = state
            .prepare(Damage::Full, |cx| {
                cx.push_selection_scope(SelectionScope::new("scope", Rect::new(0, 0, 2, 1)));
                for fragment in
                    plain_text_fragments("scope", "source", Rect::new(0, 0, 2, 1), 0, "界", 0, 1)
                {
                    cx.push_selection_fragment(fragment);
                }
            })
            .unwrap();
        assert!(
            prepared
                .set_selection_text(SelectionText::from([("source".into(), "x".to_owned())]))
                .is_err()
        );
        prepared
            .set_selection_text(SelectionText::from([("source".into(), "界".to_owned())]))
            .unwrap();
        assert_eq!(
            prepared.selection_text()[&crate::selection::SelectionContentId::new("source")],
            "界"
        );
        assert!(
            state
                .present_prepared(Some(prepared.clone()), |_, _| Err::<(), _>("failed"))
                .is_err()
        );
        assert!(state.selection_text.is_none());
        state
            .present_prepared(Some(prepared), |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(state.selection_text.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn projected_metadata_commits_atomically_and_rejects_missing_bounds() {
        use crate::semantic::{ProjectedBounds, SemanticRegion};
        let limits = PresentationLimits {
            max_cells: 4096,
            max_entries: 4096,
            max_bytes: 1_048_576,
        };
        let mut state = PresentationState::new(Rect::new(0, 0, 8, 2));
        let bounds = ProjectedBounds::new(
            Rect::new(0, 0, 2, 1),
            GridTransform::new(Point::new(1, 0), 1375).unwrap(),
        )
        .unwrap();
        let mut prepared = state
            .prepare(Damage::Full, |cx| {
                cx.push_semantic(SemanticRegion::new("label", bounds.cell_cover(), "text"));
            })
            .unwrap();
        let metadata = ProjectedMetadata {
            selection: std::collections::BTreeMap::default(),
            semantics: [("label".into(), bounds)].into(),
        };
        prepared
            .set_projected_metadata(metadata.clone(), limits)
            .unwrap();
        assert!(
            prepared
                .set_projected_metadata(ProjectedMetadata::default(), limits)
                .is_err()
        );
        assert_eq!(prepared.projected_metadata(), Some(&metadata));
        assert!(
            state
                .present_prepared(Some(prepared.clone()), |_, _| Err::<(), _>("failed"))
                .is_err()
        );
        assert!(state.projected_metadata.is_none());
        state
            .present_prepared(Some(prepared), |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(state.projected_metadata.as_deref(), Some(&metadata));
        let next = state
            .prepare(Damage::Regions(vec![Rect::new(0, 0, 1, 1)]), |_| {})
            .unwrap();
        assert!(matches!(next.damage(), Damage::Full));
        assert!(next.projected_metadata().is_none());
    }

    #[test]
    fn transformed_ime_cursor_keeps_fractional_bounds_and_rejects_occlusion() {
        use std::sync::Arc;
        let limits = PresentationLimits {
            max_cells: 4096,
            max_entries: 4096,
            max_bytes: 1_048_576,
        };
        for scale in [875, 1375] {
            let state = PresentationState::new(Rect::new(0, 0, 8, 4));
            let mut prepared = state.prepare(Damage::Full, |_| {}).unwrap();
            let transform = GridTransform::new(Point::new(1, 1), scale).unwrap();
            let bounds =
                crate::semantic::ProjectedBounds::new(Rect::new(1, 0, 1, 1), transform).unwrap();
            let grid = PreparedGridFragment::new(
                "text",
                Arc::new(Buffer::empty(Rect::new(0, 0, 2, 1))),
                transform,
                vec![Rect::new(1, 1, 4, 2)],
            )
            .unwrap()
            .with_cursor(Cursor::visible(Point::new(1, 0)))
            .unwrap();
            prepared.set_grid_fragments(vec![grid], limits).unwrap();
            assert_eq!(prepared.ime_cursor_bounds(), Some(bounds));
            let unfocused = PreparedGridFragment::new(
                "text",
                Arc::new(Buffer::empty(Rect::new(0, 0, 2, 1))),
                transform,
                vec![Rect::new(1, 1, 4, 2)],
            )
            .unwrap();
            prepared
                .set_grid_fragments(vec![unfocused], limits)
                .unwrap();
            assert_eq!(prepared.ime_cursor_bounds(), None);
            let hidden = PreparedGridFragment::new(
                "text",
                Arc::new(Buffer::empty(Rect::new(0, 0, 2, 1))),
                transform,
                vec![Rect::new(1, 1, 1, 1)],
            )
            .unwrap()
            .with_cursor(Cursor::visible(Point::new(1, 0)))
            .unwrap();
            prepared.set_grid_fragments(vec![hidden], limits).unwrap();
            assert_eq!(prepared.ime_cursor_bounds(), None);
        }
    }

    #[test]
    fn preparation_is_owned_and_does_not_commit() {
        let state = PresentationState::new(Rect::new(0, 0, 2, 1));
        let prepared = state
            .prepare(Damage::Full, |cx| paint(cx, "staged", "A"))
            .unwrap();
        assert_eq!(state.hits().regions(), []);
        assert!(state.retained_buffer().is_none());
        drop(state);
        assert_eq!(prepared.buffer().cells().at(0).symbol, "A");
        assert_eq!(prepared.hits().regions()[0].id.as_str(), "staged");
        assert_eq!(prepared.focus().active().unwrap().as_str(), "staged");
    }

    #[test]
    fn failed_backend_preserves_interactions_and_retry_repairs_cells() {
        let mut state = PresentationState::new(Rect::new(0, 0, 2, 1));
        state
            .present(
                Damage::Full,
                |cx| paint(cx, "committed", "A"),
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        let failed = state.present(
            Damage::Full,
            |cx| paint(cx, "speculative", "B"),
            |prepared, previous| {
                assert_eq!(prepared.buffer().cells().at(0).symbol, "B");
                assert!(previous.is_some());
                Err::<(), _>("output failed")
            },
        );
        assert_eq!(failed, Err("output failed"));
        assert_eq!(state.hits().regions()[0].id.as_str(), "committed");
        assert_eq!(state.focus().active().unwrap().as_str(), "committed");
        assert!(state.retained_buffer().is_none());
        state
            .present(
                Damage::None,
                |cx| paint(cx, "repaired", "C"),
                |prepared, previous| {
                    assert_eq!(prepared.damage(), &Damage::Full);
                    assert!(previous.is_none());
                    Ok::<_, ()>(())
                },
            )
            .unwrap();
        assert_eq!(state.hits().regions()[0].id.as_str(), "repaired");
    }

    #[test]
    fn terminal_and_neutral_backend_receive_identical_regional_composition() {
        let area = Rect::new(0, 0, 2, 1);
        let mut terminal = crate::terminal::Terminal::new(Vec::new(), area);
        let mut state = PresentationState::new(area);
        terminal.draw(|cx| paint(cx, "initial", "A")).unwrap();
        state
            .present(
                Damage::Full,
                |cx| paint(cx, "initial", "A"),
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        let render = |cx: &mut PaintCx<'_, '_>| {
            cx.fill(LocalRect::new(0, 0, 1, 1), "B", Style::new());
            cx.push_hit(HitRegion::new("replacement", Rect::new(0, 0, 1, 1)));
        };
        let damage = Damage::Regions(vec![Rect::new(0, 0, 1, 1)]);
        let prepared = state.prepare(damage.clone(), render).unwrap();
        terminal.draw_damage(damage, render).unwrap();
        assert_eq!(terminal.retained_buffer(), Some(prepared.buffer()));
        assert_eq!(terminal.hits(), prepared.hits());
        assert_eq!(terminal.cursor(), prepared.cursor());
        assert_eq!(terminal.focus(), prepared.focus());
        assert_eq!(terminal.image_scene(), prepared.image_scene());
        assert_eq!(terminal.selection(), prepared.selection());
        assert_eq!(terminal.semantics(), prepared.semantics());
    }

    #[test]
    fn no_damage_does_not_render_or_output_after_commit() {
        let mut state = PresentationState::new(Rect::new(0, 0, 2, 1));
        state
            .present(Damage::Full, |_| {}, |_, _| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(
            state.present::<(), ()>(Damage::None, |_| panic!("render"), |_, _| panic!("output")),
            Ok(None)
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn output_primitives_support_transport_round_trips() {
        fn assert_transport<T: serde::Serialize + serde::de::DeserializeOwned>() {}
        assert_transport::<Buffer>();
        assert_transport::<Cursor>();
        assert_transport::<HitMap>();
        assert_transport::<FocusTrap>();
        assert_transport::<SelectionScene>();
        assert_transport::<SemanticScene>();
        assert_transport::<ImageScene>();
        assert_transport::<ImageSceneDelta>();
        assert_transport::<Damage>();
    }

    #[test]
    fn accessibility_payload_participates_in_prepared_admission() {
        use crate::semantic::{SemanticAccessibility, SemanticAction, SemanticRegion};
        let state = PresentationState::new(Rect::new(0, 0, 2, 1));
        let prepared = state
            .prepare(Damage::Full, |cx| {
                let mut region = SemanticRegion::new("a", Rect::new(0, 0, 1, 1), "label");
                region.accessibility = Some(SemanticAccessibility {
                    label: Some("x".repeat(128)),
                    description: Some("description".into()),
                    text: Some("text".into()),
                    actions: vec![SemanticAction::Focus, SemanticAction::Activate],
                    ..SemanticAccessibility::default()
                });
                cx.push_semantic(region);
            })
            .unwrap();
        assert_eq!(
            prepared.semantics().regions()[0]
                .accessibility
                .as_ref()
                .unwrap()
                .label
                .as_ref()
                .unwrap()
                .len(),
            128
        );
        assert_eq!(
            prepared.validate_limits(PresentationLimits {
                max_cells: 2,
                max_entries: 10,
                max_bytes: 64,
            }),
            Err(PresentationLimitError::Bytes)
        );
        assert_eq!(
            prepared.validate_limits(PresentationLimits {
                max_cells: 2,
                max_entries: 1,
                max_bytes: 1024,
            }),
            Err(PresentationLimitError::Entries)
        );
    }

    #[test]
    fn bounded_cell_admission_precedes_rendering() {
        let state = PresentationState::new(Rect::new(0, 0, 2, 1));
        let limits = PresentationLimits {
            max_cells: 1,
            max_entries: 10,
            max_bytes: 100,
        };
        assert_eq!(
            state.prepare_bounded(limits, Damage::Full, |_| panic!("render")),
            Err(PresentationLimitError::Cells)
        );
    }

    #[test]
    fn bounded_scene_admission_precedes_output_and_preserves_authority() {
        let mut state = PresentationState::new(Rect::new(0, 0, 2, 1));
        state
            .present(
                Damage::Full,
                |cx| paint(cx, "committed", "A"),
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        for (max_entries, max_bytes, expected) in [
            (0, 100, PresentationLimitError::Entries),
            (10, 1, PresentationLimitError::Bytes),
        ] {
            let limits = PresentationLimits {
                max_cells: 2,
                max_entries,
                max_bytes,
            };
            let result = state.present_bounded::<(), ()>(
                limits,
                Damage::Full,
                |cx| paint(cx, "speculative", "B"),
                |_, _| panic!("output"),
            );
            assert!(matches!(result, Err(PresentationError::Limit(error)) if error == expected));
            assert_eq!(state.hits().regions()[0].id.as_str(), "committed");
            assert_eq!(state.retained_buffer().unwrap().cells().at(0).symbol, "A");
        }
        let limits = PresentationLimits {
            max_cells: 2,
            max_entries: 10,
            max_bytes: 100,
        };
        assert!(matches!(
            state.present_bounded(
                limits,
                Damage::Full,
                |cx| paint(cx, "speculative", "B"),
                |_, _| Err::<(), _>("failed")
            ),
            Err(PresentationError::Output("failed"))
        ));
        assert!(state.retained_buffer().is_none());
        assert_eq!(state.hits().regions()[0].id.as_str(), "committed");
    }
}
