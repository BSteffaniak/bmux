use bmux_plugin::{AttachInputModifiers, RenderLayerItem, RenderOp};
use bmux_plugin_ui::{Effects, PluginUi as _, UiRuntime, ViewCx};
use bmux_plugin_ui_kit::text::width;

use super::mini::STYLES;
use super::screen::*;
use super::view::Frame;
use super::*;
use crate::ThemeSelection;
use crate::control_contract::appearance_origins_v1::{Look as Brought, Origins, Package};
use crate::control_contract::appearance_v1::{Borders, Colors, Line, LineChange};
use crate::control_contract::appearance_v2::{Changes, Entry as Theme, Gallery};
use crate::control_contract::theme_control_v1::Snapshot;
use bmux_shaders_plugin_api::shaders_chosen_v1::Chosen;
use bmux_shaders_plugin_api::shaders_theme_v1::{ThemeShader, ThemeShaders};
use bmux_shaders_plugin_api::shaders_types::{Entry, Parameter, ParameterKind};

const NONE: AttachInputModifiers = AttachInputModifiers {
    shift: false,
    alt: false,
    control: false,
    super_key: false,
    hyper: false,
    meta: false,
};

pub(super) fn theme(name: &str, light: bool) -> Theme {
    let (fg, bg) = if light {
        ("#202020", "#fafafa")
    } else {
        ("#e0e0e0", "#101018")
    };
    let line = |color: &str| Line {
        style: "rounded".to_owned(),
        color: color.to_owned(),
        gradient_axis: "horizontal".to_owned(),
        ..Line::default()
    };
    Theme {
        name: name.to_owned(),
        description: format!("What {name} looks like"),
        own: name.starts_with("my"),
        animated: name == "snake",
        effects: false,
        colors: Colors {
            foreground: fg.to_owned(),
            background: bg.to_owned(),
            cursor: "#3080d0".to_owned(),
            selection: "#808080".to_owned(),
            border: "#c04080".to_owned(),
            quiet_border: "#707070".to_owned(),
            gradient_from: String::new(),
            gradient_to: String::new(),
            status_background: bg.to_owned(),
            status_foreground: fg.to_owned(),
            tab: "#3080d0".to_owned(),
        },
        mode: "#5fff87".to_owned(),
        palette: Vec::new(),
        borders: Borders {
            focused: line("#c04080"),
            unfocused: line("#707070"),
            zoomed: line("#c04080"),
        },
    }
}

fn some_themes() -> Gallery {
    Gallery {
        themes: vec![
            theme("aurora", false),
            theme("harbor", false),
            theme("my-own", false),
            theme("paper", true),
            theme("snake", false),
        ],
        configured: theme("", false),
        favorites: vec!["paper".to_owned()],
        current: Snapshot {
            revision: 3,
            selection: ThemeSelection::Preset {
                name: "aurora".to_owned(),
            },
        },
        changes: Changes::default(),
        window_only: false,
        reduced_motion: false,
    }
}

