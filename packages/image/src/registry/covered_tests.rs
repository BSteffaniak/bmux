//! Images wholly under an opaque one: clients are not sent them until they no longer are.

use super::*;
use crate::codec::kitty::parse_command;

const SIDE: usize = 64;

fn registry(limits: ImageLimits) -> ImageRegistry {
    ImageRegistry::with_limits(limits)
        .with_viewport_height(20)
        .with_deferred_work()
}

fn limits(max_images: usize, max_pane_bytes: usize) -> ImageLimits {
    ImageLimits {
        max_images,
        max_image_bytes: 0,
        max_pane_bytes,
        budget: None,
    }
}

fn unlimited() -> ImageRegistry {
    registry(limits(1000, 0))
}

fn kitty(registry: &mut ImageRegistry, (row, col): (u16, u16), body: &str) {
    let command = parse_command(body.as_bytes(), ImagePosition { row, col }).unwrap();
    registry.handle_event(
        ImageEvent::KittyCommand {
            command,
            filtered_byte_offset: 0,
        },
        8,
        16,
    );
    make(registry);
}

/// Run the registry's work, and return how many images it was for.
fn make(registry: &mut ImageRegistry) -> usize {
    let mut made = 0;
    loop {
        let work = registry.work();
        if work.is_empty() {
            return made;
        }
        made += work.len();
        let finished = work.into_iter().map(ImageWork::run).collect();
        assert!(registry.finish(finished).is_empty());
    }
}

/// Show a picture of one shade with `keys`. One of 4 bytes a pixel is as opaque as `alpha`.
fn show(registry: &mut ImageRegistry, at: (u16, u16), shade: u8, alpha: Option<u8>, keys: &str) {
    let mut pixel = vec![shade, 1, 2];
    pixel.extend(alpha);
    let format = pixel.len() * 8;
    let pixels = crate::codec::base64::base64_encode(&pixel.repeat(SIDE * SIDE));
    let body = format!("Ga=T,f={format},s={SIDE},v={SIDE},{keys};{pixels}");
    kitty(registry, at, &body);
}

fn shade(image: &PaneImage) -> u8 {
    let raw = image.payload.raw.as_deref().unwrap();
    bmux_raster::decode(raw, 64, 64, 1 << 20).unwrap().rgba[0]
}

#[derive(Default)]
struct Client {
    images: Vec<PaneImage>,
    sequence: u64,
    /// Images it was sent.
    sent: usize,
}

impl Client {
    /// Follow the registry, and check that whoever reads it another way sees the same.
    #[track_caller]
    fn expect(&mut self, registry: &ImageRegistry, expected: &[u8]) {
        let delta = registry.changes_since(self.sequence);
        self.images
            .retain(|image| !delta.removed.contains(&image.id));
        self.sent += delta.added.len();
        self.images.extend(delta.added);
        self.sequence = delta.sequence;
        let shades = |images: &[PaneImage]| {
            let mut shades = images.iter().map(shade).collect::<Vec<_>>();
            shades.sort_unstable();
            shades
        };
        assert_eq!(shades(&self.images), expected, "a client that followed");
        assert_eq!(
            shades(&registry.delta_since(0).added),
            expected,
            "attached now"
        );
        assert_eq!(
            shades(&registry.projected().unwrap()),
            expected,
            "projected"
        );
        let mut capture = registry.capture_history(&mut { usize::MAX }).unwrap();
        assert!(capture.finish().is_empty());
        assert_eq!(shades(&capture.project_viewport(0, 20)), expected, "frozen");
        let placed = capture.placed_in_window(80, 20, |row, col| Ok((row, col)));
        let placed: Vec<_> = placed
            .unwrap()
            .into_iter()
            .map(|(image, _)| image)
            .collect();
        assert_eq!(shades(&placed), expected, "frozen, whole");
    }
}

