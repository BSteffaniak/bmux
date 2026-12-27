//! Frames keep a replica exactly level with its source grid: every frame applied leaves the
//! replica's whole snapshot (screens, history, cursor, modes, palette) equal to the source's,
//! however output is split, however often the replica syncs, and across resizes, resets,
//! screen switches and history erasure.

use crate::{
    FrameApplyError, FrameSummary, GridLimits, GridSnapshot, ReplicaCursor, TerminalGrid,
    TerminalGridStream,
};

/// A small deterministic generator (xorshift), so every failure replays from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }

    /// An index below `len`.
    fn pick(&mut self, len: usize) -> usize {
        usize::try_from(self.below(len as u64)).unwrap_or(0)
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// Kitty keyboard flag requests a burst may hold: push, pop, set, pop past the bottom.
const KEYBOARD_MODES: [&[u8]; 4] = [b"\x1b[>11u", b"\x1b[<u", b"\x1b[=2;2u", b"\x1b[<9u"];

/// One random burst of terminal output, mixing what programs write.
fn burst(rng: &mut Rng, out: &mut Vec<u8>) {
    let words: [&str; 8] = [
        "hello",
        "界面",
        "e\u{301}x",
        "👨‍👩‍👧",
        "tab\tbed",
        "a",
        "~$ ",
        "─┼─",
    ];
    match rng.below(26) {
        0..=5 => {
            for _ in 0..rng.below(12) {
                out.extend_from_slice(words[rng.pick(8)].as_bytes());
                out.push(b' ');
            }
        }
        6 => out.extend_from_slice(b"\r\n"),
        7 => {
            for _ in 0..rng.below(40) {
                out.extend_from_slice(b"line of history\r\n");
            }
        }
        8 => out.extend_from_slice(format!("\x1b[{}m", rng.below(108)).as_bytes()),
        // With underline styles and colors: extended styles replicate as the rest do.
        9 => out.extend_from_slice(
            format!(
                "\x1b[38;5;{}m\x1b[48;2;{};9;9m\x1b[4:{};58:5:{}m",
                rng.below(256),
                rng.below(256),
                rng.below(6),
                rng.below(256)
            )
            .as_bytes(),
        ),
        10 => out.extend_from_slice(
            format!("\x1b[{};{}H", rng.below(30) + 1, rng.below(90) + 1).as_bytes(),
        ),
        11 => out.extend_from_slice(
            [
                &b"\x1b[J"[..],
                b"\x1b[1J",
                b"\x1b[2J",
                b"\x1b[K",
                b"\x1b[2K",
                b"\x1b[3J",
            ][rng.pick(6)],
        ),
        12 => out.extend_from_slice(
            format!("\x1b[{};{}r", rng.below(10) + 1, rng.below(20) + 10).as_bytes(),
        ),
        13 => out.extend_from_slice(
            format!(
                "\x1b[{}{}",
                rng.below(5) + 1,
                ["L", "M", "S", "T", "@", "P"][rng.pick(6)]
            )
            .as_bytes(),
        ),
        14 => out.extend_from_slice(
            [
                &b"\x1b[?1049h"[..],
                b"\x1b[?1049l",
                b"\x1b[?47h",
                b"\x1b[?47l",
            ][rng.pick(4)],
        ),
        15 => out.extend_from_slice(&b"wrapping ".repeat(rng.pick(30))),
        16 => out.extend_from_slice(b"\x1b[r\x1bM\x1bD\x1bE"),
        17 => out.extend_from_slice(if rng.chance(20) { b"\x1bc" } else { b"\x1b[!p" }),
        18 => out.extend_from_slice(b"\x1b7\x1b[5;5H\x1b[4hins\x1b[4l\x1b8"),
        19 => out.extend_from_slice(
            [&b"\x1b(0lqk\x1b(B"[..], b"\x1b)0\x0eaq\x0f", b"\x1b(B\x0f"][rng.pick(3)],
        ),
        20 => out.extend_from_slice(
            [
                &b"\x1bH"[..],
                b"\x1b[g",
                b"\x1b[3g",
                b"\t\t",
                b"\x1b[2I",
                b"\x1b[Z",
            ][rng.pick(6)],
        ),
        21 => out.extend_from_slice(
            [&b"\x1b[?6h"[..], b"\x1b[?6l", b"\x1b[?7l", b"\x1b[?7h"][rng.pick(4)],
        ),
        22 => out.extend_from_slice(
            [
                &b"\x1b]22;pointer\x07"[..],
                b"\x1b]22;>crosshair\x07",
                b"\x1b]22;<\x07",
                b"\x1b]22;\x07",
            ][rng.pick(4)],
        ),
        23 => out.extend_from_slice(b"\xff\xfe\xe7\x95"),
        24 => out.extend_from_slice(format!("\x1b[{}G\x1b[1;3m", rng.below(120)).as_bytes()),
        _ if rng.chance(30) => out.extend_from_slice(KEYBOARD_MODES[rng.pick(4)]),
        _ => out.extend_from_slice(b"\x1b[?25l\x1b[?2004h\x1b[?1000h\x1b[?25h"),
    }
}

/// A grid's whole snapshot, revisions included, without what replication does not carry, as a
/// replica does not parse: the parser's unfinished prefix, and the cursor saved on the alternate
/// screen.
fn replicated(grid: &TerminalGrid) -> GridSnapshot {
    let mut snapshot = grid.snapshot(0, 100_000);
    snapshot.pending_bytes.clear();
    snapshot.saved_alternate_cursor = crate::SavedCursorSnapshot::default();
    snapshot
}

/// The paths where `left` and `right` differ, at most 12.
fn differ(path: &str, left: &serde_json::Value, right: &serde_json::Value, out: &mut Vec<String>) {
    use serde_json::Value;
    if out.len() >= 12 || left == right {
        return;
    }
    match (left, right) {
        (Value::Object(l), Value::Object(r)) => {
            for (key, value) in l {
                differ(
                    &format!("{path}.{key}"),
                    value,
                    r.get(key).unwrap_or(&Value::Null),
                    out,
                );
            }
        }
        (Value::Array(l), Value::Array(r)) if l.len() == r.len() => {
            for (index, (a, b)) in l.iter().zip(r).enumerate() {
                differ(&format!("{path}[{index}]"), a, b, out);
            }
        }
        (Value::Array(l), Value::Array(r)) => {
            out.push(format!("{path}: {} vs {} entries", l.len(), r.len()));
        }
        _ => {
            let show = |value: &Value| value.to_string().chars().take(300).collect::<String>();
            out.push(format!("{path}: {} vs {}", show(left), show(right)));
        }
    }
}

/// A replica: a grid kept only by frames, and where it is.
struct Replica {
    grid: TerminalGrid,
    cursor: ReplicaCursor,
}

impl Replica {
    fn new() -> Self {
        Self {
            grid: TerminalGrid::new(1, 1, GridLimits::default()).unwrap(),
            cursor: ReplicaCursor::default(),
        }
    }

    /// Write the frame bringing this replica level with `source`, as the server does.
    fn frame(&self, source: &mut TerminalGridStream, history: usize) -> (Vec<u8>, FrameSummary) {
        let mut bytes = Vec::new();
        let summary = source
            .grid_mut()
            .write_frame_since(self.cursor, history, &mut bytes);
        (bytes, summary)
    }

    /// Bring the replica level with `source` through a frame and check it is.
    fn sync(&mut self, source: &mut TerminalGridStream, context: &str) {
        let (bytes, summary) = self.frame(source, usize::MAX);
        self.grid
            .apply_frame(&bytes, &mut self.cursor)
            .unwrap_or_else(|error| panic!("{context}: {error}"));
        assert_eq!(self.cursor, summary.next, "{context}: cursor advances");
        let (replica, source) = (replicated(&self.grid), replicated(source.grid()));
        if replica != source {
            let mut differences = Vec::new();
            differ(
                "",
                &serde_json::to_value(&replica).unwrap(),
                &serde_json::to_value(&source).unwrap(),
                &mut differences,
            );
            panic!(
                "{context}: replica differs from its source (replica, source):\n{}",
                differences.join("\n")
            );
        }
    }
}

#[test]
fn replicas_stay_level_with_their_source_through_random_output() {
    for seed in 1..=24_u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let (mut cols, mut rows) = (90_u16, 30_u16);
        // Grids that keep no history, a little, and plenty.
        let limits = GridLimits {
            scrollback_rows: [0, 3, 500][usize::try_from(seed % 3).unwrap_or(0)],
        };
        let mut source = TerminalGridStream::new(cols, rows, limits).unwrap();
        let (mut eager, mut lazy) = (Replica::new(), Replica::new());
        let mut out = Vec::new();
        for step in 0..400 {
            out.clear();
            for _ in 0..=rng.below(4) {
                burst(&mut rng, &mut out);
            }
            // Split the burst anywhere, as reads split output.
            let split = rng.pick(out.len() + 1);
            source.process(&out[..split]);
            source.process(&out[split..]);
            if rng.chance(3) {
                cols = 20 + u16::try_from(rng.pick(100)).unwrap_or(0);
                rows = 5 + u16::try_from(rng.pick(40)).unwrap_or(0);
                source.resize(cols, rows).unwrap();
            }
            let context = format!("seed {seed} step {step}");
            if rng.chance(60) {
                eager.sync(&mut source, &format!("{context} eager"));
            }
            if rng.chance(4) {
                lazy.sync(&mut source, &format!("{context} lazy"));
            }
        }
        eager.sync(&mut source, &format!("seed {seed} final eager"));
        lazy.sync(&mut source, &format!("seed {seed} final lazy"));
    }
}

