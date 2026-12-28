//! Window-lifetime AccessKit bridge for committed retained semantics.
//!
//! Only explicit visible semantic text is exported, never terminal history. The
//! host must commit after successful presentation and invalidate on resize/loss.
//! Actions are bounded, generation-fenced intents, not application mutations.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use accesskit::{
    Action, ActionHandler, ActionRequest, ActivationHandler, DeactivationHandler, Node, NodeId,
    Role, TreeId, TreeInfo, TreeUpdate,
};
use bmux_tui::geometry::Rect;
use bmux_tui::semantic::{SemanticAction, SemanticScene};

const ROOT: NodeId = NodeId(0);
const MAX_REGIONS: usize = 4096;
const MAX_TEXT_BYTES: usize = 1_048_576;
const MAX_ACTIONS: usize = 64;

/// Mapping from committed presentation cells to physical window pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AccessibilityGeometry {
    /// Committed visible cell clip, not execution-grid dimensions.
    pub clip: Rect,
    pub origin_x: f64,
    pub origin_y: f64,
    pub cell_width: f64,
    pub cell_height: f64,
}

/// Intent to route through existing interaction handling after revision checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessibilityAction {
    pub generation: u64,
    pub semantic_id: String,
    pub action: SemanticAction,
}

/// Rejection is explicit; rejected updates leave the previous tree intact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessibilityError {
    InvalidGeometry,
    StaleGeneration,
    DuplicateIdentity,
    BudgetExceeded,
    ActionQueueOverflow,
}

struct Target {
    id: String,
    actions: Vec<SemanticAction>,
}

/// What the last accepted commit described; the platform tree is built from it.
#[derive(PartialEq)]
struct Committed {
    scene: SemanticScene,
    projected: Option<BTreeMap<String, bmux_tui::semantic::ProjectedBounds>>,
    geometry: AccessibilityGeometry,
}

struct State {
    generation: u64,
    next_id: u64,
    targets: BTreeMap<NodeId, Target>,
    tree: TreeUpdate,
    /// The committed semantics changed since `tree` was built. The tree is built only when an
    /// assistive technology asks for it (the adapter is active), not for every frame.
    tree_stale: bool,
    committed: Option<Committed>,
    queue: VecDeque<AccessibilityAction>,
    overflow: bool,
}

fn empty_tree() -> TreeUpdate {
    TreeUpdate {
        nodes: vec![(ROOT, Node::new(Role::Window))],
        tree: Some(TreeInfo::new(ROOT)),
        tree_id: TreeId::ROOT,
        focus: ROOT,
    }
}

/// The state, recovering one a panic left poisoned as invalidated (no authority survives it).
fn lock_state(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|poisoned| {
        state.clear_poison();
        let mut state = poisoned.into_inner();
        state.invalidate();
        state
    })
}

/// Where a scene's regions are, in root cells.
#[derive(Clone, Copy, Debug)]
pub enum Projection<'a> {
    /// Where the cells are: each region has bounds, which its own cells cover.
    Cells(&'a BTreeMap<String, bmux_tui::semantic::ProjectedBounds>),
    /// Where an effect shows them, which is not where their cells are. Regions without
    /// bounds are not visible.
    Shown(&'a BTreeMap<String, bmux_tui::semantic::ProjectedBounds>),
}

impl<'a> Projection<'a> {
    const fn bounds(self) -> &'a BTreeMap<String, bmux_tui::semantic::ProjectedBounds> {
        match self {
            Self::Cells(bounds) | Self::Shown(bounds) => bounds,
        }
    }

    fn fits(self, scene: &SemanticScene, cell: [f64; 2]) -> bool {
        match self {
            Self::Cells(bounds) => {
                bounds.len() == scene.regions().len()
                    && scene.regions().iter().all(|region| {
                        bounds.get(&region.id).is_some_and(|bounds| {
                            bounds.pixel_cover(cell).is_some() && bounds.cell_cover() == region.area
                        })
                    })
            }
            Self::Shown(bounds) => bounds
                .values()
                .all(|bounds| bounds.pixel_cover(cell).is_some()),
        }
    }
}

