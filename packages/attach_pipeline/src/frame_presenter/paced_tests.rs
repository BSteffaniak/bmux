//! Large images go to a Kitty host in parts, with text between them.

use super::{FramePresenter, FrameSpec, Presented};
use crate::projection_images::CheckedPayload;
use bmux_tui::geometry::Rect;
use bmux_tui::image::{ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePlacement};
use bmux_tui::style::Style;

const PART: usize = 32 * 1024;
const AREA: Rect = Rect::new(2, 2, 10, 5);

/// A PNG of noise, about 260 KB.
fn image(seed: u32) -> CheckedPayload {
    let mut value = seed;
    let pixels: Vec<u8> = (0..256 * 256 * 4)
        .map(|_| {
            value = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            value.to_be_bytes()[0]
        })
        .collect();
    CheckedPayload::new(ImagePayload::Png {
        bytes: bmux_raster::encode_png(256, 256, 4, &pixels)
            .unwrap()
            .into(),
        width: 256,
        height: 256,
    })
    .unwrap()
}

struct Host {
    presenter: FramePresenter,
    /// Everything written, in order.
    written: Vec<String>,
    size: (u16, u16),
}

impl Host {
    fn new() -> Self {
        let mut presenter = FramePresenter::new();
        let mut capabilities = bmux_image::HostImageCapabilities {
            kitty_graphics: true,
            ..Default::default()
        };
        capabilities.cell_pixel_width = 10;
        capabilities.cell_pixel_height = 20;
        presenter.set_image_host(capabilities, bmux_image::ImageConfig::default());
        presenter.set_paced_images(true);
        let mut host = Self {
            presenter,
            written: Vec::new(),
            size: (40, 12),
        };
        host.frame("", &[]);
        host.written.clear();
        host
    }

    fn frame(&mut self, text: &str, images: &[(&str, &CheckedPayload, Rect)]) -> String {
        let spec = FrameSpec {
            full: !self.presenter.shown(),
            size: self.size,
            margins: false,
            host: true,
        };
        let presented = self
            .presenter
            .present(&spec, |canvas| {
                canvas.declare_images();
                canvas.text(0, 0, text, Style::new());
                for (key, payload, area) in images {
                    canvas.checked_image(ImagePlacement {
                        fit: ImageFit::Stretch,
                        allocation: None,
                        key: ImageKey::new(*key),
                        payload: payload.payload().clone(),
                        destination: *area,
                        clip: *area,
                        lifecycle: ImageLifecycle::Frame,
                        z: 0,
                    });
                }
                Ok::<_, ()>(())
            })
            .unwrap()
            .presented;
        let bytes = match presented {
            Presented::Frame(bytes) => String::from_utf8(bytes).unwrap(),
            Presented::Unchanged => String::new(),
            Presented::Unsupported(reason) => panic!("{reason}"),
        };
        self.written.push(bytes.clone());
        bytes
    }

    fn part(&mut self) -> String {
        let mut bytes = Vec::new();
        self.presenter.write_image_part(&mut bytes, PART);
        let bytes = String::from_utf8(bytes).unwrap();
        self.written.push(bytes.clone());
        bytes
    }

    /// The graphics commands written, without their data, checked against what Kitty allows:
    /// nothing but chunks of the same image between the first and the last chunk of one.
    fn commands(&self) -> Vec<String> {
        let mut open: Option<String> = None;
        let written = self.written.concat();
        let mut commands = Vec::new();
        for command in written.split("\x1b_G").skip(1) {
            let command = command.split("\x1b\\").next().unwrap();
            let control = command.split(';').next().unwrap().to_owned();
            let id = control
                .split(',')
                .find(|key| key.starts_with("i="))
                .unwrap()
                .to_owned();
            if let Some(open) = &open {
                assert!(
                    control.starts_with("a=t") && id == *open,
                    "{control} within the transmission of {open}"
                );
            }
            if control.starts_with("a=t") {
                open = control.contains("m=1").then_some(id);
            }
            commands.push(control);
        }
        assert!(open.is_none(), "a transmission was left open");
        commands
    }
}

/// Every cell differs from the text before, so a frame holds all of it.
fn typed(index: usize) -> String {
    ["typed", "keys!"][index % 2].to_owned()
}

/// A frame never waits for more than the one part before it, however large the image is.
#[test]
fn text_goes_between_the_parts_of_an_image() {
    let payload = image(1);
    let images = [("a", &payload, AREA)];
    let mut host = Host::new();
    let first = host.frame(&typed(0), &images);
    assert!(
        first.contains(&typed(0)) && !first.contains("a=t"),
        "{first}"
    );
    assert!(host.presenter.images_owed());
    let mut parts = 0;
    while host.presenter.sends_image() {
        let part = host.part();
        assert!(part.len() < PART + 4400, "{}", part.len());
        parts += 1;
        // One part between two texts; nothing of an image in a text's frame.
        let text = host.frame(&typed(parts), &images);
        assert!(text.contains(&typed(parts)), "{text}");
        assert!(!text.contains("a=t"), "{text}");
        assert_eq!(
            text.contains("a=p"),
            !host.presenter.sends_image(),
            "placed once it is whole: {text}"
        );
    }
    assert!(parts > 8, "{parts}");
    assert!(!host.presenter.images_owed());
    let commands = host.commands();
    let sent = commands.iter().filter(|it| it.starts_with("a=t")).count();
    let ends = commands.iter().filter(|it| it.contains("m=0")).count();
    assert_eq!((sent, ends), (payload.len().div_ceil(3072), 1));
    // Nothing more is due, and another frame sends nothing again.
    assert!(!host.frame("more", &images).contains("\x1b_G"));
}