fn offer(gallery: Gallery) -> Offer {
    Offer {
        gallery,
        effects: None,
        origins: Origins::default(),
    }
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
        screen.show();
        screen.take(offer(some_themes()), true);
        Self {
            screen,
            asked,
            cx: ViewCx::sized(160, 48),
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
            let (control, key) = key
                .strip_prefix("ctrl+")
                .map_or((false, *key), |key| (true, key));
            let modifiers = AttachInputModifiers { control, ..NONE };
            self.send(Msg::Key(key.to_owned(), modifiers));
        }
    }

    /// Go to the effects of a window that draws an amber tube.
    fn effects(&mut self) {
        self.press(&["tab"]);
        let look = |shader: &str, preset: Option<&str>, tint: &str| Effect {
            shader: shader.to_owned(),
            preset: preset.map(str::to_owned),
            about: format!("What {shader} does to everything in the window, at some length"),
            targets: vec!["window".to_owned(), "pane".to_owned()],
            moving: preset.is_some(),
            tint: tint.to_owned(),
        };
        let kinds = [
            ("curvature", ParameterKind::Float, "0.05"),
            ("lines", ParameterKind::Int, "3"),
            ("bezel", ParameterKind::Bool, "true"),
            ("phosphor", ParameterKind::Choice, "amber"),
            ("glow-color", ParameterKind::Color, "#ffb000"),
            ("offset", ParameterKind::Vec2, "0.1, 0.2"),
        ];
        let parameters = kinds.map(|(name, kind, value)| Parameter {
            name: name.to_owned(),
            group: if name == "offset" { "Place" } else { "Tube" }.to_owned(),
            kind,
            max: 10.0,
            choices: vec!["amber".to_owned(), "green".to_owned()],
            value: value.to_owned(),
            default_value: value.to_owned(),
            ..Parameter::default()
        });
        self.screen.effects.take_report(Some(Report {
            on: true,
            entries: vec![Entry {
                key: "crt@window".to_owned(),
                shader: "crt".to_owned(),
                target: "window".to_owned(),
                targets: vec!["window".to_owned(), "pane".to_owned()],
                enabled: true,
                preset: Some("amber".to_owned()),
                presets: vec!["amber".to_owned(), "green".to_owned()],
                parameters: parameters.into(),
                ..Entry::default()
            }],
            ..Report::default()
        }));
        self.screen.effects.take_looks(vec![
            look("bloom", None, ""),
            look("crt", Some("amber"), "#ffb000"),
            look("crt", Some("green"), "#33ff66"),
            look("vignette", None, ""),
        ]);
        self.asked();
    }

    fn asked(&mut self) -> Vec<Ask> {
        std::iter::from_fn(|| self.asked.try_recv().ok()).collect()
    }

    fn last_shown(&mut self) -> Look {
        self.asked()
            .into_iter()
            .rev()
            .find_map(|ask| match ask {
                Ask::Show(look) => Some(look),
                _ => None,
            })
            .expect("a look shown in the window")
    }

    /// What is on the panel, as text, and whether everything stays inside of it.
    fn drawn(self, (w, h): (u16, u16)) -> String {
        let target = PluginSurfaceTarget::Layout(PluginLayoutId::new("bmux.theme", "panel"));
        let mount = Mount::new("bmux.theme", "appearance", target);
        let mut runtime = UiRuntime::new(self.screen, mount);
        let _ = runtime.resize(w, h);
        let mut text = String::new();
        for surface in runtime.whole_surfaces() {
            // The host refuses a surface with two regions of one name.
            let mut names = std::collections::BTreeSet::new();
            for region in &surface.interactive_regions {
                assert!(names.insert(&region.local_id), "{} twice", region.local_id);
            }
            for item in &surface.items {
                let RenderLayerItem::Op(op) = &item.item else {
                    continue;
                };
                let (x, y, run) = match op {
                    RenderOp::TextRun { x, y, text, .. } => (*x, *y, text.clone()),
                    RenderOp::StyledText { x, y, spans } => {
                        let run = spans.iter().map(|span| span.text.as_str()).collect();
                        (*x, *y, run)
                    }
                    _ => continue,
                };
                assert!(
                    x + width(&run) <= w && y < h,
                    "{run:?} at {x},{y} of {w}x{h}"
                );
                text.push_str(&run);
                text.push('\n');
            }
        }
        text
    }
}

#[test]
fn moving_shows_a_look_and_escape_puts_back_what_was_there() {
    let mut test = Test::new();
    assert!(test.asked().is_empty(), "opening shows nothing new");
    test.press(&["right"]);
    assert_eq!(test.last_shown().theme, "harbor");
    test.press(&["esc"]);
    assert_eq!(test.asked(), [Ask::Restore]);
    assert!(!test.screen.open);
}