/// A region's bounds in committed root cells, clipped to the visible clip; `None` when it is
/// not visible.
fn region_bounds(
    region: &bmux_tui::semantic::SemanticRegion,
    projected: Option<&BTreeMap<String, bmux_tui::semantic::ProjectedBounds>>,
    clip: Rect,
) -> Result<Option<bmux_tui::semantic::ProjectedBounds>, AccessibilityError> {
    let bounds = if let Some(projected) = projected {
        projected.get(&region.id).copied()
    } else {
        bmux_tui::semantic::ProjectedBounds::new(
            region.area,
            bmux_tui::grid_fragment::GridTransform::new(bmux_tui::geometry::Point::new(0, 0), 1000)
                .ok_or(AccessibilityError::InvalidGeometry)?,
        )
    };
    Ok(bounds.and_then(|bounds| bounds.clipped(clip)))
}

/// A region's physical pixel edges.
fn region_pixels(
    bounds: bmux_tui::semantic::ProjectedBounds,
    g: AccessibilityGeometry,
) -> [f64; 4] {
    [
        g.origin_x + bounds.min[0] * g.cell_width,
        g.origin_y + bounds.min[1] * g.cell_height,
        g.origin_x + bounds.max[0] * g.cell_width,
        g.origin_y + bounds.max[1] * g.cell_height,
    ]
}

impl State {
    fn new() -> Self {
        Self {
            generation: 0,
            next_id: 1,
            targets: BTreeMap::new(),
            tree: empty_tree(),
            tree_stale: false,
            committed: None,
            queue: VecDeque::new(),
            overflow: false,
        }
    }

    #[cfg(test)]
    fn commit(
        &mut self,
        generation: u64,
        scene: &SemanticScene,
        geometry: AccessibilityGeometry,
    ) -> Result<bool, AccessibilityError> {
        self.commit_projected(generation, scene, None, geometry)
    }

    /// Accept a committed frame's semantics. Every check runs here, so a rejected update
    /// leaves the previous tree intact; building the tree waits until it is asked for.
    /// Returns whether the semantics changed: an unchanged frame only advances the generation
    /// (its tree, node identities included, describes the new frame exactly).
    fn commit_projected(
        &mut self,
        generation: u64,
        scene: &SemanticScene,
        projected: Option<Projection<'_>>,
        geometry: AccessibilityGeometry,
    ) -> Result<bool, AccessibilityError> {
        if generation <= self.generation {
            return Err(AccessibilityError::StaleGeneration);
        }
        let g = geometry;
        if ![g.origin_x, g.origin_y, g.cell_width, g.cell_height]
            .iter()
            .all(|v| v.is_finite())
            || g.cell_width <= 0.0
            || g.cell_height <= 0.0
        {
            return Err(AccessibilityError::InvalidGeometry);
        }
        let right = g.origin_x + (f64::from(g.clip.x) + f64::from(g.clip.width)) * g.cell_width;
        let bottom = g.origin_y + (f64::from(g.clip.y) + f64::from(g.clip.height)) * g.cell_height;
        if !right.is_finite() || !bottom.is_finite() {
            return Err(AccessibilityError::InvalidGeometry);
        }
        if scene.regions().len() > MAX_REGIONS {
            return Err(AccessibilityError::BudgetExceeded);
        }
        if projected.is_some_and(|projected| !projected.fits(scene, [g.cell_width, g.cell_height]))
        {
            return Err(AccessibilityError::InvalidGeometry);
        }
        let projected = projected.map(Projection::bounds);
        let mut bytes = 0usize;
        let mut seen = BTreeMap::new();
        for region in scene.regions() {
            bytes = bytes
                .saturating_add(region.id.len())
                .saturating_add(region.role.len());
            if let Some(a) = &region.accessibility {
                for text in [&a.label, &a.description, &a.text].into_iter().flatten() {
                    bytes = bytes.saturating_add(text.len());
                }
                if a.actions.len() > 3 {
                    return Err(AccessibilityError::BudgetExceeded);
                }
            }
            if seen.insert(&region.id, ()).is_some() {
                return Err(AccessibilityError::DuplicateIdentity);
            }
            if let Some(bounds) = region_bounds(region, projected, g.clip)?
                && !region_pixels(bounds, g).iter().all(|edge| edge.is_finite())
            {
                return Err(AccessibilityError::InvalidGeometry);
            }
        }
        if bytes > MAX_TEXT_BYTES {
            return Err(AccessibilityError::BudgetExceeded);
        }
        // Node identities are never recycled; every commit must leave room for its own.
        if u64::try_from(scene.regions().len())
            .ok()
            .and_then(|regions| self.next_id.checked_add(regions))
            .is_none()
        {
            return Err(AccessibilityError::BudgetExceeded);
        }
        self.generation = generation;
        self.queue.clear();
        self.overflow = false;
        let unchanged = self.committed.as_ref().is_some_and(|committed| {
            committed.geometry == geometry
                && committed.projected.as_ref() == projected
                && committed.scene == *scene
        });
        if unchanged {
            return Ok(false);
        }
        self.committed = Some(Committed {
            scene: scene.clone(),
            projected: projected.cloned(),
            geometry,
        });
        self.targets.clear();
        self.tree_stale = true;
        Ok(true)
    }

