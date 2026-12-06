//! Frozen wire-compatibility fixtures for `bmux_recording_protocol` frames.
//!
//! To regenerate after an intentional protocol bump, run:
//! `BMUX_REGEN_WIRE_FIXTURES=1 cargo test -p bmux_recording_protocol --test wire_fixtures`

use bmux_recording_protocol::{
    DisplayActivityKind, DisplayCursorShape, DisplayTrackEnvelope, DisplayTrackEvent, read_frames,
    write_frame,
};
use std::env;
use std::fs;
use std::path::PathBuf;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("wire_fixtures")
}

fn canonical_display_track() -> Vec<DisplayTrackEnvelope> {
    vec![
        DisplayTrackEnvelope {
            mono_ns: 1_000,
            event: DisplayTrackEvent::Resize { cols: 80, rows: 24 },
        },
        DisplayTrackEnvelope {
            mono_ns: 2_000,
            event: DisplayTrackEvent::CursorSnapshot {
                x: 4,
                y: 2,
                visible: true,
                shape: DisplayCursorShape::Bar,
                blink_enabled: false,
            },
        },
        DisplayTrackEnvelope {
            mono_ns: 3_000,
            event: DisplayTrackEvent::Activity {
                kind: DisplayActivityKind::Output,
            },
        },
    ]
}

#[test]
fn recording_protocol_wire_fixtures_match_frozen_bytes() {
    let dir = fixtures_dir();
    fs::create_dir_all(&dir).expect("create wire_fixtures directory");
    let regen = env::var("BMUX_REGEN_WIRE_FIXTURES").is_ok_and(|v| v != "0");

    let frames = canonical_display_track();
    let mut encoded = Vec::new();
    for frame in &frames {
        write_frame(&mut encoded, frame).expect("write display track frame");
    }

    let path = dir.join("display_track_v1.bin");
    if regen {
        fs::write(&path, &encoded).expect("write recording wire fixture");
        return;
    }

    let frozen = fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "missing wire fixture {} ({err}); run with BMUX_REGEN_WIRE_FIXTURES=1",
            path.display()
        )
    });

    let decoded = read_frames::<DisplayTrackEnvelope>(&frozen)
        .expect("decode frozen recording display track");
    assert_eq!(decoded.bytes_remaining, 0);
    assert_eq!(decoded.frames, frames);
    assert_eq!(
        encoded, frozen,
        "encoded display_track_v1 bytes drifted from frozen wire fixture"
    );
}