/// Output above a fixed last row: each frame moves the region's rows and carries the lines that
/// entered history, so a replica holds the same screen, history and line count.
#[test]
fn replicas_receive_the_history_of_a_region_above_a_fixed_row() {
    for scrollback_rows in [0, 5, 500] {
        let mut source = TerminalGridStream::new(12, 6, GridLimits { scrollback_rows }).unwrap();
        let mut replica = Replica::new();
        source.process(b"\x1b[6;1Hstatus\x1b[1;5r\x1b[1;1H");
        replica.sync(&mut source, "start");
        for step in 0..40 {
            source.process(format!("line {step} wraps at the edge\r\n").as_bytes());
            if step % 4 == 0 {
                source.process(b"\x1b[2S");
            }
            let context = format!("{scrollback_rows} rows, step {step}");
            let (_, summary) = replica.frame(&mut source, usize::MAX);
            assert!(!summary.reset, "{context}");
            replica.sync(&mut source, &context);
        }
        let (replica, source) = (&replica.grid, source.grid());
        assert!(source.total_scrolled_rows() > 80);
        assert_eq!(replica.total_scrolled_rows(), source.total_scrolled_rows());
        assert_eq!(crate::content_text(replica), crate::content_text(source));
    }
}

/// Bring `replica` level with `relay`, itself a replica, through a frame `relay` writes; say
/// whether it was a reset frame.
fn relay_sync(relay: &mut TerminalGrid, replica: &mut Replica, context: &str) -> bool {
    let mut bytes = Vec::new();
    let summary = relay.write_frame_since(replica.cursor, usize::MAX, &mut bytes);
    replica
        .grid
        .apply_frame(&bytes, &mut replica.cursor)
        .unwrap_or_else(|error| panic!("{context}: {error}"));
    assert_eq!(
        replicated(&replica.grid),
        replicated(relay),
        "{context}: relayed replica differs from the relay"
    );
    summary.reset
}