#[test]
fn choosing_a_theme_colors_the_panes_unless_they_are_told_not_to() {
    let mut test = Test::new();
    assert!(!test.screen.panes(), "nothing changed: the panes stay");
    test.press(&["right"]);
    assert_eq!(test.last_shown().changes.panes, Some(true));
    test.press(&["left"]);
    assert_eq!(test.last_shown().changes, Changes::default());
    test.press(&["enter"]);
    assert_eq!(test.asked(), [Ask::Restore], "back where it was: nothing");

    let mut test = Test::new();
    test.press(&["right", "ctrl+b"]);
    assert_eq!(test.last_shown().changes.panes, Some(false));
    test.press(&["right"]);
    let shown = test.last_shown().changes.panes;
    assert_eq!(shown, Some(false), "what was said holds for the next theme");

    // One row of the borders, which taking back their changes leaves alone.
    let mut test = Test::new();
    test.press(&["tab", "tab", "right", "down", "down", "down", "left"]);
    let changes = test.last_shown().changes;
    assert_eq!(changes.panes, Some(true));
    assert_ne!(changes.focused, LineChange::default());
    test.press(&["ctrl+r"]);
    let changes = test.last_shown().changes;
    assert_eq!(changes.panes, Some(true));
    assert_eq!(changes.focused, LineChange::default());
}

#[test]
fn enter_keeps_once() {
    let mut test = Test::new();
    test.press(&["right", "ctrl+t"]);
    test.asked();
    test.press(&["enter", "enter"]);
    let asked = test.asked();
    let [Ask::Keep(look)] = asked.as_slice() else {
        panic!("{asked:?}");
    };
    assert_eq!((look.theme.as_str(), look.window_only), ("harbor", true));
    assert!(test.screen.open, "until it is kept");
    test.screen.failed("no".to_owned());
    test.press(&["enter"]);
    assert_eq!(test.asked().len(), 1, "it can be tried again");
}

#[test]
fn keeping_what_is_in_use_only_closes() {
    let mut test = Test::new();
    test.press(&["right", "left", "enter"]);
    assert_eq!(test.asked().last(), Some(&Ask::Restore));
    assert!(!test.screen.open);
}

#[test]
fn typing_finds_themes_and_settings() {
    let mut test = Test::new();
    test.press(&["p", "a", "p"]);
    assert_eq!(test.screen.themes().len(), 1);
    assert_eq!(test.last_shown().theme, "paper");
    test.press(&["ctrl+u"]);
    for key in "gradient".chars() {
        test.press(&[&key.to_string()]);
    }
    assert_eq!(test.screen.themes(), Vec::<&Theme>::new());
    assert_eq!(test.screen.spot(), Some(Spot::Setting(0)));
    test.press(&["enter"]);
    assert_eq!(test.screen.section, Section::Borders);
    assert_eq!(test.screen.row, Row::Gradient);
    // Letters search from here too.
    test.press(&["l", "i", "g", "h", "t"]);
    assert_eq!(test.screen.section, Section::Themes);
    let found: Vec<_> = test.screen.themes().iter().map(|e| &e.name).collect();
    assert_eq!(found, ["paper"]);
}

/// From a server far away the themes arrive after someone began to type.
#[test]
fn what_was_typed_before_the_themes_arrived_finds_them() {
    let mut test = Test::new();
    let (asks, asked) = mpsc::unbounded_channel();
    test.screen = Screen::new(asks);
    test.asked = asked;
    test.screen.show();
    test.press(&["h", "a", "r", "b"]);
    test.screen.take(offer(some_themes()), true);
    assert_eq!(test.screen.now.theme, "harbor");
    test.press(&["enter"]);
    let asked = test.asked();
    assert!(
        matches!(asked.last(), Some(Ask::Keep(look)) if look.theme == "harbor"),
        "{asked:?}"
    );
}

#[test]
fn a_theme_of_a_package_shows_its_own_name() {
    let evening = theme("example.pack/late-evening", false);
    assert_eq!(title(&evening), "Late Evening");
}

/// Two packages with an "Evening" each, one of which brings a shader.
fn evenings() -> Offer {
    let mut gallery = some_themes();
    let evenings = ["a.pack/evening", "b.pack/evening"];
    gallery
        .themes
        .extend(evenings.map(|name| theme(name, false)));
    let package = |id: &str, name: &str| Package {
        id: id.to_owned(),
        name: name.to_owned(),
    };
    Offer {
        gallery,
        effects: None,
        origins: Origins {
            packages: vec![package("a.pack", "Harbour"), package("b.pack", "Meadow")],
            looks: vec![Brought {
                theme: "b.pack/evening".to_owned(),
                shaders: ThemeShaders {
                    stack: vec![ThemeShader {
                        shader: "b.pack/warm-light".to_owned(),
                        ..ThemeShader::default()
                    }],
                },
            }],
        },
    }
}