    /// The platform tree of the committed semantics, built now if they changed since.
    fn tree(&mut self) -> &TreeUpdate {
        if self.tree_stale {
            self.build_tree();
        }
        &self.tree
    }

    fn build_tree(&mut self) {
        self.tree_stale = false;
        let Some(committed) = &self.committed else {
            self.tree = empty_tree();
            self.targets.clear();
            return;
        };
        let g = committed.geometry;
        let projected = committed.projected.as_ref();
        let mut nodes = Vec::new();
        let mut children = Vec::new();
        let mut targets = BTreeMap::new();
        let mut next_id = self.next_id;
        let mut focus = ROOT;
        for region in committed.scene.regions() {
            // Checked when committed.
            let Ok(Some(bounds)) = region_bounds(region, projected, g.clip) else {
                continue;
            };
            // Never recycle a platform node ID across trees: delayed OS actions
            // for an old tree must not acquire the newest frame's authority.
            let id = NodeId(next_id);
            next_id = next_id.saturating_add(1);
            let mut node = Node::new(match region.role.as_str() {
                "button" => Role::Button,
                "text" | "label" => Role::Label,
                "textbox" | "text_input" => Role::TextInput,
                "tab" => Role::Tab,
                "terminal" => Role::Terminal,
                _ => Role::GenericContainer,
            });
            let pixels = region_pixels(bounds, g);
            node.set_bounds(accesskit::Rect::new(
                pixels[0], pixels[1], pixels[2], pixels[3],
            ));
            if let Some(a) = &region.accessibility {
                if !a.sensitive {
                    if let Some(label) = &a.label {
                        node.set_label(label.clone());
                    }
                    if let Some(description) = &a.description {
                        node.set_description(description.clone());
                    }
                    if let Some(text) = &a.text {
                        node.set_value(text.clone());
                    }
                }
                if a.disabled {
                    node.set_disabled();
                }
                if let Some(selected) = a.selected {
                    node.set_selected(selected);
                }
                if !a.disabled {
                    for action in &a.actions {
                        node.add_action(to_accesskit(*action));
                    }
                    if a.focused {
                        focus = id;
                    }
                    targets.insert(
                        id,
                        Target {
                            id: region.id.clone(),
                            actions: a.actions.clone(),
                        },
                    );
                }
            }
            children.push(id);
            nodes.push((id, node));
        }
        let mut root = Node::new(Role::Window);
        root.set_children(children);
        nodes.push((ROOT, root));
        self.tree = TreeUpdate {
            nodes,
            tree: Some(TreeInfo::new(ROOT)),
            tree_id: TreeId::ROOT,
            focus,
        };
        self.next_id = next_id;
        self.targets = targets;
    }

