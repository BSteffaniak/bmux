use std::sync::Mutex;

use bmux_keyboard::Modifiers;
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{MouseButton, MouseEvent};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use simvar_observer::ReplayControl;

use super::*;
use crate::telemetry::{InvariantStatus, Invariants, Pulse, Shape, TimelineEvent};
use crate::{Entity, FleetState};

const WIDTH: u16 = 140;
const HEIGHT: u16 = 40;

#[derive(Default)]
struct Calls {
    replays: Vec<(u64, bool)>,
    shrinks: Vec<u64>,
    verifies: Vec<u64>,
    paused: bool,
    parallel: u64,
    controls: Vec<Arc<ReplayControl>>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Calls>>);

impl Controller for Fake {
    fn status(&self) -> FleetState {
        let calls = self.0.lock().unwrap();
        FleetState {
            paused: calls.paused,
            max_parallel: calls.parallel.max(2),
            active: 2,
        }
    }
    fn pause(&self) {
        self.0.lock().unwrap().paused = true;
    }
    fn resume(&self) {
        self.0.lock().unwrap().paused = false;
    }
    fn set_max_parallel(&self, count: u64) {
        self.0.lock().unwrap().parallel = count;
    }
    fn stop(&self) {}
    fn replay(&self, seed: u64, _: u64, control: Option<Arc<ReplayControl>>) -> Option<RunId> {
        let mut calls = self.0.lock().unwrap();
        calls.replays.push((seed, control.is_some()));
        if let Some(control) = control {
            calls.controls.push(control);
        }
        Some(RunId {
            worker: 0,
            run: u64::try_from(calls.replays.len()).unwrap(),
        })
    }
    fn verify(&self, seed: u64, _: u64) -> Option<RunId> {
        let mut calls = self.0.lock().unwrap();
        calls.verifies.push(seed);
        Some(RunId {
            worker: 0,
            run: 1000 + u64::try_from(calls.verifies.len()).unwrap(),
        })
    }
    fn shrink(&self, seed: u64, _: u64) -> Option<RunId> {
        self.0.lock().unwrap().shrinks.push(seed);
        Some(RunId {
            worker: 0,
            run: 1000,
        })
    }
}

/// A view listing two processes.
struct Processes;

impl SimView for Processes {
    fn title(&self) -> String {
        "Kernel".into()
    }
    fn telemetry(&mut self, _: RunId, _: &Arc<dyn std::any::Any + Send + Sync>) {}
    fn entities(&self, _: RunId) -> Vec<Entity> {
        ["sh", "sleep"]
            .iter()
            .enumerate()
            .map(|(i, name)| Entity {
                id: format!("p{i}"),
                kind: "process".into(),
                label: (*name).into(),
                status: "running".into(),
                tone: Tone::Good,
                depth: u16::try_from(i).unwrap(),
            })
            .collect()
    }
    fn card(&self, _: RunId, entity: &str, _: u16) -> Vec<bmux_tui::text::Line> {
        vec![bmux_tui::text::Line::raw(format!("card of {entity}"))]
    }
}

fn app() -> (App, Fake) {
    let fake = Fake::default();
    let app = App::new(
        Options {
            title: "pane-runtime".into(),
            views: vec![Box::new(Processes)],
            controller: Some(Box::new(fake.clone())),
            interest: Arc::new(Interest::default()),
            findings: None,
            open: None,
        },
        Instant::now(),
    );
    (app, fake)
}

fn id(worker: u64, run: u64) -> RunId {
    RunId { worker, run }
}

fn start(app: &mut App, run: RunId, seed: u64) {
    app.event(
        SimEvent::RunStarted {
            id: run,
            seed,
            props: vec![],
            steps: Some(100),
            worker: run.worker,
            kind: RunKind::Fleet,
            epoch_offset: 3,
        },
        Instant::now(),
    );
    app.event(
        SimEvent::Telemetry {
            id: run,
            payload: Arc::new(Shape(vec!["personality:windows".into()])),
        },
        Instant::now(),
    );
}

