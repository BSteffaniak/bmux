//! The window's pointer over the presentation: cell coordinates, icons and scroll steps.
use bmux_shader_control::Glass;

use super::PresentationViewport;

/// Convert framebuffer pixels to fractional presentation coordinates. Content
/// cell mapping belongs to the committed CLI compositor, not this adapter.
pub(super) fn pointer_position(
    point: bmux_frontend_runtime::input::PhysicalPoint,
    viewport: PresentationViewport,
    cell: [f32; 2],
    glass: &Glass,
) -> Option<[f64; 2]> {
    if !point.x.is_finite()
        || !point.y.is_finite()
        || point.x < 0.0
        || point.y < 0.0
        || !cell.iter().all(|value| value.is_finite() && *value > 0.0)
    {
        return None;
    }
    let position = through(
        glass,
        [point.x / f64::from(cell[0]), point.y / f64::from(cell[1])],
    );
    // Past the edge of a bent picture there is nothing.
    (position.iter().all(|at| *at >= 0.0)
        && position[0] < f64::from(viewport.columns)
        && position[1] < f64::from(viewport.rows))
    .then_some(position)
}

/// Like [`pointer_position`], for a held button: the nearest position inside the grid. The
/// pointer may leave the grid, even the window, while the button is down, and whoever took the
/// press must still learn where it goes and that it was released. `None` only for a pointer or
/// a cell that has no size or place.
pub(super) fn held_position(
    point: bmux_frontend_runtime::input::PhysicalPoint,
    viewport: PresentationViewport,
    cell: [f32; 2],
    glass: &Glass,
) -> Option<[f64; 2]> {
    if !point.x.is_finite()
        || !point.y.is_finite()
        || !cell.iter().all(|value| value.is_finite() && *value > 0.0)
        || viewport.columns == 0
        || viewport.rows == 0
    {
        return None;
    }
    // The last position of the last cell: its far edge already belongs to the next one.
    let nearest = |position: f64, cells: u16| position.clamp(0.0, f64::from(cells).next_down());
    let [column, row] = through(
        glass,
        [point.x / f64::from(cell[0]), point.y / f64::from(cell[1])],
    );
    Some([
        nearest(column, viewport.columns),
        nearest(row, viewport.rows),
    ])
}

/// The cell shown at `position`, which is in cells too.
#[allow(clippy::cast_possible_truncation)] // Positions in a window, or close to one.
fn through(glass: &Glass, position: [f64; 2]) -> [f64; 2] {
    if glass.is_flat() {
        return position;
    }
    glass
        .content_at(position.map(|at| at as f32))
        .map(f64::from)
}

pub(super) fn accumulate_scroll(remainder: &mut [f64; 2], x: f64, y: f64) -> (i16, i16) {
    let mut steps = [0_i16; 2];
    for (axis, delta) in [x, y].into_iter().enumerate() {
        if !delta.is_finite() {
            continue;
        }
        let total = remainder[axis] + delta;
        let whole = total
            .trunc()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX));
        steps[axis] = whole as i16;
        remainder[axis] = (total - whole).clamp(-1.0, 1.0);
    }
    (steps[0], steps[1])
}

/// Whether a click's modifiers ask to open the link under it: cmd on macOS, ctrl elsewhere.
pub(super) const fn link_modifier(modifiers: bmux_frontend_runtime::input::Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.super_key
    } else {
        modifiers.control
    }
}

