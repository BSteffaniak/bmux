//! Frozen wire fixtures for attach image transport.
//!
//! The pane runtime sends image deltas (and image windows, the same
//! [`AttachPaneImage`] encoding) to attach clients as JSON: `serde_json::to_vec`
//! in the pane runtime plugin, `serde_json::from_slice::<Vec<AttachPaneImageDelta>>`
//! in the clients. The stored binary form of [`AttachPaneImage`] is covered by
//! the recording protocol's display track fixtures.
//!
//! Regenerate after an intended wire change with
//! `BMUX_BLESS=1 cargo nextest run -p bmux_attach_image_protocol --test wire_fixtures`.

use bmux_attach_image_protocol::{
    AttachImageProtocol, AttachPaneImage, AttachPaneImageDelta, CompressionId,
};
use bmux_test_support::wire_fixture::{self, WireCodec};
use std::path::Path;
use std::sync::Arc;
use switchy_uuid::Uuid;

type Deltas = Vec<AttachPaneImageDelta>;

const CODEC: WireCodec<Deltas> = WireCodec {
    extension: "json",
    encode: |deltas| serde_json::to_vec(deltas).expect("encode image deltas"),
    decode: |bytes| serde_json::from_slice(bytes).map_err(|err| err.to_string()),
};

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
        pixel_height: 32,
    }
}

fn fixtures() -> Vec<(&'static str, Deltas)> {
    vec![
        (
            "image_deltas",
            vec![
                AttachPaneImageDelta {
                    pane_id: Uuid::from_u128(1),
                    added: vec![
                        image(1, AttachImageProtocol::Sixel, CompressionId::None),
                        image(2, AttachImageProtocol::KittyGraphics, CompressionId::Zstd),
                        image(3, AttachImageProtocol::ITerm2, CompressionId::Lz4),
                    ],
                    removed: Vec::new(),
                    sequence: 1,
                },
                AttachPaneImageDelta {
                    pane_id: Uuid::from_u128(2),
                    added: Vec::new(),
                    removed: vec![1, 3],
                    sequence: 7,
                },
            ],
        ),
        ("image_deltas_empty", Vec::new()),
    ]
}

#[test]
fn image_deltas_match_frozen_fixtures() {
    wire_fixture::verify(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/wire_fixtures"),
        &CODEC,
        &fixtures(),
    );
}
