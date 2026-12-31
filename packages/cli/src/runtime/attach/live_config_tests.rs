//! Attachments that follow their configuration files, over the scripted server of
//! [`super`].
use super::super::super::live_config::{AttachConfig, Files};
use super::*;

/// The newest warnings of this process, for a wait that hangs.
static WARNINGS: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// A line of the log for [`WARNINGS`].
struct KeepWarnings;

impl switchy_log::fmt::MakeWriter for KeepWarnings {
    fn write_record(&self, record: &[u8]) -> io::Result<()> {
        let mut warnings = WARNINGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if warnings.len() == 100 {
            warnings.pop_front();
        }
        warnings.push_back(String::from_utf8_lossy(record).into_owned());
        drop(warnings);
        Ok(())
    }
}

/// A wait of this test that hangs shows the newest warnings. Threads that no scope of the test
/// reaches log them too, so they are the whole process's: under `cargo test` also other tests'.
fn describe_warnings_when_hung() {
    thread_local!(static DESCRIBED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if DESCRIBED.replace(true) {
        return;
    }
    let _ = switchy_log::set_global_default(switchy_log::registry::Registry::new(
        switchy_log::filter::Filter::new("warn"),
        vec![Box::new(switchy_log::fmt::FmtLayer::new(KeepWarnings))],
    ));
    bmux_test_support::wait::describe_hangs(|| {
        let lines = WARNINGS
            .try_lock()
            .ok()?
            .iter()
            .map(String::as_str)
            .collect::<String>();
        Some(format!("the newest warnings, of any test:\n{lines}"))
    });
}

/// A terminal that notes when it takes and releases the mouse.
struct MouseTerminal {
    inner: HeadlessAttachTerminal,
    mouse: Arc<Mutex<Vec<bool>>>,
}

impl Write for MouseTerminal {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl AttachTerminal for MouseTerminal {
    fn geometry(&self) -> TerminalGeometry {
        self.inner.geometry()
    }

    fn enter_attach_mode(&mut self, kitty: bool, mouse: bool, paste: bool) -> Result<bool> {
        self.mouse.lock().unwrap().push(mouse);
        self.inner.enter_attach_mode(kitty, mouse, paste)
    }

    fn set_mouse_capture(&mut self, enabled: bool) -> Result<()> {
        self.mouse.lock().unwrap().push(enabled);
        Ok(())
    }

    fn next_event(&mut self) -> AttachTerminalEventFuture<'_> {
        self.inner.next_event()
    }

    fn observe_scrollback(&self, active: bool) {
        self.inner.observe_scrollback(active);
    }

    fn restore_after_attach_ui(&mut self) -> Result<()> {
        self.inner.restore_after_attach_ui()
    }

    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    fn detect_image_capabilities(&mut self) -> bmux_image::host_caps::HostImageCapabilities {
        self.inner.detect_image_capabilities()
    }
}

struct Attached {
    server: FakeAttachServer,
    handle: HeadlessAttachTerminalHandle,
    mouse: Arc<Mutex<Vec<bool>>>,
    attach: switchy_async::task::JoinHandle<Result<AttachRunOutcome>>,
}

impl Attached {
    /// Attach with the configuration files of the runtime at `paths`.
    async fn start(paths: &ConfigPaths) -> Self {
        let (client, server) = FakeAttachServer::connect(FakeSession::Present).await;
        let detached = Ok::<u8, attach_terminal_commands::AttachCommandError>(1);
        server.answer(
            "detach",
            FakeAnswer::Reply(bmux_plugin_sdk::encode_service_message(&detached).unwrap()),
        );
        let (inner, handle) = HeadlessAttachTerminal::new(100, 24);
        let mouse = Arc::<Mutex<Vec<bool>>>::default();
        let mut terminal = MouseTerminal {
            inner,
            mouse: Arc::clone(&mouse),
        };
        let scope = NativeAttachScope {
            config_paths: Some(paths.clone()),
            ..NativeAttachScope::default()
        };
        let attach = switchy_async::task::spawn(within_native_attach(scope, async move {
            run_session_attach_with_terminal_reconnecting(
                client,
                Some(&FAKE_SESSION.to_string()),
                None,
                false,
                None,
                &mut terminal,
                None,
                None,
                None,
                None,
            )
            .await
        }));
        eventually("the first hydrate", || {
            server.served("attach-snapshot-state") > 0
        })
        .await;
        Self {
            server,
            handle,
            mouse,
            attach,
        }
    }

    fn shows(&self, text: &str) -> bool {
        self.handle.output_screen_text(100, 24).contains(text)
    }

    /// Press a key that only the configuration file binds, to `detach`.
    async fn detach(self, key: char) {
        self.handle
            .send_event(Event::Key(KeyEvent::new(
                KeyCode::Char(key),
                KeyModifiers::ALT,
            )))
            .unwrap();
        let outcome = switchy_async::time::timeout(HANG_GUARD, self.attach)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{key} does not detach; the server saw {:?}; the screen shows\n{}",
                    self.server.operations.lock().unwrap(),
                    self.handle.output_screen_text(100, 24)
                )
            })
            .unwrap()
            .expect("a clean exit");
        assert_eq!(outcome.exit_reason, AttachExitReason::Detached);
    }
}