    fn invalidate(&mut self) {
        self.tree = empty_tree();
        self.tree_stale = false;
        self.committed = None;
        self.targets.clear();
        self.queue.clear();
        self.overflow = false;
    }

    fn action(&mut self, request: ActionRequest) {
        if request.target_tree != TreeId::ROOT {
            return;
        }
        let action = match request.action {
            Action::Focus => SemanticAction::Focus,
            Action::Click => SemanticAction::Activate,
            Action::ShowContextMenu => SemanticAction::ShowContextMenu,
            _ => return,
        };
        // Targets of a tree not built yet were never shown to the platform.
        if self.tree_stale {
            return;
        }
        let Some(target) = self.targets.get(&request.target_node) else {
            return;
        };
        if !target.actions.contains(&action) {
            return;
        }
        if self.queue.len() == MAX_ACTIONS {
            self.overflow = true;
            return;
        }
        self.queue.push_back(AccessibilityAction {
            generation: self.generation,
            semantic_id: target.id.clone(),
            action,
        });
    }
}

fn to_accesskit(action: SemanticAction) -> Action {
    match action {
        SemanticAction::Focus => Action::Focus,
        SemanticAction::Activate => Action::Click,
        SemanticAction::ShowContextMenu => Action::ShowContextMenu,
    }
}

struct Activation(Arc<Mutex<State>>);
impl ActivationHandler for Activation {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        Some(lock_state(&self.0).tree().clone())
    }
}
struct Actions {
    state: Arc<Mutex<State>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}
impl ActionHandler for Actions {
    fn do_action(&mut self, request: ActionRequest) {
        lock_state(&self.state).action(request);
        (self.wake)();
    }
}
struct Deactivation;
impl DeactivationHandler for Deactivation {
    fn deactivate_accessibility(&mut self) {}
}

/// Private third-party bridge. Must be dropped before its window.
pub(crate) struct AccessibilityAdapter {
    adapter: accesskit_winit::Adapter,
    state: Arc<Mutex<State>>,
}

impl AccessibilityAdapter {
    /// Construct on the event-loop thread before the window is first shown.
    pub(crate) fn new(
        event_loop: &winit::event_loop::ActiveEventLoop,
        window: &winit::window::Window,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let state = Arc::new(Mutex::new(State::new()));
        let adapter = accesskit_winit::Adapter::with_direct_handlers(
            event_loop,
            window,
            Activation(state.clone()),
            Actions {
                state: state.clone(),
                wake,
            },
            Deactivation,
        );
        Self { adapter, state }
    }

    pub(crate) fn process_event(
        &mut self,
        window: &winit::window::Window,
        event: &winit::event::WindowEvent,
    ) {
        self.adapter.process_event(window, event);
    }

    /// Give an active assistive technology the current tree (built only now, and only then).
    fn update_platform(&mut self) {
        let state = &self.state;
        self.adapter
            .update_if_active(|| lock_state(state).tree().clone());
    }

    pub(crate) fn commit(
        &mut self,
        generation: u64,
        scene: &SemanticScene,
        geometry: AccessibilityGeometry,
    ) -> Result<(), AccessibilityError> {
        self.commit_projected(generation, scene, geometry, None)
    }

    pub(crate) fn commit_projected(
        &mut self,
        generation: u64,
        scene: &SemanticScene,
        geometry: AccessibilityGeometry,
        projected: Option<Projection<'_>>,
    ) -> Result<(), AccessibilityError> {
        let committed =
            lock_state(&self.state).commit_projected(generation, scene, projected, geometry);
        match committed {
            // Unchanged semantics: the platform already has this tree.
            Ok(false) => Ok(()),
            Ok(true) => {
                self.update_platform();
                Ok(())
            }
            Err(error) => {
                lock_state(&self.state).invalidate();
                self.update_platform();
                Err(error)
            }
        }
    }

