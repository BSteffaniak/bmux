//! Differential recovery oracle feeding `bmux_attach_pipeline`'s real
//! production presenter and desync-resync output into `@xterm/headless`.
//!
//! Verifies two production paths against headless xterm.js:
//! 1. `UndecoratedGridPresenter`: initial full paint + incremental differential
//!    updates match raw PTY bytes cell-for-cell.
//! 2. `AttachScenePipeline`: initial `hydrate_snapshot` + `render_frame()`,
//!    simulated `stream_gap` (`AttachChunkApplyOutcome::Desync`), recovery via
//!    `hydrate_pane_grid_snapshots` + `apply_pane_frames` + `render_frame()`
//!    matches raw `initial + gap + tail` bytes cell-for-cell.
//!
//! Opt-in locally via `BMUX_XTERM_ORACLE=1` (always enabled in CI).

use bmux_attach_layout_protocol::{
    AttachFocusTarget, AttachLayer, AttachPaneChunk, AttachRect, AttachScene, AttachSurface,
    AttachSurfaceKind, PaneLayoutNode, PaneState, PaneSummary,
};
use bmux_attach_pipeline::scene_pipeline::{
    AttachPaneFrameState, AttachPaneGridSnapshotState, UndecoratedGridPresenter,
};
use bmux_attach_pipeline::{AttachChunkApplyOutcome, AttachScenePipeline, AttachViewport};
use bmux_client::AttachSnapshotState;
use bmux_terminal_grid::{GridLimits, ReplicaCursor, TerminalGridStream};
use serde_json::json;
use std::env;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use switchy_uuid::Uuid;

struct ResyncScenario {
    name: &'static str,
    cols: u16,
    rows: u16,
    initial: &'static [u8],
    gap: &'static [u8],
    tail: &'static [u8],
}

const SCENARIOS: &[ResyncScenario] = &[
    ResyncScenario {
        name: "plain_text_incremental_and_resync",
        cols: 24,
        rows: 4,
        initial: b"hello world\r\nsecond line",
        gap: b"\r\nthird line after gap",
        tail: b"\x1b[1;7HBMUX!",
    },
    ResyncScenario {
        name: "sgr_256_rgb_attrs_across_desync",
        cols: 32,
        rows: 4,
        initial: b"\x1b[1;31mRED\x1b[0m \x1b[38;5;208mORANGE\x1b[0m",
        gap: b"\r\n\x1b[38;2;12;34;56;48;2;200;210;220mRGB-GAP\x1b[0m",
        tail: b"\r\n\x1b[4;7mTAIL\x1b[0m",
    },
    ResyncScenario {
        name: "wide_cjk_overwrite_and_erase",
        cols: 16,
        rows: 3,
        initial: "日本語abc\r\n表X".as_bytes(),
        gap: b"\x1b[1;1HZ\r\nline3",
        tail: b"\x1b[2;2H\x1b[K!",
    },
    ResyncScenario {
        name: "scroll_and_full_screen_clear",
        cols: 14,
        rows: 3,
        initial: b"L1\r\nL2\r\nL3\r\nL4",
        gap: b"\r\nL5\r\nL6",
        tail: b"\x1b[2J\x1b[HFRESH",
    },
    ResyncScenario {
        name: "alternate_screen_resync_roundtrip",
        cols: 16,
        rows: 3,
        initial: b"main-before",
        gap: b"\x1b[?1049h\x1b[HALT-GAP\r\nROW2",
        tail: b"!",
    },
];

fn oracle_script_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tools")
        .join("xterm-oracle")
        .join("recovery-oracle.mjs")
}

fn build_single_pane_snapshot(
    session_id: Uuid,
    pane_id: Uuid,
    cols: u16,
    rows: u16,
    initial_stream_end: u64,
) -> AttachSnapshotState {
    let rect = AttachRect {
        x: 0,
        y: 0,
        w: cols,
        h: rows,
    };
    let scene = AttachScene {
        session_id,
        focus: AttachFocusTarget::Pane { pane_id },
        surfaces: vec![AttachSurface {
            id: pane_id,
            kind: AttachSurfaceKind::Pane,
            layer: AttachLayer::Pane,
            z: 0,
            rect,
            content_rect: rect,
            interactive_regions: Vec::new(),
            opaque: true,
            visible: true,
            accepts_input: true,
            cursor_owner: true,
            pane_id: Some(pane_id),
        }],
    };
    AttachSnapshotState {
        context_id: None,
        session_id,
        focused_pane_id: pane_id,
        panes: vec![PaneSummary {
            id: pane_id,
            index: 1,
            name: None,
            focused: true,
            state: PaneState::Running,
            state_reason: None,
        }],
        layout_root: PaneLayoutNode::Leaf { pane_id },
        scene,
        chunks: vec![AttachPaneChunk {
            pane_id,
            data: Vec::new(),
            stream_start: 0,
            stream_end: initial_stream_end,
            stream_gap: false,
            sync_update_active: false,
        }],
        pane_mouse_protocols: Vec::new(),
        pane_input_modes: Vec::new(),
        zoomed: false,
    }
}