fn finish(app: &mut App, run: RunId, seed: u64, success: bool) {
    let mut index = RunIndex::default();
    for n in 0..400 {
        index.record(n, usize::try_from(n % 3).unwrap(), || {
            format!("thread-{}", n % 3)
        });
    }
    index.event(TimelineEvent {
        decision: 120,
        kind: "crash".into(),
        label: "server crashed".into(),
        tone: Tone::Warn,
        entity: None,
    });
    index.finished = true;
    app.event(
        SimEvent::Telemetry {
            id: run,
            payload: Arc::new(index),
        },
        Instant::now(),
    );
    app.event(
        SimEvent::Telemetry {
            id: run,
            payload: Arc::new(Invariants(vec![InvariantStatus {
                name: "6. crash sweep".into(),
                checked: 4,
                failures: vec![],
            }])),
        },
        Instant::now(),
    );
    app.event(
        SimEvent::RunFinished {
            id: run,
            seed,
            success,
            cancelled: false,
            report: if success {
                String::new()
            } else {
                "Error:\n6. the crashed server's sessions still run [630]\n".into()
            },
            steps: 100,
            real_time: Duration::from_millis(5),
            sim_time: Duration::from_secs(2),
        },
        Instant::now(),
    );
}

/// Draw a frame, commit its hit regions, and return its text.
fn draw(app: &mut App) -> String {
    let area = Rect::new(0, 0, WIDTH, HEIGHT);
    let mut buffer = Buffer::empty(area);
    let mut frame = Frame::new(&mut buffer);
    app.render(&mut PaintCx::new(&mut frame));
    let hits = frame.hits().clone();
    drop(frame);
    app.commit(&hits);
    crate::views::frame_text(&buffer, HEIGHT)
}

fn region(app: &App, id: &str) -> Rect {
    app.router
        .scene()
        .regions()
        .iter()
        .find(|r| r.id.as_str() == id)
        .unwrap_or_else(|| panic!("no region {id}"))
        .area
}

fn click(app: &mut App, id: &str) {
    let area = region(app, id);
    let at = bmux_tui::geometry::Point::new(area.x, area.y);
    for kind in [
        MouseEventKind::Move,
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.input(&Event::Mouse(MouseEvent::new(kind, at)), Instant::now());
    }
}

fn key(app: &mut App, code: KeyCode) {
    app.input(
        &Event::Key(KeyStroke {
            key: code,
            modifiers: Modifiers::NONE,
        }),
        Instant::now(),
    );
}

#[test]
fn the_fleet_shows_workers_outcomes_and_invariants() {
    let (mut app, _) = app();
    start(&mut app, id(1, 1), 0xabc);
    start(&mut app, id(2, 1), 0xdef);
    app.event(
        SimEvent::Telemetry {
            id: id(1, 1),
            payload: Arc::new(Pulse { decisions: 50 }),
        },
        Instant::now(),
    );
    start(&mut app, id(3, 1), 7);
    finish(&mut app, id(3, 1), 7, true);
    let text = draw(&mut app);
    assert!(text.contains("Workers"), "{text}");
    assert!(text.contains("w1"), "{text}");
    assert!(text.contains("w2"), "{text}");
    assert!(text.contains("Outcomes"), "{text}");
    assert!(text.contains("windows"), "{text}");
    assert!(text.contains("6. crash sweep"), "{text}");
    assert!(text.contains("none so far"), "{text}");
}

#[test]
fn clicking_a_worker_opens_its_live_run_and_esc_returns() {
    let (mut app, _) = app();
    start(&mut app, id(1, 4), 0xabc);
    draw(&mut app);
    click(&mut app, "worker.1.4");
    assert_eq!(app.tab, 2);
    let text = draw(&mut app);
    assert!(text.contains("LIVE"), "{text}");
    assert!(text.contains("Overview"), "{text}");
    // The run is watched while open.
    app.tick(Instant::now());
    assert!(app.interest.watching(id(1, 4)));
    key(&mut app, KeyCode::Escape);
    assert_eq!(app.tab, 0);
    assert_eq!(app.tabs.len(), 2);
}