#[test]
fn themes_of_packages_are_told_apart() {
    let open = || {
        let mut test = Test::new();
        test.screen.take(evenings(), true);
        test.screen.now.theme = "b.pack/evening".to_owned();
        test
    };
    for size in [(160, 48), (120, 40), (80, 30)] {
        let text = open().drawn(size);
        for name in ["Harbour", "Meadow"] {
            assert!(text.contains(name), "{size:?}: {text}");
        }
    }
    let wide = open().drawn((160, 48));
    assert!(wide.contains("from Meadow"), "{wide}");
    assert!(wide.contains("Effects: Warm Light"), "{wide}");
    let mut test = open();
    test.press(&["m", "e", "a", "d", "o", "w"]);
    let found: Vec<_> = test.screen.themes().iter().map(|one| &one.name).collect();
    assert_eq!(found, ["b.pack/evening"]);
    // One that the server says nothing about goes by its id.
    assert_eq!(test.screen.package("c.pack/x"), Some("c.pack"));
    assert_eq!(test.screen.package("aurora"), None);
}

#[test]
fn the_theme_in_use_may_be_removed_with_its_package() {
    let mut test = Test::new();
    test.screen.take(evenings(), true);
    test.screen.now.theme = "a.pack/evening".to_owned();
    test.asked();
    test.screen.take(offer(some_themes()), false);
    assert_eq!(test.screen.now.theme, "");
    assert!(test.screen.mini().is_some(), "cards need its colors");
    assert!(test.asked().is_empty(), "the window stays as it is");
    let shown = test.drawn((160, 48));
    assert!(shown.contains("Evening is not installed"), "{shown}");
}

#[test]
fn a_themes_effects_or_ones_own() {
    let mine = Chosen {
        on: true,
        ..Chosen::default()
    };
    let open = || {
        let mut test = Test::new();
        let offer = Offer {
            effects: Some(mine.clone()),
            ..evenings()
        };
        test.screen.take(offer, true);
        assert!(!test.screen.can(Command::Reset), "aurora brings none");
        test.screen.now.theme = "b.pack/evening".to_owned();
        test
    };
    assert!(open().drawn((160, 48)).contains("not Warm Light"));
    let mut test = open();
    test.press(&["ctrl+r"]);
    assert_eq!(test.last_shown().effects, None);
    assert!(test.drawn((160, 48)).contains("With my effects"));
    let mut test = open();
    test.press(&["ctrl+r", "ctrl+r"]);
    assert_eq!(test.last_shown().effects, Some(mine.clone()));
}

#[test]
fn filters_leave_the_look_alone() {
    let mut test = Test::new();
    test.send(Msg::Filter(Filter::Light));
    assert_eq!(test.screen.themes().len(), 1);
    assert_eq!(test.screen.spot(), None);
    test.send(Msg::Filter(Filter::Favorites));
    assert_eq!(test.screen.themes().len(), 1);
    assert_eq!(test.asked(), []);
    test.press(&["down"]);
    assert_eq!(test.last_shown().theme, "paper");
    test.press(&["ctrl+f"]);
    assert_eq!(test.asked(), [Ask::Favorite("paper".to_owned(), false)]);
    assert_eq!(test.screen.themes(), Vec::<&Theme>::new());
}

#[test]
fn borders_change_and_go_back_to_the_themes_own() {
    let mut test = Test::new();
    test.press(&["tab", "tab"]);
    assert_eq!(test.screen.section, Section::Borders);
    test.press(&["right", "right", "right"]);
    let shown = test.last_shown();
    assert_eq!(shown.changes.focused.style.as_deref(), Some("thick"));
    assert_eq!(shown.changes.unfocused.style, None);
    test.press(&["left", "left", "left"]);
    assert_eq!(test.last_shown().changes, Changes::default());
    // Another gradient, between two colors.
    test.press(&["down", "down", "right", "right"]);
    let line = test.last_shown().changes.focused;
    assert_eq!(line.gradient_from.as_deref(), Some("#c04080"));
    assert_eq!(line.gradient_to.as_deref(), Some("#3080d0"));
    assert_eq!(test.screen.rows().len(), 8);
    // A plain color must not stay hidden behind the gradient.
    test.press(&["up", "right"]);
    let line = test.last_shown().changes.focused;
    assert_eq!(line.color.as_deref(), Some("#c04080"));
    assert_eq!(line.gradient_from.as_deref(), Some(""));
    test.press(&["ctrl+r"]);
    assert_eq!(test.last_shown().changes, Changes::default());
}

