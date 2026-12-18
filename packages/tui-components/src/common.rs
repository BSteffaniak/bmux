//! Shared neutral primitives for higher-level TUI components.

use bmux_tui::component::LogicalSize;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::style::{Modifier, Style};

/// Hash `text` exactly as hashing the `String` that formatting it builds would (a `str` writes
/// its bytes, then `0xff`), without building it: revisions hash `Debug` text of types that
/// implement no `Hash` every frame.
#[cfg(any(feature = "scroll-view", feature = "virtual-list", test))]
pub(crate) fn hash_text(text: std::fmt::Arguments<'_>, state: &mut impl std::hash::Hasher) {
    struct Writer<'a, H>(&'a mut H);
    impl<H: std::hash::Hasher> std::fmt::Write for Writer<'_, H> {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            self.0.write(text.as_bytes());
            Ok(())
        }
    }
    // Writing into a hasher cannot fail; formatting that reports an error would have made
    // `format!` panic.
    let _ = std::fmt::Write::write_fmt(&mut Writer(state), text);
    state.write_u8(0xff);
}

/// Translate pointer input without treating a clipped edge as the control origin.
/// Outside-clip releases still reach controls to cancel pointer capture.
#[cfg(any(
    feature = "menu",
    feature = "selectable-list",
    feature = "text-view",
    feature = "virtual-list",
    test,
))]
pub(crate) fn local_control_event(
    event: &bmux_tui::event::Event,
    cx: &bmux_tui::component::EventCx<'_>,
    layout: &bmux_tui::component::LayoutNode,
    scrollbar_captured: bool,
) -> Option<bmux_tui::event::Event> {
    use bmux_tui::event::{Event, MouseEventKind};
    let Event::Mouse(mouse) = event else {
        return Some(event.clone());
    };
    if scrollbar_captured && matches!(mouse.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_)) {
        let (x, y) = cx.local_point(mouse.position);
        let mut local = *mouse;
        local.position = Point::new(
            u16::try_from(x.max(0)).unwrap_or(u16::MAX),
            u16::try_from(y.max(0)).unwrap_or(u16::MAX),
        );
        return Some(Event::Mouse(local));
    }
    let visible = cx.find_visible_rect(&layout.id)?;
    if !visible.contains(mouse.position) {
        return matches!(mouse.kind, MouseEventKind::Up(_) | MouseEventKind::Move).then(|| {
            let mut outside = *mouse;
            outside.position = Point::new(u16::MAX, u16::MAX);
            Event::Mouse(outside)
        });
    }
    let (x, y) = cx.local_point(mouse.position);
    let mut local = *mouse;
    local.position = Point::new(u16::try_from(x).ok()?, u16::try_from(y).ok()?);
    Some(Event::Mouse(local))
}

/// Runtime interaction flags common to interactive controls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[allow(clippy::struct_excessive_bools)]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InteractionState {
    /// Control currently has keyboard focus.
    pub focused: bool,
    /// Pointer is currently over the control's active area.
    pub hovered: bool,
    /// Primary pointer/button activation is currently held.
    pub pressed: bool,
    /// Control is disabled and should ignore activation input.
    pub disabled: bool,
}

impl InteractionState {
    /// Capture ephemeral interaction flags, not a stable wire contract.
    #[must_use]
    pub fn snapshot(&self) -> serde_json::Value {
        state_snapshot(self)
    }

    /// Restore bounded interaction flags atomically.
    ///
    /// # Errors
    /// Returns an error for malformed or oversized snapshots.
    pub fn restore_snapshot(&mut self, snapshot: &serde_json::Value) -> Result<(), String> {
        *self = decode_state_snapshot(snapshot)?;
        Ok(())
    }

    /// Create enabled interaction state with no focus/hover/press flags set.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            focused: false,
            hovered: false,
            pressed: false,
            disabled: false,
        }
    }

    /// Return state marked as focused.
    #[must_use]
    pub const fn focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    /// Return state marked as disabled.
    #[must_use]
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// The background a control's `normal` style paints, beneath a caller's row
/// fallback style: the cells a control fills past its text keep the surface
/// its theme put it on instead of resetting to the terminal's defaults.
#[cfg(any(
    feature = "checkbox",
    feature = "date-picker",
    feature = "radio-group",
    feature = "select-dropdown"
))]
#[must_use]
pub(crate) const fn surface_fallback(normal: Style, fallback: Style) -> Style {
    let mut surface = Style::new();
    surface.bg = normal.bg;
    surface.patch(fallback)
}

