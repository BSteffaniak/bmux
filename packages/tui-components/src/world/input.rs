//! Input through the inverse projection: pointer events reach the front-most surface under the
//! pointer, in its local cells.

use bmux_tui::component::{Constraints, EventCx, LayoutCx};
use bmux_tui::event::{Event, EventOutcome, MouseEventKind};
use bmux_tui::geometry::Point;

use super::scene::{PlacedSurface, World, WorldLayout};
use super::surface::{SurfaceContent, SurfaceId};

/// The result of [`WorldInput::route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorldRouting {
    /// The surface the event was for, if any.
    pub surface: Option<SurfaceId>,
    /// The pointer's local cell on that surface (`None` for keys and paste, and for a captured
    /// pointer that left the surface's plane).
    pub local: Option<Point>,
    /// What the surface's component did. [`EventOutcome::Ignored`] (also when no surface took
    /// the event, the surface takes no input, or its content is a paint closure) means route
    /// the event on: to the camera controller, or to the caller's own handling of `local`.
    pub outcome: EventOutcome,
    /// Whether the focused surface changed.
    pub focus_changed: bool,
}

impl WorldRouting {
    const IGNORED: Self = Self {
        surface: None,
        local: None,
        outcome: EventOutcome::Ignored,
        focus_changed: false,
    };

    /// Whether a surface's component consumed the event.
    #[must_use]
    pub const fn consumed(&self) -> bool {
        !matches!(self.outcome, EventOutcome::Ignored)
    }

    /// Whether the world should be drawn again.
    #[must_use]
    pub const fn needs_redraw(&self) -> bool {
        self.focus_changed || matches!(self.outcome, EventOutcome::Redraw)
    }
}

/// Caller-owned input state of a world: the focused surface and the surface holding a pointer
/// capture. Transient, like the plane's `LiveInput`.
///
/// Route each event through [`Self::route`] first and hand it to the
/// [`CameraController`](super::CameraController) when it is not
/// [consumed](WorldRouting::consumed):
///
/// | Event | Goes to |
/// | --- | --- |
/// | Press | the front-most surface whose draw shows the pointer's cell ([`WorldLayout::surface_at`]): it takes the focus when it is interactive, and the pointer capture when its component consumes the press. A press on no interactive surface clears the focus. |
/// | Drag, release | the capturing surface wherever the pointer is (a release ends the capture), else the surface under the pointer |
/// | Pointer move | the surface under the pointer |
/// | Wheel | the surface under the pointer when it has the focus (otherwise the camera dollies) |
/// | Key, paste | the focused surface, while it is drawn; a focused surface no longer drawn loses the focus |
/// | Anything else | nobody |
///
/// Each event is localized through the surface's draw with
/// [`EventCx::with_mapping`], so its component's rectangle tests are exact through any
/// perspective, and the component is laid out again at its size (it is caller state, as when it
/// was painted).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorldInput {
    focused: Option<SurfaceId>,
    captured: Option<SurfaceId>,
}

impl WorldInput {
    /// The focused surface: keys go to it.
    #[must_use]
    pub const fn focused(&self) -> Option<SurfaceId> {
        self.focused
    }

    /// The surface holding the pointer capture.
    #[must_use]
    pub const fn captured(&self) -> Option<SurfaceId> {
        self.captured
    }

    /// Focus `surface` (`None` clears the focus); returns whether the focus changed.
    pub fn focus(&mut self, surface: Option<SurfaceId>) -> bool {
        let changed = self.focused != surface;
        self.focused = surface;
        changed
    }

    /// Clear the focus and the capture; returns whether the focus changed.
    pub fn blur(&mut self) -> bool {
        self.captured = None;
        self.focus(None)
    }

    /// Route `event` to the surface it is for (see the [type docs](Self)), through `layout`
    /// (the layout `world` was last painted with).
    pub fn route(
        &mut self,
        event: &Event,
        world: &World<'_>,
        layout: &WorldLayout,
    ) -> WorldRouting {
        self.route_with(event, world, layout, |point| layout.surface_at(point))
    }

