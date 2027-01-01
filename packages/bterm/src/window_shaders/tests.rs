use bmux_frontend_runtime::input::{InputEvent, KeyPhase, Modifiers, PhysicalPoint, PointerButton};
use bmux_shader_control::ShaderConfiguration;
use bmux_shaders_plugin_api::shaders_late_types::SlowAnswer;

use super::*;

const FRAME: Duration = Duration::from_millis(16);

fn shown(x: f32) -> CursorShown {
    CursorShown {
        area: [x, 40.0, 10.0, 20.0],
        look: CursorLook::Block,
        color: [255, 0, 0],
    }
}

fn shaders(configuration: &str) -> WindowShaders {
    WindowShaders::new(
        bmux_toml::from_str(configuration).unwrap(),
        None,
        Catalog::default(),
    )
}

/// Waits until the shader library has read everything.
fn settled(shaders: &mut WindowShaders) {
    bmux_test_support::wait::until("shaders to be read", || {
        shaders.catch_up(Instant::now());
        shaders.control.entries().iter().all(|entry| !entry.loading)
    });
}

#[test]
fn a_window_without_shaders_starts_nothing_and_asks_for_no_frame() {
    let mut shaders = WindowShaders::new(ShaderConfiguration::default(), None, Catalog::default());
    let now = Instant::now();
    shaders.catch_up(now);
    assert!(shaders.library.is_none());
    // As the first frame would.
    shaders.repaint = false;
    for later in 0..5 {
        let now = now + Duration::from_secs(later);
        assert_eq!(shaders.service(now, FRAME, true), None);
    }
    assert!(shaders.glass().is_flat());
}

#[test]
fn saved_settings_are_taken_and_broken_ones_told() {
    let root = bmux_test_tmp::FixtureDir::create("shader-settings").unwrap();
    let file = std::fs::canonicalize(root.path())
        .unwrap()
        .join("bterm.toml");
    std::fs::write(&file, "").unwrap();
    let mut shaders = shaders("");
    let read = file.clone();
    let mut settings = Settings::new(vec![file.clone()], move || {
        let text = std::fs::read_to_string(&read).unwrap();
        bmux_toml::from_str(&text).map_err(|error| error.to_string())
    });
    settings.start(shaders.waker());
    shaders.follow(Some(settings));
    std::fs::write(&file, "stack = [{ shader = 'vignette' }]").unwrap();
    bmux_test_support::wait::until("the settings", || {
        shaders.catch_up(Instant::now());
        shaders.control.entries().len() == 1
    });
    std::fs::write(&file, "stack = 7").unwrap();
    bmux_test_support::wait::until("the problem", || {
        shaders.catch_up(Instant::now());
        shaders.telling.settings_problem.is_some()
    });
    assert_eq!(
        shaders.control.entries().len(),
        1,
        "the last good ones stay"
    );
}

#[test]
fn the_cursor_is_told_from_its_bottom_edge_with_the_one_before() {
    let mut trace = Trace::default();
    assert!(trace.follow(Some(shown(20.0))));
    assert!(!trace.follow(Some(shown(20.0))));
    assert!(!trace.follow(None));
    assert!(!trace.follow(Some(shown(20.0))));
    assert!(trace.follow(Some(shown(50.0))));
    let mut uniforms = FrameUniforms::default();
    trace.tell(&mut uniforms, [10.0, 20.0]);
    assert_eq!(uniforms.cursor, [40.0, 40.0, 10.0, 20.0]);
    assert_eq!(uniforms.previous_cursor, [10.0, 40.0, 10.0, 20.0]);
    assert_eq!(uniforms.cursor_color, [1.0, 0.0, 0.0, 1.0]);
    assert_eq!(uniforms.cursor_visible, 1);
}

