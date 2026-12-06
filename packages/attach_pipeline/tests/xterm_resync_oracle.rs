//! Differential oracle feeding `bmux_attach_pipeline`'s production host output
//! into `@xterm/headless` and comparing it with xterm.js fed the pane's raw
//! bytes.
//!
//! Each case runs through two production paths:
//! 1. `UndecoratedGridPresenter`, presenting a snapshot after each step
//!    (`initial`, `gap`, `tail`) as differential paints.
//! 2. `AttachScenePipeline`, hydrated from a snapshot of `initial`, then
//!    receiving `gap` as a `stream_gap` chunk (a `Desync`), resynced from a
//!    full replica frame, then receiving `tail` as one incremental replica
//!    frame.
//!
//! The cases are the scenarios in `tools/oracle-vectors/attach-resync.toml`
//! and seeded pseudo-random streams (`BMUX_TEST_SEED` / `BMUX_TEST_SEEDS`).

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
use bmux_test_support::oracle::{Backend, EscapedBytes, load_scenarios};
use bmux_test_support::rng::{XorShift64, seeds};
use bmux_test_support::xterm_oracle::{self, OracleVector};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ops::Range;
use switchy_uuid::Uuid;

/// One attach case: the pane's bytes before, inside and after a stream gap.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResyncScenario {
    name: String,
    cols: u16,
    rows: u16,
    initial: EscapedBytes,
    gap: EscapedBytes,
    tail: EscapedBytes,
    #[serde(default)]
    divergence: BTreeMap<Backend, String>,
}

/// Seeds run when neither `BMUX_TEST_SEED` nor `BMUX_TEST_SEEDS` is set.
const DEFAULT_SEED_COUNT: u64 = 24;
/// Spreads the small consecutive seeds across xorshift's state space, so the
/// first draws of neighbouring seeds differ.
const SEED_SPREAD: u64 = 0x517c_c1b7_2722_0a95;
const RANDOM_COLS: Range<usize> = 8..48;
const RANDOM_ROWS: Range<usize> = 3..14;
/// Operations generated for `initial`, `gap` and `tail` of a random case.
const RANDOM_OPS: [usize; 3] = [20, 20, 15];
/// How far past the client's last byte the gap chunk starts.
const GAP_SKIPPED_BYTES: u64 = 100;

const TEXT: &[&str] = &["a", "XYZ", " ", "0123", "\r\n", "\n", "\t", "表", "日"];
const SGR: &[&str] = &[
    "\x1b[0m",
    "\x1b[1;31m",
    "\x1b[3;32;44m",
    "\x1b[4;7m",
    "\x1b[38;5;208m",
    "\x1b[48;5;25m",
    "\x1b[38;2;10;200;150m",
    "\x1b[48;2;40;20;60m",
    "\x1b[2m",
];
/// EL, ED, ECH, IL, DL, ICH, DCH, SU, and SD with the default background.
const EDIT: &[&str] = &[
    "\x1b[K",
    "\x1b[1K",
    "\x1b[2K",
    "\x1b[J",
    "\x1b[2J",
    "\x1b[2X",
    "\x1b[1L",
    "\x1b[1M",
    "\x1b[1@",
    "\x1b[2P",
    "\x1b[1S",
    "\x1b[49m\x1b[1T",
];
/// Printed between DECSC and DECRC: one narrow character, which cannot
/// scroll even in the last column.
const SAVED_TEXT: &str = "s";
const RELATIVE_MOTION: &[u8] = b"ABCD";
const RELATIVE_MOTION_COUNT: Range<usize> = 1..5;

/// What a random stream is built from.
///
/// The behaviours where xterm.js and bmux knowingly differ are kept out of
/// random streams, each reproduced instead by a named scenario with a ledger
/// entry: SD with a background colour (BMUX-XTERM-003), DECRC after a scroll
/// (BMUX-XTERM-005), erases, character edits or DECSC while a wrap is pending
/// (BMUX-XTERM-006, -007, -008), and a stream ending with a wrap pending
/// (BMUX-XTERM-009). So SD resets the background first, edits and DECSC start
/// with a CUP, which ends a pending wrap, and every random case ends with one.
#[derive(Clone, Copy)]
enum Op {
    Text,
    CursorPosition,
    Sgr,
    /// A CUP, then an erase, insert, delete or scroll.
    Edit,
    /// A CUP, DECSC, another CUP and a print, then DECRC; nothing between
    /// DECSC and DECRC can scroll.
    SaveRestore,
    RelativeMotion,
}

