use bmux_marketplace_plugin_api::marketplace_types::{
    InstalledPlugin, InstalledVersion, Listing, Repository,
};
use bmux_plugin::{AttachInputModifiers, RenderLayerItem, RenderOp};
use bmux_plugin_ui::{Effects, PluginUi as _, UiRuntime, ViewCx};

use super::look::width;
use super::screen::*;
use super::*;

const NONE: AttachInputModifiers = AttachInputModifiers {
    shift: false,
    alt: false,
    control: false,
    super_key: false,
    hyper: false,
    meta: false,
};

fn offer(name: &str, change: impl FnOnce(&mut Listing)) -> Listing {
    let mut listing = Listing {
        plugin_id: format!("bmux.{}", name.to_lowercase()),
        version: "2.0.0".to_owned(),
        name: format!("bmux {name}"),
        description: format!("What {name} does, said in a sentence that is not that short"),
        publisher: "bmux".to_owned(),
        repository: "official".to_owned(),
        repository_name: "bmux plugins".to_owned(),
        third_party: false,
        featured: false,
        capabilities: vec!["bmux.tabs.read".to_owned()],
        optional_capabilities: Vec::new(),
        dependencies: Vec::new(),
        live_reload: true,
        parts: vec![Part::Server, Part::Client],
        download_bytes: Some(1_200_000),
        unavailable: None,
        versions: vec!["2.0.0".to_owned()],
        installed: None,
        update_available: false,
        bundled: false,
    };
    change(&mut listing);
    listing
}

fn installed(listing: &mut Listing, version: &str) {
    listing.installed = Some(InstalledVersion {
        version: version.to_owned(),
        repository: Some("official".to_owned()),
        compatible: None,
    });
    listing.update_available = version != listing.version;
}

fn here(name: &str, repository: Option<&str>) -> InstalledPlugin {
    InstalledPlugin {
        id: format!("bmux.{}", name.to_lowercase()),
        version: Some("1.0.0".to_owned()),
        previous: Some("0.9.0".to_owned()),
        repository: repository.map(str::to_owned),
        repository_name: None,
        parts: vec![Part::Server],
        running: None,
        problem: None,
    }
}