#[test]
fn a_drag_is_told_as_on_shadertoy() {
    let mut shaders = shaders("");
    let now = Instant::now();
    let moved = |x, y| InputEvent::PointerMoved {
        position: PhysicalPoint { x, y },
    };
    let button = |phase| InputEvent::PointerButton {
        button: PointerButton::Left,
        phase,
        modifiers: Modifiers::default(),
    };
    shaders.input(&moved(30.0, 40.0), now);
    shaders.input(&button(KeyPhase::Press), now);
    shaders.input(&moved(50.0, 60.0), now);
    let mut uniforms = FrameUniforms::default();
    shaders.pointer.tell(&mut uniforms, [10.0, 10.0]);
    assert_eq!(uniforms.mouse, [40.0, 50.0, 20.0, 30.0]);
    assert_eq!(uniforms.buttons, 1);
    shaders.input(&button(KeyPhase::Release), now);
    shaders.input(&moved(90.0, 90.0), now);
    shaders.pointer.tell(&mut uniforms, [10.0, 10.0]);
    assert_eq!(uniforms.mouse, [40.0, 50.0, -40.0, -50.0]);
    assert_eq!((uniforms.pointer, uniforms.buttons), ([80.0, 80.0], 0));
}

fn order(sequence: u64, command: wire::ShaderCommand) -> wire::Numbered {
    wire::Numbered { sequence, command }
}

fn answer(sequence: u64, answer: SlowAnswer) -> asking::Answers {
    asking::Answers {
        epoch: 7,
        given: vec![asking::Given {
            sequence,
            shader: "crt@window".into(),
            target: None,
            answer,
        }],
    }
}

/// Nothing changes until the question is answered, and the answer is there in the next window.
#[test]
fn a_late_look_is_asked_about_and_the_answer_kept() {
    let root = bmux_test_tmp::FixtureDir::create("shader-question").unwrap();
    let file = root.path().join("last.json");
    let look = "stack = [{ shader = 'crt', preset = 'amber' }]";
    let window = |screen| {
        let mut shaders = shaders(look);
        shaders.remember(file.clone());
        shaders.set_screen(screen);
        settled(&mut shaders);
        shaders
    };
    let late = Some(Late {
        shown: 20.0,
        wanted: 60.0,
    });
    let mut large = window([3840, 2160]);
    let id = large.control.entries()[0].id;
    large.ask(id, late);
    let question = large.question.clone().expect("a question");
    assert_eq!(question.preset.as_deref(), Some("amber"));
    assert!(question.can_lighten && !question.crashed);
    large.stale = true;
    large.catch_up(Instant::now());
    assert_eq!(large.question, Some(question), "it stays open");
    assert!(large.control.entries()[0].drawn().is_some(), "and is drawn");

    large.take_answers(&answer(1, SlowAnswer::Lighter), Instant::now());
    large.reconsider_question();
    assert_eq!(large.question, None);
    assert!(large.control.entries()[0].is_lighter());
    assert!(window([3840, 2160]).control.entries()[0].is_lighter());
    assert!(!window([1920, 1080]).control.entries()[0].is_lighter());

    // Still late, it can only be kept or switched off. Kept, it is not asked about again.
    large.ask(id, late);
    assert!(large.question.as_ref().is_some_and(|one| !one.can_lighten));
    large.take_answers(&answer(2, SlowAnswer::Keep), Instant::now());
    large.reconsider_question();
    large.ask(id, late);
    assert_eq!(large.question, None);
    assert!(!large.control.entries()[0].is_lighter());
}

/// On Wayland a window looks hidden while its compositor waits for a slow frame. That does not
/// keep the question away; being hidden does.
#[test]
fn a_very_slow_look_is_asked_about_though_the_window_seems_hidden_in_between() {
    for hidden in [false, true] {
        let mut shaders = shaders("stack = [{ shader = 'crt' }]");
        settled(&mut shaders);
        shaders.repaint = false;
        let id = shaders.control.entries()[0].id;
        let mut now = Instant::now();
        shaders.time([1, 1], now);
        shaders.lateness.restart();
        for _ in 0..60 {
            shaders.service(now + Duration::from_millis(300), FRAME, false);
            if hidden {
                shaders.unseen();
            }
            now += Duration::from_millis(350);
            shaders.service(now, FRAME, true);
            let late = shaders.lateness.drew(Frame {
                at: now,
                wanted: Some(FRAME),
                frame: FRAME,
                cost: None,
            });
            if late.is_some() {
                shaders.ask(id, late);
            }
        }
        assert_eq!(shaders.question.is_some(), !hidden);
    }
}