fn runtime_paths(root: &std::path::Path) -> ConfigPaths {
    describe_warnings_when_hung();
    let paths = ConfigPaths::new(
        root.join("config"),
        root.join("runtime"),
        root.join("data"),
        root.join("state"),
    );
    switchy_fs::sync::create_dir_all(&paths.config_dir).unwrap();
    paths
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_clients_follow_the_saved_configuration() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = runtime_paths(root.path());
    let save = |text: &str| switchy_fs::sync::write(paths.config_file(), text).unwrap();
    // The file does not exist yet when they attach.
    let (first, second) = (Attached::start(&paths).await, Attached::start(&paths).await);
    let all = |condition: &dyn Fn(&Attached) -> bool| condition(&first) && condition(&second);
    eventually("the mouse taken", || {
        all(&|client| *client.mouse.lock().unwrap() == [true])
    })
    .await;

    let good = "[behavior.mouse]\nenabled = false\n[keybindings.global]\n\"alt+z\" = \"detach\"\n";
    save(good);
    eventually("the mouse given back", || {
        all(&|client| *client.mouse.lock().unwrap() == [true, false])
    })
    .await;

    // A mistake is shown with its place and without its value, and changes nothing.
    save(&good.replace("detach", "no-such-secret"));
    eventually("the mistake", || {
        all(&|client| client.shows("config not applied: bmux.toml:4:1: keybindings.global"))
    })
    .await;
    assert!(!first.shows("secret"));
    first.detach('z').await;

    save(&format!("{good}\n[behavior]\nkitty_keyboard = false\n"));
    eventually("what needs a restart", || {
        second.shows("behavior.kitty_keyboard: takes effect after a restart")
    })
    .await;
    save(&good.replace("alt+z", "alt+y").replace("false", "true"));
    eventually("the mouse taken again", || {
        *second.mouse.lock().unwrap() == [true, false, true]
    })
    .await;
    second.detach('y').await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn scrollback_freezes_once_the_changed_configuration_says_so() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = runtime_paths(root.path());
    let client = Attached::start(&paths).await;
    let frozen = "[behavior]\nkitty_keyboard = false\nscrollback.mode = \"frozen\"\n";
    switchy_fs::sync::write(paths.config_file(), frozen).unwrap();
    // This is told once the whole change is taken over.
    eventually("what needs a restart", || {
        client.shows("behavior.kitty_keyboard: takes effect after a restart")
    })
    .await;
    scroll_into_a_capture(&client.server, &client.handle).await;
    client.attach.abort();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_settings_are_asked_for_once_more_after_a_passing_error() {
    use bmux_plugin_sdk::host_points::host_plugins_events::{self, PluginSet};
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = runtime_paths(root.path());
    let client = Attached::start(&paths).await;
    client.server.answer("refused", FakeAnswer::Unavailable);
    let set = PluginSet {
        revision: 1,
        plugins: Vec::new(),
    };
    let kind = host_plugins_events::STATE_KIND;
    let payload = serde_json::to_vec(&set).unwrap();
    client.server.publish(kind.as_str(), payload).await;
    let asked = || client.server.served("refused");
    eventually("the second question", || asked() == 2).await;
    // The second error is not asked about again.
    switchy_async::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(asked(), 2);
    client.attach.abort();
}

#[test]
fn copies_go_where_the_changed_configuration_says() {
    use super::super::super::terminal_copy::{CopiedTo, CopyPlace, TerminalCopies};
    let mut state = super::super::tests::attach_view_state_with_scrollback_fixture();
    let mut config = BmuxConfig::default();
    state.terminal_copies = TerminalCopies::new(
        config.clipboard.copy_to_terminal,
        Some(CopyPlace::default()),
    );
    let alerts = std::sync::RwLock::default();
    for (setting, goes_to) in [
        (
            bmux_config::ClipboardCopyToTerminal::Always,
            CopiedTo::Terminal,
        ),
        (
            bmux_config::ClipboardCopyToTerminal::Never,
            CopiedTo::Clipboard,
        ),
    ] {
        config.clipboard.copy_to_terminal = setting;
        apply_view_settings(&config, &mut state, &alerts);
        let copied = state.terminal_copies.copy("text", |_| Ok(()));
        assert_eq!(copied.unwrap(), goes_to, "{setting:?}");
    }
}

#[test]
fn only_a_configuration_from_the_files_follows_them() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = runtime_paths(root.path());
    switchy_fs::sync::write(paths.config_file(), "[general]\nmouse_support = true\n").unwrap();
    let mut selected = BmuxConfig::load_isolated_with_paths_and_overrides(
        &paths,
        &bmux_config::ConfigLoadOverrides::default(),
    )
    .unwrap();
    let follows = |selected: &BmuxConfig| {
        AttachConfig::follow(Files::isolated(&paths), Some(selected.clone()))
            .unwrap()
            .is_watching()
    };
    assert!(follows(&selected));
    selected.multi_client.default_follow_mode ^= true;
    assert!(!follows(&selected));
}

