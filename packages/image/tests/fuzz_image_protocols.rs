//! Seeded adversarial Sixel, Kitty and iTerm2 streams through
//! `ImageInterceptor` and `ImageRegistry`.
//!
//! Needs the `sixel`, `kitty` and `iterm2` features (this target's required
//! features: without them the interceptor recognises nothing). A failing seed
//! replays with `BMUX_TEST_SEED=<seed>`.

use bmux_image::{ImageInterceptor, ImageRegistry, PaneImage};
use bmux_test_support::rng::{XorShift64, seeds};

const DEFAULT_SEEDS: u64 = 128;
const OPS_PER_SEED: usize = 200;
/// Chunks are `1..=MAX_CHUNK` bytes, so sequences split across chunks.
const MAX_CHUNK: usize = 40;
const MAX_ENCODED_BYTES: usize = 2048;
const MAX_REGISTRY_IMAGES: usize = 32;
const MAX_REGISTRY_BYTES: usize = 256 * 1024;
/// The pane's cell size in pixels, which turns image pixels into cells.
const CELL_WIDTH_PX: u16 = 8;
const CELL_HEIGHT_PX: u16 = 16;
/// Payload bytes of a sequence larger than `MAX_ENCODED_BYTES`.
const OVERSIZED_PAYLOAD: usize = 2 * MAX_ENCODED_BYTES;
const MAX_PAYLOAD: usize = 512;

const KITTY_HEADERS: &[&[u8]] = &[
    b"\x1b_Ga=T,f=100,i=1;",
    b"\x1b_Ga=t,f=32,s=2,v=2,m=1;",
    b"\x1b_Gm=0;",
    b"\x1b_Ga=d,d=a;",
    b"\x1b_Ga=p,i=999999,c=500,r=500;",
    b"\x1b_Ga=q,f=24,s=999999999,v=999999999;",
    b"\x1b_Ginvalid===,,;",
];
const SIXEL_INTRODUCERS: &[&[u8]] = &[
    b"\x1bPq",
    b"\x1bP0;1;0q",
    b"\x1bP\"1;1;10;10q",
    b"\x1bP999999;999999q",
];
const ITERM2_HEADERS: &[&[u8]] = &[
    b"\x1b]1337;File=inline=1;width=10;height=5:",
    b"\x1b]1337;File=inline=1;size=999999999:",
    b"\x1b]1337;File=name=Zm9v;inline=0:",
    b"\x1b]1337;File=;;;:",
];
const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
const SIXEL_BODY: &[u8] = b"#0;2;100;50;0!99~-$\"?@ABC";
/// Terminal output that is not an image: text, CSI and a non-image OSC.
const PASSTHROUGH: &[&[u8]] = &[
    b"normal terminal text ",
    b"\x1b[31mred\x1b[0m\r\n",
    b"\x1b]0;window title\x07",
    "wide 表 text".as_bytes(),
];

#[derive(Clone, Copy)]
enum Ending {
    Terminated,
    /// Left open; whatever follows lands inside the sequence.
    Open,
}

fn push_payload(rng: &mut XorShift64, out: &mut Vec<u8>, alphabet: &[u8], len: usize) {
    out.extend((0..len).map(|_| *rng.pick(alphabet)));
}

/// One image sequence of a random protocol.
fn push_image(rng: &mut XorShift64, out: &mut Vec<u8>, ending: Ending) {
    let len = if rng.chance(1, 8) {
        OVERSIZED_PAYLOAD
    } else {
        rng.range(0, MAX_PAYLOAD)
    };
    let terminator: &[u8] = match rng.range(0, 3) {
        0 => {
            out.extend_from_slice(rng.pick(KITTY_HEADERS));
            push_payload(rng, out, BASE64, len);
            b"\x1b\\"
        }
        1 => {
            out.extend_from_slice(rng.pick(SIXEL_INTRODUCERS));
            push_payload(rng, out, SIXEL_BODY, len);
            b"\x1b\\"
        }
        _ => {
            out.extend_from_slice(rng.pick(ITERM2_HEADERS));
            push_payload(rng, out, BASE64, len);
            if rng.chance(1, 2) { b"\x07" } else { b"\x1b\\" }
        }
    };
    if matches!(ending, Ending::Terminated) {
        out.extend_from_slice(terminator);
    }
}