/// Each generated operation and its relative weight.
const OP_WEIGHTS: &[(Op, usize)] = &[
    (Op::Text, 4),
    (Op::CursorPosition, 1),
    (Op::Sgr, 1),
    (Op::Edit, 2),
    (Op::SaveRestore, 1),
    (Op::RelativeMotion, 2),
];

fn pick_op(rng: &mut XorShift64) -> Op {
    let total = OP_WEIGHTS.iter().map(|(_, weight)| weight).sum();
    let mut draw = rng.range(0, total);
    for &(op, weight) in OP_WEIGHTS {
        if draw < weight {
            return op;
        }
        draw -= weight;
    }
    unreachable!("draw is below the total weight")
}

/// A CUP to a random cell. It also ends any pending wrap, which the
/// operations that diverge at the right margin need (see [`Op`]).
fn random_cup(rng: &mut XorShift64, cols: u16, rows: u16) -> String {
    let row = rng.range(1, usize::from(rows) + 1);
    let col = rng.range(1, usize::from(cols) + 1);
    format!("\x1b[{row};{col}H")
}

fn random_vt(rng: &mut XorShift64, cols: u16, rows: u16, ops: usize) -> Vec<u8> {
    let mut out = String::new();
    for _ in 0..ops {
        match pick_op(rng) {
            Op::Text => out.push_str(rng.pick(TEXT)),
            Op::CursorPosition => out.push_str(&random_cup(rng, cols, rows)),
            Op::Sgr => out.push_str(rng.pick(SGR)),
            Op::Edit => {
                out.push_str(&random_cup(rng, cols, rows));
                out.push_str(rng.pick(EDIT));
            }
            Op::SaveRestore => {
                let saved_at = random_cup(rng, cols, rows);
                let moved_to = random_cup(rng, cols, rows);
                out.push_str(&format!("{saved_at}\x1b7{moved_to}{SAVED_TEXT}\x1b8"));
            }
            Op::RelativeMotion => {
                let count = rng.range(RELATIVE_MOTION_COUNT.start, RELATIVE_MOTION_COUNT.end);
                let direction = char::from(*rng.pick(RELATIVE_MOTION));
                out.push_str(&format!("\x1b[{count}{direction}"));
            }
        }
    }
    out.into_bytes()
}

fn random_case(seed: u64) -> ResyncScenario {
    let mut rng = XorShift64::new(seed.wrapping_mul(SEED_SPREAD));
    let cols = u16::try_from(rng.range(RANDOM_COLS.start, RANDOM_COLS.end)).expect("fits u16");
    let rows = u16::try_from(rng.range(RANDOM_ROWS.start, RANDOM_ROWS.end)).expect("fits u16");
    let [initial, gap, mut tail] =
        RANDOM_OPS.map(|ops| EscapedBytes(random_vt(&mut rng, cols, rows, ops)));
    tail.0
        .extend_from_slice(random_cup(&mut rng, cols, rows).as_bytes());
    ResyncScenario {
        name: format!("random_seed_{seed}_{cols}x{rows}"),
        cols,
        rows,
        initial,
        gap,
        tail,
        divergence: BTreeMap::new(),
    }
}