#[test]
fn a_color_is_typed_moved_and_undone() {
    let mut test = Test::new();
    test.press(&["tab", "tab", "down", "enter"]);
    assert!(test.screen.picking.is_some());
    test.press(&["#", "0", "0", "f", "f", "0", "0"]);
    let shown = test.last_shown();
    assert_eq!(shown.changes.focused.color.as_deref(), Some("#00ff00"));
    test.press(&["down", "left"]);
    assert_ne!(test.last_shown(), shown);
    test.press(&["esc"]);
    assert!(test.screen.picking.is_none());
    assert_eq!(test.last_shown().changes, Changes::default());
}

#[test]
fn a_copy_is_edited_made_readable_and_saved_under_a_name() {
    let mut test = Test::new();
    test.press(&["ctrl+e", "enter"]);
    for key in "202020".chars() {
        test.press(&[&key.to_string()]);
    }
    test.press(&["enter"]);
    let draft = test.last_shown().draft.expect("draft");
    assert_eq!(draft.name, "aurora");
    assert_eq!(draft.colors.foreground, "#202020");
    let readable = |colors: &Colors| Role::Text.contrast(colors).expect("colors").1;
    assert!(!readable(&draft.colors));
    test.press(&["ctrl+f"]);
    assert!(readable(&test.last_shown().draft.expect("draft").colors));
    // Leaving asks first.
    test.press(&["esc"]);
    assert_eq!(
        test.screen.dialog.as_ref().map(|dialog| &dialog.question),
        Some(&Question::Discard)
    );
    test.press(&["esc", "ctrl+s"]);
    let dialog = test.screen.dialog.as_ref().expect("a name is asked for");
    assert_eq!(dialog.input.as_ref().expect("input").text(), "aurora-2");
    test.press(&["enter"]);
    let asked = test.asked();
    let Some(Ask::Save {
        name,
        replace,
        look,
    }) = asked.last()
    else {
        panic!("{asked:?}");
    };
    assert_eq!((name.as_str(), *replace), ("aurora-2", false));
    assert!(look.draft.is_some());
    test.screen.failed("there is one already".to_owned());
    let dialog = test.screen.dialog.as_ref().expect("still open");
    assert!(dialog.problem.is_some());
}

#[test]
fn only_a_theme_of_ones_own_is_deleted_and_never_while_it_shows() {
    let mut test = Test::new();
    test.press(&["ctrl+x"]);
    assert!(test.screen.dialog.is_none());
    test.press(&["right", "right"]);
    test.asked();
    test.press(&["ctrl+x", "enter"]);
    let asked = test.asked();
    let [Ask::Show(look), Ask::Delete(name)] = asked.as_slice() else {
        panic!("{asked:?}");
    };
    assert_eq!((look.theme.as_str(), name.as_str()), ("aurora", "my-own"));
}

#[test]
fn hiding_the_panel_leaves_the_keys_with_it() {
    let mut test = Test::new();
    test.press(&["ctrl+p"]);
    assert!(test.screen.hidden && test.screen.open);
    test.press(&["x"]);
    assert!(!test.screen.hidden);
    assert!(
        test.screen.search.is_empty(),
        "that key only brings it back"
    );
}