#[test]
fn a_failure_is_toasted_reproduced_and_then_shrunk() {
    let (mut app, fake) = app();
    start(&mut app, id(1, 1), 42);
    finish(&mut app, id(1, 1), 42, false);
    assert_eq!(app.toasts.len(), 1);
    app.tick(Instant::now());
    assert_eq!(fake.0.lock().unwrap().replays, [(42, false)]);
    let job = app.store.failures[0].confirming.unwrap();
    app.event(
        SimEvent::RunStarted {
            id: job,
            seed: 42,
            props: vec![],
            steps: None,
            worker: 0,
            kind: RunKind::Replay,
            epoch_offset: 3,
        },
        Instant::now(),
    );
    app.event(
        SimEvent::RunFinished {
            id: job,
            seed: 42,
            success: false,
            cancelled: false,
            report: String::new(),
            steps: 1,
            real_time: Duration::ZERO,
            sim_time: Duration::ZERO,
        },
        Instant::now(),
    );
    assert_eq!(app.store.failures[0].reproduced, Some(true));
    app.tick(Instant::now());
    assert_eq!(fake.0.lock().unwrap().shrinks, [42]);
    key(&mut app, KeyCode::Char('f'));
    let text = draw(&mut app);
    assert!(text.contains("Failures by cause"), "{text}");
    assert!(text.contains("crashed server"), "{text}");
    assert!(text.contains("shrinking"), "{text}");
}

#[test]
fn a_failure_that_does_not_reproduce_is_verified_and_shows_where_it_diverges() {
    let (mut app, fake) = app();
    start(&mut app, id(1, 1), 42);
    finish(&mut app, id(1, 1), 42, false);
    app.tick(Instant::now());
    let job = app.store.failures[0].confirming.unwrap();
    app.event(
        SimEvent::RunStarted {
            id: job,
            seed: 42,
            props: vec![],
            steps: None,
            worker: 0,
            kind: RunKind::Replay,
            epoch_offset: 3,
        },
        Instant::now(),
    );
    app.event(
        SimEvent::RunFinished {
            id: job,
            seed: 42,
            success: true,
            cancelled: false,
            report: String::new(),
            steps: 1,
            real_time: Duration::ZERO,
            sim_time: Duration::ZERO,
        },
        Instant::now(),
    );
    assert_eq!(app.store.failures[0].reproduced, Some(false));
    // Not reproduced: a verify job looks for where a replay parts from the run, not a shrink.
    app.tick(Instant::now());
    assert_eq!(fake.0.lock().unwrap().verifies, [42]);
    assert_eq!(fake.0.lock().unwrap().shrinks, [] as [u64; 0]);
    let verifying = app.store.failures[0].verifying.unwrap();
    key(&mut app, KeyCode::Char('f'));
    let text = draw(&mut app);
    assert!(text.contains("verifying"), "{text}");
    app.event(
        SimEvent::Verified {
            id: verifying,
            verification: Verification::Diverged(
                "the first difference: observation 12, terminal output".into(),
            ),
        },
        Instant::now(),
    );
    assert_eq!(app.store.failures[0].verifying, None);
    assert!(app.toasts.iter().any(|t| t.title.contains("diverges")));
    let text = draw(&mut app);
    assert!(text.contains("diverges from the seed"), "{text}");
    assert!(text.contains("observation 12, terminal output"), "{text}");
}

/// The median time to draw a frame of `app` (and commit its hit regions), after warming up.
fn frame_time(app: &mut App) -> Duration {
    for _ in 0..3 {
        draw(app);
    }
    let mut times: Vec<Duration> = (0..20)
        .map(|_| {
            let start = Instant::now();
            draw(app);
            start.elapsed()
        })
        .collect();
    times.sort();
    times[times.len() / 2]
}

/// The dashboard's performance budget: with 64 workers running and a 50 000-decision run open, a
/// frame draws within 8 ms in a release build (`cargo test --release -p bmux_simvar_tui budget`,
/// as CI runs it). A debug build only checks that such frames draw.
#[test]
fn a_frame_of_a_large_fleet_and_run_draws_within_the_budget() {
    const BUDGET: Duration = Duration::from_millis(8);
    let (mut app, _) = app();
    for worker in 1..=64 {
        start(&mut app, id(worker, 1), worker);
    }
    let mut index = RunIndex::default();
    for n in 0..50_000_u64 {
        let thread = usize::try_from(n % 8).unwrap();
        index.record(n, thread, || format!("thread-{thread}"));
    }
    for decision in (0..50_000).step_by(250) {
        index.event(TimelineEvent {
            decision,
            kind: "open".into(),
            label: "pane opened".into(),
            tone: Tone::Info,
            entity: None,
        });
    }
    app.event(
        SimEvent::Telemetry {
            id: id(1, 1),
            payload: Arc::new(index),
        },
        Instant::now(),
    );
    let fleet = frame_time(&mut app);
    app.act(Action::OpenRun(id(1, 1)));
    app.tick(Instant::now());
    let run = frame_time(&mut app);
    assert!(draw(&mut app).contains("thread-7"));
    eprintln!("median frame: Fleet {fleet:?}, Run {run:?} (budget {BUDGET:?})");
    if !cfg!(debug_assertions) {
        assert!(fleet <= BUDGET, "a Fleet frame took {fleet:?}");
        assert!(run <= BUDGET, "a Run frame took {run:?}");
    }
}