/// Default keyboard-focus overlay, visible without color or extra layout cells.
/// Controls with a `focus_style` builder can opt out with `Style::new()`.
pub const DEFAULT_FOCUS_STYLE: Style = Style::new().add_modifier(Modifier::UNDERLINE);

/// Styles resolved from common interaction flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractionStyles {
    /// Base/default style.
    pub normal: Style,
    /// Style for focused controls.
    pub focused: Style,
    /// Style for hovered controls.
    pub hovered: Style,
    /// Style for pressed controls.
    pub pressed: Style,
    /// Style for disabled controls.
    pub disabled: Style,
}

impl InteractionStyles {
    /// Create a style set.
    #[must_use]
    pub const fn new(
        normal: Style,
        focused: Style,
        hovered: Style,
        pressed: Style,
        disabled: Style,
    ) -> Self {
        Self {
            normal,
            focused,
            hovered,
            pressed,
            disabled,
        }
    }

    /// Resolve style from interaction state.
    ///
    /// Precedence is disabled > pressed > focused > hovered > normal.
    #[must_use]
    pub const fn resolve(self, state: InteractionState) -> Style {
        if state.disabled {
            self.disabled
        } else if state.pressed {
            self.pressed
        } else if state.focused {
            self.focused
        } else if state.hovered {
            self.hovered
        } else {
            self.normal
        }
    }
}

/// Reusable mouse behavior policy for simple controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComponentMousePolicy {
    /// Whether the control accepts mouse events at all.
    pub enabled: bool,
    /// Whether pointer movement should update hover state.
    pub hover: bool,
    /// Whether primary-button clicks activate the control.
    pub click: bool,
}

impl ComponentMousePolicy {
    /// Mouse handling disabled.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            hover: false,
            click: false,
        }
    }

    /// Common button-like mouse behavior.
    #[must_use]
    pub const fn button() -> Self {
        Self {
            enabled: true,
            hover: true,
            click: true,
        }
    }
}

impl Default for ComponentMousePolicy {
    fn default() -> Self {
        Self::disabled()
    }
}

/// Runtime pointer drag state for controls that opt into dragging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DragState {
    /// Initial pointer position where dragging started.
    pub origin: Point,
    /// Most recent pointer position.
    pub current: Point,
}

impl DragState {
    /// Start a drag at `origin`.
    #[must_use]
    pub const fn new(origin: Point) -> Self {
        Self {
            origin,
            current: origin,
        }
    }

    /// Return updated drag state.
    #[must_use]
    pub const fn moved_to(mut self, current: Point) -> Self {
        self.current = current;
        self
    }

    /// Return signed terminal-cell delta from origin to current.
    #[must_use]
    pub const fn delta(self) -> (i32, i32) {
        (
            self.current.x as i32 - self.origin.x as i32,
            self.current.y as i32 - self.origin.y as i32,
        )
    }
}

/// A stable identifier associated with a rectangular hit region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitRegionId(pub u64);

/// Reusable rectangular hit-region primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComponentHitRegion {
    /// Caller-chosen stable region id.
    pub id: HitRegionId,
    /// Region area in terminal cells.
    pub area: bmux_tui::geometry::Rect,
}

impl ComponentHitRegion {
    /// Create a hit region.
    #[must_use]
    pub const fn new(id: HitRegionId, area: bmux_tui::geometry::Rect) -> Self {
        Self { id, area }
    }

    /// Return true when `point` is inside this region.
    #[must_use]
    pub const fn contains(self, point: Point) -> bool {
        self.area.contains(point)
    }
}

/// Return the id of the first hit region containing `point`.
#[must_use]
pub fn hit_region_at(regions: &[ComponentHitRegion], point: Point) -> Option<HitRegionId> {
    regions
        .iter()
        .find_map(|region| region.contains(point).then_some(region.id))
}

/// Reusable resize bounds primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeBounds {
    /// Minimum size.
    pub min: bmux_tui::geometry::Size,
    /// Optional maximum size.
    pub max: Option<bmux_tui::geometry::Size>,
}

impl ResizeBounds {
    /// Create resize bounds.
    #[must_use]
    pub const fn new(min: bmux_tui::geometry::Size, max: Option<bmux_tui::geometry::Size>) -> Self {
        Self { min, max }
    }