#[test]
fn everything_fits_at_every_size() {
    for size in [
        (160, 48),
        (140, 34),
        (100, 30),
        (84, 24),
        (60, 20),
        (40, 12),
    ] {
        for state in 0..12 {
            let mut test = Test::new();
            test.cx = ViewCx::sized(size.0, size.1);
            match state {
                1 => test.press(&["b", "o", "r", "d", "e", "r"]),
                2 => test.press(&["tab", "tab"]),
                3 => test.press(&[
                    "tab", "tab", "down", "down", "right", "right", "down", "enter",
                ]),
                4 => test.press(&["ctrl+e"]),
                5 => test.press(&["ctrl+e", "enter", "0"]),
                6 => test.press(&["ctrl+e", "enter", "0", "enter", "ctrl+s"]),
                7 => test.press(&["tab"]),
                8 => {
                    test.press(&["tab"]);
                    test.screen.effects.take_report(None);
                }
                9 => test.effects(),
                10 => {
                    test.effects();
                    test.press(&["right", "ctrl+e"]);
                }
                11 => {
                    test.effects();
                    test.press(&["ctrl+e", "end", "pagedown", "pagedown", "pagedown"]);
                }
                _ => {}
            }
            let drawn = test.drawn(size);
            assert!(!drawn.is_empty(), "{size:?}, {state}");
        }
    }
    for size in [(160, 48), (100, 30), (84, 24)] {
        let text = Test::new().drawn(size);
        for shown in [
            "This window",
            "Use this look",
            "Panes use the theme's colors",
        ] {
            assert!(text.contains(shown), "{size:?}: {shown}");
        }
    }
    let text = Test::new().drawn((160, 48));
    for shown in [
        "Appearance",
        "Aurora",
        "Paper",
        "All windows",
        "Use this look",
    ] {
        assert!(text.contains(shown), "{shown}");
    }
    // Too small for it.
    assert_eq!(Test::new().drawn((30, 8)), "");
}

#[test]
fn the_gallery_scrolls_with_the_cursor() {
    let mut test = Test::new();
    test.cx = ViewCx::sized(60, 20);
    let grid = Frame::of(&test.cx).grid(0, test.screen.themes().len());
    assert_eq!((grid.columns(), grid.shown_rows()), (2, 2));
    test.press(&["end"]);
    assert_eq!(test.screen.top, 1);
    test.send(Msg::Scroll(1));
    assert_eq!(test.screen.top, 0);
    assert_eq!(
        test.last_shown().theme,
        "snake",
        "the wheel chooses nothing"
    );
}

#[test]
fn every_style_can_be_reached() {
    let mut test = Test::new();
    test.press(&["tab", "tab"]);
    let mut seen = Vec::new();
    for _ in 0..STYLES.len() {
        test.press(&["right"]);
        seen.push(test.last_shown().changes.focused.style.expect("style"));
    }
    let all: Vec<_> = STYLES.iter().map(|(name, ..)| (*name).to_owned()).collect();
    assert_eq!(seen, all);
}

#[test]
fn escape_from_a_picked_color_puts_back_the_themes_own() {
    let mut test = Test::new();
    test.press(&["tab", "tab", "down"]);
    let before = test.screen.now.clone();
    test.press(&["enter", "right", "right"]);
    assert_ne!(test.last_shown().changes, before.changes);
    test.press(&["esc"]);
    assert_eq!(test.last_shown(), before);
}

#[test]
fn effects_are_tried_kept_and_put_back() {
    let mut test = Test::new();
    test.press(&["tab"]);
    assert_eq!(
        test.asked(),
        [Ask::Effects],
        "the window is asked only here"
    );
    let mut test = Test::new();
    test.effects();
    assert_eq!(test.asked(), [], "nothing is tried before the cursor moves");
    let names = |look: &Look| -> Vec<String> {
        let chosen = look.effects.as_ref().expect("a choice");
        chosen
            .stack
            .iter()
            .map(|one| one.shader.shader.clone())
            .collect()
    };
    // It is on the amber tube, which is in use.
    test.press(&["left"]);
    let shown = test.last_shown();
    assert_eq!(names(&shown), ["crt", "bloom"]);
    assert_eq!(shown.theme, "aurora", "the theme stays");
    test.press(&["ctrl+a", "right", "right"]);
    assert_eq!(names(&test.last_shown()), ["crt", "bloom"]);
    test.press(&["enter"]);
    let asked = test.asked();
    let [Ask::Keep(kept)] = asked.as_slice() else {
        panic!("{asked:?}");
    };
    let chosen = kept.effects.as_ref().expect("a choice");
    assert_eq!(chosen.stack[0].shader.preset.as_deref(), Some("green"));
    test.screen.failed("no".to_owned());
    test.press(&["esc"]);
    assert_eq!(test.asked(), [Ask::Restore]);
}

