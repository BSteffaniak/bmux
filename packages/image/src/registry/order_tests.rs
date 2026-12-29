//! The order overlapping images lie in, which is Kitty's for images of that protocol (checked
//! against kitty 0.49.2) and the order of placement for others.

use super::*;
use crate::codec::kitty::parse_command;

fn registry() -> ImageRegistry {
    ImageRegistry::new(100, 0).with_viewport_height(20)
}

fn kitty(registry: &mut ImageRegistry, row: u16, body: &str) {
    let command = parse_command(body.as_bytes(), ImagePosition { row, col: 0 }).unwrap();
    registry.handle_event(
        ImageEvent::KittyCommand {
            command,
            filtered_byte_offset: 0,
        },
        8,
        16,
    );
}

/// Show an image of one pixel, named by its shade, on 4 by 4 cells. It is not quite opaque: what
/// lies wholly under an opaque one is not shown at all.
fn show(registry: &mut ImageRegistry, row: u16, shade: u8, keys: &str) {
    let pixel = crate::codec::base64::base64_encode(&[shade, 0, 0, 254]);
    kitty(
        registry,
        row,
        &format!("Ga=T,f=32,s=1,v=1,c=4,r=4,{keys};{pixel}"),
    );
}

fn sixel(registry: &mut ImageRegistry, row: u16, shade: u8) {
    registry.add_image(
        ImageProtocol::Sixel,
        ImagePayload {
            raw: Some(vec![shade].into()),
            pixels: None,
        },
        ImagePosition { row, col: 0 },
        ImageCellSize { rows: 4, cols: 4 },
        ImagePixelSize {
            width: 1,
            height: 1,
        },
    );
    registry.settle();
}

/// The shade [`show`] or [`sixel`] gave an image.
fn shade(image: &PaneImage) -> u8 {
    let raw = image.payload.raw.as_deref().unwrap();
    if image.protocol == ImageProtocol::Sixel {
        return raw[0];
    }
    let decoded = bmux_raster::decode(raw, 1, 1, 64).unwrap();
    decoded.rgba[0]
}

fn shades(images: &[PaneImage]) -> Vec<u8> {
    images.iter().map(shade).collect()
}

/// What a client keeps: it drops what was removed, then puts what was added on top.
#[derive(Default)]
struct Client {
    images: Vec<PaneImage>,
    sequence: u64,
    told: usize,
}

impl Client {
    fn update(&mut self, registry: &ImageRegistry) {
        let delta = registry.delta_since(self.sequence);
        self.images
            .retain(|image| !delta.removed.contains(&image.id));
        self.told = delta.added.len();
        self.images.extend(delta.added);
        self.sequence = delta.sequence;
    }
}

/// Every way to read the images gives `expected`, lowest first; so does a client that followed.
#[track_caller]
fn check(registry: &ImageRegistry, client: &mut Client, expected: &[u8]) {
    client.update(registry);
    assert_eq!(shades(&client.images), expected, "a client that followed");
    assert_eq!(
        shades(&registry.delta_since(0).added),
        expected,
        "a client that attached now"
    );
    assert_eq!(shades(&registry.projected().unwrap()), expected);
    let capture = registry.capture_history(&mut { usize::MAX }).unwrap();
    assert_eq!(shades(&capture.project_viewport(0, 20)), expected, "frozen");
    let same = |row, col| Ok((row, col));
    let mapped = capture.project_mapped(80, 20, &mut { usize::MAX }, same);
    assert_eq!(shades(&mapped.unwrap()), expected, "frozen, mapped");
    let placed = capture.placed_in_window(80, 20, same).unwrap();
    let whole: Vec<_> = placed.iter().map(|(image, _)| image.clone()).collect();
    assert_eq!(shades(&whole), expected, "frozen, whole");
    // Cut above and below, as a client cuts what it was given.
    let cut = placed
        .into_iter()
        .map(|(image, hidden)| (image, hidden + 1))
        .collect();
    if whole
        .iter()
        .all(|image| image.protocol == ImageProtocol::KittyGraphics)
    {
        let cut = ImageRegistry::cut_to_window(cut, 80, 20);
        assert_eq!(shades(&cut), expected, "frozen, cut");
    }
}

