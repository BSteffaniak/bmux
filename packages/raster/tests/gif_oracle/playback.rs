//! Playback equivalence: what a viewer shows, as screens and how long each lasts.

use super::cases::{Case, Timing};
use bmux_raster::gif::{AnimationEncoder, Compositor, DEFAULT_MEMORY_LIMIT};

/// Screens (RGBA, alpha one bit, transparent pixels all zero) with their
/// durations in centiseconds: zero-length screens dropped, equal neighbours
/// merged.
pub type Playback = Vec<(Vec<u8>, u64)>;

/// Alpha reduced to one bit; transparent pixels lose their colour.
pub fn normalize(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|pixel| {
            if pixel[3] == 0 {
                [0; 4]
            } else {
                [pixel[0], pixel[1], pixel[2], 0xff]
            }
        })
        .collect()
}

fn push(playback: &mut Playback, screen: Vec<u8>, duration: u64) {
    if duration == 0 {
        return;
    }
    match playback.last_mut() {
        Some((last, total)) if *last == screen => *total += duration,
        _ => playback.push((screen, duration)),
    }
}

/// What the case's source frames show.
pub fn expected(case: &Case) -> Playback {
    let mut playback = Playback::new();
    for (index, frame) in case.frames.iter().enumerate() {
        let duration = match frame.timing {
            Timing::Delay(delay) => u64::from(delay),
            Timing::At(at) => {
                let next = case.frames.get(index + 1).map_or_else(
                    || case.end.unwrap_or(at),
                    |next| match next.timing {
                        Timing::At(next) => next,
                        Timing::Delay(_) => at,
                    },
                );
                next.saturating_sub(at)
            }
        };
        push(&mut playback, normalize(&frame.rgba), duration);
    }
    playback
}

/// What a GIF shows, through `Compositor`.
pub fn decoded(gif: &[u8]) -> Playback {
    let mut compositor = Compositor::new(gif, DEFAULT_MEMORY_LIMIT).unwrap();
    let mut playback = Playback::new();
    while let Some(frame) = compositor.next_frame().unwrap() {
        push(
            &mut playback,
            normalize(frame.rgba),
            u64::from(frame.info.delay),
        );
    }
    playback
}

/// Encode a case with the animation encoder.
pub fn encode(case: &Case) -> Vec<u8> {
    let mut encoder =
        AnimationEncoder::new(Vec::new(), case.width, case.height, case.options.clone()).unwrap();
    for frame in &case.frames {
        match (frame.timing, frame.damage.as_deref()) {
            (Timing::Delay(delay), None) => encoder.add_frame(&frame.rgba, delay),
            (Timing::Delay(delay), Some(damage)) => {
                encoder.add_frame_with_damage(&frame.rgba, delay, damage)
            }
            (Timing::At(at), damage) => encoder.add_frame_at(&frame.rgba, damage, at),
        }
        .unwrap();
    }
    match case.end {
        Some(end) => encoder.finish_at(end),
        None => encoder.finish(),
    }
    .unwrap()
}
