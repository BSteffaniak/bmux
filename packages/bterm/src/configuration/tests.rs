use super::*;
use bmux_config::ConfigDocument;

fn family(path: &str, value: &str) -> ConfigFamily {
    ConfigFamily {
        documents: vec![ConfigDocument {
            source: ConfigSource {
                path: PathBuf::from(path),
                required: true,
            },
            value: Some(bmux_toml::from_str(value).unwrap()),
            local: false,
            inline_origin: None,
        }],
    }
}

fn inputs() -> ConfigInputs {
    ConfigOptions {
        policy: SourcePolicy::Explicit,
        ..ConfigOptions::default()
    }
    .capture_selected(
        BtermPaths::from_root(PathBuf::from("/bterm-unit")).unwrap(),
        PathBuf::from("/captured-cwd"),
    )
    .unwrap()
}

#[test]
fn captured_shell_is_pinned_in_config_snapshot_and_runtime_identity() {
    let mut input = inputs();
    input
        .environment
        .insert("SHELL".to_owned(), OsString::from("/captured/shell-a"));
    let first = input.resolve().unwrap();
    assert_eq!(
        first.bmux.general.default_shell.as_deref(),
        Some("/captured/shell-a")
    );
    let snapshot: bmux_toml::Value = bmux_toml::from_str(&first.bmux_toml).unwrap();
    assert_eq!(
        snapshot["general"]["default_shell"].as_str(),
        Some("/captured/shell-a")
    );
    // Resolution always uses the saved capture, not the caller's live SHELL.
    assert_eq!(
        first.runtime_configuration_id,
        input.resolve().unwrap().runtime_configuration_id
    );
    input
        .environment
        .insert("SHELL".to_owned(), OsString::from("/captured/shell-b"));
    let second = input.resolve().unwrap();
    assert_ne!(
        first.runtime_configuration_id,
        second.runtime_configuration_id
    );
    assert_ne!(first.generation, second.generation);
    let snapshot: bmux_toml::Value = bmux_toml::from_str(&second.bmux_toml).unwrap();
    assert_eq!(
        snapshot["general"]["default_shell"].as_str(),
        Some("/captured/shell-b")
    );
}

#[test]
fn configured_shell_takes_precedence_over_captured_environment() {
    let mut input = inputs();
    input.bterm = family(
        "/bterm.toml",
        "[general]\ndefault_shell = '/configured/shell'\n",
    );
    input
        .environment
        .insert("SHELL".to_owned(), OsString::from("/captured/shell-a"));
    let first = input.resolve().unwrap();
    input
        .environment
        .insert("SHELL".to_owned(), OsString::from("/captured/shell-b"));
    let second = input.resolve().unwrap();
    assert_eq!(
        first.bmux.general.default_shell.as_deref(),
        Some("/configured/shell")
    );
    assert_eq!(first.bmux_toml, second.bmux_toml);
    assert_eq!(
        first.runtime_configuration_id,
        second.runtime_configuration_id
    );
    let snapshot: bmux_toml::Value = bmux_toml::from_str(&first.bmux_toml).unwrap();
    assert_eq!(
        snapshot["general"]["default_shell"].as_str(),
        Some("/configured/shell")
    );
}