#[test]
fn opening_a_finished_run_replays_it_and_the_transport_steps_it() {
    let (mut app, fake) = app();
    start(&mut app, id(1, 1), 99);
    finish(&mut app, id(1, 1), 99, true);
    app.act(Action::OpenRun(id(1, 1)));
    app.tick(Instant::now());
    // The cursor plus keyframes along the run's 400 decisions.
    let replays = fake.0.lock().unwrap().replays.len();
    assert!(replays > 1, "{replays}");
    let text = draw(&mut app);
    assert!(text.contains("REPLAY"), "{text}");
    assert!(text.contains("Timeline"), "{text}");
    assert!(text.contains("thread-1"), "{text}");
    click(&mut app, "transport.back");
    let cursor = &app.current_run().unwrap().travel.as_ref().unwrap().cursor;
    assert_eq!(cursor.target, 398);
    // Clicking an event on the timeline goes there.
    draw(&mut app);
    click(&mut app, "event.120");
    let travel = app.current_run().unwrap().travel.as_ref().unwrap();
    assert_eq!(travel.cursor.target, 120);
}

#[test]
fn a_failed_run_opens_at_its_failure() {
    let (mut app, _) = app();
    start(&mut app, id(1, 1), 99);
    let mut index = RunIndex::default();
    for n in 0..400 {
        index.record(n, 0, || "main".into());
    }
    index.event(TimelineEvent {
        decision: 250,
        kind: "failure".into(),
        label: "6. broken".into(),
        tone: Tone::Bad,
        entity: None,
    });
    index.finished = true;
    app.event(
        SimEvent::Telemetry {
            id: id(1, 1),
            payload: Arc::new(index),
        },
        Instant::now(),
    );
    app.event(
        SimEvent::RunFinished {
            id: id(1, 1),
            seed: 99,
            success: false,
            cancelled: false,
            report: "Error:\n6. broken\n".into(),
            steps: 1,
            real_time: Duration::ZERO,
            sim_time: Duration::ZERO,
        },
        Instant::now(),
    );
    app.act(Action::OpenRun(id(1, 1)));
    let travel = app.current_run().unwrap().travel.as_ref().unwrap();
    assert_eq!(travel.cursor.target, 250);
}

#[test]
fn pages_and_sim_views_drill_in_by_clicks() {
    let (mut app, _) = app();
    start(&mut app, id(1, 1), 5);
    app.act(Action::OpenRun(id(1, 1)));
    draw(&mut app);
    click(&mut app, "page.4");
    let text = draw(&mut app);
    assert!(text.contains("Kernel"), "{text}");
    assert!(text.contains("sleep"), "{text}");
    click(&mut app, "entity.p1");
    let text = draw(&mut app);
    assert!(text.contains("card of p1"), "{text}");
    // Pointing at another row highlights it but leaves the card alone.
    let other = region(&app, "entity.p0");
    app.input(
        &Event::Mouse(MouseEvent::new(
            MouseEventKind::Move,
            bmux_tui::geometry::Point::new(other.x, other.y),
        )),
        Instant::now(),
    );
    let text = draw(&mut app);
    assert!(text.contains("card of p1"), "{text}");
    assert!(!text.contains("card of p0"), "{text}");
    // A second click opens it in full.
    click(&mut app, "entity.p1");
    assert_eq!(app.current_run().unwrap().entity.as_deref(), Some("p1"));
    key(&mut app, KeyCode::Escape);
    assert_eq!(app.current_run().unwrap().entity, None);
}