fn single_pane_snapshot(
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

fn source_stream(case: &ResyncScenario) -> TerminalGridStream {
    TerminalGridStream::new(case.cols, case.rows, GridLimits::default())
        .expect("valid case dimensions")
}

fn raw_bytes(case: &ResyncScenario) -> Vec<u8> {
    [case.initial.0.as_slice(), &case.gap.0, &case.tail.0].concat()
}

fn vector(case: &ResyncScenario, path: &str, host_bytes: Vec<u8>) -> OracleVector {
    OracleVector {
        name: format!("{path}_{}", case.name),
        cols: case.cols,
        rows: case.rows,
        scrollback: GridLimits::default().scrollback_rows,
        initial: raw_bytes(case),
        keyframe: host_bytes,
        expected_divergence: case.divergence.get(&Backend::Xterm).cloned(),
        ..OracleVector::default()
    }
}

fn undecorated_presenter_vector(case: &ResyncScenario) -> OracleVector {
    let mut source = source_stream(case);
    let mut presenter = UndecoratedGridPresenter::new(case.cols, case.rows);
    let mut host_bytes = Vec::new();
    for step in [&case.initial, &case.gap, &case.tail] {
        source.process(&step.0);
        let snapshot = source.snapshot(0, usize::from(case.rows));
        presenter
            .present(&mut host_bytes, &snapshot)
            .expect("presenter step");
    }
    vector(case, "undecorated_presenter", host_bytes)
}

fn scene_pipeline_resync_vector(case: &ResyncScenario) -> OracleVector {
    let session_id = Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
    let pane_id = Uuid::from_u128(0xaaaa_bbbb_cccc_dddd_eeee_ffff_0000_1111);
    let (cols, rows) = (case.cols, case.rows);

    let mut source = source_stream(case);
    source.process(&case.initial.0);

    let mut pipeline = AttachScenePipeline::new(AttachViewport {
        cols,
        rows,
        top_inset: 0,
        right_inset: 0,
        bottom_inset: 0,
        left_inset: 0,
    });
    let initial_end = u64::try_from(case.initial.0.len()).expect("len fits u64");
    pipeline.hydrate_snapshot(single_pane_snapshot(
        session_id,
        pane_id,
        cols,
        rows,
        initial_end,
    ));
    pipeline
        .hydrate_pane_grid_snapshots(vec![AttachPaneGridSnapshotState {
            pane_id,
            stream_end: initial_end,
            snapshot: source.snapshot(0, usize::from(rows)),
        }])
        .expect("initial grid snapshot hydration");

    let mut host_bytes = Vec::new();
    let mut render = |pipeline: &mut AttachScenePipeline, step: &str| {
        if let Some(frame) = pipeline
            .render_frame()
            .unwrap_or_else(|error| panic!("render {step} frame: {error}"))
        {
            host_bytes.extend_from_slice(&frame);
        }
    };
    render(&mut pipeline, "initial");

    let gap_start = initial_end + GAP_SKIPPED_BYTES;
    let outcome = pipeline.apply_chunk(&AttachPaneChunk {
        pane_id,
        data: case.gap.0.clone(),
        stream_start: gap_start,
        stream_end: gap_start + u64::try_from(case.gap.0.len()).expect("len fits u64"),
        stream_gap: true,
        sync_update_active: false,
    });
    assert_eq!(outcome, AttachChunkApplyOutcome::Desync, "{}", case.name);

    // The server moves past the gap; the client resyncs from a full frame.
    source.process(&case.gap.0);
    let mut frame = Vec::new();
    let after_gap =
        source
            .grid_mut()
            .write_frame_since(ReplicaCursor::default(), usize::MAX, &mut frame);
    let resync_needed = pipeline.apply_pane_frames(vec![AttachPaneFrameState {
        pane_id,
        sync_update_active: false,
        frame,
    }]);
    assert!(
        resync_needed.is_empty(),
        "{}: a full replica frame must not request another resync",
        case.name
    );
    render(&mut pipeline, "resync");

    source.process(&case.tail.0);
    let mut frame = Vec::new();
    source
        .grid_mut()
        .write_frame_since(after_gap.next, usize::MAX, &mut frame);
    let resync_needed = pipeline.apply_pane_frames(vec![AttachPaneFrameState {
        pane_id,
        sync_update_active: false,
        frame,
    }]);
    assert!(
        resync_needed.is_empty(),
        "{}: the incremental tail frame must apply after the resync",
        case.name
    );
    render(&mut pipeline, "tail");

    vector(case, "attach_scene_pipeline_resync", host_bytes)
}

#[test]
#[ignore = "needs node + npm ci in tools/xterm-oracle; run with --run-ignored only"]
fn attach_pipeline_output_matches_xterm_headless() {
    let cases = load_scenarios::<ResyncScenario>("attach-resync.toml")
        .into_iter()
        .chain(seeds(DEFAULT_SEED_COUNT).into_iter().map(random_case));
    let mut vectors = Vec::new();
    for case in cases {
        vectors.push(undecorated_presenter_vector(&case));
        vectors.push(scene_pipeline_resync_vector(&case));
    }
    xterm_oracle::run(&vectors);
}