pub(super) fn native_pointer_icon(
    pointer: bmux_attach_pipeline::pointer_shape::ResolvedPointerShape,
) -> Option<bterm_native_platform::CursorIcon> {
    use bmux_attach_pipeline::pointer_shape::ResolvedPointerShape;
    use bmux_terminal_protocol::pointer_shape::PointerShape;
    use bterm_native_platform::CursorIcon;
    let ResolvedPointerShape::Shape(shape) = pointer else {
        return None;
    };
    Some(match shape {
        PointerShape::Alias => CursorIcon::Alias,
        PointerShape::Cell => CursorIcon::Cell,
        PointerShape::Copy => CursorIcon::Copy,
        PointerShape::Crosshair => CursorIcon::Crosshair,
        PointerShape::Default => CursorIcon::Default,
        PointerShape::EResize => CursorIcon::EResize,
        PointerShape::EwResize => CursorIcon::EwResize,
        PointerShape::Grab => CursorIcon::Grab,
        PointerShape::Grabbing => CursorIcon::Grabbing,
        PointerShape::Help => CursorIcon::Help,
        PointerShape::Move => CursorIcon::Move,
        PointerShape::NResize => CursorIcon::NResize,
        PointerShape::NeResize => CursorIcon::NeResize,
        PointerShape::NeswResize => CursorIcon::NeswResize,
        PointerShape::NoDrop => CursorIcon::NoDrop,
        PointerShape::NotAllowed => CursorIcon::NotAllowed,
        PointerShape::NsResize => CursorIcon::NsResize,
        PointerShape::NwResize => CursorIcon::NwResize,
        PointerShape::NwseResize => CursorIcon::NwseResize,
        PointerShape::Pointer => CursorIcon::Pointer,
        PointerShape::Progress => CursorIcon::Progress,
        PointerShape::SResize => CursorIcon::SResize,
        PointerShape::SeResize => CursorIcon::SeResize,
        PointerShape::SwResize => CursorIcon::SwResize,
        PointerShape::Text => CursorIcon::Text,
        PointerShape::VerticalText => CursorIcon::VerticalText,
        PointerShape::WResize => CursorIcon::WResize,
        PointerShape::Wait => CursorIcon::Wait,
        PointerShape::ZoomIn => CursorIcon::ZoomIn,
        PointerShape::ZoomOut => CursorIcon::ZoomOut,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_pointer_mapping_covers_css_and_keeps_hidden_distinct() {
        use bmux_attach_pipeline::pointer_shape::ResolvedPointerShape;
        use bmux_terminal_protocol::pointer_shape::PointerShape;
        use bterm_native_platform::CursorIcon;
        for shape in PointerShape::ALL {
            assert!(native_pointer_icon(ResolvedPointerShape::Shape(shape)).is_some());
        }
        assert_eq!(native_pointer_icon(ResolvedPointerShape::Hidden), None);
        assert_eq!(
            native_pointer_icon(ResolvedPointerShape::Shape(PointerShape::Grabbing)),
            Some(CursorIcon::Grabbing)
        );
        assert_eq!(
            native_pointer_icon(ResolvedPointerShape::Shape(PointerShape::Default)),
            Some(CursorIcon::Default)
        );
    }

    #[test]
    fn a_held_buttons_position_stays_inside_the_grid() {
        use bmux_frontend_runtime::input::PhysicalPoint;
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 1,
        };
        let cell = [10.0, 20.0];
        let held = |x, y| held_position(PhysicalPoint { x, y }, viewport, cell, &Glass::default());
        let inside = PhysicalPoint { x: 15.0, y: 30.0 };
        assert_eq!(
            held(15.0, 30.0),
            pointer_position(inside, viewport, cell, &Glass::default())
        );
        for (x, y, column, row) in [
            (-40.0, 30.0, 0, 1),
            (15.0, -0.5, 1, 0),
            (800.0, 480.0, 79, 23),
            (1.0e12, 1.0e12, 79, 23),
        ] {
            let position = held(x, y).unwrap();
            assert_eq!(
                [position[0].floor() as u16, position[1].floor() as u16],
                [column, row]
            );
            let again = PhysicalPoint {
                x: position[0] * 10.0,
                y: position[1] * 20.0,
            };
            assert!(pointer_position(again, viewport, cell, &Glass::default()).is_some());
        }
        assert_eq!(held(f64::NAN, 0.0), None);
        assert_eq!(held(0.0, f64::INFINITY), None);
        let point = PhysicalPoint { x: 1.0, y: 1.0 };
        assert_eq!(
            held_position(point, viewport, [0.0, 20.0], &Glass::default()),
            None
        );
    }

    /// Under curved glass the pointer finds the cell it is seen on, and a held button stays
    /// inside the grid where the glass shows none.
    #[test]
    fn the_pointer_finds_what_curved_glass_shows_under_it() {
        use bmux_frontend_runtime::input::PhysicalPoint;
        use bmux_render_shaders::{FrameUniforms, ParameterValues, Warp, WarpKind, WarpScalar};
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 1,
        };
        let cell = [10.0, 20.0];
        let barrel = Warp(vec![WarpKind::Barrel {
            amount: WarpScalar::Fixed(0.2),
        }]);
        let bent = barrel.bind(&[], &ParameterValues::default(), &FrameUniforms::default());
        let window = bmux_shader_control::Pane {
            area: [0.0, 0.0, 80.0, 24.0],
            warps: vec![bent],
        };
        let glass = Glass::new(Some(window), []);
        for cell_wanted in [[4.5, 2.5], [40.5, 12.5], [70.5, 3.5], [60.5, 20.5]] {
            let [x, y] = glass.shown_at(cell_wanted);
            let seen = PhysicalPoint {
                x: f64::from(x * cell[0]),
                y: f64::from(y * cell[1]),
            };
            let [column, row] = pointer_position(seen, viewport, cell, &glass).unwrap();
            assert_eq!(
                [column.floor(), row.floor()],
                cell_wanted.map(|at| f64::from(at.floor()))
            );
        }
        // The corner shows no cell.
        let corner = PhysicalPoint { x: 1.0, y: 1.0 };
        assert_eq!(pointer_position(corner, viewport, cell, &glass), None);
        assert_eq!(
            held_position(corner, viewport, cell, &glass),
            Some([0.0, 0.0])
        );
    }

    #[test]
    fn fractional_scroll_accumulates_and_rejects_nonfinite_input() {
        let mut remainder = [0.0; 2];
        assert_eq!(accumulate_scroll(&mut remainder, 0.4, -0.4), (0, 0));
        assert_eq!(accumulate_scroll(&mut remainder, 0.8, -0.8), (1, -1));
        assert_eq!(
            accumulate_scroll(&mut remainder, f64::NAN, f64::INFINITY),
            (0, 0)
        );
    }

    fn pointer_cell(
        point: bmux_frontend_runtime::input::PhysicalPoint,
        viewport: PresentationViewport,
        cell: [f32; 2],
    ) -> Option<(u16, u16)> {
        let [column, row] = pointer_position(point, viewport, cell, &Glass::default())?;
        Some((column.floor() as u16, row.floor() as u16))
    }

    #[test]
    fn native_pointer_projection_preserves_fractional_positions() {
        use bmux_frontend_runtime::input::PhysicalPoint;
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 1,
        };
        assert_eq!(
            pointer_position(
                PhysicalPoint { x: 15.0, y: 31.0 },
                viewport,
                [10.0, 20.0],
                &Glass::default()
            ),
            Some([1.5, 1.55])
        );
        assert_eq!(
            pointer_position(
                PhysicalPoint { x: 800.0, y: 1.0 },
                viewport,
                [10.0, 20.0],
                &Glass::default()
            ),
            None
        );
        assert_eq!(
            pointer_position(
                PhysicalPoint {
                    x: f64::NAN,
                    y: 1.0
                },
                viewport,
                [10.0, 20.0],
                &Glass::default()
            ),
            None
        );
    }

    #[test]
    fn pointer_projection_requires_visible_committed_cell_bounds() {
        use bmux_frontend_runtime::input::PhysicalPoint;
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 2,
        };
        assert_eq!(
            pointer_cell(PhysicalPoint { x: 15.0, y: 31.0 }, viewport, [10.0, 20.0]),
            Some((1, 1))
        );
        assert_eq!(
            pointer_cell(PhysicalPoint { x: 800.0, y: 1.0 }, viewport, [10.0, 20.0]),
            None
        );
        assert_eq!(
            pointer_cell(PhysicalPoint { x: -1.0, y: 1.0 }, viewport, [10.0, 20.0]),
            None
        );
        assert_eq!(
            pointer_cell(
                PhysicalPoint {
                    x: f64::NAN,
                    y: 1.0
                },
                viewport,
                [10.0, 20.0]
            ),
            None
        );
    }
}
