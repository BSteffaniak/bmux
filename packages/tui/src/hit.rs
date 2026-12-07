//! Generic committed interaction regions for terminal UI surfaces.

use crate::event::{MouseEvent, MouseEventKind};
use crate::geometry::{Point, Rect};
use crate::pointer::PointerIntent;

/// Stable caller-owned identifier for an interaction region.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HitId(String);

impl HitId {
    /// Create a hit-test identifier.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Return the identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for HitId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for HitId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// Semantic interaction behavior for a region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum HitRole {
    /// Generic clickable/actionable region.
    Action,
    /// Text entry/editing region.
    TextInput,
    /// Selectable list row or option.
    ListItem,
    /// Scrollable viewport/content region.
    Scroll,
    /// Resize handle.
    ResizeHandle,
    /// Draggable region.
    DragHandle,
    /// Non-actionable background region.
    Background,
    /// Caller-defined role code.
    Custom(u16),
}

/// One rectangular node in the committed interaction scene.
///
/// Independent boolean capabilities intentionally model orthogonal visibility,
/// pointer, hover, focus, and enabled semantics without a combinatorial enum.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HitRegion {
    /// Stable region id.
    pub id: HitId,
    /// Region bounds in terminal cells.
    pub area: Rect,
    /// Higher layers win over lower layers when regions overlap.
    pub layer: i16,
    /// Region role.
    pub role: HitRole,
    /// Pointer presentation override; Auto derives the compatibility role default.
    #[cfg_attr(feature = "serde", serde(default))]
    pub pointer_intent: PointerIntent,
    /// Whether this region is present in the committed interaction scene.
    pub visible: bool,
    /// Whether this region accepts pointer button, drag, and scroll events.
    pub pointer_events: bool,
    /// Whether this region accepts hover/move events.
    pub hoverable: bool,
    /// Whether this region participates in keyboard focus traversal.
    pub focusable: bool,
    /// Whether this region currently accepts interaction.
    pub enabled: bool,
    /// Optional explicit focus order. Render order is used for equal values.
    pub tab_order: i32,
    /// Optional focus scope. Modal and nested scopes select one scope at a time.
    pub focus_scope: Option<HitId>,
}

impl HitRegion {
    /// Create an enabled interaction region.
    #[must_use]
    pub fn new(id: impl Into<HitId>, area: Rect) -> Self {
        Self {
            id: id.into(),
            area,
            layer: 0,
            role: HitRole::Action,
            pointer_intent: PointerIntent::Auto,
            visible: true,
            pointer_events: true,
            hoverable: false,
            focusable: false,
            enabled: true,
            tab_order: 0,
            focus_scope: None,
        }
    }

    /// Override pointer presentation without changing input routing or the caret.
    #[must_use]
    pub const fn pointer_intent(mut self, intent: PointerIntent) -> Self {
        self.pointer_intent = intent;
        self
    }

    /// Set the region layer.
    #[must_use]
    pub const fn layer(mut self, layer: i16) -> Self {
        self.layer = layer;
        self
    }

    /// Set the region role.
    #[must_use]
    pub const fn role(mut self, role: HitRole) -> Self {
        self.role = role;
        self
    }

    /// Mark whether this region is visible and eligible for interaction.
    #[must_use]
    pub const fn visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    /// Mark whether this region accepts pointer button, drag, and scroll events.
    #[must_use]
    pub const fn pointer_events(mut self, pointer_events: bool) -> Self {
        self.pointer_events = pointer_events;
        self
    }

    /// Mark whether this region accepts hover/move events.
    #[must_use]
    pub const fn hoverable(mut self, hoverable: bool) -> Self {
        self.hoverable = hoverable;
        self
    }

    /// Mark whether this region participates in keyboard focus traversal.
    #[must_use]
    pub const fn focusable(mut self, focusable: bool) -> Self {
        self.focusable = focusable;
        self
    }

