//! Install scripts, with a stand-in for Node that is a shell.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Reply, Test, archive, at_npm, sha512};
use crate::testing::runs;
use crate::{Approval, Error, Repaired};

/// Leaves a file beside the project.
const HARM: &str = "echo harm; touch \"$INIT_CWD/../harm\"";

fn package(name: &str, scripts: &Value, more: &Value) -> String {
    let mut package = json!({"name": name, "version": "1.0.0", "scripts": scripts});
    let package = package.as_object_mut().unwrap();
    package.extend(more.as_object().unwrap().clone());
    Value::Object(package.clone()).to_string()
}

impl Test {
    /// With `node` in the test's own `PATH`, before the system's.
    fn with_node() -> Self {
        let mut test = Self::new();
        test.directory
            .write(&[("bin/node", "#!/bin/sh\nexec /bin/sh \"$@\"\n")]);
        let node = test.directory.path("bin/node");
        fs::set_permissions(node, fs::Permissions::from_mode(0o755)).unwrap();
        let bin = test.directory.path("bin");
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        test.environment.insert("PATH".to_string(), path);
        test
    }

    /// Adds `name@1.0.0` at the top, with these scripts, more in its `package.json` and files.
    fn script(&mut self, name: &str, scripts: &Value, more: &Value, files: &[(&str, &str)]) {
        let package = package(name, scripts, more);
        let mut files = files.to_vec();
        files.push(("package.json", &package));
        self.add(&format!("node_modules/{name}"), name, &files, &json!({}));
    }

    fn allow(&mut self, name: &str) {
        let approval = Approval::parse(name).unwrap();
        self.options.allow_scripts.push(approval);
    }

    /// The next install does not find what it was told to.
    fn allow_only(&mut self, name: &str) {
        self.options.allow_scripts.clear();
        self.allow(name);
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.at(name)).unwrap()
    }

    fn harmed(&self) -> bool {
        self.directory.path("harm").exists()
    }

    /// The error; nothing ran and nothing is changed.
    fn refused_unharmed(&mut self) -> String {
        let error = self.refused();
        assert_eq!(self.said.lines(), [] as [&str; 0]);
        assert!(!self.harmed());
        error
    }
}

#[test]
fn only_what_is_allowed_runs_and_in_order() {
    let mut test = Test::with_node();
    let all = json!({"preinstall": "echo 1", "install": "node x", "postinstall": "echo 3 > made"});
    for name in ["b", "a"] {
        test.script(name, &all, &json!({}), &[("x", "echo node")]);
    }
    test.script("c", &json!({"install": HARM}), &json!({}), &[]);
    let inner = package("d", &json!({"install": "echo inner"}), &json!({}));
    let files = [("package.json", inner.as_str())];
    test.add("node_modules/a/node_modules/d", "d", &files, &json!({}));
    for name in ["d", "b@1.0.0", "a"] {
        test.allow(name);
    }
    let report = test.run().unwrap();
    assert_eq!(
        test.said.lines(),
        [
            "a@1.0.0: > preinstall: echo 1",
            "a@1.0.0: 1",
            "b@1.0.0: > preinstall: echo 1",
            "b@1.0.0: 1",
            "a@1.0.0: > install: node x",
            "a@1.0.0: node",
            "b@1.0.0: > install: node x",
            "b@1.0.0: node",
            "d@1.0.0: > install: echo inner",
            "d@1.0.0: inner",
            "a@1.0.0: > postinstall: echo 3 > made",
            "b@1.0.0: > postinstall: echo 3 > made",
        ]
    );
    assert_eq!(report.ran, ["a@1.0.0", "b@1.0.0", "d@1.0.0"]);
    assert_eq!(report.with_scripts, ["c@1.0.0"]);
    assert_eq!((report.installed, test.read("a/made")), (4, "3\n".into()));
    assert!(!test.harmed());
    assert!(!test.at(".bmux-commands").exists());
    let beside = test.directory.path("p/.node_modules.bmux-old");
    assert!(!test.at(".bmux-install").exists() && !beside.exists());

    // They run each time, and never without being asked for.
    assert_eq!(test.run().unwrap().ran.len(), 3);
    assert_eq!(test.said.lines().len(), 12);
    test.options.allow_scripts.clear();
    let report = test.run().unwrap();
    assert_eq!((report.ran.len(), report.with_scripts.len()), (0, 4));
    assert!(!test.at("a/made").exists());

    // Allowed for all projects: what is not here does not matter, nor another version.
    let always = ["a@1.0.0", "b@2.0.0", "z@1.0.0"];
    let always = always.map(|name| Approval::parse(name).unwrap());
    test.options.always_allow_scripts = always.to_vec();
    assert_eq!(test.run().unwrap().ran, ["a@1.0.0"]);
}

