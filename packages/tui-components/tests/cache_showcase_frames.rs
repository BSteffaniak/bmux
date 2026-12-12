//! Frame snapshots and counters of the `cache_showcase` example: the dashboard drawn through a
//! real terminal's picture cache, its HUD after warm-up, verification finding every revision
//! honest, "everything changes" mode stepping the cache aside, and the cache turned off.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod frame_snapshot_support;

#[path = "../examples/cache_showcase/scene.rs"]
mod scene;
// The scene uses part of the shared support.
#[allow(dead_code)]
#[path = "../examples/showcase_support/mod.rs"]
mod support;

use std::time::Instant;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui::picture::cache::PictureCacheStats;
use bmux_tui::terminal::Terminal;

use scene::Dashboard;

const AREA: Rect = Rect::new(0, 0, 120, 34);

/// Draw `frames` ticks of the dashboard on `terminal`, as the runtime does (no timings).
fn drive(dashboard: &mut Dashboard, terminal: &mut Terminal<Vec<u8>>, frames: usize) {
    for _ in 0..frames {
        dashboard.prepare(terminal);
        terminal
            .draw(|cx| dashboard.render(cx, AREA))
            .expect("drawn");
        dashboard.presented(terminal, None, None);
        terminal.writer_mut().clear();
        dashboard.step();
    }
}

fn terminal() -> Terminal<Vec<u8>> {
    Terminal::new(Vec::new(), AREA)
}

const fn stats(dashboard: &Dashboard) -> PictureCacheStats {
    dashboard.stats.expect("cache on")
}

/// Paint the dashboard (with the counters it last saw) and check the frame.
fn check(dashboard: &mut Dashboard, name: &str) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    dashboard.render(&mut PaintCx::new(&mut frame), AREA);
    frame_snapshot_support::check(name, &frame);
}

fn key(dashboard: &mut Dashboard, code: KeyCode) {
    let _ = dashboard.handle(&Event::Key(KeyStroke::simple(code)), Instant::now());
}

#[test]
fn after_warm_up_only_the_clock_is_painted() {
    let mut dashboard = Dashboard::new();
    let mut terminal = terminal();
    drive(&mut dashboard, &mut terminal, 8);
    let delta = dashboard.delta().expect("cache on");
    // Every grid panel (and the inner tables and text views) is drawn from a picture; the
    // clock changes every tick and is painted.
    assert!(
        delta.hits >= u64::try_from(dashboard.panels).unwrap_or(0),
        "{delta:?}"
    );
    assert_eq!(delta.recorded, 0, "{delta:?}");
    assert_eq!(stats(&dashboard).revision_mismatches, 0);
    check(&mut dashboard, "cache_showcase_warm");
    frame_snapshot_support::check_replay("cache_showcase_warm", AREA.width, AREA.height, |cx| {
        dashboard.render(cx, AREA);
    });
}

#[test]
fn verification_finds_every_revision_honest() {
    let mut dashboard = Dashboard::new();
    key(&mut dashboard, KeyCode::Char('v'));
    let mut terminal = terminal();
    drive(&mut dashboard, &mut terminal, 30);
    let stats = stats(&dashboard);
    assert_eq!(stats.hits, 0, "verifying draws nothing from the cache");
    assert!(stats.confirmed > 0, "{stats:?}");
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
    // The live chart moved on twice in those ticks: still no mismatch.
    assert!(dashboard.tick >= 30);
}

#[test]
fn everything_changing_steps_the_cache_aside() {
    let mut dashboard = Dashboard::new();
    let mut terminal = terminal();
    drive(&mut dashboard, &mut terminal, 8);
    key(&mut dashboard, KeyCode::Char('e'));
    drive(&mut dashboard, &mut terminal, 3);
    let before = stats(&dashboard);
    drive(&mut dashboard, &mut terminal, 10);
    let after = stats(&dashboard);
    assert_eq!(after.hits, before.hits, "{after:?}");
    assert_eq!(after.recorded, before.recorded, "{after:?}");
    assert_eq!(after.revision_mismatches, 0);
    check(&mut dashboard, "cache_showcase_everything");
}

#[test]
fn the_cache_turns_off_and_on() {
    let mut dashboard = Dashboard::new();
    let mut terminal = terminal();
    drive(&mut dashboard, &mut terminal, 6);
    key(&mut dashboard, KeyCode::Char('c'));
    drive(&mut dashboard, &mut terminal, 2);
    assert_eq!(dashboard.stats, None);
    assert!(terminal.picture_cache_stats().is_none());
    check(&mut dashboard, "cache_showcase_off");
    key(&mut dashboard, KeyCode::Char('c'));
    drive(&mut dashboard, &mut terminal, 6);
    assert!(stats(&dashboard).hits > 0);
}

#[test]
fn a_click_selects_a_table_row_and_the_cache_follows() {
    let mut dashboard = Dashboard::new();
    let mut terminal = terminal();
    drive(&mut dashboard, &mut terminal, 8);
    // The first grid panel is a table at the top left, under the clock strip: its border, its
    // header, then rows. Click its fourth body row.
    let point = Point::new(4, 3 + 1 + 1 + 3);
    let now = Instant::now();
    assert_eq!(dashboard.table_selection(0), Some(0));
    let mut redraw = false;
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        redraw |= dashboard
            .handle(&Event::Mouse(MouseEvent::new(kind, point)), now)
            .redraw;
    }
    assert!(redraw);
    assert_eq!(dashboard.table_selection(0), Some(3));
    drive(&mut dashboard, &mut terminal, 8);
    let stats = stats(&dashboard);
    assert_eq!(stats.revision_mismatches, 0);
    check(&mut dashboard, "cache_showcase_clicked");
    assert!(
        dashboard
            .handle(&Event::Key(KeyStroke::simple(KeyCode::Char('q'))), now)
            .quit
    );
}

#[test]
fn the_help_fits_80_columns() {
    const NARROW: Rect = Rect::new(0, 0, 80, 24);
    let mut dashboard = Dashboard::new();
    let mut buffer = Buffer::empty(NARROW);
    let mut frame = Frame::new(&mut buffer);
    dashboard.render(&mut PaintCx::new(&mut frame), NARROW);
    let snapshot = bmux_tui::snapshot::frame_snapshot(&frame);
    for (key, action) in scene::KEYS {
        assert!(
            snapshot.contains(&format!("{key} {action}")),
            "help entry {key:?} {action:?} missing:\n{snapshot}"
        );
    }
    for (label, _) in scene::HUD.iter().filter(|(label, _)| !label.is_empty()) {
        assert!(
            snapshot.contains(&format!("{label} ")),
            "HUD entry {label:?} missing:\n{snapshot}"
        );
    }
    frame_snapshot_support::check("cache_showcase_80_columns", &frame);
}