#[test]
fn the_palette_finds_commands_and_runs_them() {
    let (mut app, fake) = app();
    key(&mut app, KeyCode::Char(':'));
    for c in "paus".chars() {
        key(&mut app, KeyCode::Char(c));
    }
    let text = draw(&mut app);
    assert!(text.contains("Pause or resume the fleet"), "{text}");
    key(&mut app, KeyCode::Enter);
    assert!(fake.0.lock().unwrap().paused);
    key(&mut app, KeyCode::Char(':'));
    for c in "parallel 6".chars() {
        key(&mut app, KeyCode::Char(c));
    }
    key(&mut app, KeyCode::Enter);
    assert_eq!(fake.0.lock().unwrap().parallel, 6);
}

#[test]
fn hit_ids_map_to_actions() {
    assert_eq!(Action::from_hit("tab.3"), Some(Action::Tab(3)));
    assert_eq!(Action::from_hit("tab.3.close"), Some(Action::CloseTab(3)));
    assert_eq!(
        Action::from_hit("worker.2.9"),
        Some(Action::OpenRun(id(2, 9)))
    );
    assert_eq!(
        Action::from_hit("failure.1.shrink"),
        Some(Action::Shrink(1))
    );
    assert_eq!(Action::from_hit("event.77"), Some(Action::Seek(77)));
    assert_eq!(
        Action::from_hit("entity.p.1"),
        Some(Action::Select("p.1".into()))
    );
    assert_eq!(
        Action::from_hit("filter.personality:linux"),
        Some(Action::Filter(Some("personality:linux".into())))
    );
    assert_eq!(Action::from_hit("list.workers"), None);
}

#[test]
fn commands_parse() {
    assert_eq!(parse_command("goto 1,200"), Some(Action::Seek(1200)));
    assert_eq!(parse_command("back 5"), Some(Action::Step(-5)));
    assert_eq!(parse_command("break fail"), Some(Action::BreakFailure));
    assert_eq!(parse_command("break 40"), Some(Action::BreakDecision(40)));
    assert_eq!(
        parse_command("break crash"),
        Some(Action::BreakEvent("crash".into()))
    );
    assert_eq!(parse_command("pause"), None);
    assert!(fuzzy("pse", "pause the fleet").is_some());
    assert!(fuzzy("xyz", "pause").is_none());
}

#[test]
fn the_wheel_scrolls_the_list_under_the_pointer() {
    let (mut app, _) = app();
    for worker in 1..=60 {
        start(&mut app, id(worker, 1), worker);
    }
    draw(&mut app);
    let area = region(&app, "list.workers");
    app.input(
        &Event::Mouse(MouseEvent::new(
            MouseEventKind::ScrollDown,
            bmux_tui::geometry::Point::new(area.x + 2, area.y + 2),
        )),
        Instant::now(),
    );
    assert_eq!(app.scroll.get("workers"), Some(&WHEEL));
}

#[test]
fn a_dragged_divider_stays_where_it_was_left_in_the_next_session() {
    let dir = std::env::temp_dir().join(format!(
        "simvar-tui-layout-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let session = || {
        App::new(
            Options {
                title: "pane-runtime".into(),
                views: vec![],
                controller: None,
                interest: Arc::new(Interest::default()),
                findings: Some(Findings::new(&dir)),
                open: None,
            },
            Instant::now(),
        )
    };
    let mut app = session();
    start(&mut app, id(1, 1), 3);
    draw(&mut app);
    let handle = region(&app, "split.col.fleet");
    let at = |x| bmux_tui::geometry::Point::new(x, handle.y + 3);
    for (kind, x) in [
        (MouseEventKind::Down(MouseButton::Left), handle.x),
        (MouseEventKind::Drag(MouseButton::Left), WIDTH / 4),
        (MouseEventKind::Up(MouseButton::Left), WIDTH / 4),
    ] {
        app.input(&Event::Mouse(MouseEvent::new(kind, at(x))), Instant::now());
    }
    assert_eq!(app.splits.get("col.fleet"), Some(&25));
    // The next session starts with the divider there.
    assert_eq!(session().splits.get("col.fleet"), Some(&25));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dragging_a_divider_resizes_and_the_scrubber_seeks() {
    let (mut app, _) = app();
    start(&mut app, id(1, 1), 3);
    draw(&mut app);
    let handle = region(&app, "split.col.fleet");
    let at = |x| bmux_tui::geometry::Point::new(x, handle.y + 3);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
    ] {
        let x = if matches!(kind, MouseEventKind::Down(_)) {
            handle.x
        } else {
            WIDTH / 4
        };
        app.input(&Event::Mouse(MouseEvent::new(kind, at(x))), Instant::now());
    }
    assert_eq!(app.splits.get("col.fleet"), Some(&25));
    finish(&mut app, id(1, 1), 3, true);
    app.act(Action::OpenRun(id(1, 1)));
    draw(&mut app);
    let scrub = region(&app, "scrub");
    app.input(
        &Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(MouseButton::Left),
            bmux_tui::geometry::Point::new(scrub.x + scrub.width / 2, scrub.y),
        )),
        Instant::now(),
    );
    let target = app
        .current_run()
        .unwrap()
        .travel
        .as_ref()
        .unwrap()
        .cursor
        .target;
    assert!((190..=210).contains(&target), "{target}");
}