#[test]
fn frames_relay_through_a_replica_to_replicas_of_its_own() {
    for seed in 1..=12_u64 {
        let mut rng = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
        let limits = GridLimits {
            scrollback_rows: [0, 3, 500][usize::try_from(seed % 3).unwrap_or(0)],
        };
        let mut source = TerminalGridStream::new(90, 30, limits).unwrap();
        let (mut relay, mut downstream) = (Replica::new(), Replica::new());
        let mut incremental = 0;
        let mut out = Vec::new();
        for step in 0..300 {
            out.clear();
            for _ in 0..=rng.below(4) {
                burst(&mut rng, &mut out);
            }
            source.process(&out);
            if rng.chance(2) {
                let cols = 20 + u16::try_from(rng.pick(100)).unwrap_or(0);
                let rows = 5 + u16::try_from(rng.pick(40)).unwrap_or(0);
                source.resize(cols, rows).unwrap();
            }
            let context = format!("seed {seed} step {step}");
            if rng.chance(70) {
                relay.sync(&mut source, &format!("{context} relay"));
            }
            // The relay's own replica follows it at its own pace, several upstream frames at a
            // time or one.
            if rng.chance(40) && !relay_sync(&mut relay.grid, &mut downstream, &context) {
                incremental += 1;
            }
        }
        relay.sync(&mut source, &format!("seed {seed} final relay"));
        relay_sync(
            &mut relay.grid,
            &mut downstream,
            &format!("seed {seed} final"),
        );
        assert_eq!(
            replicated(&downstream.grid),
            replicated(source.grid()),
            "seed {seed}: relayed replica differs from the source"
        );
        assert!(
            incremental > 0,
            "seed {seed}: the relay wrote only reset frames"
        );
    }
}

