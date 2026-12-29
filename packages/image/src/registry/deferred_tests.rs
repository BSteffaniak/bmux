//! Registries whose decoding and encoding their owner runs without the lock.

use super::*;
use crate::codec::kitty::parse_command;

const HEIGHT: u16 = 10;

fn registry() -> ImageRegistry {
    ImageRegistry::new(64, 0).with_viewport_height(HEIGHT)
}

fn deferred() -> ImageRegistry {
    registry().with_deferred_work()
}

/// Transmit and place raw pixels of one shade as `image`, 8 pixels wide and 16 a row.
fn place(registry: &mut ImageRegistry, image: u32, shade: u8, row: u16, rows: u32) {
    place_at(registry, 0, image, shade, row, rows);
}

/// [`place`] at `layer`.
fn place_at(registry: &mut ImageRegistry, layer: u64, image: u32, shade: u8, row: u16, rows: u32) {
    let height = rows * 16;
    let pixels = [shade, 2, 3].repeat(8 * height as usize);
    let text = crate::codec::base64::base64_encode(&pixels);
    let body = format!("Ga=T,f=24,i={image},z={layer},s=8,v={height};{text}");
    let at = ImagePosition { row, col: 0 };
    let command = parse_command(body.as_bytes(), at).unwrap();
    registry.handle_event(
        ImageEvent::KittyCommand {
            command,
            filtered_byte_offset: 0,
        },
        8,
        16,
    );
}

fn delete(registry: &mut ImageRegistry, image: u32) {
    let at = ImagePosition { row: 0, col: 0 };
    let command = parse_command(format!("Ga=d,d=i,i={image}").as_bytes(), at).unwrap();
    registry.handle_event(
        ImageEvent::KittyCommand {
            command,
            filtered_byte_offset: 0,
        },
        8,
        16,
    );
}

fn run(work: Vec<ImageWork>) -> Vec<FinishedImage> {
    work.into_iter().map(ImageWork::run).collect()
}

fn finish_all(registry: &mut ImageRegistry) {
    loop {
        let work = registry.work();
        if work.is_empty() {
            return;
        }
        let errors = registry.finish(run(work));
        assert!(errors.is_empty(), "{errors:?}");
    }
}

/// What a client shows, from the deltas it is sent.
#[derive(Default)]
struct Client {
    /// Lowest first.
    images: Vec<PaneImage>,
    sequence: u64,
}

impl Client {
    fn update(&mut self, registry: &ImageRegistry) {
        let delta = registry.delta_since(self.sequence);
        self.images
            .retain(|image| !delta.removed.contains(&image.id));
        for image in delta.added {
            assert!(image.payload.raw.is_some(), "sent without its bytes");
            self.images.push(image);
        }
        self.sequence = delta.sequence;
    }

    /// The first channel of each image's first pixel.
    fn shades(&self) -> Vec<u8> {
        let shade = |image| crate::compositor::clipping::decoded(image).unwrap().data[0];
        self.images.iter().map(shade).collect()
    }
}

/// Of any two images that overlap, the same one is over the other in both.
#[track_caller]
fn assert_same_overlaps(shown: &[PaneImage], expected: &[PaneImage], seed: u64) {
    let rows = |image: &PaneImage| {
        let top = image.position.row;
        top..top + image.cell_size.rows
    };
    for (index, over) in expected.iter().enumerate() {
        for under in &expected[..index] {
            if rows(under).start < rows(over).end && rows(over).start < rows(under).end {
                let place = |id| shown.iter().position(|image| image.id == id).unwrap();
                assert!(place(under.id) < place(over.id), "seed {seed}");
            }
        }
    }
}

/// An image as clients are sent it.
fn as_sent(registry: &ImageRegistry) -> Vec<PaneImage> {
    let mut images = registry.delta_since(0).added;
    images.sort_by_key(|image| image.id);
    images
}

#[test]
fn an_image_is_shown_once_its_work_is_done_and_what_it_replaces_stays_until_then() {
    let (mut registry, mut client) = (deferred(), Client::default());
    place(&mut registry, 1, 10, 0, 2);
    client.update(&registry);
    assert_eq!(client.shades(), [0_u8; 0]);
    finish_all(&mut registry);
    client.update(&registry);
    assert_eq!(client.shades(), [10]);
    // Two replacements before any is done: the first is never shown.
    place(&mut registry, 1, 20, 0, 2);
    place(&mut registry, 1, 30, 0, 2);
    client.update(&registry);
    assert_eq!(client.shades(), [10]);
    assert_eq!(registry.work().len(), 1, "only the last is worth encoding");
    finish_all(&mut registry);
    client.update(&registry);
    assert_eq!(client.shades(), [30]);
    assert_eq!(registry.images().len(), 1);
    assert_eq!(registry.history.len(), 1);
}