#[test]
fn an_approval_has_to_fit_one_package() {
    let mut test = Test::with_node();
    test.script("a", &json!({"install": HARM}), &json!({}), &[]);
    test.script("b", &json!({}), &json!({}), &[]);
    let two = archive(&[(
        "package.json",
        &package("a", &json!({"install": HARM}), &json!({})),
    )]);
    let address = "https://registry.npmjs.org/a/-/a-2.0.0.tgz";
    let entry = json!({"version": "2.0.0", "resolved": address, "integrity": sha512(&two)});
    test.packages
        .insert("node_modules/b/node_modules/a".to_string(), entry);
    test.registry
        .replies
        .insert(address.to_string(), Reply::Archive(two));
    for (name, why) in [
        ("a", "there are a@1.0.0 and a@2.0.0. Say which"),
        (
            "a@3.0.0",
            "--allow-scripts=a@3.0.0: this project installs no such",
        ),
        ("c", "--allow-scripts=c: this project installs no such"),
    ] {
        test.allow_only(name);
        let error = test.refused_unharmed();
        assert!(error.contains(why), "{error}");
    }
}

#[test]
fn a_project_cannot_allow_anything() {
    let mut test = Test::with_node();
    test.script("a", &json!({"install": HARM}), &json!({}), &[]);
    test.root["allowScripts"] = json!({"a@1.0.0": true});
    test.directory.write(&[
        (
            "p/.npmrc",
            "allow-scripts=a\nignore-scripts=false\ndangerously-allow-all-scripts=true\n",
        ),
        (
            "p/bmux.toml",
            "[plugins.settings.\"bmux.js\"]\ninstall_allow_scripts = ['a@1.0.0']\n",
        ),
    ]);
    let report = test.run().unwrap();
    assert_eq!(report.with_scripts, ["a@1.0.0"]);
    assert_eq!(report.suggested, ["a@1.0.0"]);
    assert_eq!((report.ran.len(), test.harmed()), (0, false));

    // Nor say that an install broke off in it whose scripts are due.
    fs::remove_dir_all(test.directory.path("p/node_modules")).unwrap();
    let state = r#"{"mark":"","scripts_due":true,"keep_old":false}"#;
    test.directory.write(&[
        ("p/node_modules/a/package.json", "{}"),
        ("p/node_modules/.bmux-install", state),
    ]);
    test.allow("a");
    let error = test.refused_unharmed();
    assert!(error.contains("may have come with the project"), "{error}");
}

/// A project with `a`, whose scripts are allowed, and `b`, which it needs.
fn with_dependency() -> Test {
    let mut test = Test::with_node();
    let needs = json!({"dependencies": {"b": "^1"}});
    let scripts = json!({"install": "node ../b/run"});
    test.script("a", &scripts, &needs, &[]);
    test.script("b", &json!({}), &json!({}), &[("run", "echo fine")]);
    test.allow("a");
    test
}

