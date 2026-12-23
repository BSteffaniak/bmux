use super::super::{decode, encode};
use super::{SixelPalette, encode_adaptive, encode_with};
use crate::config::{SixelDither, SixelOptions};
use crate::model::{PixelBuffer, PixelFormat};

fn picture(width: u32, height: u32, color: impl Fn(u32, u32) -> [u8; 4]) -> PixelBuffer {
    PixelBuffer {
        width,
        height,
        format: PixelFormat::Rgba8,
        data: (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .flat_map(|(x, y)| color(x, y))
            .collect(),
    }
}

/// Smooth, with far more than 256 colours.
fn sky(x: u32, y: u32) -> [u8; 4] {
    let level = |value: u32| u8::try_from(value.min(255)).unwrap();
    [
        level(40 + x / 2 + y / 3),
        level(90 + y),
        level(160 + y / 2 + x / 4),
        255,
    ]
}

fn alone(pixels: &PixelBuffer, options: &SixelOptions) -> Vec<u8> {
    encode_adaptive(pixels, options, || false).unwrap().unwrap()
}

fn next(pixels: &PixelBuffer, earlier: &SixelPalette) -> SixelPalette {
    SixelPalette::choose(pixels, &SixelOptions::default(), &[earlier], || false)
        .unwrap()
        .unwrap()
}

/// What a terminal shows, by pixel.
fn show(body: &[u8]) -> Vec<[u8; 4]> {
    decode(body).unwrap().data.as_chunks::<4>().0.to_vec()
}

fn error(pixels: &PixelBuffer, body: &[u8]) -> u64 {
    pixels
        .data
        .iter()
        .zip(decode(body).unwrap().data)
        .map(|(&a, b)| u64::from(a.abs_diff(b)).pow(2))
        .sum()
}

/// How many registers the body defines.
fn registers(body: &[u8]) -> usize {
    String::from_utf8_lossy(body).matches(";2;").count()
}

#[test]
fn few_colours_are_shown_exactly_and_survive_encoding_again() {
    // As many colours as registers, and none on the fixed encoder's cube.
    let pixels = picture(32, 24, |x, y| {
        let color = (x / 2 + y / 2 * 16) % 256;
        [
            (color % 16 * 11 + 3) as u8,
            (color / 16 * 13 + 5) as u8,
            77,
            255,
        ]
    });
    let options = SixelOptions::default().dither(SixelDither::ErrorDiffusion);
    let body = alone(&pixels, &options);
    let shown = decode(&body).unwrap();
    for (a, b) in pixels.data.iter().zip(&shown.data) {
        // Hundredths, and the decoder rounds down.
        assert!(a.abs_diff(*b) <= 2, "{a} {b}");
    }
    let again = decode(&alone(&shown, &options)).unwrap();
    assert_eq!(again, shown);
}

#[test]
fn gradients_are_far_closer_than_with_the_fixed_colours() {
    let pixels = picture(200, 150, sky);
    let fixed = error(&pixels, &encode(&pixels).unwrap());
    for (colors, times) in [(256, 40), (64, 10), (16, 2)] {
        let options = SixelOptions::default().colors(colors).approximated(colors);
        let body = alone(&pixels, &options);
        assert!(registers(&body) <= usize::from(colors));
        let adaptive = error(&pixels, &body);
        assert!(adaptive * times < fixed, "{colors}: {adaptive} {fixed}");
    }
}

/// More colours, but fewer bytes: runs go on over what is written later.
#[test]
fn a_gradient_takes_no_more_bytes_than_with_the_fixed_colours() {
    let pixels = picture(320, 320, |x, y| {
        [x, y, x + y, 255].map(|level| level.to_le_bytes()[0])
    });
    let fixed = encode(&pixels).unwrap();
    let body = alone(&pixels, &SixelOptions::default());
    let palette = SixelPalette::choose(&pixels, &SixelOptions::default(), &[], || false);
    assert!(palette.unwrap().unwrap().len() <= 128);
    assert!(body.len() < fixed.len(), "{} {}", body.len(), fixed.len());
    assert!(error(&pixels, &body) * 3 < error(&pixels, &fixed));
}

/// The same on every system.
#[test]
fn the_bytes_are_recorded() {
    let pixels = picture(97, 61, sky);
    let recorded = [
        (SixelDither::None, 0xd0e7_6862_9ba8_0cf5),
        (SixelDither::Ordered, 0x1e9c_4a70_d309_a11c),
        (SixelDither::ErrorDiffusion, 0xd7d9_a2ec_58a2_aa91),
    ];
    for (dither, expected) in recorded {
        let body = alone(&pixels, &SixelOptions::default().colors(32).dither(dither));
        let hash = body.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        });
        assert_eq!(hash, expected, "{dither:?}: {hash:#x}");
    }
}