#[test]
fn a_frame_for_another_base_is_refused_and_a_reset_frame_recovers() {
    let mut source = TerminalGridStream::new(20, 4, GridLimits::default()).unwrap();
    let mut replica = Replica::new();
    replica.sync(&mut source, "first");
    source.process(b"one\r\n");
    let (stale, summary) = Replica::new().frame(&mut source, usize::MAX);
    assert!(summary.reset, "a replica at the start gets a reset frame");
    source.process(b"two\r\n");
    let (later, _) = replica.frame(&mut source, usize::MAX);
    let mut elsewhere = replica.cursor;
    elsewhere.epoch += 1;
    assert_eq!(
        replica.grid.apply_frame(&later, &mut elsewhere),
        Err(FrameApplyError::BaseMismatch)
    );
    assert!(matches!(
        replica
            .grid
            .apply_frame(&later[..later.len() / 2], &mut replica.cursor),
        Err(FrameApplyError::Malformed(_))
    ));
    replica
        .grid
        .apply_frame(&stale, &mut replica.cursor)
        .expect("a reset frame applies from any state");
    replica.sync(&mut source, "after recovery");
}

#[test]
fn quiet_frames_carry_only_state_and_scrolls_move_rows_instead_of_resending_them() {
    let mut source = TerminalGridStream::new(40, 10, GridLimits::default()).unwrap();
    let mut replica = Replica::new();
    for line in 0..10 {
        source.process(format!("line {line}\r\n").as_bytes());
    }
    replica.sync(&mut source, "filled");
    let (quiet, summary) = replica.frame(&mut source, usize::MAX);
    assert!(summary.is_state_only());
    replica
        .grid
        .apply_frame(&quiet, &mut replica.cursor)
        .unwrap();
    source.process(b"next\r\n");
    let (scrolled, summary) = replica.frame(&mut source, usize::MAX);
    assert_eq!(summary.moves, 1, "{summary:?}");
    // The line written and the row exposed, not the screen.
    assert!(summary.rows <= 2, "{summary:?}");
    assert_eq!(summary.history, 1);
    replica
        .grid
        .apply_frame(&scrolled, &mut replica.cursor)
        .unwrap();
    assert_eq!(replicated(&replica.grid), replicated(source.grid()));
}

/// A grid that stops logging moves sends only reset frames, so a replica is never sent a delta
/// missing scrolls; logging again resumes deltas after one more reset.
#[test]
fn a_grid_not_logging_moves_sends_reset_frames_until_it_logs_again() {
    let mut source = TerminalGridStream::new(40, 4, GridLimits::default()).unwrap();
    let mut replica = Replica::new();
    replica.sync(&mut source, "start");
    source.grid_mut().set_record_frame_moves(false);
    for line in 0..6 {
        source.process(format!("unlogged {line}\r\n").as_bytes());
    }
    let (frame, summary) = replica.frame(&mut source, usize::MAX);
    assert!(summary.reset, "scrolls went unlogged: {summary:?}");
    replica
        .grid
        .apply_frame(&frame, &mut replica.cursor)
        .unwrap();
    assert_eq!(replicated(&replica.grid), replicated(source.grid()));

    source.grid_mut().set_record_frame_moves(true);
    source.process(b"logged again\r\n");
    let (frame, summary) = replica.frame(&mut source, usize::MAX);
    assert!(summary.reset, "logging restarts from a reset: {summary:?}");
    replica
        .grid
        .apply_frame(&frame, &mut replica.cursor)
        .unwrap();
    source.process(b"scrolled\r\n");
    let (frame, summary) = replica.frame(&mut source, usize::MAX);
    assert!(!summary.reset, "{summary:?}");
    assert_eq!(summary.moves, 1, "{summary:?}");
    replica
        .grid
        .apply_frame(&frame, &mut replica.cursor)
        .unwrap();
    assert_eq!(replicated(&replica.grid), replicated(source.grid()));
}

