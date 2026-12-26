//! Each screen keeps a saved cursor of its own, wherever the grid goes.

use crate::{GridLimits, GridSnapshot, ReplicaCursor, SavedCursorSnapshot, TerminalGrid};

/// A shell's cursor at row 3, column 5 in green line drawing without autowrap, and a program on
/// the alternate screen saving its own elsewhere in red.
const PROGRAM: &[u8] = b"\x1b[3;5H\x1b[32m\x1b(0\x1b[?7l\x1b[?1049h\
    \x1b[m\x1b(B\x1b[?7h\x1b[8;15H\x1b[31m\x1b7\x1b[H\x1b[m";

fn grid(bytes: &[u8]) -> TerminalGrid {
    let mut grid = TerminalGrid::new(20, 10, GridLimits::default()).unwrap();
    grid.process(bytes);
    grid
}

fn position(grid: &TerminalGrid) -> (usize, usize) {
    (grid.cursor().row, grid.cursor().col)
}

/// The program restores its own cursor, and leaving restores the shell's.
fn check(mut grid: TerminalGrid, context: &str) {
    let green = self::grid(b"\x1b[32m").current_style();
    let red = self::grid(b"\x1b[31m").current_style();
    grid.process(b"\x1b8");
    assert_eq!(position(&grid), (7, 14), "{context}");
    assert_eq!(grid.current_style(), red, "{context}");
    assert!(grid.autowrap(), "{context}");
    grid.process(b"\x1b[?1049l");
    assert_eq!(position(&grid), (2, 4), "{context}");
    assert_eq!(grid.current_style(), green, "{context}");
    assert!(grid.characters.graphics[0], "{context}");
    assert!(!grid.autowrap(), "{context}");
    // The program's cursor waits on its screen for the next one there.
    grid.process(b"\x1b[?47h\x1b8");
    assert_eq!(position(&grid), (7, 14), "{context}");
    assert_eq!(grid.current_style(), red, "{context}");
}

fn replica(source: &mut TerminalGrid) -> TerminalGrid {
    let mut replica = TerminalGrid::new(1, 1, GridLimits::default()).unwrap();
    let mut frame = Vec::new();
    source.write_frame_since(ReplicaCursor::default(), 100, &mut frame);
    replica
        .apply_frame(&frame, &mut ReplicaCursor::default())
        .unwrap();
    let mut expected = source.snapshot(0, 100);
    expected.saved_alternate_cursor = SavedCursorSnapshot::default();
    assert_eq!(replica.snapshot(0, 100), expected);
    replica
}

/// Frames leave out the cursor the program saved, but the shell's is where it was.
fn check_replica(mut replica: TerminalGrid, context: &str) {
    replica.process(b"\x1b[?1049l");
    assert_eq!(position(&replica), (2, 4), "{context}");
    assert_eq!(
        replica.current_style(),
        grid(b"\x1b[32m").current_style(),
        "{context}"
    );
    assert!(replica.characters.graphics[0], "{context}");
    assert!(!replica.autowrap(), "{context}");
}

fn hydrated(source: &TerminalGrid) -> TerminalGrid {
    let wire = serde_json::to_vec(&source.snapshot(0, 100)).unwrap();
    let snapshot: GridSnapshot = serde_json::from_slice(&wire).unwrap();
    TerminalGrid::from_snapshot(&snapshot, GridLimits::default()).unwrap()
}

#[test]
fn a_program_saving_its_cursor_leaves_the_shells() {
    check(grid(PROGRAM), "live");
    check_replica(replica(&mut grid(PROGRAM)), "replica");
    check_replica(replica(&mut replica(&mut grid(PROGRAM))), "relayed replica");
    check(hydrated(&grid(PROGRAM)), "snapshot");
    let mut budget = usize::MAX;
    check(
        grid(PROGRAM).try_clone_charged(&mut budget).unwrap(),
        "charged clone",
    );
}