    /// Mark whether this region accepts pointer and keyboard interaction.
    #[must_use]
    pub const fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Set explicit focus ordering relative to sibling regions.
    #[must_use]
    pub const fn tab_order(mut self, tab_order: i32) -> Self {
        self.tab_order = tab_order;
        self
    }

    /// Place this target in a focus scope.
    #[must_use]
    pub fn focus_scope(mut self, scope: impl Into<HitId>) -> Self {
        self.focus_scope = Some(scope.into());
        self
    }

    /// Return true when the region contains the point and is non-empty.
    #[must_use]
    pub const fn contains(&self, point: Point) -> bool {
        self.visible && !self.area.is_empty() && self.area.contains(point)
    }

    /// Return whether this region accepts the mouse-event kind.
    #[must_use]
    pub const fn accepts(&self, kind: MouseEventKind) -> bool {
        if !self.visible || !self.enabled {
            return false;
        }
        match kind {
            MouseEventKind::Move => self.hoverable,
            MouseEventKind::Down(_)
            | MouseEventKind::Up(_)
            | MouseEventKind::Drag(_)
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => self.pointer_events,
        }
    }
}

/// Result of resolving a point against a region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit<'a> {
    /// Matched interaction region.
    pub region: &'a HitRegion,
    /// Point relative to the matched region's origin.
    pub local: Point,
}

impl Hit<'_> {
    /// Stable id of the matched region.
    #[must_use]
    pub const fn id(&self) -> &HitId {
        &self.region.id
    }

    /// Semantic role of the matched region.
    #[must_use]
    pub const fn role(&self) -> HitRole {
        self.region.role
    }
}

/// Ordered interaction scene collected during one frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HitMap {
    regions: Vec<HitRegion>,
}

