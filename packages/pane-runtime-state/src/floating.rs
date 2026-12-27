//! Where floating panes are, and the requests that create and change them.
//!
//! A floating pane keeps the geometry it was asked for ([`FloatingGeometry`]),
//! and is fitted into the area its session has at the moment. So it always
//! lies within that area, and is back at its place once there is room again.

use crate::{FloatingPaneLayer, FloatingPaneScope, LayoutRect};
use bmux_attach_layout_protocol::{PaneLaunchCommand, PaneSelector};
use bmux_session_models::ClientId;
use serde::{Deserialize, Serialize};
use switchy_uuid::Uuid;

/// The smallest floating pane: its border and a little content.
const MIN_WIDTH: u16 = 4;
const MIN_HEIGHT: u16 = 3;
/// The share of the area a floating pane takes without a size of its own.
const DEFAULT_PERCENT: u8 = 60;

/// A distance in cells, or as a share of the area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FloatingLength {
    Cells(u16),
    /// 0 to 100; more counts as 100.
    Percent(u8),
}

impl FloatingLength {
    fn cells(self, room: u16) -> u16 {
        match self {
            Self::Cells(cells) => cells,
            Self::Percent(percent) => {
                let cells = u32::from(room) * u32::from(percent.min(100)) / 100;
                u16::try_from(cells).unwrap_or(room)
            }
        }
    }
}

/// One axis of a floating pane: how far from the area's start (`None`: in the
/// middle), and how long.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloatingAxis {
    pub offset: Option<FloatingLength>,
    pub extent: FloatingLength,
}

impl FloatingAxis {
    /// The offset and extent within `room` cells.
    fn fit(self, room: u16, shortest: u16) -> (u16, u16) {
        let room = room.max(1);
        let extent = self.extent.cells(room).clamp(shortest.min(room), room);
        let free = room - extent;
        let offset = self
            .offset
            .map_or(free / 2, |offset| offset.cells(room).min(free));
        (offset, extent)
    }

    /// Take a new offset or extent for the axis `shown` at an offset with an
    /// extent. What does not change what is shown is not taken: moving a pane
    /// that was shrunk to fit keeps the size it had.
    fn place(
        &mut self,
        offset: Option<FloatingLength>,
        extent: Option<FloatingLength>,
        (shown_offset, shown_extent): (u16, u16),
        room: u16,
        shortest: u16,
    ) {
        let extent = extent.filter(|extent| *extent != FloatingLength::Cells(shown_extent));
        let offset = offset.filter(|offset| *offset != FloatingLength::Cells(shown_offset));
        if let Some(offset) = offset {
            let kept = if extent.is_some() {
                shortest
            } else {
                shown_extent
            };
            self.offset = Some(match offset {
                FloatingLength::Cells(cells) => {
                    FloatingLength::Cells(cells.min(room.saturating_sub(kept)))
                }
                percent @ FloatingLength::Percent(_) => percent,
            });
        } else if extent.is_some()
            && self.offset.map(|offset| offset.cells(room)) != Some(shown_offset)
        {
            // Growing at one edge must not move the other, also of a pane in the
            // middle or one that was moved to fit.
            self.offset = Some(FloatingLength::Cells(shown_offset));
        }
        if let Some(extent) = extent {
            let start = self
                .offset
                .map_or(shown_offset, |offset| offset.cells(room));
            self.extent = match extent {
                FloatingLength::Cells(cells) => FloatingLength::Cells(
                    cells.clamp(shortest, room.saturating_sub(start).max(shortest)),
                ),
                percent @ FloatingLength::Percent(_) => percent,
            };
        }
    }
}

/// The geometry a floating pane was asked to have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloatingGeometry {
    pub horizontal: FloatingAxis,
    pub vertical: FloatingAxis,
}

impl Default for FloatingGeometry {
    fn default() -> Self {
        let axis = FloatingAxis {
            offset: None,
            extent: FloatingLength::Percent(DEFAULT_PERCENT),
        };
        Self {
            horizontal: axis,
            vertical: axis,
        }
    }
}

/// New positions (in the cells of the screen `area` lies on, or shares of
/// `area`) and sizes. What is `None` stays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FloatingPlacement {
    pub x: Option<FloatingLength>,
    pub y: Option<FloatingLength>,
    pub w: Option<FloatingLength>,
    pub h: Option<FloatingLength>,
}

impl FloatingGeometry {
    /// The geometry of a new pane: in the middle where no offset is asked for.
    #[must_use]
    pub fn new(placement: FloatingPlacement, area: LayoutRect) -> Self {
        let FloatingPlacement { x, y, w, h } = placement;
        let mut geometry = Self::default();
        geometry.horizontal.extent = w.unwrap_or(geometry.horizontal.extent);
        geometry.vertical.extent = h.unwrap_or(geometry.vertical.extent);
        let offsets = FloatingPlacement {
            x,
            y,
            ..FloatingPlacement::default()
        };
        geometry.place(offsets, area);
        geometry
    }

