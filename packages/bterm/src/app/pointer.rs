//! The window's pointer over the presentation: cell coordinates, icons and scroll steps.
use super::PresentationViewport;

/// Convert framebuffer pixels to fractional presentation coordinates. Content
/// cell mapping belongs to the committed CLI compositor, not this adapter.
pub(super) fn pointer_position(
    point: bmux_frontend_runtime::input::PhysicalPoint,
    viewport: PresentationViewport,
    cell: [f32; 2],
) -> Option<[f64; 2]> {
    if !point.x.is_finite()
        || !point.y.is_finite()
        || point.x < 0.0
        || point.y < 0.0
        || !cell.iter().all(|value| value.is_finite() && *value > 0.0)
    {
        return None;
    }
    let position = [point.x / f64::from(cell[0]), point.y / f64::from(cell[1])];
    (position[0] < f64::from(viewport.columns) && position[1] < f64::from(viewport.rows))
        .then_some(position)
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
    fn fractional_scroll_accumulates_and_rejects_nonfinite_input() {
        let mut remainder = [0.0; 2];
        assert_eq!(accumulate_scroll(&mut remainder, 0.4, -0.4), (0, 0));
        assert_eq!(accumulate_scroll(&mut remainder, 0.8, -0.8), (1, -1));
        assert_eq!(
            accumulate_scroll(&mut remainder, f64::NAN, f64::INFINITY),
            (0, 0)
        );
    }
}