#[test]
fn transparent_pixels_stay_clear_over_a_black_register() {
    let pixels = picture(60, 40, |x, y| {
        let [r, g, b, _] = sky(x * 3, y * 4);
        [r, g, b, if (x / 5 + y / 7) % 3 == 0 { 127 } else { 128 }]
    });
    let body = alone(&pixels, &SixelOptions::default().colors(32));
    for (shown, source) in show(&body).iter().zip(pixels.data.as_chunks::<4>().0) {
        assert_eq!(shown[3] == 0, source[3] < 128);
    }
    let palette = SixelPalette::choose(&pixels, &SixelOptions::default().colors(32), &[], || false);
    assert_eq!(palette.unwrap().unwrap().colors[0], [0; 3]);
    let nothing = picture(9, 13, |_, _| [9, 9, 9, 0]);
    let body = alone(&nothing, &SixelOptions::default());
    assert_eq!(body, b"\"1;1;9;13--");
}

#[test]
fn every_pixel_takes_its_nearest_register() {
    let mut state = 0x91e1_0da5_u32;
    for (width, height) in [(1, 1), (3, 7), (40, 5), (33, 19), (5, 90)] {
        let mut pixels = picture(width, height, |_, _| [0; 4]);
        for byte in &mut pixels.data {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state.to_le_bytes()[1];
        }
        let options = SixelOptions::default().colors(20);
        let palette = SixelPalette::choose(&pixels, &options, &[], || false)
            .unwrap()
            .unwrap();
        let body = encode_with(&pixels, &palette, &options, || false)
            .unwrap()
            .unwrap();
        for (shown, source) in show(&body).iter().zip(pixels.data.as_chunks::<4>().0) {
            if source[3] < 128 {
                assert_eq!(*shown, [0; 4]);
                continue;
            }
            let register = (0..palette.len())
                .min_by_key(|&register| {
                    (0..3)
                        .map(|c| u32::from(palette.colors[register][c].abs_diff(source[c])).pow(2))
                        .sum::<u32>()
                })
                .unwrap();
            let [r, g, b] = palette.percents[register]
                .map(|percent| u8::try_from(u32::from(percent) * 255 / 100).unwrap());
            assert_eq!(*shown, [r, g, b, 255], "{width}x{height}");
        }
    }
}

#[test]
fn still_parts_of_an_animation_keep_their_colours() {
    let frame = |at: u32| {
        picture(160, 90, |x, y| {
            if x.abs_diff(at * 9) < 12 && y.abs_diff(45) < 8 {
                // A colour the sky has nothing like, and another one later.
                return [230, (at * 20) as u8, 15, 255];
            }
            sky(x, y)
        })
    };
    let options = SixelOptions::default();
    let mut palette = SixelPalette::choose(&picture(160, 90, sky), &options, &[], || false)
        .unwrap()
        .unwrap();
    let mut before: Option<(PixelBuffer, Vec<[u8; 4]>)> = None;
    for at in 0..12 {
        let pixels = frame(at);
        palette = next(&pixels, &palette);
        let body = encode_with(&pixels, &palette, &options, || false)
            .unwrap()
            .unwrap();
        let shown = show(&body);
        let car = shown[(45 * 160 + at * 9) as usize];
        assert!(car[0] > 215 && car[2] < 40, "{at}: {car:?}");
        if let Some((source, before)) = &before {
            let sources = source.data.as_chunks::<4>().0.iter();
            let changed = sources
                .zip(pixels.data.as_chunks::<4>().0)
                .zip(before.iter().zip(&shown))
                .filter(|((a, b), (x, y))| a == b && x != y)
                .count();
            // A register given to the moving colour may take some of its neighbours along.
            assert!(changed * 100 < shown.len(), "{at}: {changed}");
        }
        before = Some((pixels, shown));
    }
}