#[test]
fn both_themes_draw() {
    let (mut app, _) = app();
    start(&mut app, id(1, 1), 5);
    key(&mut app, KeyCode::Char('t'));
    assert!(!app.theme.palette.dark);
    let text = draw(&mut app);
    assert!(text.contains("bmux sim"), "{text}");
    key(&mut app, KeyCode::Char('?'));
    let text = draw(&mut app);
    assert!(text.contains("Keys and pointer"), "{text}");
}

#[test]
#[ignore = "prints frames for a person to look at"]
fn print_frames() {
    let (mut app, _) = app();
    for worker in 1..=6 {
        start(&mut app, id(worker, 1), worker * 7919);
        app.event(
            SimEvent::Progress {
                id: id(worker, 1),
                step: worker * 13,
                progress: None,
            },
            Instant::now(),
        );
    }
    for n in 2..=8 {
        start(&mut app, id(9, n), n);
        finish(&mut app, id(9, n), n, n != 5);
    }
    app.tick(Instant::now());
    println!("{}", draw(&mut app));
    app.act(Action::Tab(1));
    println!("{}", draw(&mut app));
    app.act(Action::OpenRun(id(9, 4)));
    println!("{}", draw(&mut app));
}

fn stale_group() -> crate::store::FailureGroup {
    crate::findings::Finding {
        signature: "6. the crashed server's sessions still run [#] after recovery".into(),
        seed: 77,
        epoch_offset: 4,
        report: "Error:\n6. the crashed server's sessions still run [12] after recovery\n=====\nrun=3/forever\nsteps=142\n".into(),
        shape: vec!["personality:macos".into()],
        count: 67,
        build: "an earlier build".into(),
        reproduced: Some(false),
        schedule: None,
        shrunk: None,
        last_seen: 0,
    }
    .group("this build", Instant::now())
}

#[test]
fn a_saved_failure_that_passes_now_is_not_called_nondeterministic() {
    let (mut app, fake) = app();
    app.store.add_saved(stale_group());
    assert_eq!(
        app.store.failures[0].verdict(),
        crate::store::Verdict::EarlierBuild
    );
    app.act(Action::Confirm(0));
    app.tick(Instant::now());
    let job = app.store.failures[0].confirming.unwrap();
    assert_eq!(fake.0.lock().unwrap().replays, [(77, false)]);
    app.event(
        SimEvent::RunStarted {
            id: job,
            seed: 77,
            props: vec![],
            steps: None,
            worker: 0,
            kind: RunKind::Replay,
            epoch_offset: 4,
        },
        Instant::now(),
    );
    app.event(
        SimEvent::RunFinished {
            id: job,
            seed: 77,
            success: true,
            cancelled: false,
            report: String::new(),
            steps: 1,
            real_time: Duration::ZERO,
            sim_time: Duration::ZERO,
        },
        Instant::now(),
    );
    assert_eq!(
        app.store.failures[0].verdict(),
        crate::store::Verdict::PassesNow
    );
    assert!(
        app.toasts
            .iter()
            .any(|t| t.title.contains("Passes on this build"))
    );
    app.act(Action::Tab(1));
    let text = draw(&mut app);
    assert!(text.contains("passes on this build"), "{text}");
    assert!(!text.contains("nondeterministic"), "{text}");
    click(&mut app, "failure.0.forget");
    assert!(app.store.failures.is_empty());
}

