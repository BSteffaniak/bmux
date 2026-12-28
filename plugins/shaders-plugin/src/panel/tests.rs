use bmux_plugin::{AttachInputModifiers, RenderLayerItem, RenderOp};
use bmux_plugin_ui::{Effects, PluginUi as _, UiRuntime, ViewCx};
use bmux_shaders_plugin_api::shaders_types::{
    Available, Entry, Parameter, ParameterKind, PassCost, Report, ShaderCommand, Window,
};
use switchy_uuid::Uuid;

use super::knob::Part;
use super::screen::{Msg, Overlay, Pane, Row};
use super::*;

const NONE: AttachInputModifiers = AttachInputModifiers {
    shift: false,
    alt: false,
    control: false,
    super_key: false,
    hyper: false,
    meta: false,
};

fn parameter(name: &str, kind: ParameterKind, value: &str) -> Parameter {
    Parameter {
        name: name.into(),
        label: name.into(),
        group: "Tube".into(),
        kind,
        max: 1.0,
        step: 0.1,
        choices: vec!["none".into(), "slot".into()],
        value: value.into(),
        default_value: value.into(),
        ..Parameter::default()
    }
}

fn windows() -> Vec<Window> {
    let crt = Entry {
        key: "crt@window".into(),
        shader: "crt".into(),
        target: "window".into(),
        targets: vec!["window".into(), "pane".into()],
        enabled: true,
        active: true,
        presets: vec!["amber".into(), "green".into()],
        parameters: vec![
            parameter("curvature", ParameterKind::Float, "0.2"),
            parameter("mask", ParameterKind::Choice, "slot"),
            parameter("tint", ParameterKind::Color, "#ffb000"),
        ],
        passes: vec![PassCost {
            name: "tube".into(),
            gpu_us: 1_250,
        }],
        ..Entry::default()
    };
    let vignette = Entry {
        key: "vignette@window".into(),
        shader: "vignette".into(),
        target: "window".into(),
        targets: vec!["window".into()],
        ..Entry::default()
    };
    vec![Window {
        client: Uuid::from_u128(1),
        report: Report {
            on: true,
            adapter: "llvmpipe".into(),
            entries: vec![crt, vignette],
            shaders: vec![Available {
                name: "bloom".into(),
                ..Available::default()
            }],
            ..Report::default()
        },
    }]
}

struct Test {
    screen: Screen,
    asked: mpsc::UnboundedReceiver<Ask>,
    cx: ViewCx,
}

impl Test {
    fn new() -> Self {
        let (asks, asked) = mpsc::unbounded_channel();
        let mut screen = Screen::new(asks);
        screen.open = true;
        assert!(screen.show(windows()));
        assert!(!screen.show(windows()), "nothing new");
        Self {
            screen,
            asked,
            cx: ViewCx::sized(46, 30),
        }
    }

    fn send(&mut self, msg: Msg) {
        let mut fx = Effects {
            cx: self.cx,
            ..Effects::default()
        };
        self.screen.update(msg, &mut fx);
    }

    fn press(&mut self, keys: &[&str]) {
        for key in keys {
            self.send(Msg::Key((*key).to_owned(), NONE));
        }
    }

    fn asked(&mut self) -> Option<ShaderCommand> {
        match self.asked.try_recv().ok()? {
            Ask::Change(_, command) => Some(command),
            Ask::Look => None,
        }
    }

    fn set(&mut self) -> (String, Option<String>) {
        match self.asked() {
            Some(ShaderCommand::Set { mut values, .. }) => {
                let value = values.remove(0);
                (value.name, value.value)
            }
            other => panic!("{other:?}"),
        }
    }
}

/// The rows of text a panel shows.
fn drawn(screen: Screen, w: u16, h: u16) -> Vec<String> {
    let target = PluginSurfaceTarget::Layout(screen::layout_request(true).id);
    let mut ui = UiRuntime::new(screen, Mount::new(crate::PLUGIN_ID, "shaders", target));
    ui.resize(w, h);
    let mut cells = vec![vec![' '; usize::from(w)]; usize::from(h)];
    for surface in ui.whole_surfaces() {
        for item in &surface.items {
            if let RenderLayerItem::Op(RenderOp::TextRun { x, y, text, .. }) = &item.item {
                for (at, letter) in (usize::from(*x)..).zip(text.chars()) {
                    if let Some(cell) = cells
                        .get_mut(usize::from(*y))
                        .and_then(|row| row.get_mut(at))
                    {
                        *cell = letter;
                    }
                }
            }
        }
    }
    cells
        .into_iter()
        .map(|row| row.into_iter().collect::<String>().trim_end().to_owned())
        .collect()
}