#[test]
fn images_lie_in_the_order_they_were_placed() {
    let mut registry = registry();
    let mut client = Client::default();
    let mut expected = Vec::new();
    for shade in 1..=12 {
        sixel(&mut registry, 1, shade);
        expected.push(shade);
        check(&registry, &mut client, &expected);
    }
}

#[test]
fn kitty_images_lie_by_z_and_then_as_they_were_first_sent() {
    let mut registry = registry();
    let mut client = Client::default();
    // Descending ids: the written rule would put 50 on top, kitty does not.
    show(&mut registry, 0, 50, "i=50,p=1");
    show(&mut registry, 1, 10, "i=10");
    check(&registry, &mut client, &[50, 10]);
    show(&mut registry, 0, 5, "i=5,z=5");
    show(&mut registry, 1, 6, "i=6,z=-3");
    show(&mut registry, 1, 7, "i=7");
    check(&registry, &mut client, &[6, 50, 10, 7, 5]);
    // One sent again, or placed again with another z.
    show(&mut registry, 0, 51, "i=50,p=1");
    check(&registry, &mut client, &[6, 51, 10, 7, 5]);
    kitty(&mut registry, 0, "Ga=p,i=50,p=1,c=4,r=4,z=9");
    check(&registry, &mut client, &[6, 10, 7, 5, 51]);
    kitty(&mut registry, 0, "Ga=p,i=50,p=1,c=4,r=4");
    check(&registry, &mut client, &[6, 51, 10, 7, 5]);
    // Deleted with its data and sent again, it is a new image.
    kitty(&mut registry, 0, "Ga=d,d=I,i=50");
    show(&mut registry, 0, 52, "i=50,p=1");
    check(&registry, &mut client, &[6, 10, 7, 52, 5]);
}

#[test]
fn kitty_images_sent_first_and_placed_later_lie_as_they_were_sent() {
    let mut registry = registry();
    let mut client = Client::default();
    for shade in [1, 2] {
        let pixel = crate::codec::base64::base64_encode(&[shade, 0, 0, 254]);
        let body = format!("Ga=t,f=32,s=1,v=1,i={shade};{pixel}");
        kitty(&mut registry, 0, &body);
    }
    kitty(&mut registry, 1, "Ga=p,i=2,c=4,r=4");
    sixel(&mut registry, 1, 9);
    kitty(&mut registry, 0, "Ga=p,i=1,c=4,r=4");
    check(&registry, &mut client, &[1, 2, 9]);
}

#[test]
fn a_placement_made_again_keeps_its_place_among_those_of_its_image() {
    let mut registry = registry();
    show(&mut registry, 0, 1, "i=1,p=1");
    kitty(&mut registry, 1, "Ga=p,i=1,p=2,c=4,r=4");
    kitty(&mut registry, 2, "Ga=p,i=1,p=1,c=4,r=4");
    let rows = |images: &[PaneImage]| images.iter().map(|it| it.position.row).collect::<Vec<_>>();
    assert_eq!(rows(&registry.delta_since(0).added), [2, 1]);
}

#[test]
fn a_changed_image_takes_only_those_over_it_along() {
    let mut registry = registry();
    let mut client = Client::default();
    show(&mut registry, 0, 1, "i=1");
    for id in 2..=6 {
        show(&mut registry, 1, id, &format!("i={id}"));
    }
    for id in 7..=12 {
        show(&mut registry, 10, id, &format!("i={id}"));
    }
    check(&registry, &mut client, &(1..=12).collect::<Vec<_>>());
    show(&mut registry, 0, 21, "i=1");
    client.update(&registry);
    assert_eq!(client.told, 6, "not those that do not touch it");
    let over = shades(&client.images);
    let place = |shade| over.iter().position(|it| *it == shade).unwrap();
    assert!((2..=6).all(|id| place(21) < place(id)), "{over:?}");
}

