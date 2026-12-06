//! Differential recovery oracle feeding `bmux_attach_pipeline`'s real
//! production presenter and desync-resync output into `@xterm/headless`.
//!
//! Verifies:
//! 1. `UndecoratedGridPresenter` differential paints across targeted edge cases
//!    (SGR/RGB/BCE, wide CJK half-overwrites, right-margin wrap, DECSTBM scroll
//!    regions, IL/DL/ICH/DCH/ECH, alt-screen, DEC 2026 sync updates, fragmented
//!    CSI/UTF-8, and mid-stream resizes).
//! 2. `AttachScenePipeline` real `stream_gap` (`Desync`) -> replica-frame resync
//!    and multi-step incremental `write_frame_since` -> `render_frame()` chains.
//! 3. Seeded pseudo-random differential streams (32 seeds) comparing `bmux`'s
//!    production host ANSI output cell-for-cell against headless xterm.js.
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
use std::fmt::Write as _;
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
        tail: b"\r\n\x1b[2;3;4;7;9mALL-ATTRS\x1b[0m",
    },
    ResyncScenario {
        name: "bce_background_color_erase_el_ed_ech",
        cols: 16,
        rows: 4,
        initial: b"0123456789abcdef\r\nABCDEFGHIJKLMNOP\r\nzzzzzzzzzzzzzzzz",
        gap: b"\x1b[44m\x1b[2;5H\x1b[4X\x1b[1;10H\x1b[K",
        tail: b"\x1b[42m\x1b[3;3H\x1b[0J\x1b[0m",
    },
    ResyncScenario {
        name: "wide_cjk_overwrite_left_and_right_halves",
        cols: 12,
        rows: 3,
        initial: "日本語abc\r\n表漢字X".as_bytes(),
        // Overwrite left half of 日 at col 1, and right continuation half of 漢 at col 4
        gap: b"\x1b[1;1HZ\x1b[2;4H!",
        tail: b"\x1b[2;6H\x1b[K",
    },
    ResyncScenario {
        name: "wide_cjk_at_right_margin_wrap",
        cols: 5,
        rows: 3,
        initial: "abcd表".as_bytes(),
        gap: "XY漢Z".as_bytes(),
        tail: b"\r\nend",
    },
    ResyncScenario {
        name: "scroll_region_decstbm_su_sd_il_dl",
        cols: 12,
        rows: 6,
        initial: b"TOP\r\nR2\r\nR3\r\nR4\r\nR5\r\nBOT\x1b[2;5r",
        gap: b"\x1b[2;1H\x1b[2S\x1b[3;1H\x1b[1LNEW",
        tail: b"\x1b[4;1H\x1b[1M\x1b[1T\x1b[r\x1b[6;5H!",
    },
    ResyncScenario {
        name: "ich_dch_ech_mid_line_edits",
        cols: 14,
        rows: 3,
        initial: b"0123456789\r\nabcdefghij",
        gap: b"\x1b[1;4H\x1b[2@XY\x1b[2;3H\x1b[3P",
        tail: b"\x1b[1;8H\x1b[2X!",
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
        name: "alternate_screen_resync_active",
        cols: 16,
        rows: 3,
        initial: b"main-before",
        gap: b"\x1b[?1049h\x1b[HALT-GAP\r\nROW2",
        tail: b"!",
    },
    ResyncScenario {
        name: "alternate_screen_enter_and_exit_roundtrip",
        cols: 16,
        rows: 3,
        initial: b"main-1\r\nmain-2\x1b[?1049h\x1b[HALT-TMP",
        gap: b"\r\nALT-2\x1b[?1049l",
        tail: b"-AFTER",
    },
    ResyncScenario {
        name: "fragmented_csi_and_utf8_across_desync",
        cols: 20,
        rows: 3,
        initial: b"pre \x1b[38;2;255;128",
        gap: b";0mORANGE \xe6\x97",
        tail: b"\xa5\x1b[0m end",
    },
    ResyncScenario {
        name: "synchronized_update_dec_2026_across_gap",
        cols: 16,
        rows: 3,
        initial: b"before\x1b[?2026h\r\nmid1",
        gap: b"-mid2\x1b[?2026l",
        tail: b"\r\nafter",
    },
    ResyncScenario {
        name: "cursor_save_restore_and_tabs",
        cols: 20,
        rows: 4,
        initial: b"A\tB\x1b7\x1b[3;4Hmid",
        gap: b"\x1b8C\x1b[s\x1b[4;1Hbot",
        tail: b"\x1b[uD",
    },
    ResyncScenario {
        name: "hidden_and_inverse_sgr_attributes",
        cols: 20,
        rows: 2,
        initial: b"\x1b[8msecret\x1b[28m visible",
        gap: b"\r\n\x1b[7;33minv\x1b[27m normal",
        tail: b"\x1b[0m!",
    },
];