/// Nothing but the image changed when its last part was written: the frame after it places it.
#[test]
fn an_unchanged_frame_places_an_image_that_arrived() {
    let payload = image(1);
    let images = [("a", &payload, AREA)];
    let mut host = Host::new();
    host.frame("same", &images);
    while host.presenter.sends_image() {
        host.part();
        if host.presenter.sends_image() {
            assert_eq!(host.frame("same", &images), "");
        }
    }
    assert!(host.frame("same", &images).contains("a=p"));
    host.commands();
}

/// The image goes away, moves, or the client leaves in the middle of a transmission.
#[test]
fn an_unfinished_image_ends_cleanly() {
    let payload = image(1);
    let other = image(2);
    let images = [("a", &payload, AREA)];
    // Its pane closed.
    let mut host = Host::new();
    host.frame("", &images);
    host.part();
    host.frame("closed", &[]);
    assert!(!host.presenter.images_owed());
    let commands = host.commands();
    assert!(
        commands.last().unwrap().starts_with("a=d,d=I"),
        "{commands:?}"
    );
    // It can be shown again.
    host.frame("", &images);
    while host.presenter.sends_image() {
        host.part();
    }
    assert!(host.frame("", &images).contains("a=p"));
    host.commands();

    // The client left.
    let mut host = Host::new();
    host.frame("", &images);
    host.part();
    let mut left = Vec::new();
    host.presenter.release_images(&mut left).unwrap();
    host.written.push(String::from_utf8(left).unwrap());
    assert!(!host.presenter.images_owed());
    host.commands();

    // The terminal was resized and the image moved: the same transmission goes on.
    let mut host = Host::new();
    host.frame("", &images);
    host.part();
    host.size = (30, 10);
    let moved = [("a", &payload, Rect::new(1, 3, 8, 4))];
    host.frame("resized", &moved);
    while host.presenter.sends_image() {
        host.part();
    }
    assert!(host.frame("", &moved).contains("\x1b[4;2H\x1b_Ga=p"));
    let commands = host.commands();
    let ends = commands.iter().filter(|it| it.contains("m=0")).count();
    assert_eq!(ends, 1, "{commands:?}");

    // What reached the terminal is unknown.
    let mut host = Host::new();
    host.frame("", &images);
    host.part();
    host.presenter.forget();
    host.frame("", &images);
    while host.presenter.sends_image() {
        host.part();
    }
    assert!(host.frame("", &images).contains("a=p"));
    host.commands();

    // Replaced before it was whole, each time: some of them still show.
    let mut host = Host::new();
    host.frame("", &images);
    host.part();
    let frame = host.frame("", &[("b", &other, AREA)]);
    assert!(frame.contains("a=p"));
    assert!(!host.presenter.images_owed());
    host.commands();
}

/// What is shown where a new image goes stays until that one is whole.
#[test]
fn the_image_before_stays_while_the_next_one_is_sent() {
    let (first, second) = (image(1), image(2));
    let mut host = Host::new();
    let images = [("a", &first, AREA)];
    host.frame("", &images);
    while host.presenter.sends_image() {
        host.part();
    }
    host.frame("", &images);
    let images = [("b", &second, AREA)];
    assert!(!host.frame("", &images).contains("a=d"));
    while host.presenter.sends_image() {
        host.part();
    }
    let placed = host.frame("", &images);
    assert!(
        placed.find("a=p").unwrap() < placed.find("a=d").unwrap(),
        "{placed}"
    );
    host.commands();
}

/// Images checked before are not decoded again: one that could not be is written as it is.
#[test]
fn checked_images_are_not_decoded_by_frames() {
    let payload = ImagePayload::Png {
        bytes: vec![7; 100].into(),
        width: 8,
        height: 8,
    };
    let placement = ImagePlacement {
        fit: ImageFit::Stretch,
        allocation: None,
        key: ImageKey::new("a"),
        payload,
        destination: AREA,
        clip: AREA,
        lifecycle: ImageLifecycle::Frame,
        z: 0,
    };
    for checked in [true, false] {
        let mut host = Host::new();
        let spec = FrameSpec {
            full: false,
            size: host.size,
            margins: false,
            host: true,
        };
        let frame = host
            .presenter
            .present(&spec, |canvas| {
                canvas.declare_images();
                if checked {
                    canvas.checked_image(placement.clone());
                } else {
                    canvas.image(placement.clone());
                }
                Ok::<_, ()>(())
            })
            .unwrap();
        let written = matches!(&frame.presented, Presented::Frame(bytes)
            if String::from_utf8_lossy(bytes).contains("a=p"));
        assert_eq!(written, checked);
    }
}
