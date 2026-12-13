//! Arbitrary animations through the animation encoder: whatever the frames,
//! options and damage, decoding the GIF shows exactly the source frames for
//! exactly their durations (colours are drawn from at most 255 per frame, so
//! palettes are exact), and encoding again gives the same bytes.
#![no_main]

use bmux_gif::{AnimationEncoder, AnimationOptions, Compositor, Rect, Repeat};
use libfuzzer_sys::fuzz_target;

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn byte(&mut self) -> u8 {
        let Some((&first, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        first
    }

    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.byte(), self.byte()])
    }
}

type Playback = Vec<(Vec<u8>, u64)>;

fn normalize(rgba: &[u8]) -> Vec<u8> {
    rgba.chunks_exact(4)
        .flat_map(|p| if p[3] == 0 { [0; 4] } else { [p[0], p[1], p[2], 255] })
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

fuzz_target!(|data: &[u8]| {
    let mut input = Input(data);
    let width = u16::from(input.byte() % 24) + 1;
    let height = u16::from(input.byte() % 16) + 1;
    let flags = input.byte();
    let options = AnimationOptions {
        repeat: if flags & 1 == 0 { Repeat::Infinite } else { Repeat::Finite(2) },
        deltas: flags & 2 == 0,
        merge_duplicates: flags & 4 == 0,
        ..AnimationOptions::default()
    };
    let timeline = flags & 8 != 0;
    // A pool of up to 255 colours, a quarter of them transparent.
    let pool: Vec<[u8; 4]> = (0..usize::from(input.byte()) + 1)
        .map(|_| {
            let [r, g, b, a] = [input.byte(), input.byte(), input.byte(), input.byte()];
            [r, g, b, if a < 64 { 0 } else { a }]
        })
        .collect();
    let pixels = usize::from(width) * usize::from(height);
    let mut canvas: Vec<u8> = (0..pixels)
        .flat_map(|_| pool[usize::from(input.byte()) % pool.len()])
        .collect();
    let mut frames = Vec::new();
    for _ in 0..(input.byte() % 8) + 1 {
        let mut damage = Vec::new();
        for _ in 0..input.byte() % 4 {
            let rect = Rect::new(
                u16::from(input.byte()) % width,
                u16::from(input.byte()) % height,
                u16::from(input.byte()) % width + 1,
                u16::from(input.byte()) % height + 1,
            );
            let color = pool[usize::from(input.byte()) % pool.len()];
            let clipped = rect.clip(width, height);
            for y in clipped.top..clipped.top + clipped.height {
                for x in clipped.left..clipped.left + clipped.width {
                    let at = (usize::from(y) * usize::from(width) + usize::from(x)) * 4;
                    canvas[at..at + 4].copy_from_slice(&color);
                }
            }
            damage.push(rect);
        }
        let delay = if input.byte() & 1 == 0 { u64::from(input.byte() % 8) } else { u64::from(input.u16()) * 3 };
        frames.push((canvas.clone(), delay, damage));
    }

    let encode = || {
        let mut encoder = AnimationEncoder::new(Vec::new(), width, height, options.clone()).unwrap();
        let mut at = 0;
        for (rgba, delay, damage) in &frames {
            if timeline {
                encoder.add_frame_at(rgba, Some(damage), at).unwrap();
            } else {
                let delay = u16::try_from(*delay).unwrap_or(u16::MAX);
                encoder.add_frame_with_damage(rgba, delay, damage).unwrap();
            }
            at += delay;
        }
        if timeline { encoder.finish_at(at) } else { encoder.finish() }.unwrap()
    };
    let gif = encode();
    assert_eq!(encode(), gif, "deterministic");

    let mut expected = Playback::new();
    for (rgba, delay, _) in &frames {
        let delay = if timeline { *delay } else { u64::from(u16::try_from(*delay).unwrap_or(u16::MAX)) };
        push(&mut expected, normalize(rgba), delay);
    }
    let mut decoded = Playback::new();
    let mut compositor = Compositor::new(&gif, u64::MAX).unwrap();
    while let Some(frame) = compositor.next_frame().unwrap() {
        push(&mut decoded, normalize(frame.rgba), u64::from(frame.info.delay));
    }
    assert!(decoded == expected, "playback differs");
});