#[test]
fn a_program_saving_its_cursor_leaves_the_shells_through_resizes() {
    // Every size holds both cursors, and both screens' rows above them.
    for sizes in [&[(30, 10)][..], &[(18, 9)], &[(20, 14), (25, 8), (20, 10)]] {
        let mut resized = grid(PROGRAM);
        for &(width, height) in sizes {
            resized.resize(width, height).unwrap();
        }
        check(resized.clone(), &format!("{sizes:?}"));
        check_replica(replica(&mut resized), &format!("{sizes:?} replica"));
        check(hydrated(&resized), &format!("{sizes:?} snapshot"));
    }
}

#[test]
fn the_shells_cursor_stays_on_its_text_when_the_program_saved_its_own() {
    // Twelve columns wrap onto a third row at five.
    let mut resized = grid(b"abcdefghijkl\x1b[?1049h\x1b[9;9H\x1b7");
    resized.resize(5, 10).unwrap();
    resized.process(b"\x1b[?1049lX");
    let rows = crate::visible_text_lines(&resized, 0, 10);
    assert_eq!(rows[..3], ["abcde", "fghij", "klX  "]);
}

#[test]
fn a_saved_pending_wrap_goes_with_its_screen() {
    let line = [b'a'; 20];
    let program = [&line[..], b"\x1b[?1049h\x1b[2;2H\x1b7"].concat();
    // The next character wraps at the same width, and follows the text at a greater one.
    for (size, cursor) in [((20, 10), (1, 1)), ((20, 12), (1, 1)), ((30, 10), (0, 21))] {
        let mut grid = grid(&program);
        grid.resize(size.0, size.1).unwrap();
        let mut replica = replica(&mut grid);
        grid.process(b"\x1b8x");
        assert_eq!(position(&grid), (1, 2), "{size:?}");
        for (grid, context) in [(&mut replica, "replica"), (&mut grid, "live")] {
            grid.process(b"\x1b[?1049lX");
            assert_eq!(position(grid), cursor, "{size:?} {context}");
        }
    }
}

#[test]
fn soft_reset_on_the_alternate_screen_keeps_the_shells_cursor() {
    let mut grid = grid(PROGRAM);
    grid.process(b"\x1b[!p\x1b8");
    assert_eq!(position(&grid), (0, 0));
    grid.process(b"\x1b[?1049l");
    assert_eq!(position(&grid), (2, 4));
}

#[test]
fn snapshots_from_before_each_screen_saved_its_own_still_restore_the_shell() {
    let mut wire = serde_json::to_value(grid(PROGRAM).snapshot(0, 100)).unwrap();
    assert!(
        wire.as_object_mut()
            .unwrap()
            .remove("saved_alternate_cursor")
            .is_some()
    );
    let snapshot: GridSnapshot = serde_json::from_value(wire).unwrap();
    let mut old = TerminalGrid::from_snapshot(&snapshot, GridLimits::default()).unwrap();
    old.process(b"\x1b[?1049l");
    assert_eq!(position(&old), (2, 4));
    // Nothing saved on the alternate screen: snapshots read by older versions are as before.
    let main = serde_json::to_value(grid(b"\x1b7").snapshot(0, 100)).unwrap();
    assert!(main.get("saved_alternate_cursor").is_none());
}

/// A replica refuses a frame version it does not know and is then sent the same again, so a
/// cursor saved on the alternate screen, which outlives its program, must not need a new one.
#[test]
fn a_cursor_saved_on_the_alternate_screen_leaves_the_frame_version() {
    for bytes in [
        &b"\x1b7\x1b[?1049h"[..],
        b"\x1b[?1049h\x1b7",
        b"\x1b[?1049h\x1b7\x1b[?1049l",
    ] {
        let mut frame = Vec::new();
        grid(bytes).write_frame_since(ReplicaCursor::default(), 0, &mut frame);
        assert_eq!(frame[0], 2);
    }
}

/// A replica started from a snapshot does not keep a cursor that no frame would update.
#[test]
fn a_frame_clears_the_alternate_cursor_a_snapshot_brought() {
    let mut source = grid(PROGRAM);
    let mut replica = hydrated(&source);
    let mut frame = Vec::new();
    source.write_frame_since(ReplicaCursor::default(), 100, &mut frame);
    replica
        .apply_frame(&frame, &mut ReplicaCursor::default())
        .unwrap();
    let kept = replica.snapshot(0, 100).saved_alternate_cursor;
    assert_eq!(kept, SavedCursorSnapshot::default());
}