#[test]
fn work_for_an_image_gone_meanwhile_brings_nothing_back() {
    type Gone = fn(&mut ImageRegistry);
    let gone: [Gone; 5] = [
        |registry| delete(registry, 1),
        ImageRegistry::clear,
        ImageRegistry::clear_display,
        ImageRegistry::reset,
        |registry| {
            registry.scroll_up(30).unwrap();
            registry.evict_history(5);
        },
    ];
    for (case, gone) in gone.into_iter().enumerate() {
        let (mut registry, mut client) = (deferred(), Client::default());
        place(&mut registry, 1, 10, 0, 3);
        finish_all(&mut registry);
        client.update(&registry);
        // Shorter than the one it replaces, so history drops it first.
        place(&mut registry, 1, 20, 0, 1);
        let finished = run(registry.work());
        gone(&mut registry);
        assert!(registry.finish(finished).is_empty());
        finish_all(&mut registry);
        client.update(&registry);
        assert_eq!(client.shades(), [0_u8; 0], "case {case}");
        assert!(registry.holds_nothing(), "case {case}");
    }
}

#[test]
fn work_for_an_image_that_moved_meanwhile_is_done_again() {
    let mut registry = deferred();
    place(&mut registry, 1, 10, 4, 3);
    let finished = run(registry.work());
    registry
        .remap_positions(6, |row, col| Ok((row, col)))
        .unwrap();
    assert!(registry.finish(finished).is_empty());
    finish_all(&mut registry);
    let [image] = registry.images() else {
        panic!("one image is shown");
    };
    assert_eq!((image.position.row, image.cell_size.rows), (4, 2));
    assert_eq!(image.pixel_size.height, 32);
}

#[test]
fn a_capture_made_before_the_work_is_done_has_the_newest_image() {
    let mut registry = deferred();
    place(&mut registry, 1, 10, 0, 2);
    finish_all(&mut registry);
    place(&mut registry, 1, 20, 0, 2);
    let capture = registry.capture_history(&mut (1 << 20)).unwrap();
    let images = capture.project_viewport(0, HEIGHT);
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].payload.pixels.as_ref().unwrap().data[0], 20);
    assert!(images[0].payload.raw.is_some());
}

/// Place a PNG as an iTerm2 image of four rows at `row`.
#[cfg(feature = "iterm2")]
fn place_png(registry: &mut ImageRegistry, png: &[u8], row: u16) {
    registry.handle_event(
        ImageEvent::ITerm2Image {
            data: crate::codec::iterm2::encode_body_with_cells(png, 4, 4),
            position: ImagePosition { row, col: 0 },
            filtered_byte_offset: 0,
        },
        8,
        16,
    );
}

/// Wider than an image may be to be cut.
#[cfg(feature = "iterm2")]
fn wide_png() -> Vec<u8> {
    bmux_raster::encode_png(5000, 64, 3, &[7].repeat(5000 * 64 * 3)).unwrap()
}

#[cfg(feature = "iterm2")]
#[test]
fn an_image_too_large_to_be_cut_is_kept_and_shown_again_once_whole() {
    let (mut registry, mut client) = (deferred(), Client::default());
    place_png(&mut registry, &wide_png(), 0);
    finish_all(&mut registry);
    client.update(&registry);
    assert_eq!(client.images.len(), 1);
    registry.scroll_up(1).unwrap();
    assert_eq!(registry.finish(run(registry.work())).len(), 1);
    // It is not tried again with each row, but still counts.
    for _ in 0..2 {
        assert!(registry.work().is_empty());
        client.update(&registry);
        assert!(client.images.is_empty());
        assert!(registry.held_bytes() > 0);
        registry.scroll_up(1).unwrap();
    }
    assert!(
        registry
            .remap_positions(HEIGHT, |row, col| Ok((row + 3, col)))
            .unwrap()
            .is_empty()
    );
    finish_all(&mut registry);
    client.update(&registry);
    assert_eq!(client.images.len(), 1);
    assert_eq!(client.images[0].cell_size.rows, 4);
    // Left out again, it goes once it has scrolled out of the history.
    registry.scroll_up(2).unwrap();
    assert_eq!(registry.finish(run(registry.work())).len(), 1);
    registry.scroll_up(10).unwrap();
    registry.evict_history(5);
    assert!(registry.holds_nothing());
    assert_eq!(registry.held_bytes(), 0);
}