#[test]
fn opening_a_saved_failure_replays_up_to_the_failure_and_says_why() {
    let (mut app, fake) = app();
    app.store.add_saved(stale_group());
    app.act(Action::OpenFailure(0));
    let travel = app.current_run().unwrap().travel.as_ref().unwrap();
    assert_eq!(travel.cursor.target, u64::MAX);
    assert!(
        travel
            .cursor
            .control
            .breakpoints()
            .contains(&simvar_observer::Breakpoint::Failure)
    );
    assert_eq!(fake.0.lock().unwrap().replays.len(), 1);
    let text = draw(&mut app);
    assert!(text.contains("Why it failed"), "{text}");
    assert!(text.contains("still run [12] after recovery"), "{text}");
    assert!(text.contains("replaying to the failure"), "{text}");
    assert!(text.contains("run 3/forever · 142 steps"), "{text}");
}

/// Start a replay job `job` of `seed` and finish it cut short, as simvar reports a job a stop
/// cancelled.
fn cancel_replay(app: &mut App, job: RunId, seed: u64) {
    app.event(
        SimEvent::RunStarted {
            id: job,
            seed,
            props: vec![],
            steps: None,
            worker: 0,
            kind: RunKind::Replay,
            epoch_offset: 3,
        },
        Instant::now(),
    );
    app.event(
        SimEvent::RunFinished {
            id: job,
            seed,
            success: false,
            cancelled: true,
            report: String::new(),
            steps: 1,
            real_time: Duration::ZERO,
            sim_time: Duration::ZERO,
        },
        Instant::now(),
    );
}

#[test]
fn a_cancelled_run_is_counted_apart_and_raises_no_failure() {
    let (mut app, _) = app();
    start(&mut app, id(1, 1), 7);
    finish(&mut app, id(1, 1), 7, true);
    start(&mut app, id(1, 2), 8);
    app.event(
        SimEvent::RunFinished {
            id: id(1, 2),
            seed: 8,
            success: false,
            cancelled: true,
            report: "cut short".into(),
            steps: 40,
            real_time: Duration::from_millis(2),
            sim_time: Duration::from_secs(1),
        },
        Instant::now(),
    );
    assert!(app.toasts.is_empty(), "a cancelled run is no failure");
    assert!(app.store.failures.is_empty());
    assert_eq!(
        (
            app.store.totals.passed,
            app.store.totals.failed,
            app.store.totals.cancelled
        ),
        (1, 0, 1)
    );
    app.tick(Instant::now());
    let text = draw(&mut app);
    assert!(text.contains("1 cancelled"), "{text}");
    assert!(text.contains("⊘ 1"), "{text}");
    assert!(text.contains("⊘1"), "the worker counts it: {text}");
}

#[test]
fn a_replay_cut_short_leaves_its_failure_unconfirmed() {
    let (mut app, fake) = app();
    start(&mut app, id(1, 1), 42);
    finish(&mut app, id(1, 1), 42, false);
    app.tick(Instant::now());
    let job = app.store.failures[0].confirming.unwrap();
    cancel_replay(&mut app, job, 42);
    let failure = &app.store.failures[0];
    assert_eq!(failure.reproduced, None);
    assert_eq!(failure.confirming, None);
    assert!(app.toasts.iter().any(|t| t.title == "Replay cut short"));
    // Nothing was settled, so neither a shrink nor a verify follows.
    app.tick(Instant::now());
    let calls = fake.0.lock().unwrap();
    assert_eq!(calls.shrinks, [] as [u64; 0]);
    assert_eq!(calls.verifies, [] as [u64; 0]);
}

#[test]
fn a_verify_cut_short_says_so() {
    let (mut app, _) = app();
    start(&mut app, id(1, 1), 42);
    finish(&mut app, id(1, 1), 42, false);
    app.store.verifying(0, id(0, 9));
    app.event(
        SimEvent::Verified {
            id: id(0, 9),
            verification: Verification::Cancelled,
        },
        Instant::now(),
    );
    assert_eq!(
        app.store.failures[0].verification,
        Some(Verification::Cancelled)
    );
    assert!(app.toasts.iter().any(|t| t.title == "Verify cut short"));
    key(&mut app, KeyCode::Char('f'));
    let text = draw(&mut app);
    assert!(text.contains("verifying was cut short"), "{text}");
}