    /// Clear authority on surface loss or uncommitted geometry change.
    pub(crate) fn invalidate(&mut self) {
        lock_state(&self.state).invalidate();
        self.update_platform();
    }

    pub(crate) fn take_actions(&mut self) -> Result<Vec<AccessibilityAction>, AccessibilityError> {
        let mut state = lock_state(&self.state);
        if state.overflow {
            state.queue.clear();
            state.overflow = false;
            return Err(AccessibilityError::ActionQueueOverflow);
        }
        Ok(state.queue.drain(..).collect())
    }
}

impl Drop for AccessibilityAdapter {
    fn drop(&mut self) {
        // Revoke callback authority before the platform adapter tears down its
        // async accessibility service and releases its shared state handles.
        lock_state(&self.state).invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::semantic::{SemanticAccessibility, SemanticRegion};

    fn geometry() -> AccessibilityGeometry {
        AccessibilityGeometry {
            clip: Rect::new(2, 1, 8, 4),
            origin_x: 3.0,
            origin_y: 5.0,
            cell_width: 8.0,
            cell_height: 16.0,
        }
    }

    fn scene(sensitive: bool) -> SemanticScene {
        let mut scene = SemanticScene::new();
        let mut region = SemanticRegion::new("stable", Rect::new(0, 0, 5, 3), "button");
        region.accessibility = Some(SemanticAccessibility {
            label: Some("private name".into()),
            description: Some("private description".into()),
            text: Some("private text".into()),
            sensitive,
            focused: true,
            actions: vec![SemanticAction::Activate],
            ..Default::default()
        });
        scene.push(region);
        scene.push(SemanticRegion::new(
            "offscreen",
            Rect::new(30, 30, 4, 2),
            "button",
        ));
        scene
    }

    fn click(id: NodeId) -> ActionRequest {
        ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: id,
            data: None,
        }
    }

    #[test]
    fn actions_for_another_tree_do_not_target_root_nodes() {
        let mut state = State::new();
        state.commit(1, &scene(false), geometry()).unwrap();
        assert_eq!(state.tree().tree_id, TreeId::ROOT);
        let id = state.tree().nodes[0].0;
        let mut request = click(id);
        request.target_tree = TreeId(accesskit::Uuid::from_u128(1));
        state.action(request);
        assert_eq!(state.queue.len(), 0);
        state.action(click(id));
        assert_eq!(state.queue.len(), 1);
    }

    #[test]
    fn projection_clips_using_committed_physical_geometry() {
        let mut state = State::new();
        state.commit(1, &scene(false), geometry()).unwrap();
        assert_eq!(state.tree().nodes.len(), 2);
        let node = &state.tree().nodes[0].1;
        assert_eq!(
            node.bounds(),
            Some(accesskit::Rect::new(19.0, 21.0, 43.0, 53.0))
        );
        assert_eq!(node.label(), Some("private name"));
        assert_ne!(state.tree().focus, ROOT);
    }

    #[test]
    fn projected_semantics_preserve_fractional_physical_edges_and_failure_state() {
        use bmux_tui::{
            geometry::Point, grid_fragment::GridTransform, presentation::ProjectedMetadata,
            semantic::ProjectedBounds,
        };
        for scale in [875, 1375] {
            let mut state = State::new();
            let mut scene = SemanticScene::new();
            let bounds = ProjectedBounds::new(
                Rect::new(1, 0, 2, 1),
                GridTransform::new(Point::new(2, 1), scale).unwrap(),
            )
            .unwrap();
            scene.push(SemanticRegion::new(
                "fractional",
                bounds.cell_cover(),
                "label",
            ));
            let metadata = ProjectedMetadata {
                selection: BTreeMap::new(),
                semantics: [("fractional".into(), bounds)].into(),
            };
            let geometry = AccessibilityGeometry {
                clip: Rect::new(0, 0, 16, 4),
                origin_x: 3.0,
                origin_y: 5.0,
                cell_width: 10.5,
                cell_height: 18.0,
            };
            state
                .commit_projected(
                    1,
                    &scene,
                    Some(Projection::Cells(&metadata.semantics)),
                    geometry,
                )
                .unwrap();
            assert_eq!(
                state.tree().nodes[0].1.bounds(),
                Some(accesskit::Rect::new(
                    3.0 + bounds.min[0] * 10.5,
                    5.0 + bounds.min[1] * 18.0,
                    3.0 + bounds.max[0] * 10.5,
                    5.0 + bounds.max[1] * 18.0,
                ))
            );
            let committed_bounds = state.tree().nodes[0].1.bounds();
            assert_eq!(
                state.commit_projected(
                    2,
                    &scene,
                    Some(Projection::Cells(&BTreeMap::new())),
                    geometry
                ),
                Err(AccessibilityError::InvalidGeometry)
            );
            assert_eq!(state.generation, 1);
            assert_eq!(state.tree().nodes[0].1.bounds(), committed_bounds);
        }
    }

