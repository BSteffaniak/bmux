//! A slider whose track shows the colors it leads to.

use bmux_color::Rgb;
use bmux_plugin::{AttachPointerButton, AttachPointerPhase, ExtensionRect as Rect};
use bmux_plugin_ui::{Element, Pointer};

use crate::paint::{Paint, on};

/// Paint a track of `cells` columns, two colors in each, with the handle at `value` (from 0 to
/// 1). `color` gives the color at a place of the track.
pub fn track(
    out: &mut Paint,
    (x, y): (u16, u16),
    cells: u16,
    value: f64,
    color: impl Fn(f64) -> Rgb,
) {
    if cells == 0 {
        return;
    }
    let handle = cell(value, cells);
    let half = |at: u16, side: f64| (f64::from(at) + side) / f64::from(cells);
    out.colored(
        x,
        y,
        '▌',
        (0..cells).map(|at| on(color(half(at, 0.25)), color(half(at, 0.75)))),
    );
    let under = color(value);
    let mark = if Rgb::WHITE.contrast_ratio(under) >= Rgb::BLACK.contrast_ratio(under) {
        Rgb::WHITE
    } else {
        Rgb::BLACK
    };
    out.text(x + handle, y, "┃", on(mark, under).bold());
}

/// The column of `value` on a track of `cells`.
fn cell(value: f64, cells: u16) -> u16 {
    let last = f64::from(cells.saturating_sub(1));
    let value = if value.is_nan() { 0.0 } else { value };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within 0..=65534.
    {
        (value.clamp(0.0, 1.0) * last).round() as u16
    }
}

/// The value at column `x` of a track of `cells`; a drag may be outside of it.
#[must_use]
pub fn value_at(x: i32, cells: u16) -> f64 {
    let last = f64::from(cells.saturating_sub(1).max(1));
    (f64::from(x) / last).clamp(0.0, 1.0)
}

/// What takes the presses, drags and wheel steps over the track at `at`, to be placed there.
/// `set` gets the value under the pointer, `turn` how far the wheel turned.
pub fn input<Msg: Clone>(
    key: &str,
    at: Rect,
    set: impl Fn(f64) -> Msg + Send + Sync + 'static,
    turn: impl Fn(i16) -> Msg + Send + Sync + 'static,
) -> Element<Msg> {
    let cells = at.w;
    Element::empty()
        .fill()
        .key(key.to_owned())
        .role("slider")
        .on_scroll(turn)
        .on_pointer(move |pointer: &Pointer| {
            let held = pointer.button == Some(AttachPointerButton::Left);
            match pointer.phase {
                AttachPointerPhase::Down if held => Some(set(value_at(pointer.x, cells))),
                AttachPointerPhase::Drag => Some(set(value_at(pointer.x, cells))),
                _ => None,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_column_and_its_value_agree() {
        for cells in [2, 7, 40] {
            for column in 0..cells {
                assert_eq!(cell(value_at(i32::from(column), cells), cells), column);
            }
        }
        assert!(value_at(-4, 10).abs() < f64::EPSILON);
        assert!((value_at(99, 10) - 1.0).abs() < f64::EPSILON);
        assert_eq!(cell(f64::NAN, 10), 0);
        assert_eq!(cell(0.5, 1), 0);
    }
}