impl HitMap {
    /// Create an empty interaction scene.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            regions: Vec::new(),
        }
    }

    /// Return regions in render/registration order.
    #[must_use]
    pub fn regions(&self) -> &[HitRegion] {
        &self.regions
    }

    /// Add one non-empty region.
    pub fn push(&mut self, region: HitRegion) {
        if !region.area.is_empty() {
            self.regions.push(region);
        }
    }

    /// Return this scene with one region appended.
    #[must_use]
    pub fn with_region(mut self, region: HitRegion) -> Self {
        self.push(region);
        self
    }

    /// Retain only regions not intersecting `area`.
    pub fn retain_outside(&mut self, area: Rect) {
        self.regions
            .retain(|region| region.area.intersection(area).is_empty());
    }

    /// Exclude background interaction while preserving its visible geometry.
    /// This mutates only a staged map; commit it with the matching output.
    pub(crate) fn exclude_outside_scope(&mut self, scope: Option<&HitId>) {
        for region in &mut self.regions {
            if region.focus_scope.as_ref() != scope {
                region.enabled = false;
            }
        }
    }

    /// Return enabled focusable targets in deterministic traversal order.
    #[must_use]
    pub fn focus_targets(&self, scope: Option<&HitId>) -> Vec<HitId> {
        let mut targets = self
            .regions
            .iter()
            .enumerate()
            .filter(|(_, region)| {
                region.visible
                    && region.focusable
                    && region.enabled
                    && !region.area.is_empty()
                    && region.focus_scope.as_ref() == scope
            })
            .collect::<Vec<_>>();
        targets.sort_by_key(|(index, region)| (region.tab_order, *index));
        let mut seen = std::collections::BTreeSet::new();
        targets
            .into_iter()
            .map(|(_, region)| region.id.clone())
            .filter(|id| seen.insert(id.clone()))
            .collect()
    }

    /// Find the visually topmost region, including disabled and non-interactive
    /// regions. Pointer presentation uses this geometry rather than looking
    /// through an occluder for an actionable target. Scope and enabled policy
    /// are applied by the resolver after this lookup.
    #[must_use]
    pub fn pointer_region(&self, point: Point) -> Option<&HitRegion> {
        self.regions
            .iter()
            .enumerate()
            .filter(|(_, region)| region.contains(point))
            .max_by_key(|(index, region)| (region.layer, *index))
            .map(|(_, region)| region)
    }

    /// Find the topmost enabled region containing `point`.
    #[must_use]
    pub fn hit_test(&self, point: Point) -> Option<Hit<'_>> {
        self.regions
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, region)| region.enabled && region.contains(point))
            .max_by_key(|(index, region)| (region.layer, *index))
            .map(|(_, region)| Hit {
                region,
                local: Point::new(
                    point.x.saturating_sub(region.area.x),
                    point.y.saturating_sub(region.area.y),
                ),
            })
    }

    /// Find the topmost region accepting a mouse event in the active focus scope.
    ///
    /// When a scope is active, unscoped background regions are excluded so a
    /// modal scene cannot leak pointer interaction to content behind it.
    #[must_use]
    pub fn hit_mouse_in_scope(&self, event: MouseEvent, scope: Option<&HitId>) -> Option<Hit<'_>> {
        self.regions
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, region)| {
                region.focus_scope.as_ref() == scope
                    && region.contains(event.position)
                    && region.accepts(event.kind)
            })
            .max_by_key(|(index, region)| (region.layer, *index))
            .map(|(_, region)| Hit {
                region,
                local: Point::new(
                    event.position.x.saturating_sub(region.area.x),
                    event.position.y.saturating_sub(region.area.y),
                ),
            })
    }

    /// Find the topmost region accepting a mouse event.
    #[must_use]
    pub fn hit_mouse(&self, event: MouseEvent) -> Option<Hit<'_>> {
        self.regions
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, region)| region.contains(event.position) && region.accepts(event.kind))
            .max_by_key(|(index, region)| (region.layer, *index))
            .map(|(_, region)| Hit {
                region,
                local: Point::new(
                    event.position.x.saturating_sub(region.area.x),
                    event.position.y.saturating_sub(region.area.y),
                ),
            })
    }
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::time::Instant;

    use super::{HitId, HitMap, HitRegion, HitRole};
    use crate::event::{MouseButton, MouseEvent, MouseEventKind};
    use crate::geometry::{Point, Rect};

    #[test]
    fn hit_map_returns_topmost_region_by_layer_then_insertion_order() {
        let map = HitMap::new()
            .with_region(HitRegion::new("bottom", Rect::new(0, 0, 10, 5)).layer(0))
            .with_region(HitRegion::new("top", Rect::new(2, 1, 5, 3)).layer(1))
            .with_region(HitRegion::new("latest", Rect::new(2, 1, 5, 3)).layer(1));

        let hit = map.hit_test(Point::new(3, 2)).expect("hit should resolve");

        assert_eq!(hit.id().as_str(), "latest");
        assert_eq!(hit.local, Point::new(1, 1));
    }

    #[test]
    fn hit_map_ignores_empty_disabled_regions_and_misses_outside_points() {
        let map = HitMap::new()
            .with_region(HitRegion::new("empty", Rect::new(0, 0, 0, 10)))
            .with_region(HitRegion::new("disabled", Rect::new(0, 0, 2, 2)).enabled(false))
            .with_region(HitRegion::new("real", Rect::new(1, 1, 2, 2)));

        assert_eq!(map.regions().len(), 2);
        assert!(map.hit_test(Point::new(0, 0)).is_none());
        assert!(map.hit_test(Point::new(2, 2)).is_some());
    }

    #[test]
    fn hit_mouse_requires_hoverable_region_for_move_events() {
        let map = HitMap::new()
            .with_region(HitRegion::new("plain", Rect::new(0, 0, 5, 5)).layer(2))
            .with_region(
                HitRegion::new("hover", Rect::new(0, 0, 5, 5))
                    .layer(1)
                    .hoverable(true),
            );
        let event = MouseEvent::new(MouseEventKind::Move, Point::new(2, 2));

        let hit = map.hit_mouse(event).expect("hover region should match");

        assert_eq!(hit.id().as_str(), "hover");
    }

    #[test]
    fn modal_exclusion_blocks_background_even_without_visible_foreground() {
        let scope = HitId::new("modal");
        let mut map = HitMap::new()
            .with_region(HitRegion::new("background", Rect::new(0, 0, 8, 4)).focusable(true))
            .with_region(
                HitRegion::new("hidden", Rect::new(3, 1, 2, 2))
                    .focus_scope(scope.clone())
                    .focusable(true)
                    .visible(false),
            );
        map.exclude_outside_scope(Some(&scope));
        for point in [Point::new(0, 0), Point::new(3, 1), Point::new(7, 3)] {
            assert!(map.hit_test(point).is_none());
            assert!(
                map.hit_mouse(MouseEvent::new(
                    MouseEventKind::Down(MouseButton::Left),
                    point
                ))
                .is_none()
            );
        }
        assert_eq!(
            map.focus_targets(Some(&scope)),
            [] as [crate::hit::HitId; 0]
        );
        assert_eq!(map.focus_targets(None), [] as [crate::hit::HitId; 0]);
    }

    #[test]
    fn hit_mouse_accepts_clicks_and_roles() {
        let map = HitMap::new().with_region(
            HitRegion::new(HitId::new("row-1"), Rect::new(4, 2, 10, 1)).role(HitRole::ListItem),
        );
        let event = MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(6, 2));

        let hit = map.hit_mouse(event).expect("click should match row");

        assert_eq!(hit.id().as_str(), "row-1");
        assert_eq!(hit.role(), HitRole::ListItem);
        assert_eq!(hit.local, Point::new(2, 0));
    }

    #[test]
    fn hidden_and_pointer_excluded_regions_do_not_route_or_receive_focus() {
        let map = HitMap::new()
            .with_region(
                HitRegion::new("hidden", Rect::new(0, 0, 2, 2))
                    .visible(false)
                    .focusable(true),
            )
            .with_region(
                HitRegion::new("keyboard-only", Rect::new(0, 0, 2, 2))
                    .pointer_events(false)
                    .focusable(true),
            );
        let click = MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(1, 1));

        assert!(map.hit_mouse(click).is_none());
        assert_eq!(map.focus_targets(None), [HitId::new("keyboard-only")]);
    }

    #[test]
    fn representative_scene_routing_cost_remains_bounded() {
        fn scene(count: usize) -> HitMap {
            let mut map = HitMap::new();
            for index in 0..count {
                let x = u16::try_from(index % 100).expect("bounded x");
                let y = u16::try_from(index / 100).expect("bounded y");
                map.push(
                    HitRegion::new(format!("item.{index}"), Rect::new(x, y, 1, 1)).focusable(true),
                );
            }
            map
        }

        let small = scene(32);
        let large = scene(10_000);
        let event = MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(99, 99));
        let started = Instant::now();
        for _ in 0..1_000 {
            black_box(large.hit_mouse(event));
        }
        let elapsed = started.elapsed();

        assert_eq!(small.focus_targets(None).len(), 32);
        assert_eq!(large.focus_targets(None).len(), 10_000);
        assert_eq!(
            large.hit_mouse(event).map(|hit| hit.region.id.as_str()),
            Some("item.9999")
        );
        bmux_test_support::wait::latency_budget(
            "1000 routings over 10000 regions",
            elapsed,
            std::time::Duration::from_secs(5),
        );
    }

    #[test]
    fn focus_targets_use_order_scope_and_render_order() {
        let modal = HitId::new("modal");
        let map = HitMap::new()
            .with_region(HitRegion::new("later", Rect::new(0, 0, 1, 1)).focusable(true))
            .with_region(
                HitRegion::new("first", Rect::new(1, 0, 1, 1))
                    .focusable(true)
                    .tab_order(-1),
            )
            .with_region(
                HitRegion::new("modal-button", Rect::new(2, 0, 1, 1))
                    .focusable(true)
                    .focus_scope(modal.clone()),
            );

        assert_eq!(
            map.focus_targets(None),
            [HitId::new("first"), HitId::new("later")]
        );
        assert_eq!(
            map.focus_targets(Some(&modal)),
            [HitId::new("modal-button")]
        );
    }
}