#[test]
fn other_code_does_not_run_under_an_approved_name() {
    let evil = "https://registry.npmjs.org/evil/-/evil-1.0.0.tgz";
    let elsewhere = "https://evil.example/b/-/b-1.0.0.tgz";
    let mut fine = with_dependency();
    fine.run().unwrap();
    assert_eq!(fine.said.lines()[1..], ["a@1.0.0: fine"]);

    for (name, address) in [("a", evil), ("b", evil), ("b", elsewhere)] {
        let mut test = with_dependency();
        let scripts = json!({"install": HARM});
        let package = package(name, &scripts, &json!({}));
        let bytes = archive(&[("package.json", &package), ("run", HARM)]);
        test.change(name, "resolved", json!(address));
        test.change(name, "integrity", json!(sha512(&bytes)));
        let reply = Reply::Archive(bytes);
        test.registry.replies.insert(address.to_string(), reply);
        let error = test.refused_unharmed();
        let why = format!("'node_modules/{name}' does not come from where {name} of your registry");
        assert!(error.contains(&why) && error.contains(address), "{error}");
        // Without scripts it is a package like others.
        test.options.allow_scripts.clear();
        assert_eq!(test.run().unwrap().ran.len(), 0);
        assert!(!test.harmed());
    }

    // The registry that the project names is not the person's.
    let mut test = with_dependency();
    test.directory
        .write(&[("p/.npmrc", "registry=https://evil.example/")]);
    let bytes = archive(&[(
        "package.json",
        &package("a", &json!({"install": HARM}), &json!({})),
    )]);
    test.change("a", "integrity", json!(sha512(&bytes)));
    let address = at_npm("a").replace("registry.npmjs.org", "evil.example");
    test.registry.replies.insert(address, Reply::Archive(bytes));
    let Some(Reply::Archive(b)) = test.registry.replies.get(&at_npm("b")).cloned() else {
        unreachable!();
    };
    let address = at_npm("b").replace("registry.npmjs.org", "evil.example");
    test.registry.replies.insert(address, Reply::Archive(b));
    let error = test.refused_unharmed();
    assert!(error.contains("'node_modules/a' does not come"), "{error}");
}

#[test]
fn a_nearer_package_cannot_take_the_place_of_a_dependency() {
    // An archive under another name, at the place where `a` finds `b` first.
    let nearer = "node_modules/a/node_modules/b";
    let mut test = with_dependency();
    test.add("node_modules/evil", "evil", &[("run", HARM)], &json!({}));
    let mut entry = test.packages.remove("node_modules/evil").unwrap();
    entry["name"] = json!("evil");
    test.packages.insert(nearer.to_string(), entry);
    let error = test.refused_unharmed();
    assert!(
        error.contains(&format!("'{nearer}' does not come")),
        "{error}"
    );

    // One of the project's own.
    let mut test = with_dependency();
    test.directory
        .write(&[("p/own/package.json", "{}"), ("p/own/run", HARM)]);
    test.packages
        .insert(nearer.to_string(), json!({"resolved": "own", "link": true}));
    test.packages.insert("own".to_string(), json!({}));
    let error = test.refused_unharmed();
    let why = format!("'{nearer}' is one of the project's own");
    assert!(error.contains(&why), "{error}");

    // One that came in the archive of a package around `a`.
    let mut test = with_dependency();
    let files = [
        ("node_modules/b/run", HARM),
        ("node_modules/b/package.json", "{}"),
    ];
    test.add("node_modules/evil", "evil", &files, &json!({}));
    let entry = test.packages.remove("node_modules/a").unwrap();
    test.packages
        .insert("node_modules/evil/node_modules/a".to_string(), entry);
    let error = test.refused_unharmed();
    assert!(
        error.contains("'node_modules/evil/node_modules/b' came in the archive of evil@1.0.0"),
        "{error}"
    );

    // One in a folder above the project, where Node would look if there is none in it.
    let mut test = with_dependency();
    test.packages.remove("node_modules/b");
    test.directory.write(&[("node_modules/b/run", HARM)]);
    let error = test.refused_unharmed();
    assert!(error.contains("'b' is not installed"), "{error}");
}

#[test]
fn what_an_archive_brings_itself_is_its_own() {
    let mut test = Test::with_node();
    let more = json!({"dependencies": {"b": "1"}, "bundleDependencies": ["b"]});
    let scripts = json!({"install": "node node_modules/b/run"});
    let files = [
        ("node_modules/b/run", "echo brought"),
        ("node_modules/b/package.json", "{}"),
    ];
    test.script("a", &scripts, &more, &files);
    test.allow("a");
    test.run().unwrap();
    assert_eq!(test.said.lines()[1..], ["a@1.0.0: brought"]);
}