/// Each picture of a video tells clients of itself and of what lies over it, whose contents they
/// have: a client asks for the bytes of one image, however many lie over it.
#[test]
fn a_video_below_ten_still_images_stays_cheap() {
    for overlapping in [0, 3] {
        let mut registry = registry();
        let mut client = Client::default();
        show(&mut registry, 0, 100, "i=1");
        for id in 2..12 {
            let row = if id < 2 + overlapping { 3 } else { 10 };
            show(&mut registry, row, id, &format!("i={id}"));
        }
        client.update(&registry);
        for step in 101..110 {
            let known: std::collections::BTreeSet<_> =
                client.images.iter().map(|image| image.id).collect();
            show(&mut registry, 0, step, "i=1");
            let delta = registry.delta_since(client.sequence);
            let new = delta.added.iter().filter(|it| !known.contains(&it.id));
            assert_eq!(new.map(shade).collect::<Vec<_>>(), [step]);
            client.update(&registry);
            assert_eq!(client.told, 1 + usize::from(overlapping));
        }
    }
}

/// An image below the rows that scroll stays where it is, and those that move past it stay over
/// or under it.
#[test]
fn images_keep_their_order_when_only_the_rows_above_scroll() {
    let mut registry = registry();
    let mut client = Client::default();
    show(&mut registry, 9, 1, "i=1");
    show(&mut registry, 12, 2, "i=2");
    show(&mut registry, 10, 3, "i=3");
    check(&registry, &mut client, &[1, 2, 3]);
    registry.scroll_region_up(11, 1).unwrap();
    check(&registry, &mut client, &[1, 2, 3]);
    let rows: Vec<_> = client.images.iter().map(|it| it.position.row).collect();
    assert_eq!(rows, [8, 12, 9]);
}

/// As kitty does: nothing says that an image without an id replaces another, nor that a
/// placement without one does.
#[test]
fn kitty_images_and_placements_without_ids_stay_beside_each_other() {
    for deferred in [false, true] {
        let mut registry = registry();
        if deferred {
            registry = registry.with_deferred_work();
        }
        show(&mut registry, 0, 1, "q=2");
        show(&mut registry, 1, 2, "q=2");
        show(&mut registry, 2, 3, "i=7");
        kitty(&mut registry, 3, "Ga=p,i=7,c=4,r=4");
        kitty(&mut registry, 5, "Ga=p,i=7,c=4,r=4");
        let rows = |registry: &ImageRegistry| {
            let images = registry.images().iter();
            images.map(|it| it.position.row).collect::<Vec<_>>()
        };
        assert_eq!(rows(&registry), [0, 1, 2, 3, 5]);
        // The data of an image sent again replaces what showed it; in place, as before.
        show(&mut registry, 4, 4, "i=7");
        assert_eq!(rows(&registry)[..2], [0, 1]);
        finish(&mut registry);
        assert_eq!(rows(&registry), [0, 1, 4]);
        kitty(&mut registry, 6, "Ga=p,i=7,c=4,r=4");
        finish(&mut registry);
        assert_eq!(rows(&registry), [0, 1, 4, 6]);
        kitty(&mut registry, 0, "Ga=d,d=i,i=7");
        assert_eq!(rows(&registry), [0, 1]);
        kitty(&mut registry, 0, "Ga=d,d=a");
        assert_eq!(rows(&registry), [0; 0]);
    }
}

/// Make what deferred images wait for, as the server does.
fn finish(registry: &mut ImageRegistry) {
    loop {
        let work = registry.work();
        if work.is_empty() {
            return;
        }
        let finished = work.into_iter().map(ImageWork::run).collect();
        assert!(registry.finish(finished).is_empty());
    }
}

/// Both screens count on: an image of the normal screen does not tie with an alternate one's.
#[test]
fn the_normal_screen_keeps_its_order_while_hidden() {
    let mut registry = registry();
    let mut client = Client::default();
    show(&mut registry, 0, 2, "i=2");
    show(&mut registry, 0, 1, "i=1");
    registry.set_alternate_screen(true);
    show(&mut registry, 0, 4, "i=4");
    show(&mut registry, 0, 3, "i=3");
    client.update(&registry);
    assert_eq!(shades(&client.images), [4, 3]);
    registry.set_alternate_screen(false);
    show(&mut registry, 0, 5, "i=5");
    check(&registry, &mut client, &[2, 1, 5]);
}