/// A program that shows picture after picture in the same place, none with an id.
#[test]
fn of_sixty_pictures_in_one_place_a_client_holds_one() {
    for alpha in [None, Some(255)] {
        let mut registry = unlimited();
        let mut client = Client::default();
        for number in 1..=60 {
            show(&mut registry, (0, 0), number, alpha, "c=20,r=10");
            client.expect(&registry, &[number]);
            assert_eq!(client.sent, usize::from(number), "each is sent once");
        }
        // Output beside them neither sends nor makes anything.
        registry.scroll_region_up(19, 0).unwrap();
        client.expect(&registry, &[60]);
        assert_eq!((client.sent, make(&mut registry)), (60, 0));
    }
}

#[test]
fn what_a_translucent_picture_covers_stays() {
    let mut registry = unlimited();
    let mut client = Client::default();
    show(&mut registry, (0, 0), 1, None, "c=20,r=10");
    show(&mut registry, (0, 0), 2, Some(254), "c=20,r=10");
    client.expect(&registry, &[1, 2]);
    show(&mut registry, (0, 0), 3, Some(255), "c=20,r=10");
    client.expect(&registry, &[3]);
}

#[test]
fn an_edge_that_shows_keeps_a_picture() {
    let mut registry = unlimited();
    let mut client = Client::default();
    show(&mut registry, (2, 2), 1, None, "c=10,r=5");
    for (number, (at, keys)) in [
        ((2, 2), "c=9,r=5"),
        ((2, 2), "c=10,r=4"),
        ((3, 2), "c=10,r=5"),
        ((2, 3), "c=10,r=5"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = number + 5;
        show(&mut registry, at, 9, None, &format!("i={id},{keys}"));
        client.expect(&registry, &[1, 9]);
        kitty(&mut registry, (0, 0), &format!("Ga=d,d=I,i={id}"));
        client.expect(&registry, &[1]);
    }
    show(&mut registry, (1, 1), 9, None, "c=12,r=7");
    client.expect(&registry, &[9]);
}

/// A sixel is shown as large as it is where the terminal does sixels: another size may leave a
/// strip of the last cells free.
#[cfg(feature = "sixel")]
#[test]
fn a_sixel_covers_only_its_like() {
    let mut registry = unlimited();
    let mut sixel = |row, width| {
        registry.handle_event(
            ImageEvent::SixelImage {
                data: format!("\"1;1;{width};6#1;2;9;9;9#1!{width}~").into_bytes(),
                position: ImagePosition { row, col: 0 },
                pixel_size: ImagePixelSize { width, height: 6 },
                filtered_byte_offset: 0,
            },
            8,
            16,
        );
        make(&mut registry);
        registry.delta_since(0).added.len()
    };
    assert_eq!(sixel(0, 15), 1);
    assert_eq!(sixel(0, 15), 1);
    assert_eq!(sixel(0, 14), 2, "as many cells, but narrower");
    assert_eq!(sixel(1, 14), 3);
}

#[test]
fn a_covered_picture_comes_back() {
    let start = || {
        let mut registry = unlimited();
        let mut client = Client::default();
        show(&mut registry, (0, 0), 1, None, "i=1,c=20,r=10");
        show(&mut registry, (0, 0), 2, None, "i=2,p=1,c=20,r=10");
        client.expect(&registry, &[2]);
        (registry, client)
    };
    // The upper one is deleted.
    let (mut registry, mut client) = start();
    kitty(&mut registry, (0, 0), "Ga=d,d=i,i=2");
    client.expect(&registry, &[1]);
    // It is placed elsewhere, or under the other.
    let (mut registry, mut client) = start();
    kitty(&mut registry, (0, 30), "Ga=p,i=2,p=1,c=20,r=10");
    client.expect(&registry, &[1, 2]);
    kitty(&mut registry, (0, 0), "Ga=p,i=2,p=1,c=20,r=10,z=-1");
    client.expect(&registry, &[1]);
    // It is sent again, with holes.
    let (mut registry, mut client) = start();
    show(&mut registry, (0, 0), 3, Some(0), "i=2,p=1,c=20,r=10");
    client.expect(&registry, &[1, 3]);
    // The hidden screen kept both.
    let (mut registry, mut client) = start();
    registry.set_alternate_screen(true);
    assert!(registry.delta_since(0).added.is_empty());
    registry.set_alternate_screen(false);
    client.expect(&registry, &[2]);
    kitty(&mut registry, (0, 0), "Ga=d,d=i,i=2");
    client.expect(&registry, &[1]);
}

/// Neither whole on screen, one after the other above it.
#[test]
fn scrolling_does_not_uncover() {
    let mut registry = unlimited();
    let mut client = Client::default();
    show(&mut registry, (0, 0), 1, None, "c=20,r=10");
    show(&mut registry, (0, 0), 2, None, "c=20,r=10");
    for _ in 0..9 {
        registry.scroll_up(1).unwrap();
        make(&mut registry);
        client.expect(&registry, &[2]);
    }
    registry.scroll_up(1).unwrap();
    assert_eq!(registry.delta_since(0).added.len(), 0);
    let capture = registry.capture_history(&mut { usize::MAX }).unwrap();
    let back = capture.project_viewport(10, 20);
    assert_eq!(back.iter().map(shade).collect::<Vec<_>>(), [2]);
}

/// Nothing is made of a picture that would not be shown.
#[test]
fn covered_pictures_are_no_work() {
    let mut registry = unlimited();
    show(&mut registry, (0, 0), 1, None, "c=20,r=10,z=5");
    let pixels = crate::codec::base64::base64_encode(&[9; SIDE * SIDE * 3]);
    let body = format!("Ga=T,f=24,s={SIDE},v={SIDE},c=20,r=10;{pixels}");
    let at = ImagePosition { row: 0, col: 0 };
    let command = parse_command(body.as_bytes(), at).unwrap();
    let event = ImageEvent::KittyCommand {
        command,
        filtered_byte_offset: 0,
    };
    registry.handle_event(event, 8, 16);
    assert!(registry.work().is_empty());
}

#[test]
fn limits_remove_what_nobody_sees_first() {
    // Room for three, by count and by bytes; a picture of another shade may take a few more.
    let bytes = {
        let mut registry = unlimited();
        show(&mut registry, (0, 0), 1, None, "c=4,r=4");
        registry.history_bytes()
    };
    for limits in [limits(3, 0), limits(1000, bytes * 3 + bytes / 2)] {
        let mut registry = registry(limits);
        let mut client = Client::default();
        show(&mut registry, (0, 0), 1, None, "c=4,r=4");
        show(&mut registry, (0, 10), 2, None, "c=4,r=4");
        for shade in 3..=9 {
            show(&mut registry, (0, 10), shade, None, "c=4,r=4");
            client.expect(&registry, &[1, shade]);
        }
        // One that scrolled off goes before one on screen, and those on screen by age.
        registry.scroll_up(4).unwrap();
        show(&mut registry, (0, 0), 20, None, "c=4,r=4");
        show(&mut registry, (0, 10), 21, None, "c=4,r=4");
        show(&mut registry, (0, 20), 22, None, "c=4,r=4");
        client.expect(&registry, &[20, 21, 22]);
        show(&mut registry, (0, 30), 23, None, "c=4,r=4");
        client.expect(&registry, &[21, 22, 23]);
    }
}

/// A picture sent again keeps its old data on screen until the new is ready; one sent again under
/// an opaque one never is.
#[test]
fn what_a_covered_picture_replaces_goes_at_once() {
    let mut registry = unlimited();
    let mut client = Client::default();
    show(&mut registry, (0, 0), 1, None, "i=1,p=1,c=4,r=4");
    show(&mut registry, (0, 30), 2, None, "i=2,p=1,c=20,r=10,z=5");
    client.expect(&registry, &[1, 2]);
    show(&mut registry, (0, 30), 3, None, "i=1,p=1,c=4,r=4");
    client.expect(&registry, &[2]);
    kitty(&mut registry, (0, 0), "Ga=d,d=i,i=2");
    client.expect(&registry, &[3]);
}