#[test]
fn a_slider_of_an_effect_changes_the_window_and_escape_leads_back_step_by_step() {
    let mut test = Test::new();
    test.effects();
    test.press(&["ctrl+e"]);
    assert!(test.screen.effects.tuning);
    assert_eq!(test.asked(), []);
    let rows = test.screen.effects.rows();
    let first = rows
        .iter()
        .position(|row| matches!(row, super::effects::Row::Knob(0, _)))
        .expect("a row for the first parameter");
    test.send(Msg::Effects(super::effects::Msg::Turn(first, 0.5)));
    let shown = test.last_shown().effects.expect("a choice");
    assert_eq!(shown.stack[0].shader.params["curvature"], "5");
    test.press(&["esc"]);
    assert!(test.screen.open && !test.screen.effects.tuning);
    test.press(&["ctrl+r"]);
    assert_eq!(test.last_shown().effects, None, "as configured");
}

#[test]
fn what_is_said_about_late_effects_is_told_with_the_look() {
    use bmux_shaders_plugin_api::shaders_late_types::{Late, SlowAnswer};
    let late = |test: &mut Test| {
        test.effects();
        test.screen.effects.take_late(Some(Late::default()));
        test.press(&["ctrl+e"]);
        test.send(Msg::Effects(super::effects::Msg::Late(1)));
    };
    let mut test = Test::new();
    late(&mut test);
    assert_eq!(test.asked(), [], "not before the look is kept");
    test.press(&["enter"]);
    let lighter = vec![("crt@window".to_owned(), SlowAnswer::Lighter)];
    let kept = test.screen.now.clone();
    assert_eq!(test.asked(), [Ask::Answer(lighter), Ask::Keep(kept)]);
    test.screen.done();
    assert_eq!(test.screen.effects.answers(), []);

    let mut test = Test::new();
    late(&mut test);
    test.press(&["esc", "esc"]);
    assert_eq!(test.asked(), [Ask::Restore], "nothing was told");

    for (size, whole) in [((160, 48), true), ((56, 20), false)] {
        let mut test = Test::new();
        test.cx = ViewCx::sized(size.0, size.1);
        late(&mut test);
        let drawn = test.drawn(size);
        assert!(drawn.contains("When it runs late"), "{size:?}: {drawn}");
        assert!(drawn.contains("Lighter"), "{drawn}");
        assert_eq!(drawn.contains("Fewer pictures"), whole, "{size:?}: {drawn}");
    }
}

#[test]
fn a_window_that_knows_nothing_of_late_effects_has_no_row_for_them() {
    for size in [(160, 48), (100, 30), (56, 20)] {
        let mut test = Test::new();
        test.cx = ViewCx::sized(size.0, size.1);
        test.effects();
        test.press(&["ctrl+e"]);
        test.send(Msg::Effects(super::effects::Msg::Late(1)));
        let rows = test.screen.effects.rows();
        let knob = |row: &_| matches!(row, super::effects::Row::Knob(0, _));
        let knob = rows.iter().position(knob).expect("a parameter's row");
        test.send(Msg::Effects(super::effects::Msg::Turn(knob, 0.5)));
        assert!(test.last_shown().effects.is_some());
        test.press(&["enter"]);
        let kept = test.screen.now.clone();
        assert_eq!(test.asked(), [Ask::Keep(kept)], "nothing is told");

        let mut test = Test::new();
        test.cx = ViewCx::sized(size.0, size.1);
        test.effects();
        test.press(&["ctrl+e"]);
        let drawn = test.drawn(size);
        assert!(drawn.contains("Moves"), "{size:?}: {drawn}");
        assert!(!drawn.contains("runs late"), "{size:?}: {drawn}");
    }
}