#[test]
fn a_capped_first_frame_sends_recent_history_and_marks_the_rest_truncated() {
    let mut source = TerminalGridStream::new(30, 5, GridLimits::default()).unwrap();
    for line in 0..50 {
        source.process(format!("line {line}\r\n").as_bytes());
    }
    let mut replica = Replica::new();
    let (first, summary) = replica.frame(&mut source, 10);
    assert!(summary.reset);
    assert_eq!(summary.history, 10);
    replica
        .grid
        .apply_frame(&first, &mut replica.cursor)
        .unwrap();
    assert_eq!(replica.grid.history_line_count(), 10);
    assert_eq!(replica.grid.snapshot(0, 100).history_truncated, Some(true));
    // Later frames carry what is new; the replica keeps the recent lines it was sent.
    source.process(b"new\r\n");
    let (next, summary) = replica.frame(&mut source, 10);
    assert_eq!(summary.history, 1);
    replica
        .grid
        .apply_frame(&next, &mut replica.cursor)
        .unwrap();
    assert_eq!(replica.grid.history_line_count(), 11);
    let tail = |grid: &TerminalGrid| grid.snapshot(0, 16).rows;
    assert_eq!(tail(&replica.grid), tail(source.grid()));
}

/// Applying a frame reuses the storage of the rows it replaces: a warm replica allocates only
/// for the history lines it keeps.
#[test]
fn applying_frames_reuses_row_storage() {
    let mut source = TerminalGridStream::new(80, 24, GridLimits::default()).unwrap();
    let mut replica = Replica::new();
    source.process(&b"x".repeat(80 * 24));
    replica.sync(&mut source, "warm");
    let storage = replica.grid.viewport_row_ref(3).unwrap().cells().as_ptr();
    source.process(b"\x1b[4;1Hrewritten row");
    replica.sync(&mut source, "rewritten");
    assert_eq!(
        replica.grid.viewport_row_ref(3).unwrap().cells().as_ptr(),
        storage
    );
}

/// Pulls a source's committed frames into a replica the way a relay does.
struct CommittedPuller {
    replica: Replica,
    from_committed: bool,
    last_revision: u64,
}

impl CommittedPuller {
    fn new() -> Self {
        Self {
            replica: Replica::new(),
            from_committed: false,
            last_revision: 0,
        }
    }

    /// The next committed frame, or `None` when its revision hasn't moved.
    fn pull(&mut self, source: &mut TerminalGridStream) -> Option<crate::CommittedFrameSummary> {
        let rev = source.grid().committed_frame_revision();
        if self.replica.cursor.epoch != 0 && self.last_revision == rev {
            return None;
        }
        let mut bytes = Vec::new();
        let out = source.grid_mut().write_committed_frame_since(
            self.replica.cursor,
            self.from_committed,
            0,
            &mut bytes,
        );
        self.replica
            .grid
            .apply_frame(&bytes, &mut self.replica.cursor)
            .expect("committed frame applies");
        self.from_committed = out.from_committed;
        self.last_revision = out.revision;
        Some(out)
    }

    fn text(&self) -> String {
        crate::visible_text_trimmed(&self.replica.grid, 0, 4)
    }
}

