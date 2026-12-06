//! Seeded adversarial streams through `TerminalGridStream`, `TerminalGrid` and
//! `TerminalProtocolTracker`.
//!
//! Each seed generates a stream of hostile VT/ANSI, UTF-8 and wide-character
//! input and feeds it in random chunks with random resizes, checking the
//! grid's invariants after every step; an ignored test also requires every
//! step's snapshot to hydrate into an identical stream that stays identical
//! on the next input (it does not yet). A failure names its seed;
//! replay it with `BMUX_TEST_SEED=<seed>`, or widen the run with
//! `BMUX_TEST_SEEDS=<count>` (see `bmux_test_support::rng::seeds`).

use bmux_terminal_grid::{
    GridLimits, GridSnapshot, TerminalGridStream, TerminalProtocolTracker, content_text,
    full_screen_repaint_bytes, visible_text,
};
use bmux_test_support::rng::{XorShift64, seeds};

const LIMITS: GridLimits = GridLimits {
    scrollback_rows: 256,
};
/// Initial and resized sizes are drawn from `1..=MAX_*`.
const MAX_WIDTH: usize = 132;
const MAX_HEIGHT: usize = 48;
/// Generated sequences per seed.
const OPS_PER_SEED: usize = 200;
/// Chunks are `1..=MAX_CHUNK` bytes, so sequences split across chunks.
const MAX_CHUNK: usize = 36;
/// About one chunk in this many is followed by a resize.
const RESIZE_ONE_IN: u64 = 12;
const DEFAULT_SEEDS: u64 = 96;
/// Retained history is capped in completed logical lines; the line still
/// being written above the screen (unfinished, wrapped) is held besides them.
const OPEN_HISTORY_LINES: usize = 1;

/// CSI finals the parameter chaos ends with.
const CSI_FINALS: &[u8] = b"ABCDEFGHJKLMPSTXZ@bdfghlmnsur";
/// Private modes worth toggling, plus one no terminal knows.
const PRIVATE_MODES: &[u32] = &[
    1, 6, 7, 25, 47, 1000, 1002, 1003, 1004, 1005, 1006, 1047, 1048, 1049, 2004, 2026, 2031,
    999_999,
];
const SGR_CHAOS: &[&[u8]] = &[
    b"\x1b[m",
    b"\x1b[0;1;2;3;4;5;7;8;9m",
    b"\x1b[4:0m",
    b"\x1b[4:3;58:2::255:128:0m",
    b"\x1b[38;2;255;0;128;48;5;200m",
    b"\x1b[38;2;999m",
    b"\x1b[38:2:0:10:20:30:40:50m",
    b"\x1b[48;5;999999m",
    b"\x1b[38;5m",
    b"\x1b[;;;1;;;m",
];
const TEXT_TOKENS: &[&str] = &[
    "a",
    "hello world ",
    "\r\n",
    "\n",
    "\t",
    "\x08",
    "\x07",
    "表",
    "漢字テスト",
    "e\u{0301}",
    "\u{2764}\u{fe0f}",
    "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}",
    "\u{1f44d}\u{1f3fd}",
];
const INVALID_UTF8: &[u8] = b"\xff\xfe\x80\xc0\xaf";

fn push_number(out: &mut Vec<u8>, value: impl std::fmt::Display) {
    out.extend_from_slice(value.to_string().as_bytes());
}

fn push_csi_big_params(rng: &mut XorShift64, out: &mut Vec<u8>) {
    const MAX_PARAMS: usize = 32;
    out.extend_from_slice(b"\x1b[");
    for i in 0..rng.range(1, MAX_PARAMS) {
        if i > 0 {
            out.push(if rng.chance(1, 5) { b':' } else { b';' });
        }
        let edge_values = [0, 1, 65_535, 9_999_999, i64::from(i32::MAX)];
        if rng.chance(1, 2) {
            push_number(out, rng.pick(&edge_values));
        } else {
            push_number(out, rng.range(0, 1_000_000));
        }
    }
    out.push(*rng.pick(CSI_FINALS));
}