#[test]
fn an_older_server_says_so_and_what_it_can_do_stays() {
    use super::server::{RESTART, RESTART_WITH_TABS, Server};
    for size in [(160, 48), (100, 30), (56, 20)] {
        let older = |server| {
            let mut test = Test::new();
            test.cx = ViewCx::sized(size.0, size.1);
            test.screen.server = server;
            test
        };
        let says = |test: Test, older: bool| {
            let drawn = test.drawn(size);
            let sentence = drawn.contains("server is older");
            assert_eq!(sentence, older, "{size:?}: {drawn}");
            assert!(!drawn.contains("cannot draw"), "{size:?}: {drawn}");
            assert!(!drawn.contains("Panes use the theme"), "{size:?}: {drawn}");
        };
        for server in [Server::Themes, Server::Borders] {
            says(older(server), false);
            let mut test = older(server);
            test.press(&["tab"]);
            assert_eq!(test.asked(), [], "it cannot say what the window draws");
            says(test, true);
            for restart in [RESTART, RESTART_WITH_TABS] {
                let mut test = older(server);
                test.screen.restart = restart;
                test.press(&["tab"]);
                let with_tabs = restart == RESTART_WITH_TABS;
                assert_eq!(test.drawn(size).contains("your tabs"), with_tabs);
            }
            let mut test = older(server);
            test.press(&["tab", "tab"]);
            assert_eq!(test.screen.section, Section::Borders);
            says(test, !server.has_borders());

            // Themes are tried and kept, and nothing is asked that it does not know.
            let mut test = older(server);
            test.press(&["home", "right"]);
            let shown = test.last_shown();
            assert_eq!(shown.changes.panes, None);
            test.press(&["ctrl+b"]);
            let notice = test.screen.notice.clone().expect("a notice");
            assert!(notice.0.contains("older") && notice.1);
            assert_eq!(test.asked(), []);
            test.press(&["ctrl+e"]);
            assert_eq!(test.screen.editor.is_some(), server.has_borders());
        }
        let mut test = older(Server::Themes);
        test.screen.take(offer(some_themes()), true);
        test.press(&["home"]);
        assert_eq!(test.screen.notice, None, "it makes room for the keys");
        test.screen.take(offer(some_themes()), true);
        assert!(test.drawn(size).contains("More themes"), "{size:?}");
        let mut test = older(Server::Themes);
        test.press(&["tab", "tab", "down", "right", "delete", "ctrl+f", "ctrl+x"]);
        assert_eq!(test.asked(), [], "no borders to change");
    }
}

#[test]
fn a_search_belongs_to_its_section() {
    let mut test = Test::new();
    test.effects();
    test.press(&["g", "r", "e", "e", "n"]);
    assert_eq!(test.screen.section, Section::Effects);
    assert_eq!(test.screen.effect_cards(), [3]);
    assert_eq!(test.asked(), [], "searching changes nothing");
    test.press(&["down"]);
    assert!(test.last_shown().effects.is_some());
    test.press(&["tab", "tab"]);
    assert_eq!(test.screen.themes().len(), 6);
}

#[test]
fn a_command_names_a_section() {
    let section = |argument: &str| section_named(&[argument.to_owned()]);
    assert_eq!(section("effects"), Some(Section::Effects));
    assert_eq!(section("borders"), Some(Section::Borders));
    assert_eq!(section_named(&[]), None);
}

#[test]
fn a_kept_look_says_its_effects_and_where_they_are() {
    use bmux_shaders_plugin_api::shaders_chosen_v1::ChosenShader;
    use bmux_shaders_plugin_api::shaders_theme_v1::ThemeShader;
    let shader = |name: &str, enabled| ChosenShader {
        shader: ThemeShader {
            shader: name.to_owned(),
            ..ThemeShader::default()
        },
        enabled,
    };
    let look = |stack, window_only| Look {
        effects: Some(Chosen {
            on: true,
            stack,
            chosen_at: 0,
        }),
        window_only,
        ..Look::default()
    };
    assert_eq!(kept_note(&Look::default()), None);
    assert_eq!(
        kept_note(&look(Vec::new(), true)).as_deref(),
        Some("no effects, only this window")
    );
    let two = vec![shader("crt", true), shader("bloom", false)];
    assert_eq!(kept_note(&look(two, false)).as_deref(), Some("with CRT"));
}