    #[test]
    fn regions_shown_elsewhere_than_their_cells_are_found_there() {
        let mut state = State::new();
        let mut scene = SemanticScene::new();
        for id in ["bent", "outside"] {
            scene.push(SemanticRegion::new(id, Rect::new(1, 0, 2, 1), "label"));
        }
        let bounds = bmux_tui::semantic::ProjectedBounds {
            min: [2.25, 1.5],
            max: [4.5, 2.75],
        };
        let shown = [("bent".into(), bounds)].into();
        let cells = Some(Projection::Cells(&shown));
        assert!(
            state
                .commit_projected(1, &scene, cells, geometry())
                .is_err()
        );
        let shown = Some(Projection::Shown(&shown));
        state
            .commit_projected(1, &scene, shown, geometry())
            .unwrap();
        let g = geometry();
        assert_eq!(state.tree().nodes.len(), 2, "one region and the window");
        assert_eq!(
            state.tree().nodes[0].1.bounds(),
            Some(accesskit::Rect::new(
                g.origin_x + 2.25 * g.cell_width,
                g.origin_y + 1.5 * g.cell_height,
                g.origin_x + 4.5 * g.cell_width,
                g.origin_y + 2.75 * g.cell_height,
            ))
        );
    }

    #[test]
    fn sensitive_content_never_enters_platform_tree() {
        let mut state = State::new();
        state.commit(1, &scene(true), geometry()).unwrap();
        let node = &state.tree().nodes[0].1;
        assert_eq!(node.label(), None);
        assert_eq!(node.description(), None);
        assert_eq!(node.value(), None);
    }

    #[test]
    fn delayed_actions_cannot_acquire_new_frame_authority() {
        let mut state = State::new();
        state.commit(1, &scene(false), geometry()).unwrap();
        let old = state.tree().nodes[0].0;
        state.action(click(old));
        assert_eq!(state.queue.len(), 1);
        // Changed semantics: a new tree, and the old one's actions are refused.
        let mut changed = scene(false);
        changed.push(SemanticRegion::new("added", Rect::new(0, 3, 2, 1), "label"));
        assert!(state.commit(2, &changed, geometry()).unwrap());
        assert!(state.queue.is_empty());
        state.tree();
        state.action(click(old));
        assert!(state.queue.is_empty());
        let current = state.tree().nodes[0].0;
        state.action(click(current));
        assert_eq!(
            state.queue[0],
            AccessibilityAction {
                generation: 2,
                semantic_id: "stable".into(),
                action: SemanticAction::Activate
            }
        );
    }

    #[test]
    fn invalidation_revokes_retained_and_queued_callback_authority() {
        let mut state = State::new();
        state.commit(1, &scene(false), geometry()).unwrap();
        let old = state.tree().nodes[0].0;
        state.action(click(old));
        state.invalidate();
        state.action(click(old));
        assert!(state.queue.is_empty());
        assert!(state.targets.is_empty());
        assert_eq!(state.tree().focus, ROOT);
        assert_eq!(state.tree().nodes.len(), 1);
        assert_eq!(state.generation, 1);
        assert_eq!(
            state.commit(1, &scene(false), geometry()),
            Err(AccessibilityError::StaleGeneration)
        );
        state.commit(2, &scene(false), geometry()).unwrap();
        assert_ne!(state.tree().nodes[0].0, old);
    }