    /// Clamp a size into these bounds.
    #[must_use]
    pub const fn clamp(self, size: bmux_tui::geometry::Size) -> bmux_tui::geometry::Size {
        let mut width = if size.width < self.min.width {
            self.min.width
        } else {
            size.width
        };
        let mut height = if size.height < self.min.height {
            self.min.height
        } else {
            size.height
        };
        if let Some(max) = self.max {
            if width > max.width {
                width = max.width;
            }
            if height > max.height {
                height = max.height;
            }
        }
        bmux_tui::geometry::Size::new(width, height)
    }
}

/// Saturate a logical row/cell count into terminal-space `u16`.
///
/// Logical geometry is unbounded; this is the single conversion used where a
/// component projects a logical size onto a terminal rectangle.
#[must_use]
pub fn u16_saturating(value: impl TryInto<u16>) -> u16 {
    value.try_into().unwrap_or(u16::MAX)
}

/// The local-coordinate rectangle covering a resolved logical size.
#[must_use]
pub fn local_area_of(size: LogicalSize) -> Rect {
    Rect::new(
        0,
        0,
        u16::try_from(size.width).unwrap_or(u16::MAX),
        u16::try_from(size.height).unwrap_or(u16::MAX),
    )
}

/// Translate a terminal-space rectangle nested inside `area` into
/// `area`-relative local coordinates.
#[must_use]
pub const fn local_rect(area: Rect, inner: Rect) -> Rect {
    Rect::new(
        inner.x.saturating_sub(area.x),
        inner.y.saturating_sub(area.y),
        inner.width,
        inner.height,
    )
}

#[cfg(test)]
mod tests {
    use bmux_tui::geometry::{Point, Rect, Size};
    use bmux_tui::style::{Color, Style};

    use super::{
        ComponentHitRegion, HitRegionId, InteractionState, InteractionStyles, ResizeBounds,
        hit_region_at,
    };

    #[test]
    fn hashing_formatted_text_matches_hashing_the_string() {
        use std::hash::{DefaultHasher, Hash, Hasher};
        for key in [
            "",
            "row/7",
            "a key longer than one sip block, and then some more",
        ] {
            let mut expected = DefaultHasher::new();
            key.to_owned().hash(&mut expected);
            let mut written = DefaultHasher::new();
            super::hash_text(format_args!("{key}"), &mut written);
            assert_eq!(written.finish(), expected.finish(), "{key:?}");
        }
        let mut expected = DefaultHasher::new();
        format!("{:?}{}", Some(42), 12_345_u64).hash(&mut expected);
        let mut written = DefaultHasher::new();
        super::hash_text(format_args!("{:?}{}", Some(42), 12_345_u64), &mut written);
        assert_eq!(written.finish(), expected.finish());
    }

    #[test]
    fn captured_scrollbar_motion_survives_parent_clip() {
        use bmux_tui::component::{EventCx, LayoutId, LayoutNode, LogicalSize};
        use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
        let layout = LayoutNode::leaf(LayoutId::new("control"), LogicalSize::new(8, 4));
        let clip = Rect::new(3, 3, 8, 2);
        let mut root = EventCx::with_clip(&layout, clip);
        root.with_transform(0, 0, 3, 2, clip, |cx| {
            let drag = Event::Mouse(MouseEvent::new(
                MouseEventKind::Drag(MouseButton::Left),
                Point::new(10, 8),
            ));
            assert!(super::local_control_event(&drag, cx, &layout, false).is_none());
            let Some(Event::Mouse(local)) = super::local_control_event(&drag, cx, &layout, true)
            else {
                panic!("captured drag dropped");
            };
            assert_eq!(local.position, Point::new(7, 6));
        });
    }

    #[test]
    fn hit_region_at_returns_first_containing_region() {
        let regions = [
            ComponentHitRegion::new(HitRegionId(1), Rect::new(0, 0, 4, 4)),
            ComponentHitRegion::new(HitRegionId(2), Rect::new(2, 2, 4, 4)),
        ];

        assert_eq!(
            hit_region_at(&regions, Point::new(3, 3)),
            Some(HitRegionId(1))
        );
        assert_eq!(
            hit_region_at(&regions, Point::new(5, 5)),
            Some(HitRegionId(2))
        );
        assert_eq!(hit_region_at(&regions, Point::new(9, 9)), None);
    }