    /// [`Self::route`] with `surface_at` deciding which drawn surface (and which of its local
    /// cells) shows a terminal cell, in place of [`WorldLayout::surface_at`]'s painter's order:
    /// for a world drawn some other way, such as into a depth buffer where solid geometry may
    /// hide a surface (`raster3d`). Focus, capture and localization are as for
    /// [`Self::route`]; a cell `surface_at` assigns to no surface routes nothing.
    pub fn route_with<'l>(
        &mut self,
        event: &Event,
        world: &World<'_>,
        layout: &'l WorldLayout,
        surface_at: impl Fn(Point) -> Option<(&'l PlacedSurface, Point)>,
    ) -> WorldRouting {
        match event {
            Event::Mouse(mouse) => {
                self.route_mouse(event, mouse.kind, mouse.position, world, layout, surface_at)
            }
            Event::Key(_) | Event::Paste(_) => {
                let Some(id) = self.focused else {
                    return WorldRouting::IGNORED;
                };
                let Some(placed) = layout.surface(id).filter(|p| p.interactive) else {
                    self.focused = None;
                    self.captured = None;
                    return WorldRouting {
                        focus_changed: true,
                        ..WorldRouting::IGNORED
                    };
                };
                WorldRouting {
                    surface: Some(id),
                    local: None,
                    outcome: forward(world, placed, event, None),
                    focus_changed: false,
                }
            }
            _ => WorldRouting::IGNORED,
        }
    }

    fn route_mouse<'l>(
        &mut self,
        event: &Event,
        kind: MouseEventKind,
        point: Point,
        world: &World<'_>,
        layout: &'l WorldLayout,
        surface_at: impl Fn(Point) -> Option<(&'l PlacedSurface, Point)>,
    ) -> WorldRouting {
        if let Some(id) = self.captured
            && matches!(kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_))
        {
            if matches!(kind, MouseEventKind::Up(_)) {
                self.captured = None;
            }
            let Some(placed) = layout.surface(id) else {
                self.captured = None;
                return WorldRouting::IGNORED;
            };
            let local = placed.to_local(point);
            return WorldRouting {
                surface: Some(id),
                local,
                outcome: forward(world, placed, event, Some(point)),
                focus_changed: false,
            };
        }
        let pressing = matches!(kind, MouseEventKind::Down(_));
        let Some((placed, local)) = surface_at(point) else {
            let focus_changed = pressing && self.focus(None);
            return WorldRouting {
                focus_changed,
                ..WorldRouting::IGNORED
            };
        };
        let routed = WorldRouting {
            surface: Some(placed.id),
            local: Some(local),
            ..WorldRouting::IGNORED
        };
        if !placed.interactive {
            let focus_changed = pressing && self.focus(None);
            return WorldRouting {
                focus_changed,
                ..routed
            };
        }
        let wheel = matches!(
            kind,
            MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        );
        if wheel && self.focused != Some(placed.id) {
            return routed;
        }
        let focus_changed = pressing && self.focus(Some(placed.id));
        let outcome = forward(world, placed, event, Some(point));
        if pressing && outcome != EventOutcome::Ignored {
            self.captured = Some(placed.id);
        }
        WorldRouting {
            outcome,
            focus_changed,
            ..routed
        }
    }
}

/// Offer `event` to `placed`'s component, laid out again at its size, through the draw showing
/// `point` (the first draw for keys and a captured pointer outside).
fn forward(
    world: &World<'_>,
    placed: &PlacedSurface,
    event: &Event,
    point: Option<Point>,
) -> EventOutcome {
    // By identity: `layout` may come from an earlier frame's world, its surfaces in another
    // order.
    let Some(surface) = world.placed_surface(placed) else {
        return EventOutcome::Ignored;
    };
    let SurfaceContent::Component(element) = &surface.content else {
        return EventOutcome::Ignored;
    };
    let mapping = point.map_or_else(|| placed.draws.first(), |point| placed.mapping_at(point));
    let Some(mapping) = mapping else {
        return EventOutcome::Ignored;
    };
    let layout = element.layout(Constraints::tight(surface.size), &mut LayoutCx::new());
    let mut cx = EventCx::new(&layout);
    cx.with_mapping(mapping, event, |cx, event| {
        element.event(event, &layout, cx)
    })
}