/// When a program closes one synchronized update and opens the next inside the same write,
/// `write_committed_frame_since` delivers the finished frame via delta updates and never exposes
/// the in-progress next frame.
#[test]
fn committed_sync_frames_deliver_finished_frames_across_back_to_back_updates() {
    let mut source = TerminalGridStream::new(30, 4, GridLimits::default()).unwrap();
    source.grid_mut().set_retain_committed_sync_frame(true);
    let mut puller = CommittedPuller::new();

    // Initial non-sync output uses the live grid directly.
    source.process(b"before");
    let first = puller.pull(&mut source).expect("initial frame");
    assert!(!first.from_committed);
    assert!(!first.sync_update_active);
    assert_eq!(puller.text().trim(), "before");

    // Opening frame 1 without closing it keeps the committed revision at "before".
    source.process(b"\x1b[?2026h\x1b[H\x1b[2Jpartial-1");
    assert!(
        puller.pull(&mut source).is_none(),
        "in-progress frame 1 must not be delivered yet"
    );
    assert_eq!(puller.text().trim(), "before");

    // Closing frame 1 and immediately opening partial frame 2 in the same write delivers frame 1.
    source.process(b" done-1\x1b[?2026l\x1b[?2026h\x1b[H\x1b[2Jpartial-2");
    let frame1 = puller.pull(&mut source).expect("finished frame 1");
    assert!(frame1.from_committed);
    assert!(!frame1.sync_update_active);
    assert_eq!(puller.text().trim(), "partial-1 done-1");

    // More partial writes to frame 2 produce no new committed revision.
    source.process(b" still-2");
    assert!(
        puller.pull(&mut source).is_none(),
        "still-open frame 2 must not be delivered"
    );

    // Closing frame 2 and opening frame 3 delivers frame 2 as an incremental delta (not a reset).
    source.process(b" done-2\x1b[?2026l\x1b[?2026h\x1b[H\x1b[2Jpartial-3");
    let frame2 = puller.pull(&mut source).expect("finished frame 2");
    assert!(frame2.from_committed);
    assert!(!frame2.summary.reset, "frame 2 should be a delta frame");
    assert!(!frame2.sync_update_active);
    assert_eq!(puller.text().trim(), "partial-2 still-2 done-2");

    // Force-resetting a hung synchronized update commits partial frame 3 so replicas see it.
    assert!(source.grid_mut().reset_synchronized_update());
    assert!(!source.grid().synchronized_update());
    let flushed = puller.pull(&mut source).expect("force-flushed frame 3");
    assert!(!flushed.summary.reset);
    assert!(!flushed.sync_update_active);
    assert_eq!(puller.text().trim(), "partial-3");

    // Subsequent non-sync output flows cleanly through the committed relay as a delta.
    source.process(b"\r\nafter");
    let after = puller.pull(&mut source).expect("post-sync output");
    assert!(!after.summary.reset);
    let rendered = puller.text();
    let lines: Vec<&str> = rendered
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(lines, vec!["partial-3", "after"]);
}

/// The committed relay keeps the screen only: a program scrolling thousands of lines through
/// synchronized updates leaves the live grid its history and the relay none, while replicas
/// fed through the relay still see each finished frame and mark the history they lack.
#[test]
fn committed_sync_relay_keeps_no_second_copy_of_history() {
    let mut source = TerminalGridStream::new(40, 4, GridLimits::default()).unwrap();
    source.grid_mut().set_retain_committed_sync_frame(true);
    let mut puller = CommittedPuller::new();
    assert_eq!(source.grid().committed_sync_frame_bytes(), 0);

    for frame in 0..200 {
        let mut chunk = b"\x1b[?2026h".to_vec();
        for line in 0..20 {
            chunk.extend_from_slice(
                format!("frame {frame} line {line} padding text\r\n").as_bytes(),
            );
        }
        chunk.extend_from_slice(format!("done {frame}\x1b[?2026l").as_bytes());
        source.process(&chunk);
        puller
            .pull(&mut source)
            .expect("each finished frame is delivered");
    }

    assert!(source.grid().history_line_count() > 3_000);
    let live = source.grid().retained_capacity_bytes().unwrap();
    let relay = source.grid().committed_sync_frame_bytes();
    assert!(
        relay > 0,
        "the relay exists once synchronized updates are used"
    );
    assert!(
        relay * 20 < live,
        "the relay ({relay} bytes) must not copy the live grid's history ({live} bytes)"
    );
    assert!(puller.text().contains("done 199"));
    assert!(
        puller.replica.grid.history_truncated(),
        "a replica sent no history lines knows it lacks the source's history"
    );
}

