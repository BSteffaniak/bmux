//! Native picture draws on the wire (`BMWP\x06`, and with their edge cells `BMWP\x07`) and
//! their compatibility with cells-only (`BMWP\x05`) and version-6 viewers.
use bmux_tui::{
    damage::Damage,
    geometry::Rect,
    image::{
        ImageContribution, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat, ImagePlacement,
    },
    native_picture::{NativeProjections, PictureCapabilities},
    paint::{LocalRect, PaintCx},
    picture::{Picture, PictureRecording},
    presentation::PresentationState,
    projection::{Projection, Quad},
    style::{Color, Style},
    text::Line,
};
use bmux_web_renderer::{
    BINARY_WIRE_VERSION, BrowserFrame, DecodeError, EDGE_WIRE_VERSION, PICTURE_WIRE_VERSION,
    decode_binary, encode_binary, encode_delta, encode_edge_binary,
    encode_edge_binary_with_resources, encode_edge_delta, encode_picture_binary,
    encode_picture_binary_with_resources, encode_picture_delta, resource_requirements,
};

const AREA: Rect = Rect::new(0, 0, 40, 14);
const CARD: Rect = Rect::new(0, 0, 10, 4);
const PROJECTIVE: PictureCapabilities = PictureCapabilities::native(NativeProjections::Projective);

fn card() -> Picture {
    PictureRecording::new(CARD)
        .record(|cx| {
            cx.fill(
                LocalRect::new(0, 0, 10, 3),
                " ",
                Style::new().bg(Color::Blue),
            );
            cx.write_line(LocalRect::new(1, 1, 8, 1), &Line::from("native"));
            cx.fill(
                LocalRect::new(0, 3, 6, 1),
                "=",
                Style::new().fg(Color::Yellow),
            );
        })
        .expect("the card records")
}

fn perspective(shift: f64) -> Projection {
    Projection::quad_to_quad(
        Quad::from_cell_rect(CARD),
        Quad {
            corners: [
                [4.0 + shift, 1.0],
                [26.0 + shift, 2.0],
                [28.0 + shift, 10.0],
                [2.0 + shift, 9.0],
            ],
        },
    )
    .expect("a perspective")
}

fn image(key: &str, x: u16) -> ImagePlacement {
    ImagePlacement {
        key: ImageKey::new(key),
        payload: ImagePayload::Pixels {
            bytes: vec![9, 9, 9, 255].into(),
            width: 1,
            height: 1,
            format: ImagePixelFormat::Rgba8,
        },
        destination: Rect::new(x, 12, 2, 1),
        fit: bmux_tui::image::ImageFit::default(),
        allocation: None,
        clip: AREA,
        lifecycle: ImageLifecycle::Frame,
        z: 0,
    }
}

/// A frame with the card drawn in perspective, an image below it and one above it.
/// The frame as the picture wire carries it (see `BrowserFrame::without_native_underlays`).
fn frame(capabilities: PictureCapabilities, shift: f64, revision: u64) -> BrowserFrame {
    local_frame(capabilities, shift, revision).without_native_underlays()
}