fn push_csi_private_modes(rng: &mut XorShift64, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[?");
    for i in 0..rng.range(1, 5) {
        if i > 0 {
            out.push(b';');
        }
        push_number(out, rng.pick(PRIVATE_MODES));
    }
    out.push(*rng.pick(b"hl"));
}

fn push_random_bytes(rng: &mut XorShift64, out: &mut Vec<u8>, max: usize) {
    let len = rng.range(0, max);
    out.extend(rng.bytes(len));
}

fn push_string_terminator(rng: &mut XorShift64, out: &mut Vec<u8>) {
    out.extend_from_slice(if rng.chance(1, 2) { b"\x07" } else { b"\x1b\\" });
}

fn push_osc_chaos(rng: &mut XorShift64, out: &mut Vec<u8>) {
    match rng.range(0, 5) {
        0 => {
            out.extend_from_slice(b"\x1b]8;id=fuzz;");
            for _ in 0..rng.range(0, 256) {
                out.push(*rng.pick(b"abcdef:/?&=_%0123456789\x7f"));
            }
            push_string_terminator(rng, out);
        }
        1 => {
            out.extend_from_slice(b"\x1b]2;title-");
            for _ in 0..rng.range(0, 64) {
                out.push(*rng.pick(b"abcXYZ0123 \t"));
            }
            push_string_terminator(rng, out);
        }
        // Unterminated OSC cut short by the next sequence.
        2 => out.extend_from_slice(b"\x1b]52;c;AAAA\x1b[H"),
        3 => out.extend_from_slice(b"\x1b]22;pointer\x1b\\"),
        _ => {
            out.extend_from_slice(b"\x1b]99999;");
            push_random_bytes(rng, out, 128);
            out.extend_from_slice(b"\x1b\\");
        }
    }
}

fn push_dcs_apc_chaos(rng: &mut XorShift64, out: &mut Vec<u8>) {
    match rng.range(0, 4) {
        0 => out.extend_from_slice(b"\x1bPq#0;2;0;0;0#0!10~\x1b\\"),
        1 => out.extend_from_slice(b"\x1b_Gf=100,a=T;AAAA\x1b\\"),
        // Unterminated DCS with an embedded ESC.
        2 => out.extend_from_slice(b"\x1bP+q544e\x1bXignored"),
        _ => {
            out.extend_from_slice(b"\x1b_G");
            let len = rng.range(16, 1024);
            out.resize(out.len() + len, b'A');
            if rng.chance(1, 2) {
                out.extend_from_slice(b"\x1b\\");
            }
        }
    }
}

fn push_text(rng: &mut XorShift64, out: &mut Vec<u8>) {
    for _ in 0..rng.range(1, 8) {
        if rng.chance(1, 16) {
            out.extend_from_slice(INVALID_UTF8);
        } else {
            out.extend_from_slice(rng.pick(TEXT_TOKENS).as_bytes());
        }
    }
}

fn generate_stream(rng: &mut XorShift64, ops: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..ops {
        match rng.range(0, 8) {
            0 => push_csi_big_params(rng, &mut out),
            1 => push_csi_private_modes(rng, &mut out),
            2 => out.extend_from_slice(rng.pick(SGR_CHAOS)),
            3 => push_osc_chaos(rng, &mut out),
            4 => push_dcs_apc_chaos(rng, &mut out),
            5 | 6 => push_text(rng, &mut out),
            _ => push_random_bytes(rng, &mut out, 12),
        }
    }
    out
}

fn dimension(rng: &mut XorShift64, max: usize) -> u16 {
    u16::try_from(rng.range(1, max + 1)).expect("dimension fits u16")
}

/// Everything the stream retains, scrollback included.
fn capture(stream: &TerminalGridStream) -> GridSnapshot {
    stream.snapshot(0, stream.grid().main_row_count())
}

/// A capture without its revision counters, which count processing steps and
/// so differ between streams fed the same bytes in different chunks.
fn semantic(stream: &TerminalGridStream) -> GridSnapshot {
    let mut snapshot = capture(stream);
    snapshot.revision = 0;
    snapshot.content_revision = 0;
    snapshot
}

fn assert_invariants(
    stream: &TerminalGridStream,
    tracker: &TerminalProtocolTracker,
    context: &str,
) {
    let grid = stream.grid();
    let cursor = grid.cursor();
    assert!(
        cursor.col <= grid.width(),
        "{context}: cursor col {} past width {}",
        cursor.col,
        grid.width()
    );
    assert!(
        cursor.row < grid.height(),
        "{context}: cursor row {} past height {}",
        cursor.row,
        grid.height()
    );
    assert!(
        grid.history_line_count() <= LIMITS.scrollback_rows + OPEN_HISTORY_LINES,
        "{context}: {} history lines retained past the {} line limit",
        grid.history_line_count(),
        LIMITS.scrollback_rows
    );
    assert_eq!(
        grid.protocol_state(),
        tracker.protocol_state(),
        "{context}: grid and tracker disagree on protocol state"
    );
}

/// Hydrate a stream from `snapshot`.
fn hydrate(snapshot: &GridSnapshot, context: &str) -> TerminalGridStream {
    TerminalGridStream::from_snapshot(snapshot, LIMITS)
        .unwrap_or_else(|err| panic!("{context}: snapshot does not hydrate: {err}"))
}

/// One step of a seed's run, for checks beyond the invariants.
struct Step<'a> {
    context: &'a str,
    /// The live stream's capture before the chunk.
    before: &'a GridSnapshot,
    /// A stream hydrated from `before`, then fed the chunk.
    hydrated: &'a TerminalGridStream,
    /// The live stream after the chunk.
    live: &'a TerminalGridStream,
}