#[test]
fn a_selected_slot_is_followed_with_the_layers_around_it() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = runtime_paths(&root.path().join("slot"));
    let base = root.path().join("base.toml");
    switchy_fs::sync::write(&base, "[behavior.mouse]\nenabled = false\n").unwrap();
    switchy_fs::sync::write(paths.config_file(), "[behavior]\nkitty_keyboard = false\n").unwrap();
    let overrides = bmux_config::ConfigLoadOverrides::default().with_base_config_path(Some(base));
    let follows = |active: &ConfigPaths, selected: BmuxConfig| {
        let active = crate::runtime::slot::ActiveConfig {
            paths: active.clone(),
            overrides: overrides.clone(),
        };
        AttachConfig::follow(Files::of_runtime_in(active, &paths), Some(selected))
            .unwrap()
            .is_watching()
    };
    let slot = BmuxConfig::load_with_paths_and_overrides(&paths, &overrides).unwrap();
    assert!(!slot.behavior.mouse.enabled && !slot.behavior.kitty_keyboard);
    assert!(follows(&paths, slot.clone()));
    // Another runtime has only its own files.
    let elsewhere = runtime_paths(&root.path().join("elsewhere"));
    assert!(!follows(&elsewhere, slot));
    let alone = BmuxConfig::load_isolated_with_paths_and_overrides(
        &paths,
        &bmux_config::ConfigLoadOverrides::default(),
    );
    assert!(follows(&elsewhere, alone.unwrap()));
}

/// Press the key that the configuration binds to selecting a profile.
fn press_alt(client: &Attached, key: char) {
    client
        .handle
        .send_event(Event::Key(KeyEvent::new(
            KeyCode::Char(key),
            KeyModifiers::ALT,
        )))
        .unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_profile_selected_in_one_client_reaches_the_terminal_of_both() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = runtime_paths(root.path());
    let text = r#"
[composition]
active_profile = "one"
layer_order = ["defaults", "config", "profile:active"]
[composition.profiles.one.patch.general]
server_timeout = 1234
[composition.profiles.two.patch]
behavior.mouse.enabled = false
keybindings.global."alt+z" = "detach"
[composition.profiles.broken.patch]
keybindings.global."alt+z" = "no-such-secret"
[keybindings.global]
"alt+t" = "switch_profile two"
"alt+b" = "switch_profile broken"
"alt+n" = "switch_profile none"
"#;
    switchy_fs::sync::write(paths.config_file(), text).unwrap();
    let (first, second) = (Attached::start(&paths).await, Attached::start(&paths).await);

    // One that cannot be used is taken back, and changes nothing.
    for (key, reason) in [
        ('b', "profile switch failed: bmux.toml:12:"),
        (
            'n',
            "profile switch failed: bmux.toml:3:1: composition.active_profile",
        ),
    ] {
        press_alt(&first, key);
        eventually("the refused profile", || first.shows(reason)).await;
        assert!(!first.shows("secret"));
        assert_eq!(
            switchy_fs::sync::read_to_string(paths.config_file()).unwrap(),
            text
        );
    }
    assert_eq!(*first.mouse.lock().unwrap(), [true]);

    // The outcome of one is not taken for that of the next.
    press_alt(&first, 'b');
    press_alt(&first, 't');
    // With what the change of profile brings, which would hide it if it came by itself.
    eventually("the profile", || {
        first.shows("active profile: two; general.server_timeout: takes effect after a restart")
    })
    .await;
    eventually("the mouse given back", || {
        [&first, &second]
            .iter()
            .all(|client| *client.mouse.lock().unwrap() == [true, false])
    })
    .await;
    let saved = switchy_fs::sync::read_to_string(paths.config_file()).unwrap();
    assert!(saved.contains("active_profile = \"two\""), "{saved}");
    first.detach('z').await;
    second.detach('z').await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_says_which_setting_it_started_without() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = runtime_paths(root.path());
    let wrong = "[keybindings.global]\n\"alt+q\" = \"no-such-secret\"\n";
    switchy_fs::sync::write(paths.config_file(), wrong).unwrap();
    let client = Attached::start(&paths).await;
    eventually("what is wrong", || {
        client.shows("started without a wrong setting: bmux.toml:2:1: keybindings.global")
    })
    .await;
    // It is in the way of nothing else.
    let more = format!("{wrong}\"alt+z\" = \"detach\"\n[behavior.mouse]\nenabled = false\n");
    switchy_fs::sync::write(paths.config_file(), more).unwrap();
    eventually("the mouse given back", || {
        *client.mouse.lock().unwrap() == [true, false]
    })
    .await;
    client.detach('z').await;
}
