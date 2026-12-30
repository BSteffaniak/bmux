//! Whether shaders that move draw now.
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShaderTurn {
    Draw,
    /// Nothing before then.
    Wake(Instant),
    Nothing,
}

/// What to do about a frame `due`. `answered` is whether the window system took the last one:
/// if not, its answer wakes the window. `free` is whether every event waiting was handled and
/// nothing was drawn meanwhile. A look whose frames take longer than they last is always due,
/// and must not draw one for each key of a burst.
pub(super) fn shader_turn(
    due: Option<Instant>,
    now: Instant,
    answered: bool,
    free: bool,
) -> ShaderTurn {
    match due {
        Some(due) if due > now => ShaderTurn::Wake(due),
        Some(_) if answered && free => ShaderTurn::Draw,
        Some(_) if answered => ShaderTurn::Wake(now),
        _ => ShaderTurn::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_late_look_draws_once_the_events_waiting_were_handled() {
        let now = Instant::now();
        let late = now.checked_sub(Duration::from_millis(5)).unwrap();
        assert_eq!(
            shader_turn(Some(late), now, true, false),
            ShaderTurn::Wake(now)
        );
        assert_eq!(shader_turn(Some(late), now, true, true), ShaderTurn::Draw);
    }

    #[test]
    fn a_frame_waits_for_its_time_and_for_the_answer_to_the_last() {
        let now = Instant::now();
        let next = now + Duration::from_millis(5);
        assert_eq!(
            shader_turn(Some(next), now, true, true),
            ShaderTurn::Wake(next)
        );
        assert_eq!(
            shader_turn(Some(now), now, false, true),
            ShaderTurn::Nothing
        );
        assert_eq!(shader_turn(None, now, true, true), ShaderTurn::Nothing);
    }
}