/// Looking back at the history: one image that cannot be cut does not hide the others.
#[cfg(feature = "iterm2")]
#[test]
fn a_view_of_the_history_leaves_out_only_the_image_that_cannot_be_cut() {
    let mut registry = deferred();
    place_png(&mut registry, &wide_png(), 2);
    place(&mut registry, 1, 10, 5, 3);
    place(&mut registry, 2, 20, 9, 1);
    finish_all(&mut registry);
    let capture = registry.capture_history(&mut { usize::MAX }).unwrap();
    let shades = |images: &[PaneImage]| {
        images
            .iter()
            .map(|image| crate::compositor::clipping::decoded(image).unwrap().data[0])
            .collect::<Vec<_>>()
    };
    // Four rows down, the wide image has two of its rows, the next all.
    let from_row = |top: i64| move |row, col| Ok((row - top, col));
    let window = |width, top| {
        let budget = &mut { usize::MAX };
        capture
            .project_mapped(width, HEIGHT, budget, from_row(top))
            .unwrap()
    };
    assert_eq!(window(80, 2).len(), 3);
    assert_eq!(shades(&window(80, 4)), [10, 20]);
    // Cut at the right.
    assert_eq!(window(4, 2).len(), 3);
    assert_eq!(window(3, 2).len(), 2);
    // Its last two rows are below the view, then none.
    assert_eq!(capture.project_viewport(0, 4), []);
    assert_eq!(capture.project_viewport(0, 6).len(), 2);
    let placed = capture.placed_in_window(80, HEIGHT, from_row(4)).unwrap();
    let cut = ImageRegistry::cut_to_window(placed, 80, HEIGHT);
    assert_eq!(shades(&cut), [10, 20]);
}

#[cfg(feature = "iterm2")]
#[test]
fn a_damaged_image_goes_when_it_would_be_cut() {
    let mut registry = deferred();
    let png = bmux_raster::encode_png(8, 64, 3, &[7].repeat(8 * 64 * 3)).unwrap();
    place_png(&mut registry, &png[..png.len() - 20], 0);
    finish_all(&mut registry);
    assert_eq!(registry.images().len(), 1);
    registry.scroll_up(1).unwrap();
    assert_eq!(registry.finish(run(registry.work())).len(), 1);
    assert!(registry.holds_nothing());
}

#[cfg(feature = "iterm2")]
#[test]
fn a_full_registry_gives_up_images_left_out_before_older_ones() {
    let mut registry = ImageRegistry::new(2, 0)
        .with_viewport_height(HEIGHT)
        .with_deferred_work();
    place(&mut registry, 1, 10, 6, 1);
    place_png(&mut registry, &wide_png(), 0);
    finish_all(&mut registry);
    registry.scroll_up(1).unwrap();
    assert_eq!(registry.finish(run(registry.work())).len(), 1);
    assert_eq!(registry.history.len(), 2);
    place(&mut registry, 2, 20, 8, 1);
    finish_all(&mut registry);
    let rows = registry.images().iter().map(|image| image.position.row);
    assert_eq!(rows.collect::<Vec<_>>(), [5, 8]);
    assert_eq!(registry.history.len(), 2);
}

/// Whatever happens and whenever the work is done, a deferred registry ends up showing what one
/// that works at once shows, and so does a client following it.
#[test]
fn deferred_work_ends_as_work_done_at_once() {
    for seed in 1..=300_u64 {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut draw = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 20) % bound
        };
        let (mut at_once, mut later) = (registry(), deferred());
        let mut client = Client::default();
        let mut open = Vec::new();
        let mut alternate = false;
        for step in 0..40 {
            let (kind, a, b, c) = (draw(12), draw(3), draw(10), draw(5));
            let layer = draw(3);
            if kind == 8 {
                alternate = !alternate;
            }
            #[allow(clippy::cast_possible_truncation)] // All are below 13.
            let act = |registry: &mut ImageRegistry| match kind {
                0..=4 => place_at(registry, layer, a as u32 + 1, step, b as u16, c as u32 + 1),
                5 | 6 => registry.scroll_up(a as u16 + 1).unwrap(),
                7 => delete(registry, a as u32 + 1),
                8 => registry.set_alternate_screen(alternate),
                9 => {
                    let height = 5 + b as u16;
                    registry
                        .remap_positions(height, |row, col| Ok((row, col)))
                        .unwrap();
                }
                10 => registry.evict_main_history(a as usize * 4),
                _ if a == 0 => registry.clear_display(),
                _ => {}
            };
            act(&mut at_once);
            act(&mut later);
            match draw(4) {
                0 => open = run(later.work()),
                1 => {
                    later.finish(std::mem::take(&mut open));
                }
                2 => client.update(&later),
                _ => {}
            }
        }
        // On whichever screen each image is.
        for _ in 0..2 {
            finish_all(&mut later);
            client.update(&later);
            assert_eq!(as_sent(&later), as_sent(&at_once), "seed {seed}");
            let shown = as_sent(&later);
            let mut clients = client.images.clone();
            clients.sort_by_key(|image| image.id);
            assert_eq!(clients, shown, "seed {seed}");
            assert_same_overlaps(&client.images, &later.delta_since(0).added, seed);
            assert!(later.replaced.is_empty(), "seed {seed}");
            alternate = !alternate;
            at_once.set_alternate_screen(alternate);
            later.set_alternate_screen(alternate);
        }
    }
}
