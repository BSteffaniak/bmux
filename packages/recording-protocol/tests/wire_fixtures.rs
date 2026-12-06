//! Frozen wire fixtures for recording display tracks.
//!
//! Each fixture is a display track file as recorders write it: frames written
//! with [`write_frame`] and read back with [`read_frames`]. The tracks cover
//! every [`DisplayTrackEvent`], including image updates (the stored form of
//! [`AttachPaneImage`]).
//!
//! Regenerate after an intended wire change with
//! `BMUX_BLESS=1 cargo nextest run -p bmux_recording_protocol --test wire_fixtures`.

use bmux_attach_image_protocol::{AttachImageProtocol, AttachPaneImage, CompressionId};
use bmux_recording_protocol::{
    DisplayActivityKind, DisplayCursorShape, DisplayTrackEnvelope, DisplayTrackEvent, read_frames,
    write_frame,
};
use bmux_test_support::wire_fixture::{self, WireCodec};
use std::path::Path;
use std::sync::Arc;
use switchy_uuid::Uuid;

type Track = Vec<DisplayTrackEnvelope>;

const CODEC: WireCodec<Track> = WireCodec {
    extension: "bin",
    encode: encode_track,
    decode: decode_track,
};

fn encode_track(track: &Track) -> Vec<u8> {
    let mut bytes = Vec::new();
    for frame in track {
        write_frame(&mut bytes, frame).expect("write display track frame");
    }
    bytes
}

fn decode_track(bytes: &[u8]) -> Result<Track, String> {
    let read = read_frames(bytes).map_err(|err| err.to_string())?;
    if read.bytes_remaining != 0 {
        return Err(format!("{} trailing bytes", read.bytes_remaining));
    }
    Ok(read.frames)
}

/// Frames one nanosecond-tick apart, in order.
fn track(events: Vec<DisplayTrackEvent>) -> Track {
    (1..)
        .zip(events)
        .map(|(mono_ns, event)| DisplayTrackEnvelope { mono_ns, event })
        .collect()
}

fn image(id: u64, protocol: AttachImageProtocol, compression: CompressionId) -> AttachPaneImage {
    AttachPaneImage {
        id,
        protocol,
        raw_data: Arc::from(&b"f=100,a=T;AAAA"[..]),
        compression,
        position_row: 1,
        position_col: 2,
        cell_rows: 4,
        cell_cols: 8,
        pixel_width: 64,
        pixel_height: 64,
    }
}

fn fixtures() -> Vec<(&'static str, Track)> {
    vec![
        (
            "display_track_session",
            track(vec![
                DisplayTrackEvent::StreamOpened {
                    client_id: Uuid::from_u128(1),
                    recording_id: Uuid::from_u128(2),
                    cell_width_px: Some(8),
                    cell_height_px: Some(16),
                    window_width_px: Some(640),
                    window_height_px: Some(384),
                    terminal_profile: Some(vec![1, 2, 3]),
                },
                DisplayTrackEvent::Resize { cols: 80, rows: 24 },
                DisplayTrackEvent::FrameBytes {
                    data: b"\x1b[1;32mhello\x1b[0m\r\n".to_vec(),
                },
                DisplayTrackEvent::CursorSnapshot {
                    x: 4,
                    y: 2,
                    visible: true,
                    shape: DisplayCursorShape::Bar,
                    blink_enabled: false,
                },
                DisplayTrackEvent::Activity {
                    kind: DisplayActivityKind::Input,
                },
                DisplayTrackEvent::Activity {
                    kind: DisplayActivityKind::Output,
                },
                DisplayTrackEvent::Activity {
                    kind: DisplayActivityKind::Cursor,
                },
                DisplayTrackEvent::ImageUpdate {
                    images: vec![
                        image(1, AttachImageProtocol::Sixel, CompressionId::None),
                        image(2, AttachImageProtocol::KittyGraphics, CompressionId::Zstd),
                        image(3, AttachImageProtocol::ITerm2, CompressionId::Lz4),
                    ],
                },
                DisplayTrackEvent::StreamClosed,
            ]),
        ),
        (
            "display_track_headless",
            track(vec![
                DisplayTrackEvent::StreamOpened {
                    client_id: Uuid::from_u128(3),
                    recording_id: Uuid::from_u128(4),
                    cell_width_px: None,
                    cell_height_px: None,
                    window_width_px: None,
                    window_height_px: None,
                    terminal_profile: None,
                },
                DisplayTrackEvent::CursorSnapshot {
                    x: 0,
                    y: 0,
                    visible: false,
                    shape: DisplayCursorShape::Underline,
                    blink_enabled: true,
                },
                DisplayTrackEvent::CursorSnapshot {
                    x: 0,
                    y: 0,
                    visible: true,
                    shape: DisplayCursorShape::Block,
                    blink_enabled: true,
                },
                DisplayTrackEvent::StreamClosed,
            ]),
        ),
    ]
}

#[test]
fn display_tracks_match_frozen_fixtures() {
    wire_fixture::verify(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/wire_fixtures"),
        &CODEC,
        &fixtures(),
    );
}
