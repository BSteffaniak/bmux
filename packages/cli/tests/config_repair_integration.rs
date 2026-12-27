//! A wrong `bmux config set` changes nothing, and a broken configuration file can be found and
//! repaired with bmux itself.
#![cfg(feature = "bundled-plugins")]

use std::path::PathBuf;
use std::process::{Command, Output};

struct Home {
    root: switchy_fs::TempDir,
}

impl Home {
    fn new(config: &str) -> Self {
        let home = Self {
            root: switchy_fs::tempdir().expect("temporary directory"),
        };
        std::fs::create_dir_all(home.config().parent().unwrap()).unwrap();
        std::fs::write(home.config(), config).unwrap();
        home
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config").join("bmux.toml")
    }

    fn text(&self) -> String {
        std::fs::read_to_string(self.config()).unwrap()
    }

    fn bmux(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run bmux")
    }

    fn command(&self, args: &[&str]) -> Command {
        let root = self.root.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_bmux"));
        command
            .args(args)
            .env("HOME", root)
            .env("BMUX_CONFIG_DIR", root.join("config"))
            .env("BMUX_RUNTIME_DIR", root.join("run"))
            .env("BMUX_DATA_DIR", root.join("data"))
            .env("BMUX_STATE_DIR", root.join("state"))
            .env("BMUX_LOG_DIR", root.join("logs"));
        for name in [
            "BMUX_CONFIG",
            "BMUX_RUNTIME_NAME",
            "BMUX_SLOT_NAME",
            "BMUX_TARGET",
        ] {
            command.env_remove(name);
        }
        command
    }