#[test]
fn a_shader_the_driver_failed_over_can_be_tried_again() {
    let mut shaders = shaders("stack = [{ shader = 'crt' }]");
    settled(&mut shaders);
    let now = Instant::now();
    let id = shaders.control.entries()[0].id;
    let key = EffectKey {
        pane: None,
        effect: id,
    };
    shaders.drawn.push(Drawn {
        key,
        policy: shaders.control.entries()[0].animation,
        pane: None,
    });
    shaders.since.insert(id, now);
    shaders.device_lost("it hung", now);
    shaders.catch_up(now);
    assert!(shaders.question.as_ref().is_some_and(|one| one.crashed));
    assert!(shaders.control.entries()[0].drawn().is_none());
    let again = wire::ShaderCommand::Enable {
        shader: "crt@window".into(),
        target: None,
    };
    let orders = wire::Orders {
        epoch: 7,
        commands: vec![order(1, again)],
    };
    shaders.carry_out(orders, now);
    shaders.reconsider_question();
    assert_eq!(shaders.question, None);
    assert!(shaders.control.entries()[0].drawn().is_some());
}

/// Orders are kept by the plugin until they are reported done, so the same ones come again.
#[test]
fn a_command_is_carried_out_once_and_its_failure_told_once() {
    let mut shaders = shaders("");
    let now = Instant::now();
    let orders = wire::Orders {
        epoch: 7,
        commands: vec![
            order(
                1,
                wire::ShaderCommand::Enable {
                    shader: "crt".into(),
                    target: None,
                },
            ),
            order(
                2,
                wire::ShaderCommand::Enable {
                    shader: "no such shader".into(),
                    target: None,
                },
            ),
            order(
                3,
                wire::ShaderCommand::Toggle {
                    shader: "crt".into(),
                    target: None,
                },
            ),
        ],
    };
    shaders.library = Library::new(shaders.catalog.clone(), || {}).ok();
    shaders.carry_out(orders.clone(), now);
    shaders.carry_out(orders, now);
    let entries = shaders.control.entries();
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].enabled);
    assert_eq!(shaders.telling.done, 3);
    assert_eq!(shaders.telling.failed.len(), 1);
    assert_eq!(shaders.telling.failed[0].sequence, 2);
    // A plugin that started again counts from the beginning.
    shaders.carry_out(
        wire::Orders {
            epoch: 8,
            commands: vec![order(1, wire::ShaderCommand::All { on: Some(false) })],
        },
        now,
    );
    assert!(!shaders.control.is_on());
    assert!(shaders.telling.failed.is_empty());
}

#[test]
fn reports_say_what_a_panel_needs() {
    let mut shaders = shaders(
        r#"
        stack = [{ shader = "crt", preset = "amber", params = { curvature = 0.05 } }]
        "#,
    );
    settled(&mut shaders);
    let report = words::report(
        &shaders.control,
        |_| Doing::default(),
        &shaders.telling.shaders,
        "a GPU",
    );
    assert!(report.on);
    assert!(report.shaders.iter().any(|shader| shader.name == "crt"));
    let [entry] = &report.entries[..] else {
        panic!("{:?}", report.entries);
    };
    assert_eq!(
        (entry.key.as_str(), entry.origin.as_str()),
        ("crt@window", "configuration")
    );
    assert_eq!(entry.preset.as_deref(), Some("amber"));
    let curvature = entry
        .parameters
        .iter()
        .find(|parameter| parameter.name == "curvature")
        .unwrap();
    assert_eq!(curvature.value, "0.05");
    assert_ne!(curvature.default_value, curvature.value);
    assert!(entry.problems.is_empty(), "{:?}", entry.problems);
}