/// The frame as presented in process, its draws' underlays included.
fn local_frame(capabilities: PictureCapabilities, shift: f64, revision: u64) -> BrowserFrame {
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(capabilities);
    let prepared = state
        .prepare(Damage::Full, move |cx: &mut PaintCx<'_, '_>| {
            cx.fill(LocalRect::terminal(AREA), ".", Style::new().fg(Color::Red));
            cx.push_image(ImageContribution::Present(image("below", 0)));
            cx.draw_picture_projected(&card(), &perspective(shift))
                .expect("a projected draw");
            cx.push_image(ImageContribution::Present(image("above", 30)));
            cx.write_line(LocalRect::new(12, 5, 5, 1), &Line::from("label"));
        })
        .expect("prepared");
    BrowserFrame::from_prepared_in_generation("native-wire", revision, &prepared).expect("frame")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[test]
fn versions_are_distinct_and_cells_only_viewers_keep_version_five() {
    assert_eq!(BINARY_WIRE_VERSION, 5);
    assert_eq!(PICTURE_WIRE_VERSION, 6);
    let native = frame(PROJECTIVE, 0.0, 1);
    assert_eq!(native.native_pictures().len(), 1);
    let cells = frame(PictureCapabilities::CELLS_ONLY, 0.0, 1);
    assert!(cells.native_pictures().is_empty());
    // The cells-only encoding of a frame with native draws is byte-for-byte the encoding a
    // cells-only frame gets: version 5 never carries draws, so an old viewer sees no change.
    let v5 = encode_binary(&native).unwrap();
    assert_eq!(v5, encode_binary(&cells).unwrap());
    assert_eq!(&v5[..5], b"BMWP\x05");
    let decoded = decode_binary(&v5, None).unwrap();
    assert!(decoded.native_pictures().is_empty());
    assert_eq!(decoded, native.clone().without_native_pictures());
    // Version 6 is a different magic that a version-5-only decoder rejects as a version.
    let v6 = encode_picture_binary(&native).unwrap();
    assert_eq!(&v6[..5], b"BMWP\x06");
    assert_eq!(EDGE_WIRE_VERSION, 7);
    let v7 = encode_edge_binary(&local_frame(PROJECTIVE, 0.0, 1)).unwrap();
    assert_eq!(&v7[..5], b"BMWP\x07");
    let mut future = v6.clone();
    future[4] = 8;
    assert_eq!(decode_binary(&future, None), Err(DecodeError::Version));
}

#[test]
fn version_seven_carries_each_draws_edge_cells() {
    let native = local_frame(PROJECTIVE, 0.0, 1);
    assert!(
        native
            .native_pictures()
            .iter()
            .any(|draw| !draw.underlays().is_empty())
    );
    // A remote viewer of version 7 holds exactly what a local surface presents, the cells
    // under each picture along its edges included.
    let decoded = decode_binary(&encode_edge_binary(&native).unwrap(), None).unwrap();
    assert_eq!(decoded, native);
    for (decoded, local) in decoded
        .native_pictures()
        .iter()
        .zip(native.native_pictures())
    {
        assert_eq!(decoded.underlays(), local.underlays());
        assert_eq!(decoded.under(), local.under());
    }
    // Version 6 of the same frame still carries none.
    assert_eq!(
        decode_binary(&encode_picture_binary(&native).unwrap(), None).unwrap(),
        native.clone().without_native_underlays()
    );
    // Deltas: a pan resends the draw and its edges, not the picture; an unchanged frame
    // resends neither, and keeps the base's edges.
    let panned = local_frame(PROJECTIVE, 3.0, 2);
    let delta = encode_edge_delta(&panned, &native).unwrap();
    assert!(delta.len() < encode_edge_binary(&panned).unwrap().len());
    assert_eq!(decode_binary(&delta, Some(&native)).unwrap(), panned);
    let same = local_frame(PROJECTIVE, 3.0, 3);
    let unchanged = encode_edge_delta(&same, &panned).unwrap();
    assert_eq!(decode_binary(&unchanged, Some(&panned)).unwrap(), same);
    // A frame without draws, and resources sent separately, as in version 6.
    let cells = frame(PictureCapabilities::CELLS_ONLY, 0.0, 1);
    assert_eq!(
        decode_binary(&encode_edge_binary(&cells).unwrap(), None).unwrap(),
        cells
    );
    let separate = encode_edge_binary_with_resources(&native).unwrap();
    assert_eq!(resource_requirements(&separate).unwrap().len(), 1);
    // Edges on a version-6 frame: a version-6 decoder never sees them.
    let mut as_six = encode_edge_binary(&native).unwrap();
    as_six[4] = 6;
    assert!(decode_binary(&as_six, None).is_err());
}

#[test]
fn version_six_round_trips_draws_layers_and_a_frame_without_draws() {
    let native = local_frame(PROJECTIVE, 0.0, 1);
    let decoded = decode_binary(&encode_picture_binary(&native).unwrap(), None).unwrap();
    // Version 6 carries each draw but not the cells under its picture along its edges
    // (`underlays`): a remote viewer draws edge cells over their fallback, as before.
    assert!(
        native
            .native_pictures()
            .iter()
            .any(|draw| !draw.underlays().is_empty())
    );
    let native = native.without_native_underlays();
    assert_eq!(decoded, native);
    assert_eq!(decoded.native_pictures(), native.native_pictures());
    // Images stack with the draw by paint order: "below" (first key) under it, "above" over.
    let keys: Vec<_> = decoded
        .image_scene()
        .placements()
        .map(|placement| placement.key.as_str().to_owned())
        .collect();
    assert_eq!(keys, ["above", "below"]);
    assert_eq!(decoded.image_layers(), &[1, 0]);
    let cells = frame(PictureCapabilities::CELLS_ONLY, 0.0, 1);
    assert_eq!(
        decode_binary(&encode_picture_binary(&cells).unwrap(), None).unwrap(),
        cells
    );
    // Resources sent separately are discovered the same way in both versions.
    let separate = encode_picture_binary_with_resources(&native).unwrap();
    assert_eq!(resource_requirements(&separate).unwrap().len(), 1);
}

#[test]
fn a_delta_reuses_pictures_by_identity_and_omits_unchanged_draws() {
    let base = frame(PROJECTIVE, 0.0, 1);
    let picture = base.native_pictures()[0].picture().clone();
    let full = encode_picture_binary(&base).unwrap();
    // The full snapshot carries the picture's encoding once.
    let panned = frame(PROJECTIVE, 3.0, 2);
    assert_eq!(panned.native_pictures()[0].picture().id(), picture.id());
    let delta = encode_picture_delta(&panned, &base).unwrap();
    assert_eq!(decode_binary(&delta, Some(&base)).unwrap(), panned);
    let picture_full = encode_picture_binary(&panned).unwrap();
    assert!(delta.len() < picture_full.len());
    // The picture is identified, not resent: the delta holds its digest, not its cells' rows.
    let digest = hex(picture.id());
    assert!(contains(&delta, &digest));
    assert!(contains(&full, &digest));
    // Unchanged draws are omitted altogether.
    let same = frame(PROJECTIVE, 3.0, 3);
    let unchanged = encode_picture_delta(&same, &panned).unwrap();
    assert!(!contains(&unchanged, &digest));
    assert_eq!(decode_binary(&unchanged, Some(&panned)).unwrap(), same);
    // A delta whose base lacks the picture cannot be decoded: it was never sent.
    let cells_base = frame(PictureCapabilities::CELLS_ONLY, 0.0, 1);
    assert_eq!(
        decode_binary(&delta, Some(&cells_base)),
        Err(DecodeError::Invalid("missing picture"))
    );
    // A cells-only delta from a native base drops the draws.
    let cells = frame(PictureCapabilities::CELLS_ONLY, 3.0, 4);
    let to_cells = encode_picture_delta(&cells, &same).unwrap();
    assert_eq!(decode_binary(&to_cells, Some(&same)).unwrap(), cells);
    // Version-5 deltas against a native base carry no draws either.
    let v5 = encode_delta(&cells, &same).unwrap();
    assert!(
        decode_binary(&v5, Some(&same))
            .unwrap()
            .native_pictures()
            .is_empty()
    );
}

#[test]
fn a_snapshot_decodes_over_a_committed_base_that_holds_the_same_picture() {
    // A viewer that skipped a revision is sent a full snapshot, but still decodes it with its
    // committed frame as the base: the snapshot's inline picture is not a duplicate of the
    // base's, and the snapshot stands alone.
    let committed = frame(PROJECTIVE, 0.0, 1);
    let skipped = frame(PROJECTIVE, 3.0, 3);
    let snapshot = encode_picture_binary(&skipped).unwrap();
    assert_eq!(decode_binary(&snapshot, Some(&committed)).unwrap(), skipped);
    // A cells-only snapshot over a native base drops the draws without consulting it.
    let cells = frame(PictureCapabilities::CELLS_ONLY, 3.0, 4);
    let cells_snapshot = encode_picture_binary(&cells).unwrap();
    assert_eq!(
        decode_binary(&cells_snapshot, Some(&committed)).unwrap(),
        cells
    );
    // Whatever the base holds, a snapshot decodes as it would with no base at all.
    assert_eq!(
        decode_binary(&snapshot, Some(&cells)).unwrap(),
        decode_binary(&snapshot, None).unwrap()
    );
}

#[test]
fn tampered_native_sections_fail_closed() {
    let native = frame(PROJECTIVE, 0.0, 1);
    let bytes = encode_picture_binary(&native).unwrap();
    let digest = hex(native.native_pictures()[0].picture().id());
    // A draw naming a picture nobody sent.
    let mut wrong_digest = bytes.clone();
    let at = wrong_digest
        .windows(digest.len())
        .position(|window| window == digest)
        .unwrap();
    wrong_digest[at] ^= 1;
    assert!(decode_binary(&wrong_digest, None).is_err());
    // Truncation anywhere in the native section.
    for cut in [1, 8, 64] {
        assert!(decode_binary(&bytes[..bytes.len() - cut], None).is_err());
    }
    // Trailing bytes.
    let mut trailing = bytes;
    trailing.push(0);
    assert!(decode_binary(&trailing, None).is_err());
}

fn hex(id: &str) -> Vec<u8> {
    (0..id.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&id[index..index + 2], 16).unwrap())
        .collect()
}