    /// The geometry of a pane that is at `rect` of `area`.
    #[must_use]
    pub const fn at(rect: LayoutRect, area: LayoutRect) -> Self {
        const fn axis(offset: u16, extent: u16) -> FloatingAxis {
            FloatingAxis {
                offset: Some(FloatingLength::Cells(offset)),
                extent: FloatingLength::Cells(extent),
            }
        }
        Self {
            horizontal: axis(rect.x.saturating_sub(area.x), rect.w),
            vertical: axis(rect.y.saturating_sub(area.y), rect.h),
        }
    }

    /// Where the pane is within `area`: always inside it.
    #[must_use]
    pub fn fit(self, area: LayoutRect) -> LayoutRect {
        let (x, w) = self.horizontal.fit(area.w, MIN_WIDTH);
        let (y, h) = self.vertical.fit(area.h, MIN_HEIGHT);
        LayoutRect {
            x: area.x.saturating_add(x),
            y: area.y.saturating_add(y),
            w,
            h,
        }
    }

    /// Place the pane anew within `area`.
    pub fn place(&mut self, placement: FloatingPlacement, area: LayoutRect) {
        self.place_shown(placement, self.fit(area), area);
    }

    /// As [`Self::place`], of a pane that `area` shows at `shown`.
    pub fn place_shown(
        &mut self,
        placement: FloatingPlacement,
        shown: LayoutRect,
        area: LayoutRect,
    ) {
        let within = |offset: Option<FloatingLength>, start: u16| {
            offset.map(|offset| match offset {
                FloatingLength::Cells(cells) => FloatingLength::Cells(cells.saturating_sub(start)),
                percent @ FloatingLength::Percent(_) => percent,
            })
        };
        self.horizontal.place(
            within(placement.x, area.x),
            placement.w,
            (shown.x.saturating_sub(area.x), shown.w),
            area.w,
            MIN_WIDTH,
        );
        self.vertical.place(
            within(placement.y, area.y),
            placement.h,
            (shown.y.saturating_sub(area.y), shown.h),
            area.h,
            MIN_HEIGHT,
        );
    }

    /// Where another session's `area` shows the pane, whose program has the
    /// `size` it has in its own session.
    #[must_use]
    pub fn fit_sized(mut self, size: (u16, u16), area: LayoutRect) -> LayoutRect {
        self.horizontal.extent = FloatingLength::Cells(size.0);
        self.vertical.extent = FloatingLength::Cells(size.1);
        self.fit(area)
    }
}

/// A floating pane to create.
#[derive(Debug, Clone, Default)]
pub struct FloatingPaneRequest {
    /// The pane whose shell it takes, and which a per-pane one belongs to.
    pub target: Option<PaneSelector>,
    pub placement: FloatingPlacement,
    pub scope: FloatingPaneScope,
    pub layer: FloatingPaneLayer,
    /// `None`: above the session's other floating panes.
    pub z: Option<i32>,
    pub name: Option<String>,
    pub command: Option<PaneLaunchCommand>,
    pub anchor_pane_id: Option<Uuid>,
    pub context_id: Option<Uuid>,
    pub client_id: Option<ClientId>,
}

/// A change to one floating pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatingPaneChange {
    Place(FloatingPlacement),
    /// Give it the focus: a pane of every client or session only that of
    /// `client` (or, for a caller that is not attached, of every client of the
    /// session).
    Focus {
        client: Option<ClientId>,
        raise: bool,
    },
    Raise,
    Lower,
    Z(i32),
    Layer(FloatingPaneLayer),
}

