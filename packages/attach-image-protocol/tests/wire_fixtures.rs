//! Frozen wire-compatibility fixtures for `bmux_attach_image_protocol`.
//!
//! To regenerate after an intentional wire bump, run:
//! `BMUX_REGEN_WIRE_FIXTURES=1 cargo test -p bmux_attach_image_protocol --test wire_fixtures`

use bmux_attach_image_protocol::{AttachImageProtocol, AttachPaneImage, CompressionId};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("wire_fixtures")
}

#[test]
fn attach_image_protocol_wire_fixtures_match_frozen_bytes() {
    let dir = fixtures_dir();
    fs::create_dir_all(&dir).expect("create wire_fixtures directory");
    let regen = env::var("BMUX_REGEN_WIRE_FIXTURES").is_ok_and(|v| v != "0");

    let image = AttachPaneImage {
        id: 42,
        protocol: AttachImageProtocol::KittyGraphics,
        raw_data: Arc::from(&b"f=100,a=T;AAAA"[..]),
        compression: CompressionId::None,
        position_row: 1,
        position_col: 2,
        cell_rows: 4,
        cell_cols: 8,
        pixel_width: 64,
        pixel_height: 64,
    };

    let encoded = bmux_codec::to_vec(&image).expect("encode AttachPaneImage");
    let path = dir.join("attach_pane_image_v1.bin");

    if regen {
        fs::write(&path, &encoded).expect("write wire fixture");
        return;
    }

    let frozen = fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "missing wire fixture {} ({err}); run with BMUX_REGEN_WIRE_FIXTURES=1",
            path.display()
        )
    });
    let decoded: AttachPaneImage =
        bmux_codec::from_bytes(&frozen).expect("decode frozen AttachPaneImage");
    assert_eq!(decoded, image);
    assert_eq!(
        encoded, frozen,
        "encoded AttachPaneImage drifted from frozen wire fixture"
    );
}