    /// Standard output of a command that has to succeed.
    fn ok(&self, args: &[&str]) -> String {
        let output = self.bmux(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Standard error of a command that has to fail.
    fn refused(&self, args: &[&str]) -> String {
        let output = self.bmux(args);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    }
}

#[test]
fn a_list_is_a_list_and_bmux_still_runs() {
    let home = Home::new("# mine\n");
    home.ok(&["config", "set", "plugins.disabled", "[\"bmux.sidebar\"]"]);
    assert!(home.text().starts_with("# mine\n"));
    assert!(home.text().contains("disabled = [\"bmux.sidebar\"]"));
    home.ok(&["config", "show"]);
    home.ok(&["config", "set", "plugins.disabled", "[]"]);
}

#[test]
fn plugins_that_others_need_are_not_disabled_alone() {
    let home = Home::new("# mine\n");
    let error = home.refused(&["config", "set", "plugins.disabled", "[\"bmux.tabs\"]"]);
    assert!(error.contains("requires missing dependency"), "{error}");
    assert_eq!(home.text(), "# mine\n");

    // Whoever writes that by hand can still find and repair it.
    std::fs::write(home.config(), "[plugins]\ndisabled = [\"bmux.tabs\"]\n").unwrap();
    let error = home.refused(&["config", "show"]);
    assert!(error.contains("bmux doctor"), "{error}");
    home.ok(&["config", "path"]);
    let output = String::from_utf8(home.bmux(&["doctor"]).stdout).unwrap();
    assert!(output.contains("requires missing dependency"), "{output}");
    home.ok(&["config", "set", "plugins.disabled", "[]"]);
    home.ok(&["config", "show"]);
}

#[test]
fn a_refused_value_leaves_the_file_byte_for_byte() {
    let before = "# mine\r\n[plugins]   # odd\r\ndisabled = [ ]\r\n\r\n";
    let home = Home::new(before);
    for (key, value) in [
        ("plugins.disabled", "bmux.tabs"),
        ("plugins.disabled", "[\"bmux.tabs\""),
        ("plugin.disabled", "[]"),
        ("general.scrollback_limit", "many"),
        ("plugins.disabled.more", "1"),
    ] {
        home.refused(&["config", "set", key, value]);
        assert_eq!(home.text(), before, "{key}");
    }
    let files = std::fs::read_dir(home.config().parent().unwrap()).unwrap();
    assert_eq!(files.count(), 1);
}

#[test]
fn the_example_of_the_help_reaches_the_plugin() {
    let home = Home::new("");
    let key = "plugins.settings.bmux.tab_bar.height";
    assert!(home.ok(&["config", "set", "--help"]).contains(key));
    home.ok(&["config", "set", key, "2"]);
    assert_eq!(home.ok(&["config", "get", key]), "2\n");
    let config = bmux_config::BmuxConfig::load_from_path(&home.config()).unwrap();
    let settings = config.plugin_settings("bmux.tab_bar").unwrap();
    assert_eq!(settings["height"].as_integer(), Some(2));
}

#[test]
fn a_broken_file_is_found_and_repaired() {
    let home = Home::new(
        "[general]\nmouse_suport = true\n\n[plugins]\ndisabled = \"[\\\"bmux.tabs\\\"]\"\n",
    );
    let error = home.refused(&["server", "status"]);
    assert!(error.contains("bmux doctor"), "{error}");

    let path = home.ok(&["config", "path"]);
    assert_eq!(path.trim(), home.config().to_str().unwrap());
    for args in [
        &["doctor"][..],
        &["doctor", "--json"],
        &["config", "profiles", "lint"],
    ] {
        let output = String::from_utf8(home.bmux(args).stdout).unwrap();
        for part in [
            "bmux.toml",
            "plugins.disabled",
            "general.mouse_suport",
            "general.mouse_support",
        ] {
            assert!(output.contains(part), "{args:?} without {part}: {output}");
        }
    }
    let output = String::from_utf8(home.bmux(&["doctor"]).stdout).unwrap();
    assert!(output.contains("line 5: plugins.disabled"), "{output}");
    assert!(output.contains("line 2: general.mouse_suport"), "{output}");

    home.ok(&["config", "set", "plugins.disabled", "[]"]);
    home.ok(&["config", "show"]);
}

#[test]
fn a_file_that_is_not_toml_is_named_with_its_line() {
    let before = "[general]\nshell = \n";
    let home = Home::new(before);
    home.ok(&["config", "path"]);
    let output = String::from_utf8(home.bmux(&["doctor"]).stdout).unwrap();
    assert!(output.contains("line 2: "), "{output}");
    let error = home.refused(&["config", "set", "general.shell", "sh"]);
    assert!(error.contains("line 2 "), "{error}");
    assert_eq!(home.text(), before);
}

#[test]
fn a_repair_brings_up_what_was_hidden() {
    let before = "[composition]\nactive_profile = \"nobody\"\n[general]\nscrollback_limit = 0\n";
    let home = Home::new(before);
    let output = String::from_utf8(home.bmux(&["doctor"]).stdout).unwrap();
    for part in [
        "line 2: composition.active_profile",
        "line 4: general.scrollback_limit",
    ] {
        assert!(output.contains(part), "without {part}: {output}");
    }
    home.refused(&["config", "set", "general.server_timeout", "0"]);
    assert_eq!(home.text(), before);
    let output = home.bmux(&["config", "set", "composition.active_profile", "vim"]);
    assert!(output.status.success(), "{output:?}");
    let warning = String::from_utf8(output.stderr).unwrap();
    assert!(warning.contains("general.scrollback_limit"), "{warning}");
    home.ok(&["config", "set", "general.scrollback_limit", "5"]);
    home.ok(&["config", "show"]);
}

#[test]
fn a_setting_bmux_no_longer_has_is_removed() {
    let home = Home::new(
        "# mine\n[status_bar]\nenabled = true\n\n[appearance]\nstatus_position = \"top\"\n",
    );
    let error = home.refused(&["config", "show"]);
    assert!(error.contains("bmux config unset KEY"), "{error}");
    home.ok(&["config", "unset", "status_bar"]);
    home.ok(&["config", "unset", "appearance.status_position"]);
    assert_eq!(home.text(), "# mine\n\n[appearance]\n");
    home.ok(&["config", "show"]);
    let error = home.refused(&["config", "unset", "status_bar"]);
    assert!(error.contains("not set"), "{error}");
}

#[test]
fn a_read_only_file_stays() {
    let home = Home::new("# mine\n");
    let writable = std::fs::metadata(home.config()).unwrap().permissions();
    let mut read_only = writable.clone();
    read_only.set_readonly(true);
    std::fs::set_permissions(home.config(), read_only).unwrap();
    for args in [
        &["config", "set", "general.server_timeout", "5000"][..],
        &["config", "profiles", "switch", "vim"],
    ] {
        let error = home.refused(args);
        assert!(error.contains("read-only"), "{error}");
        assert_eq!(home.text(), "# mine\n");
    }
    std::fs::set_permissions(home.config(), writable).unwrap();
}

#[test]
fn settings_set_at_once_are_all_kept() {
    let home = Home::new("");
    let settings = [
        ["general.server_timeout", "5001"],
        ["general.scrollback_limit", "5002"],
        ["behavior.mouse.enabled", "false"],
        ["behavior.pane_term", "xterm-256color"],
    ];
    let running: Vec<_> = settings
        .iter()
        .map(|[key, value]| {
            let mut command = home.command(&["config", "set", key, value]);
            command.stdout(std::process::Stdio::null()).spawn().unwrap()
        })
        .collect();
    for mut child in running {
        assert!(child.wait().unwrap().success());
    }
    for [key, value] in settings {
        assert_eq!(home.ok(&["config", "get", key]).trim(), value, "{key}");
    }
}

/// Write a plugin that claims what a bundled one has; returns the setting that finds it.
fn conflicting_plugin(home: &Home) -> String {
    let plugins = home.root.path().join("plugins");
    std::fs::create_dir_all(plugins.join("mine")).unwrap();
    std::fs::write(
        plugins.join("mine/plugin.toml"),
        "id = \"my.logs\"\nname = \"Mine\"\nversion = \"0.1.0\"\nentry = \"plugin.so\"\n\
         owns_namespaces = [\"plugin\"]\n\
         [[commands]]\nname = \"list\"\npath = [\"plugin\", \"list\"]\n\
         summary = \"List\"\nexpose_in_cli = true\n",
    )
    .unwrap();
    // The entry, which only running the plugin would read.
    std::fs::write(plugins.join("mine/plugin.so"), "").unwrap();
    format!("search_paths = [{:?}]\n", plugins.to_str().unwrap())
}

#[test]
fn plugins_whose_commands_collide_do_not_lock_out() {
    let home = Home::new("");
    let search = conflicting_plugin(&home);
    let before = format!("[plugins]\n{search}");
    std::fs::write(home.config(), &before).unwrap();
    home.ok(&["config", "show"]);
    let error = home.refused(&["config", "set", "plugins.enabled", "[\"my.logs\"]"]);
    assert!(error.contains("could not start"), "{error}");
    assert_eq!(home.text(), before);

    // Written by hand, it is found and repaired.
    std::fs::write(home.config(), format!("{before}enabled = [\"my.logs\"]\n")).unwrap();
    let error = home.refused(&["config", "show"]);
    assert!(error.contains("bmux doctor"), "{error}");
    let output = String::from_utf8(home.bmux(&["doctor"]).stdout).unwrap();
    assert!(output.contains("my.logs"), "{output}");
    home.ok(&["config", "unset", "plugins.enabled"]);
    home.ok(&["config", "show"]);
}

#[test]
fn an_active_slot_has_its_own_file_repaired() {
    let home = Home::new("# default\n");
    let root = home.root.path();
    let slot = root.join("slot");
    std::fs::create_dir_all(&slot).unwrap();
    let file = slot.join("bmux.toml");
    std::fs::write(&file, "[general]\nserver_timeout = \"x\"\n").unwrap();
    let manifest = root.join("slots.toml");
    std::fs::write(
        &manifest,
        format!(
            "[slots.dev]\nbinary = {:?}\ninherit_base = false\nconfig_dir = {:?}\n",
            env!("CARGO_BIN_EXE_bmux"),
            slot.to_str().unwrap()
        ),
    )
    .unwrap();
    let bmux = |args: &[&str]| {
        home.command(args)
            .env_remove("BMUX_CONFIG_DIR")
            .env("BMUX_SLOTS_MANIFEST", &manifest)
            .env("BMUX_SLOT_NAME", "dev")
            .output()
            .unwrap()
    };
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    let path = bmux(&["config", "path"]);
    assert_eq!(text(path.stdout).trim(), file.to_str().unwrap());
    // What is wrong is said even by a command that does not look for it.
    assert!(text(path.stderr).contains("server_timeout"));
    let doctor = text(bmux(&["doctor"]).stdout);
    assert!(
        doctor.contains("line 2: general.server_timeout"),
        "{doctor}"
    );
    let set = bmux(&["config", "set", "general.server_timeout", "5000"]);
    assert!(set.status.success(), "{set:?}");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "[general]\nserver_timeout = 5000\n"
    );
    let get = bmux(&["config", "get", "general.server_timeout"]);
    assert_eq!(text(get.stdout), "5000\n");
    assert_eq!(home.text(), "# default\n");
}

#[test]
fn an_empty_profile_name_is_refused_and_repaired() {
    let home = Home::new("# mine\n");
    let error = home.refused(&["config", "set", "composition.active_profile", ""]);
    assert!(error.contains("must not be empty"), "{error}");
    assert_eq!(home.text(), "# mine\n");

    // An older bmux could write it.
    std::fs::write(home.config(), "[composition]\nactive_profile = \"\"\n").unwrap();
    for args in [&["doctor"][..], &["config", "profiles", "lint"]] {
        let output = String::from_utf8(home.bmux(args).stdout).unwrap();
        assert!(
            output.contains("line 2: composition.active_profile"),
            "{output}"
        );
    }
    home.ok(&["config", "set", "general.server_timeout", "5000"]);
    home.ok(&["config", "unset", "composition.active_profile"]);
    home.ok(&["config", "show"]);
}