/// What toggling a tab's floating panes did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatingPanesToggled {
    Shown,
    Hidden,
    /// The tab has none.
    Empty,
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn area(x: u16, y: u16, w: u16, h: u16) -> LayoutRect {
        LayoutRect { x, y, w, h }
    }

    const fn cells(x: u16, y: u16) -> FloatingPlacement {
        FloatingPlacement {
            x: Some(FloatingLength::Cells(x)),
            y: Some(FloatingLength::Cells(y)),
            w: None,
            h: None,
        }
    }

    #[test]
    fn a_pane_without_geometry_is_a_centred_share_of_the_area() {
        let geometry = FloatingGeometry::default();
        assert_eq!(geometry.fit(area(10, 2, 100, 40)), area(30, 10, 60, 24));
        assert_eq!(geometry.fit(area(0, 0, 50, 20)), area(10, 4, 30, 12));
    }

    #[test]
    fn a_new_pane_of_any_size_is_centred_where_it_has_no_offset() {
        let screen = area(0, 0, 80, 24);
        let half = Some(FloatingLength::Percent(50));
        let sized = FloatingPlacement {
            w: half,
            h: half,
            ..FloatingPlacement::default()
        };
        let geometry = FloatingGeometry::new(sized, screen);
        assert_eq!(geometry.fit(screen), area(20, 6, 40, 12));
        assert_eq!(geometry.fit(area(0, 0, 160, 50)), area(40, 12, 80, 25));
        let placed = FloatingPlacement {
            x: Some(FloatingLength::Cells(70)),
            ..sized
        };
        let geometry = FloatingGeometry::new(placed, screen);
        assert_eq!(geometry.fit(screen), area(40, 6, 40, 12));
    }

    #[test]
    fn a_pane_stays_within_a_smaller_area_and_returns_with_the_room() {
        let wide = area(0, 1, 200, 50);
        let geometry = FloatingGeometry::at(area(120, 31, 70, 18), wide);
        assert_eq!(geometry.fit(wide), area(120, 31, 70, 18));
        assert_eq!(geometry.fit(area(0, 1, 80, 20)), area(10, 3, 70, 18));
        assert_eq!(geometry.fit(area(0, 0, 40, 10)), area(0, 0, 40, 10));
        assert_eq!(geometry.fit(area(0, 0, 1, 1)), area(0, 0, 1, 1));
        assert_eq!(geometry.fit(wide), area(120, 31, 70, 18));
    }

    #[test]
    fn moving_a_shrunk_pane_keeps_the_size_it_had() {
        let small = area(0, 0, 60, 20);
        let mut geometry = FloatingGeometry::at(area(5, 5, 100, 10), area(0, 0, 200, 50));
        geometry.place(cells(0, 8), small);
        assert_eq!(geometry.fit(small), area(0, 8, 60, 10));
        assert_eq!(geometry.fit(area(0, 0, 200, 50)), area(5, 8, 100, 10));
    }

    #[test]
    fn a_resize_keeps_a_pane_that_was_moved_to_fit_where_it_shows() {
        let (wide, small) = (area(0, 1, 200, 50), area(0, 1, 80, 20));
        let sized = |w, h| FloatingPlacement {
            w: Some(FloatingLength::Cells(w)),
            h: Some(FloatingLength::Cells(h)),
            ..FloatingPlacement::default()
        };
        let mut geometry = FloatingGeometry::at(area(120, 31, 70, 18), wide);
        assert_eq!(geometry.fit(small), area(10, 3, 70, 18));
        geometry.place(sized(69, 17), small);
        assert_eq!(geometry.fit(small), area(10, 3, 69, 17));
        geometry.place(sized(70, 18), small);
        assert_eq!(geometry.fit(small), area(10, 3, 70, 18));
        assert_eq!(geometry.fit(wide), area(10, 3, 70, 18));
    }

    #[test]
    fn a_pane_cannot_be_placed_out_of_reach() {
        let screen = area(4, 1, 80, 24);
        let mut geometry = FloatingGeometry::at(area(10, 5, 20, 6), screen);
        geometry.place(cells(500, 500), screen);
        assert_eq!(geometry.fit(screen), area(64, 19, 20, 6));
        // It was put at the edge, not 500 cells away.
        assert_eq!(geometry.fit(area(4, 1, 300, 90)), area(64, 19, 20, 6));
        geometry.place(cells(0, 0), screen);
        assert_eq!(geometry.fit(screen), area(4, 1, 20, 6));
    }

    #[test]
    fn a_resize_keeps_the_other_edges() {
        let screen = area(0, 0, 100, 40);
        let mut geometry = FloatingGeometry::default();
        let sized = |w, h| FloatingPlacement {
            w: Some(w),
            h: Some(h),
            ..FloatingPlacement::default()
        };
        geometry.place(
            sized(FloatingLength::Cells(70), FloatingLength::Cells(24)),
            screen,
        );
        assert_eq!(geometry.fit(screen), area(20, 8, 70, 24));
        geometry.place(
            sized(FloatingLength::Cells(900), FloatingLength::Cells(0)),
            screen,
        );
        assert_eq!(geometry.fit(screen), area(20, 8, 80, 3));
        geometry.place(
            sized(FloatingLength::Percent(50), FloatingLength::Percent(200)),
            screen,
        );
        assert_eq!(geometry.fit(screen), area(20, 0, 50, 40));
        assert_eq!(geometry.fit(area(0, 0, 60, 20)), area(20, 0, 30, 20));
    }

    #[test]
    fn the_left_edge_can_be_resized() {
        let screen = area(0, 0, 100, 40);
        let mut geometry = FloatingGeometry::at(area(50, 10, 40, 10), screen);
        geometry.place(
            FloatingPlacement {
                x: Some(FloatingLength::Cells(80)),
                w: Some(FloatingLength::Cells(10)),
                ..FloatingPlacement::default()
            },
            screen,
        );
        assert_eq!(geometry.fit(screen), area(80, 10, 10, 10));
    }
}