    #[test]
    fn interaction_styles_apply_explicit_precedence() {
        let styles = InteractionStyles::new(
            Style::new().fg(Color::White),
            Style::new().fg(Color::Green),
            Style::new().fg(Color::Yellow),
            Style::new().fg(Color::Blue),
            Style::new().fg(Color::Red),
        );

        assert_eq!(
            styles.resolve(InteractionState::new().focused(true)),
            Style::new().fg(Color::Green)
        );
        assert_eq!(
            styles.resolve(InteractionState {
                hovered: true,
                pressed: true,
                ..InteractionState::new()
            }),
            Style::new().fg(Color::Blue)
        );
        assert_eq!(
            styles.resolve(InteractionState {
                focused: true,
                disabled: true,
                ..InteractionState::new()
            }),
            Style::new().fg(Color::Red)
        );
    }

    #[test]
    fn resize_bounds_clamps_minimum_and_maximum_size() {
        let bounds = ResizeBounds::new(Size::new(3, 4), Some(Size::new(10, 12)));

        assert_eq!(bounds.clamp(Size::new(1, 20)), Size::new(3, 12));
    }
}

/// Encode only native finite state; all callers consist of serializable fields.
pub(crate) fn state_snapshot(state: &impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(state).expect("native control state is JSON representable")
}

pub(crate) fn decode_state_snapshot<T: serde::de::DeserializeOwned + serde::Serialize>(
    snapshot: &serde_json::Value,
) -> Result<T, String> {
    validate_state_snapshot(snapshot)?;
    let restored: T =
        serde_json::from_value(snapshot.clone()).map_err(|error| error.to_string())?;
    // Require the complete native shape, including explicit null optional fields.
    // This also rejects unknown fields in nested dependency-owned editor state.
    if state_snapshot(&restored) != *snapshot {
        return Err("control snapshot has missing, unknown, or noncanonical fields".into());
    }
    Ok(restored)
}

// Bound traversal before cloning/decoding caller-supplied JSON. Collection and
// string budgets cover expanded tree identities and editor text as well as keys.
pub(crate) fn validate_state_snapshot(snapshot: &serde_json::Value) -> Result<(), String> {
    fn visit(
        value: &serde_json::Value,
        depth: usize,
        nodes: &mut usize,
        bytes: &mut usize,
    ) -> Result<(), String> {
        if depth > 32 || *nodes == 0 {
            return Err("control snapshot exceeds nesting or item limit".into());
        }
        *nodes -= 1;
        match value {
            serde_json::Value::String(text) => {
                *bytes = bytes
                    .checked_sub(text.len())
                    .ok_or("control snapshot exceeds string limit")?;
            }
            serde_json::Value::Array(values) => {
                if values.len() > *nodes {
                    return Err("control snapshot exceeds item limit".into());
                }
                for value in values {
                    visit(value, depth + 1, nodes, bytes)?;
                }
            }
            serde_json::Value::Object(values) => {
                if values.len() > *nodes {
                    return Err("control snapshot exceeds item limit".into());
                }
                for (key, value) in values {
                    *bytes = bytes
                        .checked_sub(key.len())
                        .ok_or("control snapshot exceeds string limit")?;
                    visit(value, depth + 1, nodes, bytes)?;
                }
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            }
        }
        Ok(())
    }
    visit(snapshot, 0, &mut 16_384, &mut 262_144)
}

#[cfg(test)]
mod snapshot_tests {
    use super::{InteractionState, validate_state_snapshot};

    #[test]
    fn malformed_and_oversized_input_does_not_replace_state() {
        let mut state = InteractionState::new().focused(true);
        let before = state;
        let mut malformed = state.snapshot();
        malformed["pressed"] = serde_json::json!("true");
        assert!(state.restore_snapshot(&malformed).is_err());
        assert_eq!(state, before);
        assert!(validate_state_snapshot(&serde_json::json!("x".repeat(262_145))).is_err());
        assert!(
            validate_state_snapshot(&serde_json::Value::Array(vec![
                serde_json::Value::Null;
                16_385
            ]))
            .is_err()
        );
        let mut nested = serde_json::Value::Null;
        for _ in 0..34 {
            nested = serde_json::json!([nested]);
        }
        assert!(validate_state_snapshot(&nested).is_err());
    }
}