fn generate_hostile_stream(rng: &mut XorShift64) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..OPS_PER_SEED {
        match rng.range(0, 5) {
            0 => push_image(rng, &mut out, Ending::Open),
            1 | 2 => push_image(rng, &mut out, Ending::Terminated),
            3 => out.extend_from_slice(rng.pick(PASSTHROUGH)),
            _ => {
                let len = rng.range(1, 24);
                out.extend(rng.bytes(len));
            }
        }
    }
    out
}

/// What the interceptor made of a stream.
struct Intercepted {
    /// The concatenated filtered output.
    filtered: Vec<u8>,
    /// Image events handed to the registry.
    events: usize,
}

/// Feed `stream` in random chunks, checking the registry after each.
fn intercept(
    rng: &mut XorShift64,
    stream: &[u8],
    registry: &mut ImageRegistry,
    seed: u64,
) -> Intercepted {
    let mut interceptor = ImageInterceptor::with_max_encoded_bytes(MAX_ENCODED_BYTES);
    let mut filtered = Vec::new();
    let mut events = 0;
    let mut offset = 0;
    while offset < stream.len() {
        let end = (offset + rng.range(1, MAX_CHUNK + 1)).min(stream.len());
        let result = interceptor.process(&stream[offset..end]);
        filtered.extend(result.filtered);
        events += result.events.len();
        for event in result.events {
            registry.handle_event(event, CELL_WIDTH_PX, CELL_HEIGHT_PX);
        }
        assert_registry_bounded(registry, &format!("seed {seed}, bytes ..{end}"));
        offset = end;
    }
    Intercepted { filtered, events }
}

fn image_bytes(image: &PaneImage) -> usize {
    image.payload.raw.as_deref().map_or(0, <[u8]>::len)
        + image
            .payload
            .pixels
            .as_ref()
            .map_or(0, |pixels| pixels.data.len())
}

fn assert_registry_bounded(registry: &ImageRegistry, context: &str) {
    let images = registry.images();
    assert!(
        images.len() <= MAX_REGISTRY_IMAGES,
        "{context}: {} images retained past {MAX_REGISTRY_IMAGES}",
        images.len()
    );
    let bytes: usize = images.iter().map(image_bytes).sum();
    assert!(
        bytes <= MAX_REGISTRY_BYTES,
        "{context}: {bytes} image bytes retained past {MAX_REGISTRY_BYTES}"
    );
}

#[test]
fn hostile_streams_keep_the_registry_bounded() {
    let mut events = 0;
    for seed in seeds(DEFAULT_SEEDS) {
        let mut rng = XorShift64::new(seed);
        let stream = generate_hostile_stream(&mut rng);
        let mut registry = ImageRegistry::new(MAX_REGISTRY_IMAGES, MAX_REGISTRY_BYTES);
        events += intercept(&mut rng, &stream, &mut registry, seed).events;
        registry.take_replies();
    }
    assert!(events > 0, "no stream produced an image event");
}

#[test]
fn non_image_output_passes_through_unchanged() {
    for seed in seeds(DEFAULT_SEEDS) {
        let mut rng = XorShift64::new(seed);
        let mut stream = Vec::new();
        let mut expected = Vec::new();
        for _ in 0..OPS_PER_SEED {
            if rng.chance(1, 2) {
                push_image(&mut rng, &mut stream, Ending::Terminated);
            } else {
                let text = rng.pick(PASSTHROUGH);
                stream.extend_from_slice(text);
                expected.extend_from_slice(text);
            }
        }
        let mut registry = ImageRegistry::new(MAX_REGISTRY_IMAGES, MAX_REGISTRY_BYTES);
        let filtered = intercept(&mut rng, &stream, &mut registry, seed).filtered;
        assert_eq!(
            String::from_utf8_lossy(&filtered),
            String::from_utf8_lossy(&expected),
            "seed {seed}: filtered output is not the non-image output"
        );
    }
}