#[test]
fn it_shows_the_stack_and_a_control_for_each_parameter() {
    let shown = drawn(Test::new().screen, 46, 30).join("\n");
    for text in [
        "Shaders",
        "1.25 ms",
        "llvmpipe",
        "● crt",
        "○ vignette",
        "Parameters · crt",
        "Preset",
        "Tube",
        "curvature",
        "━●",
        "0.2",
        "‹ slot",
        "████ #ffb000",
        "saturation",
        "Moves",
        "a add",
    ] {
        assert!(shown.contains(text), "{text} is missing:\n{shown}");
    }
    let (asks, _asked) = mpsc::unbounded_channel();
    let mut nobody = Screen::new(asks);
    nobody.open = true;
    nobody.show(Vec::new());
    let shown = drawn(nobody, 46, 30).join("\n");
    assert!(
        shown.contains("No attached window draws shaders"),
        "{shown}"
    );
}

#[test]
fn it_draws_at_any_size() {
    for (w, h) in [(0, 0), (12, 5), (20, 8), (24, 40), (120, 6)] {
        drawn(Test::new().screen, w, h);
    }
}

#[test]
fn a_slider_moves_with_the_pointer_and_shows_its_value_at_once() {
    let mut test = Test::new();
    let row = test
        .screen
        .rows()
        .iter()
        .position(|row| *row == Row::Knob(0, Part::Whole))
        .unwrap();
    test.send(Msg::Turn(row, 700));
    assert_eq!(test.set(), ("curvature".into(), Some("0.7".into())));
    test.send(Msg::Turn(row, 702));
    assert_eq!(test.asked(), None, "the same step");
    // The window still says the old value.
    test.screen.show(windows());
    let shown = |test: &Test| {
        let entry = test.screen.entry().unwrap();
        test.screen.value(entry, &entry.parameters[0]).to_owned()
    };
    assert_eq!(shown(&test), "0.7");
    test.screen.forget_pending();
    assert_eq!(shown(&test), "0.2");
    test.send(Msg::ResetRow(row));
    assert_eq!(test.set(), ("curvature".into(), None));
}

#[test]
fn the_keyboard_reaches_everything() {
    let mut test = Test::new();
    test.press(&["space"]);
    assert!(
        matches!(test.asked(), Some(ShaderCommand::Disable { shader, .. }) if shader == "crt@window")
    );
    test.press(&["t"]);
    assert!(matches!(test.asked(), Some(ShaderCommand::Retarget { to, .. }) if to == "all-panes"));
    test.press(&["tab", "right"]);
    assert!(
        matches!(test.asked(), Some(ShaderCommand::ShaderPreset { preset: Some(preset), .. }) if preset == "amber")
    );
    // Past the heading, to the first knob.
    test.press(&["down", "right"]);
    assert_eq!(test.set(), ("curvature".into(), Some("0.3".into())));
    test.press(&["down", "right"]);
    assert_eq!(test.set(), ("mask".into(), Some("none".into())));
    test.press(&["tab", "right"]);
    assert!(matches!(test.asked(), Some(ShaderCommand::Animate { .. })));
    test.press(&["a", "enter"]);
    assert!(
        matches!(test.asked(), Some(ShaderCommand::Enable { shader, .. }) if shader == "bloom")
    );
    test.press(&["s", "o", "l", "d", "enter"]);
    assert_eq!(
        test.asked(),
        Some(ShaderCommand::SavePreset { name: "old".into() })
    );
    test.press(&["s", "esc"]);
    assert_eq!(test.screen.overlay, None);
    test.send(Msg::Open(Overlay::Add));
    test.press(&["esc", "q"]);
    assert!(!test.screen.open);
    assert_eq!(test.asked(), None);
}

#[test]
fn panes_are_sized_by_their_titles() {
    let mut test = Test::new();
    let height = |test: &Test, pane| {
        let frame = view::Frame::of(&test.screen, &test.cx);
        frame.body(pane).map_or(0, |body| body.h)
    };
    let before = height(&test, Pane::Stack);
    let title = 2 + before + 1;
    test.send(Msg::Resize(Pane::Parameters, title + 4));
    assert_eq!(height(&test, Pane::Stack), before + 4);
    test.send(Msg::Fold(Pane::Motion));
    assert_eq!(height(&test, Pane::Motion), 0);
}
