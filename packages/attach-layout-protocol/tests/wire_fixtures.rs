//! Frozen wire fixtures for attach layout types.
//!
//! - Scenes travel from the pane runtime to attach clients as JSON (its attach
//!   layout and snapshot payloads: `serde_json::to_vec` in the pane runtime
//!   plugin, `serde_json::from_slice` in the clients).
//! - Pane layout trees are stored in cluster logical tabs as `bmux_codec`
//!   stable bytes (layout schema 1, decoded with `bmux_codec::from_bytes`).
//!
//! `AttachPaneChunk` has no fixture: it never crosses the wire itself (clients
//! build it from the pane runtime's typed pane chunk records).
//!
//! Regenerate after an intended wire change with
//! `BMUX_BLESS=1 cargo nextest run -p bmux_attach_layout_protocol --test wire_fixtures`.

use bmux_attach_layout_protocol::{
    AttachFocusTarget, AttachLayer, AttachRect, AttachScene, AttachSurface, AttachSurfaceKind,
    InteractiveRegion, PaneLayoutNode, PaneSplitDirection,
};
use bmux_test_support::wire_fixture::{self, WireCodec};
use std::path::{Path, PathBuf};
use switchy_uuid::Uuid;

const SCENE_CODEC: WireCodec<AttachScene> = WireCodec {
    extension: "json",
    encode: |scene| serde_json::to_vec(scene).expect("encode scene"),
    decode: |bytes| serde_json::from_slice(bytes).map_err(|err| err.to_string()),
};

const LAYOUT_CODEC: WireCodec<PaneLayoutNode> = WireCodec {
    extension: "bin",
    encode: |layout| bmux_codec::to_vec(layout).expect("encode layout"),
    decode: |bytes| bmux_codec::from_bytes(bytes).map_err(|err| err.to_string()),
};

const SESSION: Uuid = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
const LEFT_PANE: Uuid = Uuid::from_u128(1);
const RIGHT_PANE: Uuid = Uuid::from_u128(2);
const BOTTOM_PANE: Uuid = Uuid::from_u128(3);
const OVERLAY: Uuid = Uuid::from_u128(4);

fn fixtures_dir(kind: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/wire_fixtures")
        .join(kind)
}

const fn rect(x: u16, y: u16, w: u16, h: u16) -> AttachRect {
    AttachRect { x, y, w, h }
}

fn pane_surface(pane_id: Uuid, outer: AttachRect, content: AttachRect) -> AttachSurface {
    AttachSurface {
        id: pane_id,
        kind: AttachSurfaceKind::Pane,
        layer: AttachLayer::Pane,
        z: 0,
        rect: outer,
        content_rect: content,
        interactive_regions: Vec::new(),
        opaque: true,
        visible: true,
        accepts_input: true,
        cursor_owner: false,
        pane_id: Some(pane_id),
    }
}

fn scenes() -> Vec<(&'static str, AttachScene)> {
    let decorated = AttachSurface {
        interactive_regions: vec![InteractiveRegion {
            rect: rect(0, 0, 40, 1),
            region_id: "title".to_owned(),
            owning_plugin_id: "example.decoration".to_owned(),
        }],
        cursor_owner: true,
        ..pane_surface(LEFT_PANE, rect(0, 0, 40, 24), rect(1, 1, 38, 22))
    };
    let floating = AttachSurface {
        kind: AttachSurfaceKind::FloatingPane,
        layer: AttachLayer::FloatingPane,
        z: 10,
        ..pane_surface(RIGHT_PANE, rect(10, 5, 30, 10), rect(10, 5, 30, 10))
    };
    let overlay = AttachSurface {
        id: OVERLAY,
        kind: AttachSurfaceKind::Overlay,
        layer: AttachLayer::Overlay,
        z: 20,
        rect: rect(0, 23, 80, 1),
        content_rect: rect(0, 23, 80, 1),
        interactive_regions: Vec::new(),
        opaque: false,
        visible: false,
        accepts_input: false,
        cursor_owner: false,
        pane_id: None,
    };
    vec![
        (
            "empty",
            AttachScene {
                session_id: SESSION,
                focus: AttachFocusTarget::None,
                surfaces: Vec::new(),
            },
        ),
        (
            "panes_floating_and_overlay",
            AttachScene {
                session_id: SESSION,
                focus: AttachFocusTarget::Pane { pane_id: LEFT_PANE },
                surfaces: vec![decorated, floating, overlay],
            },
        ),
        (
            "surface_focus",
            AttachScene {
                session_id: SESSION,
                focus: AttachFocusTarget::Surface {
                    surface_id: OVERLAY,
                },
                surfaces: vec![pane_surface(
                    BOTTOM_PANE,
                    rect(0, 0, 80, 24),
                    rect(0, 0, 80, 24),
                )],
            },
        ),
    ]
}

fn layouts() -> Vec<(&'static str, PaneLayoutNode)> {
    vec![
        ("leaf", PaneLayoutNode::Leaf { pane_id: LEFT_PANE }),
        (
            "nested_splits",
            PaneLayoutNode::Split {
                direction: PaneSplitDirection::Horizontal,
                ratio_percent: 70,
                first: Box::new(PaneLayoutNode::Split {
                    direction: PaneSplitDirection::Vertical,
                    ratio_percent: 50,
                    first: Box::new(PaneLayoutNode::Leaf { pane_id: LEFT_PANE }),
                    second: Box::new(PaneLayoutNode::Leaf {
                        pane_id: RIGHT_PANE,
                    }),
                }),
                second: Box::new(PaneLayoutNode::Leaf {
                    pane_id: BOTTOM_PANE,
                }),
            },
        ),
    ]
}

#[test]
fn scenes_match_frozen_fixtures() {
    wire_fixture::verify(&fixtures_dir("scene"), &SCENE_CODEC, &scenes());
}

#[test]
fn layouts_match_frozen_fixtures() {
    wire_fixture::verify(&fixtures_dir("layout"), &LAYOUT_CODEC, &layouts());
}