/// Feed one seed's stream in random chunks with random resizes, checking
/// the invariants after every chunk and resize. With `check`, every step
/// also hydrates the live stream's snapshot and hands the step to it.
fn run_seed(seed: u64, mut check: Option<&mut dyn FnMut(&Step<'_>)>) -> TerminalGridStream {
    let mut rng = XorShift64::new(seed);
    let width = dimension(&mut rng, MAX_WIDTH);
    let height = dimension(&mut rng, MAX_HEIGHT);
    let mut stream = TerminalGridStream::new(width, height, LIMITS).expect("nonzero size");
    let mut tracker = TerminalProtocolTracker::new();
    let payload = generate_stream(&mut rng, OPS_PER_SEED);

    let mut offset = 0;
    while offset < payload.len() {
        let end = (offset + rng.range(1, MAX_CHUNK + 1)).min(payload.len());
        let chunk = &payload[offset..end];
        let context = format!("seed {seed}, bytes ..{end}");
        if let Some(check) = check.as_mut() {
            let before = capture(&stream);
            let mut hydrated = hydrate(&before, &context);
            hydrated.process(chunk);
            stream.process(chunk);
            check(&Step {
                context: &context,
                before: &before,
                hydrated: &hydrated,
                live: &stream,
            });
        } else {
            stream.process(chunk);
        }
        tracker.process(chunk);
        assert_invariants(&stream, &tracker, &context);
        if rng.chance(1, RESIZE_ONE_IN) {
            let width = dimension(&mut rng, MAX_WIDTH);
            let height = dimension(&mut rng, MAX_HEIGHT);
            stream.resize(width, height).expect("nonzero resize");
            assert_invariants(&stream, &tracker, &context);
        }
        offset = end;
    }
    stream
}

#[test]
fn adversarial_streams_keep_invariants_and_hydrate() {
    for seed in seeds(DEFAULT_SEEDS) {
        let stream = run_seed(seed, None);
        hydrate(&capture(&stream), &format!("seed {seed}, end"));
        // Renderers must handle whatever state the stream ended in.
        let grid = stream.grid();
        let _ = visible_text(grid, 0, grid.height());
        let _ = content_text(grid);
        let _ = full_screen_repaint_bytes(grid);
    }
}

/// Hydration must restore everything a snapshot captures, and everything
/// later input depends on.
#[test]
#[ignore = "hydration loses state on most seeds (BMUX_TEST_SEED=2, 3, 10: wide and \
            joined clusters, width-1 wrapped history); enable once terminal-grid \
            snapshots round-trip"]
fn hydrated_streams_equal_the_live_one() {
    for seed in seeds(DEFAULT_SEEDS) {
        run_seed(
            seed,
            Some(&mut |step: &Step<'_>| {
                assert_eq!(
                    &capture(&hydrate(step.before, step.context)),
                    step.before,
                    "{}: hydrated stream differs from its snapshot",
                    step.context
                );
                assert_eq!(
                    capture(step.hydrated),
                    capture(step.live),
                    "{}: stream hydrated before the chunk diverged from the live one",
                    step.context
                );
            }),
        );
    }
}

#[test]
fn byte_by_byte_fragmentation_matches_whole_chunk() {
    const OPS: usize = 80;
    const WIDTH: u16 = 40;
    const HEIGHT: u16 = 12;

    for seed in seeds(DEFAULT_SEEDS) {
        let payload = generate_stream(&mut XorShift64::new(seed), OPS);

        let mut whole = TerminalGridStream::new(WIDTH, HEIGHT, LIMITS).expect("valid size");
        whole.process(&payload);
        let mut whole_tracker = TerminalProtocolTracker::new();
        whole_tracker.process(&payload);

        let mut fragmented = TerminalGridStream::new(WIDTH, HEIGHT, LIMITS).expect("valid size");
        let mut fragmented_tracker = TerminalProtocolTracker::new();
        for byte in payload.chunks(1) {
            fragmented.process(byte);
            fragmented_tracker.process(byte);
        }

        assert_eq!(
            semantic(&fragmented),
            semantic(&whole),
            "seed {seed}: byte-by-byte parse diverged from whole-chunk parse"
        );
        assert_eq!(
            fragmented_tracker.protocol_state(),
            whole_tracker.protocol_state(),
            "seed {seed}: tracker diverged under byte-by-byte fragmentation"
        );
    }
}