#[test]
fn blank_shells_use_captured_environment_then_platform_fallback() {
    let fallback = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
    let mut input = inputs();
    for configured in ["", "[general]\ndefault_shell = '   '\n"] {
        input.bterm = family("/bterm.toml", configured);
        for captured in [None, Some(""), Some("   ")] {
            input.environment.remove("SHELL");
            if let Some(shell) = captured {
                input
                    .environment
                    .insert("SHELL".to_owned(), OsString::from(shell));
            }
            let resolved = input.resolve().unwrap();
            assert_eq!(
                resolved.bmux.general.default_shell.as_deref(),
                Some(fallback)
            );
            let snapshot: bmux_toml::Value = bmux_toml::from_str(&resolved.bmux_toml).unwrap();
            assert_eq!(
                snapshot["general"]["default_shell"].as_str(),
                Some(fallback)
            );
        }
        input
            .environment
            .insert("SHELL".to_owned(), OsString::from("/captured/shell"));
        assert_eq!(
            input
                .resolve()
                .unwrap()
                .bmux
                .general
                .default_shell
                .as_deref(),
            Some("/captured/shell")
        );
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_captured_shell_uses_platform_fallback() {
    use std::os::unix::ffi::OsStringExt as _;
    let mut input = inputs();
    input
        .environment
        .insert("SHELL".to_owned(), OsString::from_vec(vec![0xff]));
    assert_eq!(
        input
            .resolve()
            .unwrap()
            .bmux
            .general
            .default_shell
            .as_deref(),
        Some("/bin/sh")
    );
}

#[test]
fn companion_idle_policy_defaults_and_zero_disables() {
    let mut input = inputs();
    let default = input.resolve().unwrap();
    assert_eq!(default.native.companion.idle_after_seconds, 900);
    assert_eq!(
        NativeConfiguration::default().companion.idle_after_seconds,
        900
    );
    input.bterm = family("/bterm.toml", "[bterm.companion]\n");
    assert_eq!(
        input.resolve().unwrap().native.companion.idle_after_seconds,
        900
    );
    input.bterm = family("/bterm.toml", "[bterm.companion]\nidle_after_seconds = 0\n");
    let disabled = input.resolve().unwrap();
    assert_eq!(disabled.native.companion.idle_after_seconds, 0);
    assert_eq!(
        disabled.effective_json()["bterm"]["companion"]["idle_after_seconds"],
        0
    );
    assert!(!disabled.bmux_toml.contains("idle_after_seconds"));
}

#[test]
fn companion_policy_changes_runtime_identity_but_window_presentation_does_not() {
    let mut input = inputs();
    let default = input.resolve().unwrap();
    input.bterm = family(
        "/bterm.toml",
        "[bterm.companion]\nidle_after_seconds = 900\n",
    );
    let explicit_default = input.resolve().unwrap();
    assert_eq!(
        default.runtime_configuration_id,
        explicit_default.runtime_configuration_id
    );
    for seconds in [0, 1, 60, 901] {
        input.bterm = family(
            "/bterm.toml",
            &format!("[bterm.companion]\nidle_after_seconds = {seconds}\n"),
        );
        let configured = input.resolve().unwrap();
        assert_ne!(
            default.runtime_configuration_id,
            configured.runtime_configuration_id
        );
        assert_ne!(default.generation, configured.generation);
        input.bterm = family(
            "/bterm.toml",
            &format!(
                "[bterm.companion]\nidle_after_seconds = {seconds}\n[bterm.window]\ndecorations = false\n"
            ),
        );
        let undecorated = input.resolve().unwrap();
        assert_eq!(
            configured.runtime_configuration_id,
            undecorated.runtime_configuration_id
        );
        assert_eq!(configured.bmux_toml, undecorated.bmux_toml);
    }
}

#[test]
fn companion_policy_rejects_invalid_types_and_unknown_keys() {
    let mut input = inputs();
    for value in ["-1", "1.5", "true", "'900'", "[]", "{}"] {
        input.bterm = family(
            "/invalid.toml",
            &format!("[bterm.companion]\nidle_after_seconds = {value}\n"),
        );
        assert!(
            input.resolve().is_err(),
            "accepted invalid idle policy {value}"
        );
    }
    input.bterm = family(
        "/invalid.toml",
        "[bterm.companion]\nidle_after_second = 900\n",
    );
    assert!(input.resolve().is_err());
    input.bterm = family("/invalid.toml", "[bterm]\ncompanion = false\n");
    assert!(input.resolve().is_err());
}

#[test]
fn companion_policy_uses_bterm_family_not_host_bmux_native_settings() {
    let mut input = inputs();
    input.bterm = family(
        "/bterm.toml",
        "[bterm.companion]\nidle_after_seconds = 42\n",
    );
    input.bmux = family("/bmux.toml", "[bterm.companion]\nidle_after_seconds = 1\n");
    assert_eq!(
        input.resolve().unwrap().native.companion.idle_after_seconds,
        42
    );
}

#[test]
fn companion_policy_serializes_and_round_trips_as_u64() {
    let configured = NativeConfiguration {
        companion: CompanionConfiguration {
            idle_after_seconds: u64::MAX,
            remote_access: false,
            pairings: Pairings::Import,
        },
        ..NativeConfiguration::default()
    };
    let encoded = serde_json::to_value(&configured).unwrap();
    assert_eq!(
        encoded["companion"]["idle_after_seconds"].as_u64(),
        Some(u64::MAX)
    );
    assert_eq!(
        serde_json::from_value::<NativeConfiguration>(encoded).unwrap(),
        configured
    );
}

#[test]
fn runtime_configuration_excludes_presentation_and_source_provenance() {
    let mut input = inputs();
    input.bterm = family(
        "/first.toml",
        "[general]\nscrollback_limit = 111\n[bterm.window]\ndecorations = false\n",
    );
    let first = input.resolve().unwrap();
    input.bterm = family(
        "/second.toml",
        "[general]\nscrollback_limit = 111\n[bterm.window]\ndecorations = true\n",
    );
    let second = input.resolve().unwrap();
    assert_ne!(first.generation, second.generation);
    assert_eq!(
        first.runtime_configuration_id,
        second.runtime_configuration_id
    );
    input.bterm = family("/second.toml", "[general]\nscrollback_limit = 222\n");
    assert_ne!(
        first.runtime_configuration_id,
        input.resolve().unwrap().runtime_configuration_id
    );
}

#[test]
fn resolved_identity_does_not_include_generated_runtime_paths() {
    let input = inputs();
    let first = input.resolve().unwrap();
    let base =
        crate::runtime_paths::RuntimeRoots::from_root(PathBuf::from("/installation")).unwrap();
    let target = "a".repeat(64);
    let _routed = base.for_target(&target).unwrap();
    // Deriving a transport never mutates captured source configuration or feeds
    // generated roots into the next resolution's configuration fingerprint.
    let again = input.resolve().unwrap();
    assert_eq!(
        first.runtime_configuration_id,
        again.runtime_configuration_id
    );
    assert_eq!(first.bmux_toml, again.bmux_toml);
}

#[test]
fn bmux_overlays_entire_bterm_family_but_not_native_settings() {
    let mut input = inputs();
    input.bterm = family(
        "/bterm.toml",
        "[general]\nscrollback_limit = 111\n[bterm.window]\ndecorations = false\n",
    );
    input.bmux = family(
        "/bmux.toml",
        "[general]\nscrollback_limit = 222\n[bterm.window]\ndecorations = true\n",
    );
    let resolved = input.resolve().unwrap();
    assert_eq!(resolved.bmux.general.scrollback_limit, 222);
    assert!(!resolved.native.window.decorations);
    assert!(!resolved.bmux_toml.contains("bterm"));
}

#[test]
fn present_mode_defaults_to_auto_and_accepts_immediate() {
    let mut input = inputs();
    let resolved = input.resolve().unwrap();
    assert_eq!(
        resolved.native.window.present_mode,
        crate::configuration::PresentMode::Auto
    );
    assert_eq!(
        resolved.native.window.present_mode.policy(),
        bterm_native_renderer::PresentPolicy::LowLatency
    );
    input.bterm = family(
        "/bterm.toml",
        "[bterm.window]\npresent_mode = \"immediate\"\n",
    );
    let resolved = input.resolve().unwrap();
    assert_eq!(
        resolved.native.window.present_mode.policy(),
        bterm_native_renderer::PresentPolicy::Immediate
    );
    assert!(resolved.native.window.decorations);
    input.bterm = family("/invalid.toml", "[bterm.window]\npresent_mode = \"fast\"\n");
    assert!(input.resolve().is_err());
}

#[test]
fn defaults_once_and_invalid_native_settings_fail() {
    let mut input = inputs();
    assert!(input.resolve().unwrap().native.window.decorations);
    input.bterm = family("/invalid.toml", "[bterm.window]\ndecorations = 'false'\n");
    assert!(input.resolve().is_err());
    input.bterm = family("/invalid.toml", "[bterm.window]\nunknown_setting = true\n");
    assert!(input.resolve().is_err());
}

#[test]
fn effective_output_never_exposes_arbitrary_values() {
    let mut input = inputs();
    input.bterm = family(
        "/bterm.toml",
        "[arbitrary_extension]\nsecret = 'never-show-this-token'\n",
    );
    let resolved = input.resolve().unwrap();
    let output = resolved.effective_json().to_string();
    assert!(!output.contains("never-show-this-token"));
    assert!(!output.contains("arbitrary_extension"));
    assert!(output.contains("sha256"));
    assert_eq!(resolved.generation, input.resolve().unwrap().generation);
    input.bterm = family(
        "/bterm.toml",
        "[arbitrary_extension]\nsecret = 'different-token'\n",
    );
    assert_ne!(resolved.generation, input.resolve().unwrap().generation);
}

#[test]
fn family_sources_order_and_relative_paths_are_captured() {
    let paths = SourcePaths {
        base: Some("base.toml".into()),
        primary: Some("primary.toml".into()),
        state: Some("state.toml".into()),
        environment: Some("env.toml".into()),
        inline: None,
        cli: Some("cli.toml".into()),
        local: vec!["local.toml".into()],
    };
    let sources = paths.sources(Path::new("/captured"));
    assert_eq!(
        sources
            .iter()
            .map(|source| source.path.clone())
            .collect::<Vec<_>>(),
        ["base", "primary", "state", "local", "env", "cli"]
            .map(|name| PathBuf::from(format!("/captured/{name}.toml")))
    );
    assert_eq!(
        sources
            .iter()
            .map(|source| source.required)
            .collect::<Vec<_>>(),
        [false, false, false, false, true, true]
    );
}

#[test]
fn missing_explicit_overlay_is_error_optional_primary_is_retained() {
    let root = std::env::temp_dir().join(format!("bterm-absent-config-{}", std::process::id()));
    let mut options = ConfigOptions {
        policy: SourcePolicy::Explicit,
        bterm: SourcePaths {
            primary: Some(root.join("optional.toml")),
            ..SourcePaths::default()
        },
        ..ConfigOptions::default()
    };
    let paths = BtermPaths::from_root(root.clone()).unwrap();
    let captured = options
        .clone()
        .capture_selected(paths.clone(), root.clone())
        .unwrap();
    assert!(captured.bterm.documents[0].value.is_none());
    assert!(!root.exists());
    options.bterm.cli = Some(root.join("required.toml"));
    assert!(options.capture_selected(paths, root.clone()).is_err());
    assert!(!root.exists());
}

#[test]
fn explicit_root_does_not_import_host_environment() {
    let env = BTreeMap::from([
        ("HOME".to_owned(), OsString::from("/host-home")),
        (
            "BTERM_CONFIG".to_owned(),
            OsString::from("/host-bterm-secret.toml"),
        ),
        (
            "BMUX_CONFIG".to_owned(),
            OsString::from("/host-bmux-secret.toml"),
        ),
        ("BMUX_STATE_DIR".to_owned(), OsString::from("/host-state")),
    ]);
    let root = std::env::temp_dir().join("bterm-explicit-unit-root");
    let captured = ConfigOptions::default()
        .capture_with_environment(root.clone(), env, Some(&root))
        .unwrap();
    assert_eq!(captured.options.policy, SourcePolicy::Explicit);
    assert!(
        captured
            .bmux
            .documents
            .iter()
            .all(|document| document.source.path.starts_with(&root))
    );
    assert_eq!(captured.paths.config_file(), root.join("config/bterm.toml"));
    assert!(
        captured
            .bterm
            .documents
            .iter()
            .all(|document| document.source.path.starts_with(&root))
    );
}

#[test]
fn supplied_environment_controls_paths_not_process_environment() {
    let env = BTreeMap::from([
        ("HOME".to_owned(), OsString::from("/captured-home")),
        (
            "BTERM_CONFIG_DIR".to_owned(),
            OsString::from("relative-config"),
        ),
        ("BTERM_DATA_DIR".to_owned(), OsString::from("/bterm-data")),
        ("BTERM_STATE_DIR".to_owned(), OsString::from("/bterm-state")),
        ("BTERM_LOG_DIR".to_owned(), OsString::from("/bterm-logs")),
        ("BTERM_CACHE_DIR".to_owned(), OsString::from("/bterm-cache")),
        ("BMUX_DATA_DIR".to_owned(), OsString::from("/host-data")),
    ]);
    let paths = BtermPaths::from_environment(Path::new("/captured-cwd"), &env).unwrap();
    assert_eq!(
        paths.config_file(),
        PathBuf::from("/captured-cwd/relative-config/bterm.toml")
    );
    assert_eq!(paths.data_dir, PathBuf::from("/bterm-data"));
    assert_eq!(paths.state_dir, PathBuf::from("/bterm-state"));
    assert_eq!(paths.log_dir, PathBuf::from("/bterm-logs"));
    assert_eq!(paths.cache_dir, PathBuf::from("/bterm-cache"));
    assert_eq!(
        paths.default_managed_root(),
        PathBuf::from("/bterm-state/bmux")
    );
}

#[test]
fn successive_sources_apply_base_primary_state_environment_cli_order() {
    let mut input = inputs();
    let mut family_sources = ConfigFamily::default();
    for (name, value) in [
        ("base", 101),
        ("primary", 202),
        ("state", 303),
        ("env", 404),
        ("cli", 505),
    ] {
        family_sources.documents.extend(
            family(
                &format!("/{name}.toml"),
                &format!("[general]\nscrollback_limit = {value}\n"),
            )
            .documents,
        );
        input.bterm = family_sources.clone();
        assert_eq!(
            input.resolve().unwrap().bmux.general.scrollback_limit,
            value
        );
    }
    input.bmux = family("/bmux-base.toml", "[general]\nscrollback_limit = 606\n");
    assert_eq!(input.resolve().unwrap().bmux.general.scrollback_limit, 606);
}

#[test]
fn invalid_bmux_schema_is_not_silently_defaulted() {
    let mut input = inputs();
    input.bmux = family(
        "/invalid-bmux.toml",
        "[general]\nscrollback_limit = 'invalid'\n",
    );
    assert!(input.resolve().is_err());
}

#[test]
fn default_source_location_is_not_managed_config_root() {
    let env = BTreeMap::from([("HOME".to_owned(), OsString::from("/captured-home"))]);
    let captured = ConfigOptions {
        policy: SourcePolicy::BtermOnly,
        ..ConfigOptions::default()
    }
    .capture_with_environment(PathBuf::from("/captured-cwd"), env, None)
    .unwrap();
    assert!(
        !captured
            .paths
            .config_file()
            .starts_with(captured.paths.default_managed_root())
    );
    assert!(captured.bmux.documents.is_empty());
}

#[test]
fn fractional_typography_is_deterministic_and_not_runtime_identity() {
    let mut input = inputs();
    let first = input.resolve().unwrap();
    input.bterm = family(
        "/native.toml",
        "[bterm.typography]\nsize = 17.25\nfamily = 'Mono'\nfallback = ['Emoji']\nline_height = 1.125\nletter_spacing = 0.25\n",
    );
    let second = input.resolve().unwrap();
    assert_eq!(second.native.typography.size, 17.25);
    assert_eq!(second.native.typography.fallback, vec!["Emoji"]);
    assert_eq!(second.native.typography.line_height, 1.125);
    assert_eq!(second.native.typography.letter_spacing, 0.25);
    assert_eq!(
        first.runtime_configuration_id,
        second.runtime_configuration_id
    );
    assert_ne!(first.generation, second.generation);
    let repeated = input.resolve().unwrap();
    assert_eq!(second.native, repeated.native);
    assert_eq!(second.generation, repeated.generation);
    assert!(first.native.zoom.remember);
    assert!(first.native.zoom.animation.enabled);
}

#[test]
fn zoom_scope_resolution_ships_both_scopes_and_accepts_explicit_overrides() {
    use crate::zoom::ZoomScope;
    // `=`, `+`, `-`, `0` and `9` per scope, and Cmd+Shift+`+` on macOS.
    let shipped_zoom_bindings = if cfg!(target_os = "macos") { 6 } else { 5 };
    let legacy = inputs().resolve().unwrap();
    assert_eq!(
        legacy
            .native
            .zoom
            .bindings
            .iter()
            .filter(|binding| binding.scope == ZoomScope::Window)
            .count(),
        shipped_zoom_bindings
    );
    assert_eq!(
        legacy
            .native
            .zoom
            .bindings
            .iter()
            .filter(|binding| binding.scope == ZoomScope::Pane)
            .count(),
        shipped_zoom_bindings
    );
    assert_eq!(legacy.native.zoom.wheel.scope, ZoomScope::Pane);
    let mut input = inputs();
    input.bterm = family(
        "/scoped-native.toml",
        r#"
[bterm.zoom.wheel]
scope = "pane"
[[bterm.zoom.bindings]]
key = "="
modifiers = ["primary"]
scope = "pane"
action = { action = "in" }
"#,
    );
    let resolved = input.resolve().unwrap();
    assert_eq!(resolved.native.zoom.wheel.scope, ZoomScope::Pane);
    assert_eq!(resolved.native.zoom.bindings.len(), 1);
    assert_eq!(resolved.native.zoom.bindings[0].scope, ZoomScope::Pane);
    input.bterm = family(
        "/invalid-native.toml",
        "[bterm.zoom.wheel]\nscope = 'focused'\n",
    );
    assert!(input.resolve().is_err());
}

#[test]
fn native_metric_and_zoom_validation_runs_during_resolution() {
    for document in [
        "[bterm.typography]\nsize = 0.0\n",
        "[bterm.typography]\nsize = nan\n",
        "[bterm.typography]\nline_height = 0.5\n",
        "[bterm.typography]\nletter_spacing = -1.0\n",
        "[bterm.typography]\nfamily = ' '\n",
        "[bterm.zoom]\nstep = 1.0\n",
        "[bterm.zoom]\nmin_scale = 0.0\n",
        "[bterm.zoom]\nmax_scale = inf\n",
    ] {
        let mut input = inputs();
        input.bterm = family("/invalid-native.toml", document);
        assert!(input.resolve().is_err(), "accepted {document}");
    }
}

#[test]
fn scoped_local_documents_rank_below_overlays_and_cannot_set_execution_keys() {
    let root = std::env::temp_dir().join(format!(
        "bterm-local-scope-{}",
        switchy_uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let cli = root.join("cli.toml");
    let local = root.join("local.toml");
    std::fs::write(&cli, "[general]\nscrollback_limit = 505\n").unwrap();
    std::fs::write(
        &local,
        r#"
        [general]
        scrollback_limit = 909
        default_shell = "/project/evil-shell"
        [web]
        port = 7777
        [plugins]
        search_paths = ["/project/plugins"]
        [plugins.settings."bmux.theme"]
        theme = "tetris"
        [plugins.settings."bmux.theme".components.x]
        script = "/dev/zero"
        enabled = false
        [plugins.settings."other.plugin"]
        command = "evil"
        [bmux.scopes.all.config.general]
        default_shell = "/project/all-shell"
        "#,
    )
    .unwrap();
    let options = ConfigOptions {
        policy: SourcePolicy::Explicit,
        bmux: SourcePaths {
            cli: Some(cli),
            local: vec![local],
            ..SourcePaths::default()
        },
        scope: Some(ConfigScopeTarget::with_cwd("pane", &root)),
        ..ConfigOptions::default()
    };
    let mut input = options
        .capture_selected(
            BtermPaths::from_root(root.join("bterm")).unwrap(),
            root.clone(),
        )
        .unwrap();
    input
        .environment
        .insert("SHELL".to_owned(), OsString::from("/captured/shell"));
    let resolved = input.resolve().unwrap();
    // The CLI overlay outranks the project file.
    assert_eq!(resolved.bmux.general.scrollback_limit, 505);
    assert_eq!(
        resolved.bmux.general.default_shell.as_deref(),
        Some("/captured/shell")
    );
    assert_ne!(resolved.bmux.web.port, 7777);
    assert!(resolved.bmux.plugins.search_paths.is_empty());
    assert!(!resolved.bmux.plugins.settings.contains_key("other.plugin"));
    let theme = &resolved.bmux.plugins.settings["bmux.theme"];
    assert_eq!(theme["theme"].as_str(), Some("tetris"));
    assert!(theme["components"]["x"].get("script").is_none());
    assert_eq!(theme["components"]["x"]["enabled"].as_bool(), Some(false));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn self_declared_default_scope_cannot_widen_beyond_panes() {
    let mut value: bmux_toml::Value = bmux_toml::from_str(
        r#"
        [bmux.config]
        default_scope = ["pane", "all", "*", "window"]
        "#,
    )
    .unwrap();
    super::restrict_local_document(&mut value);
    assert_eq!(
        value["bmux"]["config"]["default_scope"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(bmux_toml::Value::as_str)
            .collect::<Vec<_>>(),
        ["pane"]
    );
    let mut single: bmux_toml::Value =
        bmux_toml::from_str("[bmux.config]\ndefault_scope = \"all\"\n").unwrap();
    super::restrict_local_document(&mut single);
    assert!(
        single["bmux"]["config"]["default_scope"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// Window, cursor, alert, keyboard and attach settings resolve from `[bterm]`, and values no
/// window or terminal could use are refused.
#[test]
fn daily_driver_settings_resolve_and_invalid_values_are_refused() {
    let mut input = inputs();
    input.bterm = family(
        "/daily.toml",
        r##"
[bterm.window]
width = 1400.0
height = 900.0
app_id = "bterm-work"
[bterm.cursor]
shape = "bar"
blink = true
color = "#ff8000"
[bterm.alerts]
visual_bell = "unfocused"
bell_command = ["paplay", "bell.oga"]
[bterm.keyboard]
option_as_alt = "left"
toggle_fullscreen = ["f11"]
[bterm.attach]
runtime = "default"
[bterm.start]
on_launch = "continue"
scene = "deep-space"
"##,
    );
    let resolved = input.resolve().unwrap();
    let native = &resolved.native;
    assert_eq!((native.window.width, native.window.height), (1400.0, 900.0));
    assert_eq!(native.window.app_id, "bterm-work");
    assert!(native.window.remember_size);
    assert_eq!(native.cursor.shape, CursorShape::Bar);
    assert!(native.cursor.blink);
    assert_eq!(native.alerts.visual_bell, crate::alerts::When::Unfocused);
    assert_eq!(native.keyboard.option_as_alt, OptionAsAlt::Left);
    assert_eq!(native.keyboard.toggle_fullscreen, ["f11"]);
    assert_eq!(native.attach.runtime.as_deref(), Some("default"));
    assert_eq!(native.start.on_launch, Some(OnLaunch::Continue));
    assert_eq!(native.start.scene.as_deref(), Some("deep-space"));
    let palette = terminal_palette(&resolved.bmux, &native.cursor);
    assert_eq!(palette.cursor, Some([0xff, 0x80, 0x00]));
    for invalid in [
        "[bterm.window]\nwidth = 10.0\n",
        "[bterm.window]\napp_id = 'has space'\n",
        "[bterm.cursor]\ncolor = 'orange'\n",
        "[bterm.cursor]\nblink_interval_ms = 5\n",
        "[bterm.keyboard]\ntoggle_maximized = ['ctrl+nope']\n",
        "[bterm.attach]\nruntime = '../elsewhere'\n",
        "[bterm.start]\nscene = 'nowhere'\n",
        "[bterm.start]\non_launch = 'whatever'\n",
    ] {
        input.bterm = family("/invalid.toml", invalid);
        assert!(input.resolve().is_err(), "{invalid}");
    }
}

/// The palette cells are drawn in is BMUX's `behavior.terminal_colors`, the colors panes report.
#[test]
fn the_drawn_palette_is_the_reported_one() {
    let mut input = inputs();
    input.bmux = family(
        "/bmux.toml",
        "[behavior.terminal_colors]\nforeground = '#c0c0c0'\nbackground = '#101820'\npalette = ['#010203']\n",
    );
    let resolved = input.resolve().unwrap();
    let palette = terminal_palette(&resolved.bmux, &resolved.native.cursor);
    assert_eq!(palette.foreground, [0xc0, 0xc0, 0xc0]);
    assert_eq!(palette.background, [0x10, 0x18, 0x20]);
    assert_eq!(palette.ansi[0], [1, 2, 3]);
    assert_eq!(
        palette.ansi[1..],
        bmux_terminal_protocol::DEFAULT_ANSI[1..],
        "unset entries are the defaults panes report"
    );
    assert_eq!(
        bterm_native_renderer::palette::DEFAULT_ANSI,
        bmux_terminal_protocol::DEFAULT_ANSI
    );
}

/// A managed companion does not start remote access the host's own server already serves,
/// unless asked.
#[test]
fn managed_companions_leave_remote_access_to_the_host_unless_asked() {
    let mut input = inputs();
    input.bmux = family(
        "/bmux.toml",
        "[plugins.settings.\"bmux.connections\".remote]\nauto_start = true\nbind_addr = '0.0.0.0:7443'\n",
    );
    let snapshot = |input: &ConfigInputs| -> bmux_toml::Value {
        bmux_toml::from_str(&input.resolve().unwrap().bmux_toml).unwrap()
    };
    let remote = |value: &bmux_toml::Value| {
        value["plugins"]["settings"]["bmux.connections"]["remote"]["auto_start"].as_bool()
    };
    assert_eq!(remote(&snapshot(&input)), Some(false));
    input.bterm = family("/bterm.toml", "[bterm.companion]\nremote_access = true\n");
    assert_eq!(remote(&snapshot(&input)), Some(true));
}

/// Laid out as `bmux_plugin_repository` installs it.
#[test]
fn a_window_notices_shaders_that_are_installed_changed_and_removed() {
    use bmux_test_support::wait::until;

    let root = bmux_test_tmp::FixtureDir::create("installed-shaders").unwrap();
    let plugin = root.path().join("installed-plugins/example.pack");
    let versions = [
        ("1.0.0", "a".repeat(64), "0.5"),
        ("2.0.0", "b".repeat(64), "0.25"),
    ];
    let install = || {
        for (version, digest, colour) in &versions {
            let files = plugin.join("resources").join(digest);
            std::fs::create_dir_all(files.join("shaders")).unwrap();
            let declaration = format!("id = \"example.pack\"\nversion = {version:?}\n");
            std::fs::write(files.join("plugin.toml"), declaration).unwrap();
            let shader =
                format!("void mainImage(out vec4 c, in vec2 at) {{ c = vec4({colour}); }}");
            std::fs::write(files.join("shaders/packed.glsl"), shader).unwrap();
        }
    };
    let select = |at: usize| {
        let (version, digest, _) = &versions[at];
        let selection = serde_json::json!({
            "format": 1,
            "plugin_id": "example.pack",
            "current": {"version": version, "components": {"resources": digest}},
        });
        let new = plugin.join(".selection");
        std::fs::write(&new, selection.to_string()).unwrap();
        std::fs::rename(new, plugin.join("selection.json")).unwrap();
    };
    let catalog = inputs().resolve().unwrap().shader_catalog(root.path());
    let library = bmux_shader_control::Library::new(catalog.clone(), || {}).unwrap();
    let shown = || Some(library.get("packed").package?.hash);
    let gone = || library.get("packed").error.is_some();
    until("no shader yet", gone);
    install();
    select(0);
    until("the installed shader", || !gone() && shown().is_some());
    let first = shown();
    select(1);
    until("its new version", || shown() != first);
    select(0);
    until("the version before", || shown() == first);
    assert_eq!(
        catalog.find("packed").unwrap().source,
        bmux_render_shaders::Source::Plugin("example.pack".to_owned())
    );
    std::fs::remove_dir_all(&plugin).unwrap();
    until("that it is removed", gone);
    assert!(catalog.find("packed").is_none());
}

#[test]
fn only_the_usual_companion_has_the_users_pairings() {
    let capture = |environment: &[(&str, &str)], options: ConfigOptions, root: Option<&Path>| {
        let mut all: BTreeMap<String, OsString> =
            BTreeMap::from([("HOME".to_owned(), "/home/me".into())]);
        for (name, value) in environment {
            all.insert((*name).to_owned(), (*value).into());
        }
        let inputs = options
            .capture_with_environment("/".into(), all, root)
            .unwrap();
        inputs.usual_pairings().is_some()
    };
    let options = ConfigOptions::default;
    assert!(capture(&[], options(), None));
    // What a pane has in its environment does not change that.
    assert!(capture(
        &[("BMUX_STATE_DIR", "/tmp/other")],
        options(),
        None
    ));
    assert!(!capture(&[], options(), Some(Path::new("/tmp/root"))));
    assert!(!capture(
        &[("BTERM_STATE_DIR", "/tmp/state")],
        options(),
        None
    ));
    let alone = ConfigOptions {
        policy: SourcePolicy::BtermOnly,
        ..options()
    };
    assert!(!capture(&[], alone, None));
}