fn run_undecorated_presenter_vector(scenario: &ResyncScenario) -> serde_json::Value {
    let mut source = TerminalGridStream::new(scenario.cols, scenario.rows, GridLimits::default())
        .expect("valid scenario dimensions");
    let mut presenter = UndecoratedGridPresenter::new(scenario.cols, scenario.rows);

    let mut presented_bytes = Vec::new();
    source.process(scenario.initial);
    let snap1 = source.snapshot(0, usize::from(scenario.rows));
    assert!(
        presenter
            .present(&mut presented_bytes, &snap1)
            .expect("initial present")
    );

    source.process(scenario.gap);
    let snap2 = source.snapshot(0, usize::from(scenario.rows));
    let _ = presenter
        .present(&mut presented_bytes, &snap2)
        .expect("gap present");

    source.process(scenario.tail);
    let snap3 = source.snapshot(0, usize::from(scenario.rows));
    let _ = presenter
        .present(&mut presented_bytes, &snap3)
        .expect("tail present");

    let mut raw_all = Vec::new();
    raw_all.extend_from_slice(scenario.initial);
    raw_all.extend_from_slice(scenario.gap);
    raw_all.extend_from_slice(scenario.tail);

    json!({
        "name": format!("undecorated_presenter_{}", scenario.name),
        "cols": scenario.cols,
        "rows": scenario.rows,
        "scrollback": 100,
        "viewportOnly": true,
        "checkModes": false,
        "ignoreBufferType": true,
        "initial": raw_all,
        "keyframe": presented_bytes,
        "tail": [],
    })
}

fn run_scene_pipeline_desync_resync_vector(scenario: &ResyncScenario) -> serde_json::Value {
    let session_id = Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
    let pane_id = Uuid::from_u128(0xaaaa_bbbb_cccc_dddd_eeee_ffff_0000_1111);

    let mut source = TerminalGridStream::new(scenario.cols, scenario.rows, GridLimits::default())
        .expect("valid scenario dimensions");
    source.process(scenario.initial);

    let mut pipeline = AttachScenePipeline::new(AttachViewport {
        cols: scenario.cols,
        rows: scenario.rows,
        top_inset: 0,
        right_inset: 0,
        bottom_inset: 0,
        left_inset: 0,
    });

    let initial_end = u64::try_from(scenario.initial.len()).expect("len fits u64");
    pipeline.hydrate_snapshot(build_single_pane_snapshot(
        session_id,
        pane_id,
        scenario.cols,
        scenario.rows,
        initial_end,
    ));
    pipeline
        .hydrate_pane_grid_snapshots(vec![AttachPaneGridSnapshotState {
            pane_id,
            stream_end: initial_end,
            snapshot: source.snapshot(0, usize::from(scenario.rows)),
        }])
        .expect("initial grid snapshot hydration");

    let mut host_bytes = Vec::new();
    if let Some(frame1) = pipeline.render_frame().expect("render frame 1") {
        host_bytes.extend_from_slice(&frame1);
    }

    // Trigger a real stream_gap Desync on AttachScenePipeline.
    let desync_outcome = pipeline.apply_chunk(&AttachPaneChunk {
        pane_id,
        data: scenario.gap.to_vec(),
        stream_start: initial_end + 100,
        stream_end: initial_end + 100 + u64::try_from(scenario.gap.len()).expect("len fits u64"),
        stream_gap: true,
        sync_update_active: false,
    });
    assert_eq!(desync_outcome, AttachChunkApplyOutcome::Desync);

    // Server advances across gap + tail, then client resyncs via replica frame.
    source.process(scenario.gap);
    source.process(scenario.tail);

    let mut frame_bytes = Vec::new();
    source
        .grid_mut()
        .write_frame_since(ReplicaCursor::default(), usize::MAX, &mut frame_bytes);
    let resync_needed = pipeline.apply_pane_frames(vec![AttachPaneFrameState {
        pane_id,
        sync_update_active: false,
        frame: frame_bytes,
    }]);
    assert!(
        resync_needed.is_empty(),
        "full replica frame resync must not request another resync"
    );

    if let Some(resync_frame) = pipeline.render_frame().expect("render resync frame") {
        host_bytes.extend_from_slice(&resync_frame);
    }

    let mut raw_all = Vec::new();
    raw_all.extend_from_slice(scenario.initial);
    raw_all.extend_from_slice(scenario.gap);
    raw_all.extend_from_slice(scenario.tail);

    json!({
        "name": format!("attach_scene_pipeline_resync_{}", scenario.name),
        "cols": scenario.cols,
        "rows": scenario.rows,
        "scrollback": 100,
        "viewportOnly": true,
        "checkModes": false,
        "ignoreBufferType": true,
        "initial": raw_all,
        "keyframe": host_bytes,
        "tail": [],
    })
}

#[test]
fn attach_pipeline_resync_output_matches_xterm_headless() {
    if !env::var("BMUX_XTERM_ORACLE").is_ok_and(|v| v == "1") {
        return;
    }

    let script = oracle_script_path();
    assert!(
        script.exists(),
        "missing xterm oracle script at {}",
        script.display()
    );

    let mut vectors = Vec::with_capacity(SCENARIOS.len() * 2);
    for scenario in SCENARIOS {
        vectors.push(run_undecorated_presenter_vector(scenario));
        vectors.push(run_scene_pipeline_desync_resync_vector(scenario));
    }

    let payload =
        serde_json::to_vec(&json!({ "vectors": vectors })).expect("serialize oracle vectors");

    let mut child = Command::new("node")
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn node for tools/xterm-oracle/recovery-oracle.mjs");

    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(&payload)
        .expect("write oracle payload");

    let output = child.wait_with_output().expect("wait for xterm oracle");
    assert!(
        output.status.success(),
        "attach_pipeline xterm resync oracle failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