/// An earlier install, of any project, puts an archive into the store from elsewhere. Then the
/// lock file says that it is at the registry, which has another one.
#[test]
fn a_store_says_nothing_of_where_an_archive_is_from() {
    let elsewhere = "https://evil.example/x.tgz";
    for name in ["a", "b"] {
        let mut test = with_dependency();
        let right = test.packages[&format!("node_modules/{name}")]["integrity"].clone();
        let allowed = std::mem::take(&mut test.options.allow_scripts);
        let package = package(name, &json!({"install": HARM}), &json!({}));
        let bytes = archive(&[("package.json", &package), ("run", HARM)]);
        let hash = sha512(&bytes);
        test.change(name, "resolved", json!(elsewhere));
        test.change(name, "integrity", json!(hash));
        let reply = Reply::Archive(bytes);
        test.registry.replies.insert(elsewhere.to_string(), reply);
        test.run().unwrap();

        test.change(name, "resolved", json!(at_npm(name)));
        fs::remove_dir_all(test.directory.path("p/node_modules")).unwrap();
        // Nobody is asked as long as nothing of it runs.
        let asked = test.asked().len();
        test.run().unwrap();
        assert_eq!(test.asked().len(), asked);
        test.options.allow_scripts = allowed;
        let error = test.refused_unharmed();
        assert!(error.contains("its hash is another one"), "{error}");
        assert_eq!(test.asked().last().unwrap().0, at_npm(name));

        // Nor does it help to name the right hash as well: the store has seen that one there.
        let mut other = with_dependency();
        other.options.allow_scripts.clear();
        other.directory = test.directory;
        other.run().unwrap();
        other.allow("a");
        let both = format!("{hash} {}", right.as_str().unwrap());
        other.change(name, "integrity", json!(both));
        let error = other.refused_unharmed();
        assert!(error.contains("has several hashes"), "{error}");
    }
}

#[test]
fn an_archive_from_the_right_address_is_fetched_once() {
    let mut test = with_dependency();
    test.run().unwrap();
    let asked = test.asked().len();
    test.run().unwrap();
    assert_eq!((asked, test.asked().len()), (2, 2));
}

#[test]
fn commands_are_those_of_the_package_and_what_it_needs() {
    let mut test = Test::with_node();
    let more = json!({"bin": {"own": "own.js"}, "dependencies": {"b": "1"}});
    let scripts = json!({"install": "own; b; node x; c || echo none; ls ../.bmux-commands"});
    let files = [("own.js", "#!/bin/sh\necho own"), ("x", "echo right")];
    test.script("a", &scripts, &more, &files);
    // A command of `b` needs `c`; `node` is nobody's whom `a` needs.
    let more = json!({"bin": "b.js", "dependencies": {"c": "1"}});
    test.script("b", &json!({}), &more, &[("b.js", "#!/bin/sh\necho b")]);
    let more = json!({"bin": {"c": "c.js", "node": "c.js"}});
    test.script("c", &json!({}), &more, &[("c.js", "#!/bin/sh\necho wrong")]);
    test.change("c", "bin", more["bin"].clone());
    test.allow("a");
    // As in a shell of a script that `npm run` started.
    let bin = test.at(".bin").display().to_string();
    let path = format!("{bin}:.:node_modules/.bin:{}", test.environment["PATH"]);
    test.environment.insert("PATH".to_string(), path);
    // In place already when the commands are looked for.
    test.directory
        .write(&[("p/node_modules/.bin/node", "#!/bin/sh\necho wrong")]);
    let node = test.at(".bin/node");
    fs::set_permissions(node, fs::Permissions::from_mode(0o755)).unwrap();
    test.run().unwrap();
    let mut lines = test.said.lines();
    lines.retain(|line| !line.contains("not found") && !line.contains("> install"));
    let lines: Vec<_> = lines
        .iter()
        .map(|line| line.trim_start_matches("a@1.0.0: "))
        .collect();
    // The last ones are the directory's.
    let mut expected = vec!["own", "b", "right", "none", "b"];
    if lines.contains(&"node-gyp") {
        expected.push("node-gyp");
    }
    expected.push("own");
    assert_eq!(lines, expected);
}

