//! A few bytes of a pane's output can claim an image of any size. No claim may size an
//! allocation: what the registry takes is bounded by the data that came and by what is shown.
//!
//! A counting global allocator records the most memory the test's own thread held at once.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use bmux_image::codec::base64::base64_encode;
use bmux_image::intercept::ImageInterceptor;
use bmux_image::registry::ImageRegistry;

struct Tracking;

thread_local! {
    static HELD: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn note(size: isize) {
    // `try_with`: the allocator also runs while thread-locals are torn down.
    let _ = HELD.try_with(|held| {
        held.set(held.get() + size);
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(held.get())));
    });
}

// SAFETY: forwards to the system allocator; the bookkeeping allocates nothing.
unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size().cast_signed());
        // SAFETY: same layout contract as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size().cast_signed());
        // SAFETY: same layout contract as the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size.cast_signed() - layout.size().cast_signed());
        // SAFETY: same pointer and layout contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note(-layout.size().cast_signed());
        // SAFETY: same pointer and layout contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Tracking = Tracking;

/// Runs `f` and returns its result with the most bytes it held at once.
fn peak_of<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = HELD.with(Cell::get);
    PEAK.with(|peak| peak.set(before));
    let result = f();
    (result, (PEAK.with(Cell::get) - before).unsigned_abs())
}

const MIB: usize = 1024 * 1024;

/// Feed a pane's output to `registry`: the replies owed.
fn intake(registry: &mut ImageRegistry, wire: &str) -> String {
    for event in ImageInterceptor::new().process(wire.as_bytes()).events {
        registry.handle_event(event, 10, 20);
    }
    String::from_utf8(registry.take_replies()).unwrap()
}

/// A small PNG file that says it is an image of `width` by `height`.
fn announcing(width: u32, height: u32) -> Vec<u8> {
    let mut png = bmux_raster::encode_png(2, 2, 4, &[255, 0, 0, 255].repeat(4)).unwrap();
    png[16..20].copy_from_slice(&width.to_be_bytes());
    png[20..24].copy_from_slice(&height.to_be_bytes());
    let checksum = switchy_deflate::checksum::crc32(&png[12..29]);
    png[29..33].copy_from_slice(&checksum.to_be_bytes());
    png
}

/// 10,000 by 10,000 is Kitty's largest image, and 400 MB as RGBA.
#[test]
fn a_part_of_a_small_kitty_png_that_claims_to_be_huge_takes_little_memory() {
    for (width, height, error) in [
        (10_000, 10_000, "EINVAL: image cannot be decoded"),
        (10_000, 10_001, "EFBIG: image data too large"),
    ] {
        let png = base64_encode(&announcing(width, height));
        let wire = format!("\x1b_Ga=T,f=100,i=1,w=4,h=4,c=2,r=2;{png}\x1b\\");
        let mut registry = ImageRegistry::default();
        let (replies, peak) = peak_of(|| intake(&mut registry, &wire));
        assert!(
            peak < MIB,
            "{} bytes claiming {width}x{height} took {peak} bytes",
            wire.len()
        );
        assert_eq!(replies, format!("\x1b_Gi=1;{error}\x1b\\"));
        assert!(registry.images().is_empty());
    }
}

/// A map or a scan a program shows a part of: 20 million pixels, more than are shown whole.
#[test]
fn a_part_of_a_large_kitty_png_is_shown_without_decoding_the_rest_to_memory() {
    const WIDTH: u32 = 10_000;
    const HEIGHT: u32 = 2_000;
    let tile = |x: u32, y: u32| ((x / 100 * 7 + y / 100 * 13) % 251) as u8;
    let pixels: Vec<u8> = (0..HEIGHT)
        .flat_map(|y| (0..WIDTH).map(move |x| tile(x, y)))
        .collect();
    let png = bmux_raster::encode_png(WIDTH, HEIGHT, 1, &pixels).unwrap();
    drop(pixels);
    let png = base64_encode(&png);
    let mut registry = ImageRegistry::default();
    let wire = format!("\x1b_Ga=t,f=100,i=1;{png}\x1b\\");
    assert_eq!(intake(&mut registry, &wire), "\x1b_Gi=1;OK\x1b\\");

    let whole = intake(&mut registry, "\x1b_Ga=p,i=1,p=1,c=4,r=2\x1b\\");
    assert_eq!(whole, "\x1b_Gi=1,p=1;EFBIG: image data too large\x1b\\");
    let (x, y) = (WIDTH - 150, HEIGHT - 150);
    let place = format!("\x1b_Ga=p,i=1,p=2,x={x},y={y},w=150,h=150,c=4,r=2\x1b\\");
    let (replies, peak) = peak_of(|| intake(&mut registry, &place));
    assert_eq!(replies, "\x1b_Gi=1,p=2;OK\x1b\\");
    assert!(peak < 2 * MIB, "150x150 pixels took {peak} bytes");

    let shown = registry.images()[0].payload.raw.as_deref().unwrap();
    let shown = bmux_raster::decode(shown, 150, 150, MIB as u64).unwrap();
    let expected: Vec<u8> = (y..HEIGHT)
        .flat_map(|y| (x..WIDTH).map(move |x| tile(x, y)))
        .flat_map(|gray| [gray, gray, gray, 255])
        .collect();
    assert!(shown.rgba == expected, "not the part asked for");
}

/// 8 MiB within the 10 MiB one image may have, sent as 2 by 2 pixels.
#[test]
fn compressed_kitty_pixels_are_unpacked_no_further_than_their_size() {
    let packed = switchy_deflate::compress(
        switchy_deflate::Format::Zlib,
        switchy_deflate::Level::Balanced,
        &vec![0; 8 * MIB],
    );
    let packed = base64_encode(&packed);
    let wire = format!("\x1b_Ga=T,f=32,s=2,v=2,o=z,i=1;{packed}\x1b\\");
    let mut registry = ImageRegistry::default();
    let (replies, peak) = peak_of(|| intake(&mut registry, &wire));
    assert!(peak < MIB, "2x2 pixels took {peak} bytes");
    assert_eq!(
        replies,
        "\x1b_Gi=1;EINVAL: image data does not match its size\x1b\\"
    );
}

/// Only cutting a Sixel or iTerm2 image to a pane's rows decodes it here. One of more than 64 MiB
/// as RGBA is refused before that much is taken.
#[test]
fn cutting_sixel_and_iterm2_images_that_claim_to_be_huge_takes_little_memory() {
    let png = base64_encode(&announcing(60_000, 60_000));
    for wire in [
        "\x1bPq\"1;1;60000;60000#1~\x1b\\".to_owned(),
        "\x1bPq#1!60000~".to_owned() + &"-".repeat(10_000) + "~\x1b\\",
        format!("\x1b]1337;File=inline=1;width=4;height=4:{png}\x07"),
    ] {
        let mut registry = ImageRegistry::default();
        let (cut, peak) = peak_of(|| {
            intake(&mut registry, &wire);
            registry.project_viewport(0, 1)
        });
        let start = &wire[1..20];
        assert!(peak < MIB, "{start}: took {peak} bytes");
        assert!(
            cut.is_err() || cut.is_ok_and(|images| images.is_empty()),
            "{start}: shown"
        );
    }
}