/// Kitty keyboard flags reach replicas in a frame section of their own, present only while a
/// program holds flags: other frames stay the encoding replicas before the protocol apply.
#[test]
fn keyboard_flags_replicate_and_frames_without_them_keep_the_previous_encoding() {
    let mut source = TerminalGridStream::new(20, 4, GridLimits::default()).unwrap();
    let mut replica = Replica::new();
    source.process(b"plain");
    let (frame, _) = replica.frame(&mut source, usize::MAX);
    assert_eq!(
        frame[0], 2,
        "a frame without keyboard flags keeps version 2"
    );
    replica.sync(&mut source, "plain");

    source.process(b"\x1b[>11u\x1b[?1049h\x1b[>3u");
    let (frame, _) = replica.frame(&mut source, usize::MAX);
    assert_eq!(frame[0], 3, "keyboard flags need the section");
    replica.sync(&mut source, "pushed");
    assert_eq!(replica.grid.keyboard_flags(), 3);
    let modes = replica.grid.protocol_state().keyboard_modes;
    assert_eq!(modes.current(false), 11);

    source.process(b"\x1b[<u\x1b[?1049l\x1b[<u");
    let (frame, _) = replica.frame(&mut source, usize::MAX);
    assert_eq!(frame[0], 2, "popped empty, the section is gone");
    replica.sync(&mut source, "popped");
    assert_eq!(replica.grid.keyboard_flags(), 0);
    assert!(replica.grid.protocol_state().keyboard_modes.is_empty());
}

/// Modes 1004 and 1007 reach replicas as frame flags, in the encoding every replica applies.
#[test]
fn focus_events_and_alternate_scroll_replicate_without_a_new_encoding() {
    let mut source = TerminalGridStream::new(20, 4, GridLimits::default()).unwrap();
    let mut replica = Replica::new();
    for (bytes, modes) in [
        (&b"\x1b[?1004h"[..], (true, false)),
        (b"\x1b[?1004l\x1b[?1007l", (false, true)),
        (b"\x1b[?1007h", (false, false)),
    ] {
        source.process(bytes);
        let (frame, _) = replica.frame(&mut source, usize::MAX);
        assert_eq!(frame[0], 2);
        replica.sync(&mut source, "modes");
        let protocol = replica.grid.protocol_state();
        assert_eq!(
            (protocol.focus_events, protocol.alternate_scroll_off),
            modes
        );
    }
}

/// The cursor's shape (`DECSCUSR`) and color (`OSC 12`) reach replicas in a frame section of
/// their own, present only while a program set them; a full reset clears both.
#[test]
fn cursor_appearance_replicates_and_frames_without_it_keep_the_previous_encoding() {
    let mut source = TerminalGridStream::new(20, 4, GridLimits::default()).unwrap();
    let mut replica = Replica::new();
    source.process(b"plain");
    let (frame, _) = replica.frame(&mut source, usize::MAX);
    assert_eq!(frame[0], 2, "no cursor appearance, version 2");
    replica.sync(&mut source, "plain");

    source.process(b"\x1b[5 q\x1b]12;rgb:ff/80/00\x1b\\");
    let (frame, _) = replica.frame(&mut source, usize::MAX);
    assert_eq!(frame[0], 4, "a cursor appearance needs the section");
    replica.sync(&mut source, "styled");
    let appearance = replica.grid.cursor_appearance();
    assert_eq!(appearance.shape, 5);
    assert_eq!(appearance.color, Some([0xff, 0x80, 0x00]));

    source.process(b"\x1b[2 q\x1b]112\x07");
    replica.sync(&mut source, "steady block, color reset");
    let appearance = replica.grid.cursor_appearance();
    assert_eq!((appearance.shape, appearance.color), (2, None));

    source.process(b"\x1b[0 q");
    let (frame, _) = replica.frame(&mut source, usize::MAX);
    assert_eq!(frame[0], 2, "default again, the section is gone");
    replica.sync(&mut source, "default");
    assert!(replica.grid.cursor_appearance().is_default());

    source.process(b"\x1b[6 q\x1bc");
    assert!(
        source.grid().cursor_appearance().is_default(),
        "RIS restores the terminal's cursor"
    );
}