    /// A frame whose semantics did not change keeps the tree (nothing is rebuilt or sent to
    /// the platform) and only advances the generation its actions carry; a changed one is
    /// built only when the tree is asked for.
    #[test]
    fn unchanged_semantics_keep_the_tree_and_trees_build_on_demand() {
        let mut state = State::new();
        assert!(state.commit(1, &scene(false), geometry()).unwrap());
        assert!(state.tree_stale, "not built until asked for");
        let node = state.tree().nodes[0].0;
        assert!(!state.tree_stale);
        assert!(!state.commit(2, &scene(false), geometry()).unwrap());
        assert!(!state.tree_stale);
        assert_eq!(state.tree().nodes[0].0, node);
        state.action(click(node));
        assert_eq!(state.queue[0].generation, 2);
        let mut moved = geometry();
        moved.origin_x += 1.0;
        assert!(state.commit(3, &scene(false), moved).unwrap());
        assert!(state.queue.is_empty());
        state.action(click(node));
        assert!(state.queue.is_empty(), "no actions for a tree not built");
        assert_ne!(state.tree().nodes[0].0, node);
    }

    /// A panic while the state was held leaves it invalidated, not a poisoned lock that
    /// panics every later frame.
    #[test]
    fn a_poisoned_state_recovers_invalidated() {
        let state = Arc::new(Mutex::new(State::new()));
        lock_state(&state)
            .commit(1, &scene(false), geometry())
            .unwrap();
        let poisoner = Arc::clone(&state);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison the accessibility state");
        })
        .join();
        assert!(state.is_poisoned());
        let mut recovered = lock_state(&state);
        assert_eq!(recovered.tree().nodes.len(), 1, "only the root");
        assert!(recovered.targets.is_empty());
        drop(recovered);
        assert!(!state.is_poisoned());
        lock_state(&state)
            .commit(2, &scene(false), geometry())
            .unwrap();
    }

    #[test]
    fn rejected_projection_does_not_advance_authority() {
        let mut state = State::new();
        state.commit(1, &scene(false), geometry()).unwrap();
        let prior = state.tree().clone();
        assert_eq!(
            state.commit(1, &scene(false), geometry()),
            Err(AccessibilityError::StaleGeneration)
        );
        let mut invalid = geometry();
        invalid.cell_width = f64::NAN;
        assert_eq!(
            state.commit(2, &scene(false), invalid),
            Err(AccessibilityError::InvalidGeometry)
        );
        let mut duplicate = scene(false);
        duplicate.push(duplicate.regions()[0].clone());
        assert_eq!(
            state.commit(2, &duplicate, geometry()),
            Err(AccessibilityError::DuplicateIdentity)
        );
        assert_eq!(state.tree(), &prior);
        assert_eq!(state.generation, 1);
    }

    #[test]
    fn disabled_and_unadvertised_actions_are_rejected_and_queue_is_bounded() {
        let mut state = State::new();
        let mut scene = scene(false);
        let mut disabled = scene.regions()[0].clone();
        disabled.id = "disabled".into();
        disabled.accessibility.as_mut().unwrap().disabled = true;
        scene.push(disabled);
        state.commit(1, &scene, geometry()).unwrap();
        let enabled = state.tree().nodes[0].0;
        let disabled = state.tree().nodes[1].0;
        state.action(click(disabled));
        state.action(ActionRequest {
            action: Action::Focus,
            target_tree: TreeId::ROOT,
            target_node: enabled,
            data: None,
        });
        assert!(state.queue.is_empty());
        for _ in 0..MAX_ACTIONS + 1 {
            state.action(click(enabled));
        }
        assert_eq!(state.queue.len(), MAX_ACTIONS);
        assert!(state.overflow);
    }
}
