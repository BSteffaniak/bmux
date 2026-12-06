//! Frozen wire-compatibility fixtures for `bmux_attach_layout_protocol`.
//!
//! To regenerate after an intentional wire bump, run:
//! `BMUX_REGEN_WIRE_FIXTURES=1 cargo test -p bmux_attach_layout_protocol --test wire_fixtures`

use bmux_attach_layout_protocol::{AttachFocusTarget, AttachPaneChunk, AttachScene};
use std::env;
use std::fs;
use std::path::PathBuf;
use switchy_uuid::Uuid;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("wire_fixtures")
}

#[test]
fn attach_layout_protocol_wire_fixtures_match_frozen_bytes() {
    let dir = fixtures_dir();
    fs::create_dir_all(&dir).expect("create wire_fixtures directory");
    let regen = env::var("BMUX_REGEN_WIRE_FIXTURES").is_ok_and(|v| v != "0");

    let session_id = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
    let pane_id = Uuid::from_u128(0xfedc_ba98_7654_3210_fedc_ba98_7654_3210);

    let scene = AttachScene {
        session_id,
        focus: AttachFocusTarget::None,
        surfaces: Vec::new(),
    };
    let chunk = AttachPaneChunk {
        pane_id,
        data: b"\x1b[1;32mhello\x1b[0m\r\n".to_vec(),
        stream_start: 0,
        stream_end: 18,
        stream_gap: false,
        sync_update_active: false,
    };

    let scene_bytes = bmux_codec::to_vec(&scene).expect("encode AttachScene");
    let chunk_bytes = bmux_codec::to_vec(&chunk).expect("encode AttachPaneChunk");

    for (name, encoded) in [
        ("attach_scene_v1", &scene_bytes),
        ("attach_pane_chunk_v1", &chunk_bytes),
    ] {
        let path = dir.join(format!("{name}.bin"));
        if regen {
            fs::write(&path, encoded).expect("write wire fixture");
            continue;
        }
        let frozen = fs::read(&path).unwrap_or_else(|err| {
            panic!(
                "missing wire fixture {} ({err}); run with BMUX_REGEN_WIRE_FIXTURES=1",
                path.display()
            )
        });
        assert_eq!(
            encoded.as_slice(),
            frozen.as_slice(),
            "encoded bytes for {name} drifted from frozen wire fixture"
        );
    }

    if !regen {
        let decoded_scene: AttachScene =
            bmux_codec::from_bytes(&fs::read(dir.join("attach_scene_v1.bin")).unwrap())
                .expect("decode frozen AttachScene");
        assert_eq!(decoded_scene, scene);

        let decoded_chunk: AttachPaneChunk =
            bmux_codec::from_bytes(&fs::read(dir.join("attach_pane_chunk_v1.bin")).unwrap())
                .expect("decode frozen AttachPaneChunk");
        assert_eq!(decoded_chunk, chunk);
    }
}