/// Colors a program sets (`OSC 4`, `10`, `11`) recolor what is on the screen, reach replicas,
/// snapshots and copies, and go with their resets.
#[test]
fn program_colors_replicate_resolve_and_reset() {
    use crate::Color;
    use bmux_terminal_protocol::ColorSlot;
    let mut source = TerminalGridStream::new(20, 2, GridLimits::default()).unwrap();
    let mut replica = Replica::new();
    source.process(b"a\x1b[31mb\x1b[38;2;9;9;9mc");
    replica.sync(&mut source, "text");
    let _ = replica.grid.take_viewport_changes();

    source.process(b"\x1b]4;1;#ff0000;200;rgb:00/ff/00\x07\x1b]10;#101010;#202020;#303030\x07");
    let (frame, _) = replica.frame(&mut source, usize::MAX);
    assert_eq!(frame[0], 4);
    replica.sync(&mut source, "colors");
    assert_eq!(
        replica.grid.take_viewport_changes(),
        [true, true],
        "every row is drawn again"
    );
    assert_eq!(
        replica.grid.program_color(ColorSlot::Cursor),
        Some([0x30; 3]),
        "OSC 10 sets the slots after it too"
    );
    assert_eq!(
        replica.grid.program_color(ColorSlot::Palette(200)),
        Some([0, 255, 0])
    );
    let grid = &replica.grid;
    let colors = grid.program_colors().expect("colors");
    let rgb = |value| {
        Some(Color::Rgb {
            r: value,
            g: value,
            b: value,
        })
    };
    let rows = grid.viewport_rows();
    let resolved =
        |column: usize| colors.resolve(grid.palette().get(rows[0].cells()[column].style()));
    assert_eq!((resolved(0).fg, resolved(0).bg), (rgb(0x10), rgb(0x20)));
    assert_eq!(resolved(1).fg, Some(Color::Rgb { r: 255, g: 0, b: 0 }));
    assert_eq!(resolved(2).fg, rgb(9), "RGB cells keep their color");
    let snapshot = source.grid().snapshot(0, 2);
    let restored = crate::TerminalGrid::from_snapshot(&snapshot, GridLimits::default()).unwrap();
    assert_eq!(restored.program_colors(), source.grid().program_colors());

    // Rebuilt over a grid drawn before the colors, its rows still need drawing.
    let mut rebuilt = restored.clone();
    let mut drawn = restored.clone();
    let _ = drawn.take_viewport_scroll();
    let _ = drawn.take_viewport_changes();
    rebuilt.keep_changes_since(&drawn);
    assert_eq!(rebuilt.take_viewport_changes(), [false, false]);
    let mut rebuilt = restored;
    drawn.change_colors(|colors| *colors = crate::ProgramColors::default());
    let _ = drawn.take_viewport_changes();
    rebuilt.keep_changes_since(&drawn);
    assert_eq!(rebuilt.take_viewport_changes(), [true, true]);

    // A query, a malformed color and an index out of range change nothing.
    let before = source.grid().revision();
    source.process(b"\x1b]11;?\x07\x1b]4;1;?\x07\x1b]4;1;red\x07\x1b]4;256;#ffffff\x07");
    assert_eq!(source.grid().revision(), before);

    source.process(b"\x1b]104;1\x07\x1b]110\x07");
    replica.sync(&mut source, "some reset");
    assert_eq!(replica.grid.program_color(ColorSlot::Palette(1)), None);
    assert_eq!(replica.grid.program_color(ColorSlot::Foreground), None);
    assert!(
        replica
            .grid
            .program_color(ColorSlot::Palette(200))
            .is_some()
    );
    source.process(b"\x1b]104\x07\x1b]111\x07\x1b]112\x07");
    let (frame, _) = replica.frame(&mut source, usize::MAX);
    assert_eq!(frame[0], 2, "all the terminal's own again");
    replica.sync(&mut source, "reset");
    assert!(replica.grid.program_colors().is_none());

    source.process(b"\x1b]11;#ffffff\x07\x1bc");
    assert!(
        source.grid().program_colors().is_none(),
        "RIS resets colors"
    );
}

#[test]
fn color_specs_parse_as_x11_writes_them() {
    use crate::parse_color_spec;
    assert_eq!(parse_color_spec(b"#ff8000"), Some([255, 128, 0]));
    assert_eq!(parse_color_spec(b"#f80"), Some([255, 136, 0]));
    assert_eq!(parse_color_spec(b"rgb:ffff/8080/0000"), Some([255, 128, 0]));
    assert_eq!(parse_color_spec(b"rgb:f/8/0"), Some([255, 136, 0]));
    for bad in [
        &b"red"[..],
        b"#12345",
        b"rgb:1/2",
        b"rgb:1/2/3/4",
        b"#gg0000",
        b"#+f0000",
        b"",
    ] {
        assert_eq!(parse_color_spec(bad), None);
    }
}