/// A shader drawn when the device was lost for the first time is left out if it is new, any
/// shader if the device is lost again soon.
#[test]
fn a_shader_that_costs_the_device_is_left_out() {
    let mut shaders = shaders(r#"stack = [{ shader = "crt" }]"#);
    settled(&mut shaders);
    let now = Instant::now();
    let id = shaders.control.entries()[0].id;
    let draw = |shaders: &mut WindowShaders| {
        shaders.drawn.push(Drawn {
            key: EffectKey {
                pane: None,
                effect: id,
            },
            policy: shaders.control.entries()[0].animation,
            pane: None,
        });
    };
    let long_ago = now.checked_sub(Duration::from_secs(60)).unwrap();
    shaders.since.insert(id, long_ago);
    draw(&mut shaders);
    shaders.device_lost("lost", now);
    assert!(shaders.control.entries()[0].suspension.is_none());
    draw(&mut shaders);
    shaders.device_lost("lost", now + Duration::from_secs(30));
    assert!(matches!(
        shaders.control.entries()[0].suspension,
        Some(Suspension::Device(_))
    ));
}

#[test]
fn cells_and_bounds_as_pixels() {
    let cells = bmux_tui::geometry::Rect::new(1, 2, 3, 1);
    assert_eq!(pixels(cells, [9.5, 20.0]), [10.0, 40.0, 28.0, 20.0]);
    assert_eq!(
        bounds([[1.0, 2.0, 3.0, 4.0], [0.0, 5.0, 1.0, 9.0]]),
        [0.0, 2.0, 4.0, 12.0]
    );
    assert_eq!(bounds([]), [0.0; 4]);
}

/// The first picture waits for shaders that are known by then, and never for long.
#[test]
fn the_next_window_begins_with_the_shaders_of_the_last() {
    use bmux_shaders_plugin_api::shaders_chosen_v1::{Choice, Chosen, ChosenShader};
    use bmux_shaders_plugin_api::shaders_theme_v1::ThemeShader;
    let root = bmux_test_tmp::FixtureDir::create("last-shaders").unwrap();
    let file = last_path(&root.path().join("state"));
    let choice = Choice {
        chosen: Some(Chosen {
            on: true,
            stack: vec![ChosenShader {
                shader: ThemeShader {
                    shader: "vignette".to_owned(),
                    ..ThemeShader::default()
                },
                enabled: true,
            }],
            chosen_at: 1,
        }),
    };
    let mut first = shaders("");
    first.remember(file.clone());
    first.save();
    assert!(!file.exists(), "nothing to keep");
    first.last.choice(&choice);
    first.save();

    let mut next = shaders("");
    next.remember(file.clone());
    settled(&mut next);
    let names = |shaders: &WindowShaders| -> Vec<String> {
        let entries = shaders.control.entries().iter();
        entries.map(|entry| entry.shader.clone()).collect()
    };
    assert_eq!(names(&next), ["vignette"]);
    // Nothing builds without a renderer, and nothing is waited for.
    assert_eq!(next.opening(Instant::now()), None);

    // The way out needs no reading and holds from the first picture on.
    let mut off = shaders("enabled = false");
    off.remember(file.clone());
    settled(&mut off);
    assert!(!off.control.is_on());

    // A command switched them off: also in the next window, until one switches them on.
    let order = |sequence, on| wire::Orders {
        epoch: 1,
        commands: vec![wire::Numbered {
            sequence,
            command: wire::ShaderCommand::All { on: Some(on) },
        }],
    };
    next.carry_out(order(1, false), Instant::now());
    let window = || {
        let mut shaders = shaders("");
        shaders.remember(file.clone());
        settled(&mut shaders);
        shaders
    };
    let mut after = window();
    assert_eq!(names(&after), ["vignette"]);
    assert!(!after.control.is_on());
    after.carry_out(order(1, true), Instant::now());
    assert!(window().control.is_on());

    std::fs::write(&file, "no JSON").unwrap();
    let mut broken = shaders("");
    broken.remember(file);
    broken.catch_up(Instant::now());
    assert!(broken.control.entries().is_empty());
}

#[test]
fn a_window_seen_again_forgets_its_old_picture_until_it_shows_what_it_missed() {
    let start = Instant::now();
    let at = |millis: u64| start + Duration::from_millis(millis);
    let attach = switchy_uuid::Uuid::from_u128(1);
    let output = |revision| PresentationIdentity {
        epoch: attach,
        revision,
        attached_id: attach,
        viewport_generation: 1,
    };
    let mut absence = Absence::default();
    assert!(!absence.ends_with(output(1), at(0)));
    assert!(!absence.ends_with(output(2), at(10)));
    absence.hide();
    // The old picture once more, then what is new, however late the first of it comes.
    assert!(absence.ends_with(output(2), at(5_000)));
    assert!(!absence.ends_with(output(2), at(5_100)));
    assert!(absence.ends_with(output(3), at(5_900)));
    assert!(absence.ends_with(output(4), at(6_000)));
    assert!(
        !absence.ends_with(output(4), at(6_010)),
        "an animation goes on"
    );
    assert!(!absence.ends_with(output(5), at(6_500)));
    assert!(!absence.ends_with(output(6), at(6_510)));
    // A window can stay in sight of the system while nobody looks at it.
    absence.focus(false, at(7_000));
    absence.focus(true, at(7_500));
    assert!(
        !absence.ends_with(output(7), at(7_510)),
        "a short look away"
    );
    absence.focus(false, at(8_000));
    assert!(!absence.ends_with(output(8), at(9_000)));
    absence.focus(true, at(20_000));
    assert!(absence.ends_with(output(9), at(20_010)));
}

#[test]
fn a_look_for_a_whole_window_leaves_out_what_is_for_some_panes() {
    use bmux_shaders_plugin_api::shaders_samples_v1::Sample;
    use bmux_shaders_plugin_api::shaders_theme_v1::ThemeShader;
    let mut shaders = shaders("");
    shaders.samples.ask(vec![Sample {
        picture: String::new(),
        stack: Vec::new(),
        whole: true,
        cursor: None,
    }]);
    shaders.stale = true;
    shaders.catch_up(Instant::now());
    let library = shaders.library.as_ref().unwrap();
    let is = |shader: &str, target: Option<&str>| {
        let shelved = library.wait_for(shader, Duration::from_secs(30));
        let package = shelved.package.unwrap();
        let shader = ThemeShader {
            shader: shader.to_owned(),
            target: target.map(str::to_owned),
            ..ThemeShader::default()
        };
        words::is_for_window(&shader, &package)
    };
    assert!(is("crt", None) && is("crt", Some("window")));
    assert!(!is("crt", Some("focused-pane")) && !is("focus-dim", None));
}

/// A panel's samples stay out of the way of the window's own shaders.
#[test]
fn samples_are_off_with_the_shaders_and_after_a_failure() {
    use bmux_shaders_plugin_api::shaders_samples_v1::Sample;
    let sample = || Sample {
        picture: "00ff".to_owned(),
        stack: Vec::new(),
        whole: false,
        cursor: None,
    };
    let asked = |configuration: &str| {
        let mut shaders = shaders(configuration);
        shaders.samples.ask(vec![sample()]);
        shaders.stale = true;
        shaders.catch_up(Instant::now());
        shaders
    };
    let off = asked("enabled = false");
    assert!(off.samples.is_empty() && off.library.is_none());

    let mut on = asked("");
    assert!(!on.samples.is_empty() && on.library.is_some());
    on.device_lost("lost", Instant::now());
    assert!(!on.samples.is_empty(), "they were not drawn");
}