fn data() -> Data {
    Data {
        machine: "studio".to_owned(),
        plugins: vec![
            offer("Broadcast", |_| {}),
            offer("Agents", |_| {}),
            offer("Tabs", |plugin| plugin.bundled = true),
            offer("Snapshot", |plugin| plugin.featured = true),
            offer("Clipboard", |plugin| plugin.featured = true),
            offer("Finder", |plugin| installed(plugin, "1.0.0")),
            offer("Windows", |plugin| {
                plugin.unavailable = Some("there is no build for this system".to_owned());
            }),
        ],
        installed: vec![here("Finder", Some("official")), here("Homemade", None)],
        repositories: vec![Repository {
            id: "official".to_owned(),
            location: "github:BSteffaniak/bmux".to_owned(),
            name: Some("bmux plugins".to_owned()),
            description: Some("Plugins of bmux itself".to_owned()),
            revision: Some(1),
            expires_at: None,
            fingerprint: Some("a60e-b6b0".to_owned()),
            third_party: false,
            key_change: None,
            problem: None,
        }],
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
        screen.open = true;
        screen.show(data());
        Self {
            screen,
            asked,
            cx: ViewCx::sized(120, 38),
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

    fn asked(&mut self) -> Option<Ask> {
        self.asked.try_recv().ok()
    }

    fn rows(&self) -> Vec<String> {
        let shown = |row| match row {
            Row::Heading(text) => text,
            Row::Item(Item::Plugin { id, .. }) => id.trim_start_matches("bmux.").to_owned(),
            Row::Item(item) => format!("{item:?}"),
        };
        self.screen.rows().into_iter().map(shown).collect()
    }

    fn at(&self) -> String {
        match self.screen.at() {
            Some(Item::Plugin { id, .. }) => id.trim_start_matches("bmux.").to_owned(),
            item => format!("{item:?}"),
        }
    }
}

/// The cells `screen` draws, checked to be inside its surface.
fn drawn(screen: Screen, cx: ViewCx) -> Vec<String> {
    let target = PluginSurfaceTarget::Layout(PluginLayoutId::new("test", "screen"));
    let mut ui = UiRuntime::new(screen, Mount::new("test", "marketplace", target));
    let _ = ui.resize(cx.width, cx.height);
    let surfaces = ui.whole_surfaces();
    let surface = surfaces
        .iter()
        .find(|surface| surface.modal)
        .expect("the screen is a modal surface");
    let frame = view::Frame::of(&cx);
    let (columns, rows) = (usize::from(frame.w), usize::from(frame.h));
    let mut cells = vec![vec![' '; columns]; rows];
    for item in &surface.items {
        if let RenderLayerItem::Op(RenderOp::TextRun { x, y, text, .. }) = &item.item {
            assert!(
                usize::from(*x) + usize::from(width(text)) <= columns,
                "{text}"
            );
            for (offset, letter) in text.chars().enumerate() {
                cells[usize::from(*y)][usize::from(*x) + offset] = letter;
            }
        }
    }
    cells.into_iter().map(String::from_iter).collect()
}

#[test]
fn the_list_starts_with_what_is_featured() {
    let mut test = Test::new();
    assert_eq!(
        test.rows(),
        [
            "Featured",
            "Featured",
            "clipboard",
            "snapshot",
            "All plugins",
            "agents",
            "broadcast",
            "finder",
            "windows",
            "Part of bmux",
            "tabs"
        ]
    );
    assert_eq!(test.at(), "clipboard");
    test.press(&["tab"]);
    let own = ["Added by you", "finder", "Unlisted(\"bmux.homemade\")"];
    assert_eq!(test.rows()[..3], own);
    test.press(&["tab"]);
    assert_eq!(test.rows(), ["finder"]);
    test.press(&["backtab", "backtab"]);
    assert_eq!(test.screen.tab, Tab::Discover);
}

#[test]
fn a_search_finds_names_first_and_outlives_a_change() {
    let mut test = Test::new();
    test.press(&["f", "i"]);
    assert_eq!(test.rows(), ["finder"]);
    test.press(&["backspace", "backspace", "a", "g"]);
    assert_eq!(test.at(), "agents");
    test.press(&["backspace", "down", "down"]);
    let (rows, at) = (test.rows(), test.at());
    assert_ne!(at, "agents");
    // Something was installed: the list is read again.
    test.screen.show(data());
    assert_eq!((test.rows(), test.at()), (rows, at));
    test.press(&["esc"]);
    assert!(test.screen.search.is_empty() && test.screen.open);
    test.press(&["esc"]);
    assert!(!test.screen.open);
}

#[test]
fn several_plugins_are_installed_together() {
    let mut test = Test::new();
    // Clipboard, Snapshot, and the update of Finder.
    test.press(&[" ", "down", " ", "end", " ", "up", " ", "up", " "]);
    assert_eq!(test.screen.marked.len(), 3, "neither Tabs nor Windows");
    test.press(&["enter"]);
    let Some(Ask::Install(requests)) = test.asked() else {
        panic!("nothing was asked");
    };
    let ids = requests
        .iter()
        .map(|request| request.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["bmux.clipboard", "bmux.finder", "bmux.snapshot"]);
    assert!(requests.iter().all(|request| !request.change_origin));

    // One change at a time.
    test.screen.work = Some(Progress::default());
    test.press(&["enter"]);
    assert_eq!(test.asked(), None);
    assert!(test.screen.notice.is_some());

    test.press(&["esc"]);
    assert!(test.screen.marked.is_empty() && test.screen.open);
}

#[test]
fn one_offer_is_enough_when_the_others_are_no_use() {
    let mut test = Test::new();
    let elsewhere = |mut listing: Listing| {
        listing.repository = "elsewhere".to_owned();
        listing.featured = false;
        listing
    };
    let mut data = data();
    data.plugins.extend([
        // Of use where the official one is not.
        elsewhere(offer("Windows", |_| {})),
        elsewhere(offer("Tabs", |plugin| plugin.bundled = true)),
        elsewhere(offer("Finder", |plugin| {
            plugin.unavailable = Some("no build".to_owned());
        })),
        // A choice.
        elsewhere(offer("Agents", |_| {})),
    ]);
    test.screen.show(data);
    let rows = test.rows();
    for (name, times) in [("windows", 1), ("tabs", 1), ("finder", 1), ("agents", 2)] {
        assert_eq!(
            rows.iter().filter(|row| *row == name).count(),
            times,
            "{name}"
        );
    }
    let windows = Item::Plugin {
        id: "bmux.windows".to_owned(),
        repository: "elsewhere".to_owned(),
    };
    assert!(test.screen.rows().contains(&Row::Item(windows)));
}

#[test]
fn a_link_is_offered_to_install_from() {
    for (typed, link) in [
        ("github:me/cool", "github:me/cool"),
        ("github.com/me/Cool", "https://github.com/me/Cool"),
        ("https://example.org/cool.so", "https://example.org/cool.so"),
        ("/plugins/cool.so", "/plugins/cool.so"),
    ] {
        let mut test = Test::new();
        test.send(Msg::Paste(typed.to_owned()));
        assert_eq!(test.rows().len(), 1, "{typed}");
        test.press(&["enter"]);
        assert_eq!(test.asked(), Some(Ask::Link(Some(link.to_owned()))));
    }
    let mut test = Test::new();
    test.send(Msg::Paste("https://".to_owned()));
    assert_eq!(test.rows(), Vec::<String>::new());
    let control = AttachInputModifiers {
        control: true,
        ..NONE
    };
    test.send(Msg::Key("l".to_owned(), control));
    assert_eq!(test.asked(), Some(Ask::Link(None)));
}

#[test]
fn another_version_can_be_picked() {
    let mut test = Test::new();
    let mut data = data();
    for plugin in &mut data.plugins {
        plugin.versions.push("1.5.0".to_owned());
    }
    test.screen.show(data);
    let control = AttachInputModifiers {
        control: true,
        ..NONE
    };
    test.send(Msg::Key("t".to_owned(), control));
    let Some(Ask::PickVersion { plugin, versions }) = test.asked() else {
        panic!("nothing was asked");
    };
    assert_eq!(plugin.id, "bmux.clipboard");
    assert_eq!(versions, ["2.0.0", "1.5.0"]);
}

#[test]
fn nothing_is_asked_of_a_bundled_plugin() {
    let mut test = Test::new();
    test.press(&["end"]);
    assert_eq!(test.at(), "tabs");
    test.press(&["enter", "delete"]);
    assert_eq!(test.asked(), None);
    test.press(&["f", "i", "n", "delete"]);
    assert_eq!(test.asked(), Some(Ask::Remove("bmux.finder".to_owned())));
}

/// Long enough that the next key was not held down.
fn pause() {
    const PAUSE: Duration = Duration::from_millis(450);
    #[cfg(not(feature = "simulator"))]
    std::thread::sleep(PAUSE);
    // Nobody else moves a simulated clock here.
    #[cfg(feature = "simulator")]
    {
        let end = switchy_time::Instant::now() + PAUSE;
        while switchy_time::Instant::now() < end {
            let _ = switchy_time::simulator::next_step();
        }
    }
}

#[switchy_async::test]
async fn a_held_key_does_not_confirm() {
    let mut test = Test::new();
    let ask = || Dialog::new("Install?", vec![Line::Text("It is code".to_owned())]).asking("Yes");
    let mut answer = test.screen.ask(ask());
    test.press(&["enter"; 20]);
    assert!(answer.try_recv().is_err());
    assert!(test.screen.dialog.is_some());
    pause();
    test.press(&["enter"]);
    assert_eq!(answer.await.ok(), Some(Answer::Yes));
    assert!(test.screen.dialog.is_none());

    // One to be careful with is left by Enter.
    let answer = test.screen.ask(ask().careful());
    pause();
    test.press(&["enter"]);
    assert!(answer.await.is_err());

    // Closing the screen is a no.
    let answer = test.screen.ask(ask());
    test.send(Msg::Close);
    assert!(answer.await.is_err());
}

#[switchy_async::test]
async fn text_is_typed_and_pasted_into_a_dialog() {
    let mut test = Test::new();
    let answer = test.screen.ask(
        Dialog::new("Add", Vec::new())
            .asking("Look")
            .input("Its address"),
    );
    test.press(&["enter"]);
    assert!(test.screen.dialog.is_some(), "there is nothing to look at");
    test.send(Msg::Paste("ithub:me/it\nrm -rf".to_owned()));
    test.press(&["home", "g", "end", "s", "enter"]);
    let text = Answer::Text("github:me/its".to_owned());
    assert_eq!(answer.await.ok(), Some(text));
    assert!(test.screen.search.is_empty());
}

#[test]
fn it_draws_at_any_size() {
    for (columns, rows) in [
        (200, 60),
        (120, 38),
        (104, 30),
        (88, 24),
        (80, 23),
        (44, 14),
        (32, 10),
    ] {
        for tab in 0..4 {
            for state in 0..4 {
                let mut test = Test::new();
                test.cx = ViewCx::sized(columns, rows);
                test.press(&vec!["tab"; tab]);
                test.screen.reading = state == 1;
                if state == 2 {
                    let lines = vec![Line::Text("a few words ".repeat(200))];
                    drop(
                        test.screen
                            .ask(Dialog::new("Install?", lines).asking("Install")),
                    );
                    test.press(&["pagedown"; 40]);
                }
                if state == 3 {
                    test.screen.work = Some(Progress {
                        activity: "Downloading".to_owned(),
                        downloaded: 600_000,
                        download_bytes: 1_200_000,
                    });
                }
                let screen = drawn(test.screen, test.cx).join("\n");
                assert!(screen.contains("Plugins"), "{columns}x{rows}\n{screen}");
                if state == 2 {
                    assert!(screen.contains("Cancel"), "{columns}x{rows}\n{screen}");
                }
                if state == 3 && columns >= 80 {
                    assert!(screen.contains("600.0 kB of 1.2 MB"), "{screen}");
                }
            }
        }
    }
}

#[test]
fn the_last_plugin_can_be_scrolled_to() {
    let mut test = Test::new();
    test.cx = ViewCx::sized(80, 23);
    let plugins = (0..60).map(|index| offer(&format!("Plugin{index:02}"), |_| {}));
    test.screen.show(Data {
        plugins: plugins.collect(),
        ..data()
    });
    test.press(&["end"]);
    test.screen.marked.clear();
    let cx = test.cx;
    let shown = drawn(test.screen, cx).join("\n");
    assert!(
        shown.contains("Plugin59") && shown.contains("What Plugin59"),
        "{shown}"
    );
}