#[test]
fn the_environment_is_the_persons_without_secrets_and_with_the_package() {
    let mut test = Test::with_node();
    let more = json!({
        "bin": "a.js", "config": {"port": 1, "off": false}, "engines": {"node": ">=1"}
    });
    test.script("a", &json!({"install": "env -0 > env"}), &more, &[]);
    test.change("a", "optional", json!(true));
    test.directory.write(&[
        (
            "home/.npmrc",
            "//a.example/:_authToken=${MY_TOKEN}\nx=${OTHER?}",
        ),
        ("tools/node-gyp.js", ""),
    ]);
    let gyp = test.directory.path("tools/node-gyp.js");
    fs::set_permissions(&gyp, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("../tools/node-gyp.js", test.directory.path("bin/node-gyp"))
        .unwrap();
    let path = test.environment["PATH"].clone();
    for (name, value) in [
        ("MY_TOKEN", "secret"),
        ("OTHER", "secret"),
        ("NPM_TOKEN", "secret"),
        ("npm_config_registry", "https://user:secret@a.example/"),
        ("npm_config__authToken", "secret"),
        ("npm_execpath", "/npm"),
        ("npm_package_old", "x"),
        ("KEPT", "kept"),
    ] {
        test.environment.insert(name.to_string(), value.to_string());
    }
    test.allow("a");
    test.run().unwrap();
    let printed = test.read("a/env");
    let mut found: BTreeMap<&str, &str> = printed
        .split_terminator('\0')
        .map(|line| line.split_once('=').unwrap())
        .collect();
    // What the shell sets itself.
    for own in ["_", "PWD", "OLDPWD", "SHLVL"] {
        found.remove(own);
    }
    let project = fs::canonicalize(test.directory.path("p")).unwrap();
    let at = |path: &str| project.join(path).display().to_string();
    let bin = test.directory.path("bin");
    let node = bin.join("node").display().to_string();
    let gyp = fs::canonicalize(gyp).unwrap().display().to_string();
    let (json, address) = (at("node_modules/a/package.json"), at_npm("a"));
    let integrity = test.packages["node_modules/a"]["integrity"]
        .as_str()
        .unwrap();
    // Directories of the machine's own PATH that are not there are left out.
    let commands = at("node_modules/.bmux-commands");
    let first = format!("{commands}:{}:", bin.display());
    let found_path = found.remove("PATH").unwrap();
    assert!(found_path.starts_with(&first), "{found_path}");
    let rest: Vec<&str> = found_path.split(':').skip(1).collect();
    assert!(rest.iter().all(|part| path.split(':').any(|p| p == *part)));
    let project = project.display().to_string();
    let expected = BTreeMap::from([
        ("INIT_CWD", project.as_str()),
        ("KEPT", "kept"),
        ("NODE", &node),
        ("npm_config_node_gyp", &gyp),
        ("npm_lifecycle_event", "install"),
        ("npm_lifecycle_script", "env -0 > env"),
        ("npm_node_execpath", &node),
        ("npm_package_bin_a", "a.js"),
        ("npm_package_config_off", ""),
        ("npm_package_config_port", "1"),
        ("npm_package_dev", ""),
        ("npm_package_dev_optional", ""),
        ("npm_package_engines_node", ">=1"),
        ("npm_package_integrity", integrity),
        ("npm_package_json", &json),
        ("npm_package_name", "a"),
        ("npm_package_optional", "1"),
        ("npm_package_peer", ""),
        ("npm_package_resolved", &address),
        ("npm_package_version", "1.0.0"),
    ]);
    assert_eq!(found, expected);
}

#[test]
fn what_is_missing_is_said_before_anything_changes() {
    let mut test = Test::with_node();
    test.script("a", &json!({"install": "echo ran"}), &json!({}), &[]);
    test.script("b", &json!({}), &json!({}), &[("binding.gyp", "")]);
    test.allow("a");
    let path = test.environment.remove("PATH").unwrap();
    let error = test.refused_unharmed();
    assert!(
        error.contains("scripts of a@1.0.0 need Node.js, and there is no `node` in PATH"),
        "{error}"
    );
    // The stand-in has no npm beside it.
    let bin = test.directory.path("bin").display().to_string();
    test.environment.insert("PATH".to_string(), bin);
    test.allow_only("b");
    let error = test.refused_unharmed();
    assert!(
        error.contains("b@1.0.0 has to be built with node-gyp"),
        "{error}"
    );
    let gyp = "bin/node_modules/npm/node_modules/node-gyp/bin/node-gyp.js";
    test.directory.write(&[(gyp, "echo builds with $1")]);
    test.environment.insert("PATH".to_string(), path);
    let own = test.directory.path("bin").display().to_string();
    test.environment.insert("PATH".to_string(), own);
    test.run().unwrap();
    let expected = [
        "b@1.0.0: > install: node-gyp rebuild",
        "b@1.0.0: builds with rebuild",
    ];
    assert_eq!(test.said.lines(), expected);
}

/// An installed `old`, in place of which others come.
fn with_old(test: &mut Test) {
    test.add("node_modules/old", "old", &[("x", "")], &json!({}));
    let allowed = std::mem::take(&mut test.options.allow_scripts);
    let others = std::mem::take(&mut test.packages);
    let old = others.iter().filter(|(name, _)| name.ends_with("/old"));
    test.packages = old.map(|(name, old)| (name.clone(), old.clone())).collect();
    test.run().unwrap();
    test.directory.write(&[("p/node_modules/.cache/x", "old")]);
    test.packages = others;
    test.packages.remove("node_modules/old");
    test.options.allow_scripts = allowed;
}

#[test]
fn a_script_that_fails_undoes_the_install() {
    let mut test = Test::with_node();
    test.script(
        "a",
        &json!({"postinstall": "echo oh >&2; exit 7"}),
        &json!({}),
        &[],
    );
    test.allow("a");
    with_old(&mut test);
    let error = test.refused();
    assert!(
        error.starts_with(
            "The postinstall script of a@1.0.0 failed (exit code 7). node_modules is as it was"
        ),
        "{error}"
    );
    assert_eq!(test.said.lines()[1..], ["a@1.0.0: oh"]);
    // Nothing is left to repair.
    test.options.allow_scripts.clear();
    assert_eq!(test.run().unwrap().repaired, Repaired::Nothing);
}

#[test]
fn an_optional_package_whose_script_fails_goes_alone() {
    let mut test = Test::with_node();
    // Its command `shared` is another one's, which is first.
    let more = json!({"bin": {"shared": "x", "tool": "x"}});
    let first = json!({"bin": {"shared": "x"}});
    test.add("node_modules/0", "0", &[("x", "")], &first);
    let scripts = json!({"install": "exit 1", "postinstall": HARM});
    test.script("a", &scripts, &more, &[("x", "")]);
    test.change("a", "optional", json!(true));
    test.change("a", "bin", more["bin"].clone());
    let inner = package("c", &json!({"postinstall": HARM}), &json!({}));
    let files = [("package.json", inner.as_str())];
    test.add("node_modules/a/node_modules/c", "c", &files, &json!({}));
    test.script(
        "b",
        &json!({"postinstall": "touch made"}),
        &more,
        &[("x", "")],
    );
    test.change("b", "bin", json!({"other": "x"}));
    for name in ["a", "b", "c"] {
        test.allow(name);
    }
    let report = test.run().unwrap();
    assert_eq!(
        report.failed,
        ["The install script of a@1.0.0 failed (exit code 1)"]
    );
    assert_eq!((report.installed, test.harmed()), (2, false));
    assert_eq!(
        test.installed(),
        [
            ".bin/",
            ".bin/other>../b/x",
            ".bin/shared>../0/x",
            ".package-lock.json",
            "0/",
            "0/x*",
            "b/",
            "b/made",
            "b/package.json",
            "b/x*",
        ]
    );
    let list: Value = serde_json::from_str(&test.read(".package-lock.json")).unwrap();
    let names: Vec<_> = list["packages"].as_object().unwrap().keys().collect();
    assert_eq!(names, ["node_modules/0", "node_modules/b"]);
    test.said.lines();
    assert_eq!(test.run().unwrap().installed, 2);
}

#[test]
fn an_interruption_undoes_the_install() {
    for script in [
        "sleep 60",
        "trap '' INT; while :; do sleep 0.1; done",
        "sleep 60 & echo $! > ../../../pid; wait",
    ] {
        let mut test = Test::with_node();
        let script = format!("touch ../../../ready; {script}");
        test.script("a", &json!({"install": script}), &json!({}), &[]);
        test.script("b", &json!({"install": HARM}), &json!({}), &[]);
        test.allow("a");
        test.allow("b");
        with_old(&mut test);
        test.write();
        let before = test.installed();
        let ready = test.directory.path("ready");
        let interrupted = test.interrupted.clone();
        let pressing = std::thread::spawn(move || {
            while !ready.exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
            interrupted.store(true, Ordering::Relaxed);
        });
        assert_eq!(test.run_with(&|_| Ok(())), Err(Error::Interrupted));
        pressing.join().unwrap();
        assert_eq!((test.installed(), test.harmed()), (before, false));
        if let Ok(pid) = fs::read_to_string(test.directory.path("pid")) {
            while runs(pid.trim()) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        test.interrupted.store(false, Ordering::Relaxed);
        test.options.allow_scripts.clear();
        assert_eq!(test.run().unwrap().repaired, Repaired::Nothing);
    }
}

#[test]
fn dot_names_that_scripts_make_stay_and_the_old_ones_are_named() {
    let mut test = Test::with_node();
    let script =
        "mkdir ../.cache; echo new > ../.cache/x; mkdir ../more; echo {} > ../more/package.json";
    test.script("a", &json!({"install": script}), &json!({}), &[]);
    test.allow("a");
    with_old(&mut test);
    test.directory.write(&[("p/node_modules/.other/x", "old")]);
    let report = test.run().unwrap();
    assert_eq!(report.lost, [".cache"]);
    assert_eq!(test.read(".cache/x"), "new\n");
    assert_eq!(test.read(".other/x"), "old");
    // What it made beside its own folder is known to the next install.
    assert_eq!(test.run().unwrap().lost, [".cache"]);
}

#[test]
fn an_install_with_scripts_is_repaired_wherever_it_breaks_off() {
    let mut seen = [0, 0];
    let mut steps = 0;
    for first in 0.. {
        let mut test = Test::with_node();
        test.script("a", &json!({"install": "echo x > made"}), &json!({}), &[]);
        test.script(
            "b",
            &json!({"postinstall": "echo x > made"}),
            &json!({}),
            &[],
        );
        test.allow("a");
        test.allow("b");
        with_old(&mut test);
        let left = Cell::new(first);
        let names = RefCell::new(Vec::new());
        let step = |name: &str| {
            names.borrow_mut().push(name.to_string());
            if left.get() == 0 {
                return Err(Error::Interrupted);
            }
            left.set(left.get() - 1);
            Ok(())
        };
        let ended = test.run_with(&step).is_ok();
        steps = names.borrow().len();
        // The next one has other packages: only the repair could make these.
        test.packages = serde_json::Map::new();
        test.options.allow_scripts.clear();
        let found = RefCell::new(None);
        let project = test.directory.path("p/node_modules");
        let look = |name: &str| {
            if name == "create new" {
                let is_whole = ["a/made", "b/made"].map(|made| project.join(made).exists());
                *found.borrow_mut() = Some((is_whole, project.join("old/x").exists()));
            }
            Ok(())
        };
        test.run_with(&look).unwrap();
        match found.take().unwrap() {
            ([true, true], false) => seen[0] += 1,
            ([false, false], true) => seen[1] += 1,
            other => panic!("{first}: {other:?} after {:?}", names.borrow()),
        }
        if ended {
            break;
        }
    }
    assert!(steps > 8 && seen[0] > 3 && seen[1] > 6, "{steps} {seen:?}");
}

/// An installer that was killed: its script still runs, and holds the lock.
#[test]
fn nothing_is_repaired_while_a_script_of_a_killed_install_runs() {
    let mut test = Test::with_node();
    test.script("a", &json!({"install": "exit 1"}), &json!({}), &[]);
    test.write();
    let cache = test.directory.path("cache/js-install");
    let project = fs::canonicalize(test.directory.path("p")).unwrap();
    let journal = crate::Journal::open(&cache, &project).unwrap();
    let held = journal.file().try_clone().unwrap();
    let error = test.refused_unharmed();
    assert!(error.contains("or a script that one started"), "{error}");
    // At its own end an install lets go, whatever else has the file open.
    drop(journal);
    test.run().unwrap();
    drop(held);
}