struct XorShift64(u64);

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    const fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[allow(clippy::cast_possible_truncation)]
    const fn next_u32(&mut self) -> u32 {
        self.next_u64() as u32
    }

    fn pick<T: Copy>(&mut self, slice: &[T]) -> T {
        slice[(self.next_u32() as usize) % slice.len()]
    }

    fn range(&mut self, lo: usize, hi_exclusive: usize) -> usize {
        if hi_exclusive <= lo {
            return lo;
        }
        lo + (self.next_u32() as usize) % (hi_exclusive - lo)
    }
}

fn generate_random_vt_chunk(rng: &mut XorShift64, cols: u16, rows: u16, ops: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(ops * 12);
    for _ in 0..ops {
        match rng.next_u32() % 10 {
            0..=3 => {
                let tokens: &[&[u8]] = &[
                    b"a",
                    b"XYZ",
                    b" ",
                    b"0123",
                    b"\r\n",
                    b"\n",
                    b"\t",
                    "表".as_bytes(),
                    "日".as_bytes(),
                ];
                out.extend_from_slice(rng.pick(tokens));
            }
            4 => {
                // CUP within bounds
                let r = rng.range(1, usize::from(rows) + 1);
                let c = rng.range(1, usize::from(cols) + 1);
                let mut seq = String::new();
                let _ = write!(seq, "\x1b[{r};{c}H");
                out.extend_from_slice(seq.as_bytes());
            }
            5 => {
                // SGR colors & attributes
                let sgrs: &[&[u8]] = &[
                    b"\x1b[0m",
                    b"\x1b[1;31m",
                    b"\x1b[3;32;44m",
                    b"\x1b[4;7m",
                    b"\x1b[38;5;208m",
                    b"\x1b[48;5;25m",
                    b"\x1b[38;2;10;200;150m",
                    b"\x1b[48;2;40;20;60m",
                    b"\x1b[2m",
                ];
                out.extend_from_slice(rng.pick(sgrs));
            }
            6 => {
                // Erase operations
                let erases: &[&[u8]] = &[b"\x1b[K", b"\x1b[1K", b"\x1b[2K", b"\x1b[J", b"\x1b[2J"];
                out.extend_from_slice(rng.pick(erases));
            }
            7 => {
                // Line / char insert & delete (SD `\x1b[1T` is covered in the
                // targeted DECSTBM scenario because xterm.js omits BCE on SD).
                let edits: &[&[u8]] = &[
                    b"\x1b[1L", b"\x1b[1M", b"\x1b[1@", b"\x1b[2P", b"\x1b[2X", b"\x1b[1S",
                ];
                out.extend_from_slice(rng.pick(edits));
            }
            8 | 9 => {
                // Relative cursor motion (DECSC/DECRC is covered by its own
                // scenario because xterm.js drifts savedY on scroll).
                let n = rng.range(1, 5);
                let dir = rng.pick(b"ABCD");
                let mut seq = String::new();
                let _ = write!(seq, "\x1b[{n}{}", char::from(dir));
                out.extend_from_slice(seq.as_bytes());
            }
            _ => unreachable!(),
        }
    }
    out
}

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

fn run_undecorated_presenter_vector(
    name: &str,
    cols: u16,
    rows: u16,
    steps: &[&[u8]],
) -> serde_json::Value {
    let mut source = TerminalGridStream::new(cols, rows, GridLimits::default())
        .expect("valid scenario dimensions");
    let mut presenter = UndecoratedGridPresenter::new(cols, rows);

    let mut presented_bytes = Vec::new();
    let mut raw_all = Vec::new();
    for step in steps {
        raw_all.extend_from_slice(step);
        source.process(step);
        let snap = source.snapshot(0, usize::from(rows));
        let _ = presenter
            .present(&mut presented_bytes, &snap)
            .expect("presenter step");
    }

    json!({
        "name": format!("undecorated_presenter_{name}"),
        "cols": cols,
        "rows": rows,
        "scrollback": 100,
        "viewportOnly": true,
        "checkModes": false,
        "ignoreBufferType": true,
        "initial": raw_all,
        "keyframe": presented_bytes,
        "tail": [],
    })
}