#[test]
fn a_new_scene_gets_its_own_palette() {
    let options = SixelOptions::default();
    let day = picture(160, 90, sky);
    let night = picture(160, 90, |x, y| {
        let [r, g, b, _] = sky(y, x);
        [b / 3, r / 4, g / 2, 255]
    });
    let palette = SixelPalette::choose(&day, &options, &[], || false)
        .unwrap()
        .unwrap();
    assert_eq!(next(&day, &palette), palette);
    let after = next(&night, &palette);
    let body = encode_with(&night, &after, &options, || false)
        .unwrap()
        .unwrap();
    assert!(error(&night, &body) <= error(&night, &alone(&night, &options)) * 2);
}

#[test]
fn dithering_keeps_the_mean_and_is_left_out_of_exact_pictures() {
    let grey = picture(64, 64, |x, _| {
        // Two far registers, and a grey between them.
        let level = if x < 24 {
            0
        } else if x < 48 {
            255
        } else {
            90
        };
        [level, level, level, 255]
    });
    let mean = |body: &[u8]| {
        let shown = show(body);
        let sum: u64 = shown
            .chunks(64)
            .flat_map(|row| &row[48..])
            .map(|pixel| u64::from(pixel[0]))
            .sum();
        sum / (16 * 64)
    };
    let two = SixelOptions::default().colors(2);
    let plain = mean(&alone(&grey, &two));
    let diffused = mean(&alone(&grey, &two.dither(SixelDither::ErrorDiffusion)));
    assert!(
        diffused.abs_diff(90) < 8 && plain.abs_diff(90) > 8,
        "{plain} {diffused}"
    );

    let options = SixelOptions::default();
    for dither in [SixelDither::Ordered, SixelDither::ErrorDiffusion] {
        assert_eq!(
            alone(&grey, &options.dither(dither)),
            alone(&grey, &options)
        );
    }
}

#[test]
fn cancelling_stops_at_every_step() {
    let pixels = picture(300, 40, sky);
    let options = SixelOptions::default();
    let run = |stop: usize| {
        let mut steps = 0;
        let result = encode_adaptive(&pixels, &options, || {
            steps += 1;
            steps == stop
        });
        (steps, result)
    };
    let (total, whole) = run(usize::MAX);
    assert_eq!(whole.unwrap().unwrap(), alone(&pixels, &options));
    assert!(total > 40 * 2);
    for stop in [1, 2, 4, 6, total / 2, total] {
        let (steps, result) = run(stop);
        assert_eq!(steps, stop);
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
    }
}

#[test]
fn short_and_empty_buffers_are_met_as_by_the_fixed_encoder() {
    let full = picture(2, 7, sky);
    for len in 0..full.data.len() {
        let pixels = PixelBuffer {
            data: full.data[..len].to_vec(),
            ..full.clone()
        };
        let clear = |body: &[u8]| show(body).iter().map(|p| p[3]).collect::<Vec<_>>();
        let body = alone(&pixels, &SixelOptions::default());
        assert_eq!(clear(&body), clear(&encode(&pixels).unwrap()), "{len}");
    }
    for (width, height, format) in [
        (0, 1, PixelFormat::Rgba8),
        (1, 0, PixelFormat::Rgb8),
        (1, 1, PixelFormat::Png),
    ] {
        let pixels = PixelBuffer {
            width,
            height,
            format,
            data: Vec::new(),
        };
        let body = encode_adaptive(&pixels, &SixelOptions::default(), || false).unwrap();
        assert_eq!(body, None);
    }
}

#[test]
fn parts_encoded_with_the_whole_palette_look_like_the_whole() {
    let whole = picture(120, 60, sky);
    let options = SixelOptions::default();
    let palette = SixelPalette::choose(&whole, &options, &[], || false)
        .unwrap()
        .unwrap();
    let shown = show(
        &encode_with(&whole, &palette, &options, || false)
            .unwrap()
            .unwrap(),
    );
    let part = picture(50, 20, |x, y| sky(x + 30, y + 17));
    let part = show(
        &encode_with(&part, &palette, &options, || false)
            .unwrap()
            .unwrap(),
    );
    for (y, row) in part.chunks(50).enumerate() {
        let from = (y + 17) * 120 + 30;
        assert_eq!(row, &shown[from..from + 50]);
    }
}
