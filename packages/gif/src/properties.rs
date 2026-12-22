//! Property tests: random animations round-trip through the animation encoder
//! and the compositor; LZW streams round-trip against a textbook implementation
//! written independently here, at every minimum code size, through full tables,
//! immediate and deferred clears.

use std::collections::HashMap;

use super::{
    AnimationEncoder, AnimationOptions, Compositor, DEFAULT_MEMORY_LIMIT, Dither, PaletteMode,
    Quantizer, Rect, Repeat, lzw,
};

/// A deterministic xorshift stream.
struct Rng(u64);

impl Rng {
    const fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }

    fn below_usize(&mut self, bound: usize) -> usize {
        usize::try_from(self.below(bound as u64)).unwrap()
    }

    fn below_u16(&mut self, bound: u16) -> u16 {
        u16::try_from(self.below(u64::from(bound))).unwrap()
    }
}

fn normalize(rgba: &[u8]) -> Vec<u8> {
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

type Playback = Vec<(Vec<u8>, u64)>;

fn push(playback: &mut Playback, screen: Vec<u8>, duration: u64) {
    if duration == 0 {
        return;
    }
    match playback.last_mut() {
        Some((last, total)) if *last == screen => *total += duration,
        _ => playback.push((screen, duration)),
    }
}

fn decoded(gif: &[u8]) -> Playback {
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

/// A random animation: frames edited by rectangles of colours from a pool,
/// some transparent, some repeated unchanged.
struct Animation {
    width: u16,
    height: u16,
    frames: Vec<(Vec<u8>, u64, Vec<Rect>)>,
}

fn animation(rng: &mut Rng, pool: &[[u8; 4]]) -> Animation {
    let width = 1 + rng.below_u16(24);
    let height = 1 + rng.below_u16(16);
    let mut canvas: Vec<u8> = (0..usize::from(width) * usize::from(height))
        .flat_map(|_| pool[rng.below_usize(pool.len())])
        .collect();
    let mut frames = Vec::new();
    for _ in 0..1 + rng.below(10) {
        let mut damage = Vec::new();
        for _ in 0..rng.below(4) {
            let rect = Rect::new(
                rng.below_u16(width),
                rng.below_u16(height),
                1 + rng.below_u16(width),
                1 + rng.below_u16(height),
            );
            let solid = rng.below(2) == 0;
            let color = pool[rng.below_usize(pool.len())];
            let clipped = rect.clip(width, height);
            for y in clipped.top..clipped.top + clipped.height {
                for x in clipped.left..clipped.left + clipped.width {
                    let at = (usize::from(y) * usize::from(width) + usize::from(x)) * 4;
                    let color = if solid {
                        color
                    } else {
                        pool[rng.below_usize(pool.len())]
                    };
                    canvas[at..at + 4].copy_from_slice(&color);
                }
            }
            // Damage may spill past the screen and overlap.
            damage.push(rect);
            if rng.below(3) == 0 {
                damage.push(Rect::new(
                    rng.below_u16(width),
                    rng.below_u16(height),
                    rng.below_u16(5),
                    rng.below_u16(5),
                ));
            }
        }
        let delay = match rng.below(8) {
            0 => 0,
            1 => 65_535 + rng.below(70_000),
            _ => 1 + rng.below(30),
        };
        frames.push((canvas.clone(), delay, damage));
    }
    Animation {
        width,
        height,
        frames,
    }
}

fn pool(rng: &mut Rng, colors: usize) -> Vec<[u8; 4]> {
    (0..colors)
        .map(|_| {
            let [r, g, b, a, ..] = rng.next().to_le_bytes();
            // A quarter transparent; alpha otherwise arbitrary (one bit counts).
            [r, g, b, if a < 64 { 0 } else { a }]
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Delays,
    Damage,
    Timeline,
}

fn encode(animation: &Animation, options: &AnimationOptions, mode: Mode) -> Vec<u8> {
    let mut encoder = AnimationEncoder::new(
        Vec::new(),
        animation.width,
        animation.height,
        options.clone(),
    )
    .unwrap();
    let mut at = 0;
    for (rgba, delay, damage) in &animation.frames {
        // Explicit delays are u16; longer ones exercise the timeline.
        let short = u16::try_from(*delay).unwrap_or(u16::MAX);
        match mode {
            Mode::Delays => encoder.add_frame(rgba, short),
            Mode::Damage => encoder.add_frame_with_damage(rgba, short, damage),
            Mode::Timeline => encoder.add_frame_at(rgba, Some(damage), at),
        }
        .unwrap();
        at += delay;
    }
    match mode {
        Mode::Timeline => encoder.finish_at(at),
        _ => encoder.finish(),
    }
    .unwrap()
}

fn expected(animation: &Animation, mode: Mode) -> Playback {
    let mut playback = Playback::new();
    for (rgba, delay, _) in &animation.frames {
        let delay = match mode {
            Mode::Timeline => *delay,
            _ => u64::from(u16::try_from(*delay).unwrap_or(u16::MAX)),
        };
        push(&mut playback, normalize(rgba), delay);
    }
    playback
}

fn options(rng: &mut Rng) -> AnimationOptions {
    AnimationOptions {
        repeat: if rng.below(2) == 0 {
            Repeat::Infinite
        } else {
            Repeat::Finite(rng.below_u16(5))
        },
        palette: PaletteMode::PerFrame {
            quantizer: if rng.below(2) == 0 {
                Quantizer::Wu
            } else {
                Quantizer::NeuQuant {
                    sample_factor: 1 + i32::try_from(rng.below(30)).unwrap(),
                }
            },
            dither: [
                Dither::None,
                Dither::FloydSteinberg,
                Dither::Ordered { strength: 32 },
            ][rng.below_usize(3)],
        },
        deltas: rng.below(4) != 0,
        merge_duplicates: rng.below(4) != 0,
        min_keep_run: 1 + rng.below_u16(16),
        threads: 1 + rng.below_usize(4),
    }
}

#[test]
fn random_animations_with_exact_palettes_play_back_exactly() {
    let mut rng = Rng(0x5eed_0001);
    for case in 0..600 {
        let colors = 1 + rng.below_usize(255);
        let pool = pool(&mut rng, colors);
        let animation = animation(&mut rng, &pool);
        let options = options(&mut rng);
        let mode = [Mode::Delays, Mode::Damage, Mode::Timeline][rng.below_usize(3)];
        let gif = encode(&animation, &options, mode);
        assert_eq!(
            decoded(&gif),
            expected(&animation, mode),
            "case {case}: {colors} colours, {options:?}, {mode:?}"
        );
        let cores = std::thread::available_parallelism().map_or(4, core::num::NonZero::get);
        for threads in [1, 2, 7, cores] {
            let options = AnimationOptions {
                threads,
                ..options.clone()
            };
            assert_eq!(
                encode(&animation, &options, mode),
                gif,
                "case {case}: the same bytes on {threads} threads"
            );
        }
    }
}

#[test]
fn random_animations_with_a_global_palette_play_back_exactly() {
    let mut rng = Rng(0x5eed_0002);
    for case in 0..200 {
        let colors = 1 + rng.below_usize(200);
        let pool = pool(&mut rng, colors);
        let palette = pool
            .iter()
            .flat_map(|color| [color[0], color[1], color[2]])
            .collect();
        let animation = animation(&mut rng, &pool);
        let options = AnimationOptions {
            palette: PaletteMode::Global {
                palette,
                dither: [Dither::None, Dither::FloydSteinberg][rng.below_usize(2)],
            },
            ..options(&mut rng)
        };
        let mode = [Mode::Delays, Mode::Damage, Mode::Timeline][rng.below_usize(3)];
        let gif = encode(&animation, &options, mode);
        assert_eq!(
            decoded(&gif),
            expected(&animation, mode),
            "case {case}: {options:?}, {mode:?}"
        );
    }
}

#[test]
fn quantized_frames_keep_transparency_timing_and_stay_close() {
    let mut rng = Rng(0x5eed_0003);
    for case in 0..80 {
        // More colours than a palette holds.
        let colors = 300 + rng.below_usize(2000);
        let pool = pool(&mut rng, colors);
        let animation = animation(&mut rng, &pool);
        let options = AnimationOptions {
            merge_duplicates: false,
            ..options(&mut rng)
        };
        let gif = encode(&animation, &options, Mode::Delays);
        let mut compositor = Compositor::new(&gif, DEFAULT_MEMORY_LIMIT).unwrap();
        let mut screens = Vec::new();
        while let Some(frame) = compositor.next_frame().unwrap() {
            screens.push((normalize(frame.rgba), frame.info.delay));
        }
        // Without merging, one GIF frame per source frame unless a hold splits.
        let mut screens = screens.into_iter();
        for (index, (rgba, delay, _)) in animation.frames.iter().enumerate() {
            let source = normalize(rgba);
            let mut total = 0;
            let mut shown = None;
            while total < u64::from(u16::try_from(*delay).unwrap_or(u16::MAX)) || shown.is_none() {
                let (screen, delay) = screens.next().unwrap();
                total += u64::from(delay);
                shown.get_or_insert(screen);
            }
            let shown = shown.unwrap();
            let mut error = 0_u64;
            for (a, b) in source
                .as_chunks::<4>()
                .0
                .iter()
                .zip(shown.as_chunks::<4>().0)
            {
                assert_eq!(a[3], b[3], "case {case} frame {index}: transparency");
                error += (0..3).map(|c| u64::from(a[c].abs_diff(b[c]))).sum::<u64>();
            }
            let mean = error / (source.len() as u64 / 4 * 3).max(1);
            assert!(mean <= 48, "case {case} frame {index}: mean error {mean}");
        }
    }
}

/// A textbook GIF LZW encoder over symbols below `1 << min_size`. When the
/// table is full it clears after `deferred` more codes (`None`: never).
fn reference_encode(symbols: &[u16], min_size: u8, deferred: Option<usize>) -> Vec<u8> {
    let clear = 1_u16 << min_size;
    let end = clear + 1;
    let mut out = Vec::new();
    let (mut buffer, mut bits) = (0_u64, 0_u32);
    let mut put = |code: u16, width: u8, out: &mut Vec<u8>| {
        buffer |= u64::from(code) << bits;
        bits += u32::from(width);
        while bits >= 8 {
            out.push(buffer.to_le_bytes()[0]);
            buffer >>= 8;
            bits -= 8;
        }
    };
    let mut dictionary = HashMap::new();
    let mut next = end + 1;
    let mut width = min_size + 1;
    let mut full_for = 0;
    put(clear, width, &mut out);
    let mut current: Option<u16> = None;
    for &symbol in symbols {
        let Some(prefix) = current else {
            current = Some(symbol);
            continue;
        };
        if let Some(&code) = dictionary.get(&(prefix, symbol)) {
            current = Some(code);
            continue;
        }
        put(prefix, width, &mut out);
        if next < 4096 {
            dictionary.insert((prefix, symbol), next);
            next += 1;
            if next > (1 << width) && width < 12 {
                width += 1;
            }
        } else {
            full_for += 1;
            if deferred.is_some_and(|after| full_for > after) {
                put(clear, width, &mut out);
                dictionary.clear();
                next = end + 1;
                width = min_size + 1;
                full_for = 0;
            }
        }
        current = Some(symbol);
    }
    if let Some(prefix) = current {
        put(prefix, width, &mut out);
        if next < 4096 {
            next += 1;
            if next > (1 << width) && width < 12 {
                width += 1;
            }
        }
    }
    put(end, width, &mut out);
    if bits > 0 {
        out.push(buffer.to_le_bytes()[0]);
    }
    out
}

/// A textbook GIF LZW decoder; `None` for an invalid stream.
fn reference_decode(data: &[u8], min_size: u8) -> Option<Vec<u16>> {
    let clear = 1_u16 << min_size;
    let end = clear + 1;
    let reset = || -> Vec<Vec<u16>> {
        (0..clear)
            .map(|symbol| vec![symbol])
            .chain([Vec::new(), Vec::new()])
            .collect()
    };
    let mut table = reset();
    let mut width = min_size + 1;
    let mut previous: Option<u16> = None;
    let mut out = Vec::new();
    let (mut buffer, mut bits, mut at) = (0_u64, 0_u32, 0);
    loop {
        while bits < u32::from(width) {
            buffer |= u64::from(*data.get(at)?) << bits;
            at += 1;
            bits += 8;
        }
        let code = u16::try_from(buffer & ((1 << width) - 1)).ok()?;
        buffer >>= width;
        bits -= u32::from(width);
        if code == clear {
            table = reset();
            width = min_size + 1;
            previous = None;
            continue;
        }
        if code == end {
            return Some(out);
        }
        let word = match (table.get(usize::from(code)), previous) {
            (Some(word), _) if !word.is_empty() => word.clone(),
            (_, Some(previous)) if usize::from(code) == table.len() => {
                let mut word = table[usize::from(previous)].clone();
                word.push(word[0]);
                word
            }
            _ => return None,
        };
        if let Some(previous) = previous
            && table.len() < 4096
        {
            let mut entry = table[usize::from(previous)].clone();
            entry.push(word[0]);
            table.push(entry);
            if table.len() == 1 << width && width < 12 {
                width += 1;
            }
        }
        out.extend_from_slice(&word);
        previous = Some(code);
    }
}

/// Decode with the crate's decoder in small output windows.
fn decode(data: &[u8], min_size: u8, len: usize) -> Vec<u8> {
    let mut decoder = lzw::Decoder::new(min_size);
    let mut out = vec![0; len];
    let mut written = 0;
    let mut input = data;
    let mut stalls = 0;
    while written < len {
        let end = (written + 1 + (written % 37)).min(len);
        let step = decoder.decode(input, &mut out[written..end]);
        assert!(step.status.is_ok(), "invalid code at {written} of {len}");
        if step.consumed_in == 0 && step.consumed_out == 0 {
            stalls += 1;
            assert!(stalls < 4, "decoder stalled at {written} of {len}");
        }
        input = &input[step.consumed_in..];
        written += step.consumed_out;
    }
    out
}

/// Symbols with long runs and repeats (long words) and noise (table growth).
fn symbols(rng: &mut Rng, len: usize, min_size: u8) -> Vec<u16> {
    let limit = 1_u64 << min_size;
    let mut symbols = Vec::with_capacity(len);
    while symbols.len() < len {
        match rng.below(3) {
            0 => {
                let symbol = u16::try_from(rng.below(limit)).unwrap();
                symbols.extend(std::iter::repeat_n(symbol, 1 + rng.below_usize(40)));
            }
            1 if symbols.len() > 8 => {
                let start = rng.below_usize(symbols.len() - 4);
                let run = rng.below_usize(symbols.len() - start).min(64);
                symbols.extend_from_within(start..start + run);
            }
            _ => symbols
                .extend((0..1 + rng.below(30)).map(|_| u16::try_from(rng.below(limit)).unwrap())),
        }
    }
    symbols.truncate(len);
    symbols
}

#[test]
fn lzw_encoder_output_decodes_with_the_reference_at_every_code_size() {
    let mut rng = Rng(0x5eed_0004);
    let mut full_encoder = lzw::FullEncoder::default();
    for min_size in 2..=8_u8 {
        for len in [0, 1, 2, 3, 100, 4095, 4096, 4097, 20_000, 120_000] {
            let input: Vec<u8> = symbols(&mut rng, len, min_size)
                .into_iter()
                .map(|symbol| u8::try_from(symbol).unwrap())
                .collect();
            let mut parity = Vec::new();
            lzw::encode(&input, min_size, &mut parity);
            let mut full = Vec::new();
            full_encoder.encode(&input, min_size, &mut full);
            for encoded in [parity, full] {
                let reference = reference_decode(&encoded, min_size).expect("valid stream");
                assert!(
                    reference
                        .iter()
                        .copied()
                        .eq(input.iter().map(|&b| u16::from(b))),
                    "min size {min_size}, {len} symbols"
                );
                assert_eq!(decode(&encoded, min_size, len), input);
            }
        }
    }
}

#[test]
fn lzw_decoder_reads_reference_streams_with_immediate_deferred_and_no_clears() {
    let mut rng = Rng(0x5eed_0005);
    // Minimum code sizes 2 to 11 (size 1, which the decoder also reads, has no
    // agreed width rule and is covered by a fixture); codes grow to 12 bits.
    for min_size in 2..=11_u8 {
        for deferred in [Some(0), Some(1), Some(300), None] {
            for len in [1, 5000, 60_000] {
                let input = symbols(&mut rng, len, min_size);
                let stream = reference_encode(&input, min_size, deferred);
                assert_eq!(
                    reference_decode(&stream, min_size).as_deref(),
                    Some(&input[..]),
                    "the reference itself, min size {min_size}"
                );
                // Literals beyond a byte keep their low byte.
                let expected: Vec<u8> =
                    input.iter().map(|symbol| symbol.to_le_bytes()[0]).collect();
                assert_eq!(
                    decode(&stream, min_size, len),
                    expected,
                    "min size {min_size}, clear {deferred:?}, {len} symbols"
                );
            }
        }
    }
}