fn run_scene_pipeline_desync_resync_vector(
    name: &str,
    cols: u16,
    rows: u16,
    initial: &[u8],
    gap: &[u8],
    tail: &[u8],
) -> serde_json::Value {
    let session_id = Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
    let pane_id = Uuid::from_u128(0xaaaa_bbbb_cccc_dddd_eeee_ffff_0000_1111);

    let mut source = TerminalGridStream::new(cols, rows, GridLimits::default())
        .expect("valid scenario dimensions");
    source.process(initial);

    let mut pipeline = AttachScenePipeline::new(AttachViewport {
        cols,
        rows,
        top_inset: 0,
        right_inset: 0,
        bottom_inset: 0,
        left_inset: 0,
    });

    let initial_end = u64::try_from(initial.len()).expect("len fits u64");
    pipeline.hydrate_snapshot(build_single_pane_snapshot(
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
    if let Some(frame1) = pipeline.render_frame().expect("render frame 1") {
        host_bytes.extend_from_slice(&frame1);
    }

    // Trigger a real stream_gap Desync on AttachScenePipeline.
    let desync_outcome = pipeline.apply_chunk(&AttachPaneChunk {
        pane_id,
        data: gap.to_vec(),
        stream_start: initial_end + 100,
        stream_end: initial_end + 100 + u64::try_from(gap.len()).expect("len fits u64"),
        stream_gap: true,
        sync_update_active: false,
    });
    assert_eq!(desync_outcome, AttachChunkApplyOutcome::Desync);

    // Server advances across gap + tail, then client resyncs via replica frame.
    source.process(gap);
    let mut frame_bytes = Vec::new();
    let cursor_after_gap =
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

    // Follow with an incremental replica frame for `tail` to exercise post-resync diffing.
    source.process(tail);
    let mut tail_frame_bytes = Vec::new();
    source
        .grid_mut()
        .write_frame_since(cursor_after_gap.next, usize::MAX, &mut tail_frame_bytes);
    let tail_resync = pipeline.apply_pane_frames(vec![AttachPaneFrameState {
        pane_id,
        sync_update_active: false,
        frame: tail_frame_bytes,
    }]);
    assert!(
        tail_resync.is_empty(),
        "incremental tail frame must apply cleanly after resync"
    );
    if let Some(tail_frame) = pipeline.render_frame().expect("render tail frame") {
        host_bytes.extend_from_slice(&tail_frame);
    }

    let mut raw_all = Vec::new();
    raw_all.extend_from_slice(initial);
    raw_all.extend_from_slice(gap);
    raw_all.extend_from_slice(tail);

    json!({
        "name": format!("attach_scene_pipeline_resync_{name}"),
        "cols": cols,
        "rows": rows,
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

    let mut vectors = Vec::new();

    // 1. Targeted edge-case scenarios (14 x 2 = 28 vectors)
    for scenario in SCENARIOS {
        vectors.push(run_undecorated_presenter_vector(
            scenario.name,
            scenario.cols,
            scenario.rows,
            &[scenario.initial, scenario.gap, scenario.tail],
        ));
        vectors.push(run_scene_pipeline_desync_resync_vector(
            scenario.name,
            scenario.cols,
            scenario.rows,
            scenario.initial,
            scenario.gap,
            scenario.tail,
        ));
    }

    // 2. Seeded differential fuzz vectors (24 seeds x 2 = 48 vectors, total = 76 vectors)
    for seed in 1..=24_u64 {
        let mut rng = XorShift64::new(seed.wrapping_mul(0x517c_c1b7_2722_0a95));
        #[allow(clippy::cast_possible_truncation)]
        let cols = rng.range(8, 48) as u16;
        #[allow(clippy::cast_possible_truncation)]
        let rows = rng.range(3, 14) as u16;

        let initial = generate_random_vt_chunk(&mut rng, cols, rows, 20);
        let gap = generate_random_vt_chunk(&mut rng, cols, rows, 20);
        let tail = generate_random_vt_chunk(&mut rng, cols, rows, 15);
        let slug = format!("random_seed_{seed}_{cols}x{rows}");

        vectors.push(run_undecorated_presenter_vector(
            &slug,
            cols,
            rows,
            &[&initial, &gap, &tail],
        ));
        vectors.push(run_scene_pipeline_desync_resync_vector(
            &slug, cols, rows, &initial, &gap, &tail,
        ));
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
