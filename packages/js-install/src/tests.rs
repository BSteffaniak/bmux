//! Whole installs, from a registry inside of the test.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Cursor, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest as _, Sha512};

use crate::plan::System;
use crate::tar::make::{entry, zip};
use crate::testing::{Directory, tree};
use crate::{
    Answer, Around, Environment, Error, Network, Omit, Options, Repaired, Report, Url, base64,
    install_with,
};

/// Install scripts are for `sh` here.
#[cfg(unix)]
mod scripts;

#[derive(Clone)]
enum Reply {
    Archive(Vec<u8>),
    Status(u16),
    Redirect(&'static str),
    /// Breaks off in the middle.
    Cut(Vec<u8>),
    /// Never goes on after the first byte.
    Hangs,
    /// Fails this often, then gives the archive.
    Fails(u32, Vec<u8>),
}

/// Fails with an error, or waits for ever.
struct Stuck(bool);

impl Read for Stuck {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        if self.0 {
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        Err(io::Error::other("cut off"))
    }
}

#[derive(Default)]
struct Registry {
    replies: BTreeMap<String, Reply>,
    asked: Mutex<Vec<(String, Option<String>)>>,
    failed: AtomicU32,
}

impl Network for Registry {
    fn get(&self, address: &Url, authorization: Option<&str>) -> Result<Answer, String> {
        let address = address.as_str().to_string();
        let reply = self.replies.get(&address).cloned();
        let asked = (address, authorization.map(str::to_string));
        self.asked.lock().unwrap().push(asked);
        let answer = |status, location: Option<&str>, body: Box<dyn Read>| Answer {
            status,
            location: location.map(str::to_string),
            body,
        };
        Ok(match reply.unwrap_or(Reply::Status(404)) {
            Reply::Archive(bytes) => answer(200, None, Box::new(Cursor::new(bytes))),
            Reply::Status(status) => answer(status, None, Box::new(io::empty())),
            Reply::Redirect(to) => answer(302, Some(to), Box::new(io::empty())),
            Reply::Cut(bytes) => {
                let half = bytes[..bytes.len() / 2].to_vec();
                answer(200, None, Box::new(Cursor::new(half).chain(Stuck(false))))
            }
            Reply::Hangs => answer(200, None, Box::new(Cursor::new([31]).chain(Stuck(true)))),
            Reply::Fails(times, bytes) => {
                if self.failed.fetch_add(1, Ordering::Relaxed) < times {
                    return Err("no route".to_string());
                }
                answer(200, None, Box::new(Cursor::new(bytes)))
            }
        })
    }
}

/// A project with a lock file, a home and a registry.
struct Test {
    directory: Directory,
    registry: Registry,
    root: Value,
    packages: serde_json::Map<String, Value>,
    interrupted: Arc<AtomicBool>,
    environment: Environment,
    options: Options,
    said: Said,
}

/// What scripts printed.
#[derive(Clone, Default)]
struct Said(Arc<Mutex<Vec<String>>>);

impl Said {
    fn say(&self) -> crate::Say {
        let lines = Arc::clone(&self.0);
        Arc::new(move |label, line| lines.lock().unwrap().push(format!("{label}: {line}")))
    }

    #[cfg(unix)]
    fn lines(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let files = files
        .iter()
        .map(|(path, text)| entry(&format!("package/{path}"), b'0', 0o644, text.as_bytes()));
    zip(&files.collect::<Vec<_>>())
}

fn sha512(bytes: &[u8]) -> String {
    format!("sha512-{}", base64::encode(&Sha512::digest(bytes)))
}

fn at_npm(name: &str) -> String {
    format!("https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz")
}

impl Test {
    fn new() -> Self {
        let directory = Directory::new();
        directory.write(&[("home/x", ""), ("p/index.js", "")]);
        Self {
            directory,
            registry: Registry::default(),
            root: json!({"name": "p"}),
            packages: serde_json::Map::new(),
            interrupted: Arc::default(),
            environment: Environment::new(),
            options: Options::default(),
            said: Said::default(),
        }
    }

    /// Adds `name@1.0.0` with these files in `folder`, with more in its entry.
    fn add(&mut self, folder: &str, name: &str, files: &[(&str, &str)], more: &Value) {
        let bytes = archive(files);
        let mut entry = json!({
            "version": "1.0.0", "resolved": at_npm(name), "integrity": sha512(&bytes)
        });
        entry
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        self.packages.insert(folder.to_string(), entry);
        self.registry
            .replies
            .insert(at_npm(name), Reply::Archive(bytes));
    }

    fn with(names: &[&str]) -> Self {
        let mut test = Self::new();
        for name in names {
            test.add(
                &format!("node_modules/{name}"),
                name,
                &[("index.js", name)],
                &json!({}),
            );
        }
        test
    }

    fn write(&self) {
        let mut packages = self.packages.clone();
        packages.insert(String::new(), self.root.clone());
        let lock = json!({"name": "p", "lockfileVersion": 3, "packages": packages});
        self.directory.write(&[
            ("p/package.json", &self.root.to_string()),
            ("p/package-lock.json", &lock.to_string()),
        ]);
    }

    fn run_with(&mut self, step: crate::Step<'_>) -> Result<Report, Error> {
        self.write();
        let registry = Arc::new(std::mem::take(&mut self.registry));
        let around = Around {
            home: Some(self.directory.path("home")),
            cache: self.directory.path("cache"),
            environment: self.environment.clone(),
            network: registry.clone(),
            interrupted: Arc::clone(&self.interrupted),
            say: self.said.say(),
        };
        let system = System {
            os: "linux".to_string(),
            cpu: "x64".to_string(),
            libc: Some("glibc".to_string()),
        };
        let project = self.directory.path("p");
        let result = install_with(&project, &self.options, &around, &|_, _| {}, &system, step);
        self.registry = Registry {
            replies: registry.replies.clone(),
            asked: Mutex::new(registry.asked.lock().unwrap().clone()),
            failed: AtomicU32::new(0),
        };
        result
    }

    fn run(&mut self) -> Result<Report, String> {
        self.run_with(&|_| Ok(()))
            .map_err(|error| error.to_string())
    }

    /// The error, and nothing is changed or left.
    fn refused(&mut self) -> String {
        self.write();
        let before = tree(&self.directory.path("p"));
        let error = self.run().unwrap_err();
        assert_eq!(tree(&self.directory.path("p")), before);
        error
    }

    fn at(&self, name: &str) -> PathBuf {
        self.directory.path(&format!("p/node_modules/{name}"))
    }

    fn installed(&self) -> Vec<String> {
        tree(&self.directory.path("p/node_modules"))
    }

    fn asked(&self) -> Vec<(String, Option<String>)> {
        self.registry.asked.lock().unwrap().clone()
    }

    fn change(&mut self, name: &str, key: &str, value: Value) {
        self.packages[&format!("node_modules/{name}")][key] = value;
    }
}

#[test]
fn packages_go_where_the_lock_file_says() {
    let mut test = Test::new();
    let more = json!({"bin": {"tool": "cli.js"}, "dependencies": {"b": "1"}});
    test.add(
        "node_modules/a",
        "a",
        &[
            ("cli.js", "#!x\n"),
            ("package.json", r#"{"scripts":{"install":"x"}}"#),
        ],
        &more,
    );
    test.add(
        "node_modules/a/node_modules/b",
        "b",
        &[("inner", "")],
        &json!({"bin": {"b": "inner"}}),
    );
    test.add(
        "node_modules/@s/other",
        "b2",
        &[("outer", ""), ("binding.gyp", "")],
        &json!({"name": "b2"}),
    );
    test.packages.insert(
        "node_modules/own".into(),
        json!({"resolved": "packages/own", "link": true}),
    );
    test.packages.insert(
        "packages/own".into(),
        json!({"version": "1.0.0", "bin": {"own": "x.js"}}),
    );
    test.directory.write(&[
        ("p/packages/own/package.json", "{}"),
        ("p/packages/own/x.js", ""),
    ]);
    let report = test.run().unwrap();
    #[cfg(unix)]
    assert_eq!(
        test.installed(),
        [
            ".bin/",
            ".bin/own>../own/x.js",
            ".bin/tool>../a/cli.js",
            ".package-lock.json",
            "@s/",
            "@s/other/",
            "@s/other/binding.gyp",
            "@s/other/outer",
            "a/",
            "a/cli.js*",
            "a/node_modules/",
            "a/node_modules/.bin/",
            "a/node_modules/.bin/b>../b/inner",
            "a/node_modules/b/",
            "a/node_modules/b/inner*",
            "a/package.json",
            "own>../packages/own",
        ]
    );
    assert_eq!((report.installed, report.links), (4, 1));
    assert_eq!(report.with_scripts, ["a@1.0.0", "b2@1.0.0"]);
    assert_eq!(
        report.hosts.iter().collect::<Vec<_>>(),
        ["registry.npmjs.org"]
    );
    let list: Value =
        serde_json::from_str(&fs::read_to_string(test.at(".package-lock.json")).unwrap()).unwrap();
    let names: Vec<_> = list["packages"].as_object().unwrap().keys().collect();
    assert_eq!(
        names,
        [
            "node_modules/@s/other",
            "node_modules/a",
            "node_modules/a/node_modules/b",
            "node_modules/own",
            "packages/own"
        ]
    );

    // Again, from the store, in place of the first one.
    let asked = test.asked().len();
    let before = test.installed();
    assert_eq!(test.run().unwrap(), report);
    assert_eq!((test.asked().len(), test.installed()), (asked, before));
    let beside = tree(&test.directory.path("p"));
    assert!(
        beside.iter().all(|name| !name.starts_with(".node_modules")),
        "{beside:?}"
    );
}

#[test]
fn what_a_lock_file_may_not_ask_for() {
    for (key, value, why) in [
        ("integrity", json!(null), "a@1.0.0 has no hash"),
        ("integrity", json!("sha256-AAAA md5-AAAA"), "has no hash"),
        (
            "integrity",
            json!("sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk="),
            "--allow-sha1",
        ),
        (
            "integrity",
            json!("sha512-short sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk="),
            "has no hash",
        ),
        ("resolved", json!(null), "has no address"),
        (
            "resolved",
            json!("git+ssh://git@github.com/a/a.git#1"),
            "a@1.0.0",
        ),
        (
            "resolved",
            json!("file:../a.tgz"),
            "does not come from a registry",
        ),
        (
            "resolved",
            json!("http://registry.npmjs.org/a.tgz"),
            "without https",
        ),
        (
            "resolved",
            json!("https://me:pw@h.example/a.tgz"),
            "password in its address",
        ),
        ("os", json!(["win32"]), "not for this system"),
        ("os", json!("!linux"), "not for this system"),
        ("cpu", json!(["arm64", "arm"]), "not for this system"),
        ("libc", json!(["musl"]), "not for this system"),
        ("inBundle", json!(true), "has to come in the archive"),
    ] {
        let mut test = Test::with(&["a", "b"]);
        test.change("a", key, value.clone());
        let error = test.refused();
        assert!(error.contains(why), "{key} {value}: {error}");
        assert!(!error.contains("pw"), "{error}");
    }
    for folder in [
        "node_modules/../../x",
        "/x",
        "node_modules/a/b",
        "node_modules/.bin",
        "node_modules/con",
        "../node_modules/a",
        "node_modules/a/node_modules/../../../../x",
        "node_modules",
    ] {
        let mut test = Test::with(&["a"]);
        test.add(folder, "x", &[("index.js", "")], &json!({}));
        let error = test.run();
        // Folders outside of any `node_modules` are the project's own: nothing is put there.
        let left = tree(&test.directory.path(""));
        assert!(
            left.iter()
                .all(|name| !name.contains("/x") || name.starts_with("home")),
            "{left:?}"
        );
        if folder.starts_with("node_modules") {
            assert!(
                error.unwrap_err().contains("no folder for a package"),
                "{folder}"
            );
        }
    }
    for target in ["../out", "/etc", "", "node_modules/a", "none"] {
        let mut test = Test::with(&["a"]);
        test.packages.insert(
            "node_modules/l".into(),
            json!({"resolved": target, "link": true}),
        );
        assert!(test.refused().contains("is a link to"), "{target}");
    }
}

#[cfg(unix)]
#[test]
fn a_workspace_stays_in_the_project() {
    let mut test = Test::with(&["a"]);
    test.packages.insert(
        "node_modules/l".into(),
        json!({"resolved": "packages/l", "link": true}),
    );
    test.packages
        .insert("packages/l".into(), json!({"dependencies": {"a": "1"}}));
    test.directory
        .write(&[("out/package.json", "{}"), ("p/packages/x", "")]);
    std::os::unix::fs::symlink("../../out", test.directory.path("p/packages/l")).unwrap();
    assert!(test.refused().contains("leads out of this project"));
    fs::remove_file(test.directory.path("p/packages/l")).unwrap();
    test.directory.write(&[("p/packages/l/package.json", "{}")]);
    assert!(test.refused().contains("package.json of 'packages/l'"));
    test.add(
        "node_modules/l/node_modules/b",
        "b",
        &[("x", "")],
        &json!({}),
    );
    test.directory
        .write(&[("p/packages/l/package.json", r#"{"dependencies":{"a":"1"}}"#)]);
    assert!(test.refused().contains("is a link"));
    test.packages.remove("node_modules/l/node_modules/b");
    test.add("packages/l/node_modules/b", "b", &[("x", "")], &json!({}));
    assert!(test.refused().contains("needs its own node_modules"));
}

#[test]
fn what_is_left_out() {
    let mut test = Test::with(&[
        "dev", "opt", "both", "peer", "win", "winonly", "shared", "needs", "a",
    ]);
    for (name, key) in [
        ("dev", "dev"),
        ("opt", "optional"),
        ("both", "devOptional"),
        ("peer", "peer"),
        ("win", "optional"),
        ("winonly", "optional"),
        ("shared", "optional"),
        ("needs", "optional"),
    ] {
        test.change(name, key, json!(true));
    }
    test.root =
        json!({"optionalDependencies": {"needs": "1", "opt": "1"}, "dependencies": {"a": "1"}});
    test.change("needs", "dependencies", json!({"win": "1", "shared": "1"}));
    test.change("opt", "dependencies", json!({"shared": "1"}));
    test.change("win", "os", json!(["win32"]));
    test.change("win", "dependencies", json!({"winonly": "1"}));
    let mut names = |omit: Option<&[&str]>| {
        test.options.omit = omit.map(|words| Omit::from_words(words.iter().copied()).unwrap());
        let report = test.run().unwrap();
        let names = test
            .installed()
            .into_iter()
            .filter(|name| name.matches('/').count() == 1 && name.ends_with('/'));
        let names: Vec<String> = names
            .map(|name| name.trim_end_matches('/').to_string())
            .collect();
        assert_eq!(report.installed, names.len());
        (
            names.join(" "),
            report.omitted,
            report.other_systems.join(" "),
        )
    };
    let expect =
        |names: &str, omitted, other: &str| (names.to_string(), omitted, other.to_string());
    assert_eq!(
        names(None),
        expect("a both dev opt peer shared", 0, "win@1.0.0")
    );
    assert_eq!(
        names(Some(&["dev"])),
        expect("a both opt peer shared", 1, "win@1.0.0")
    );
    assert_eq!(names(Some(&["optional"])), expect("a both dev peer", 5, ""));
    assert_eq!(
        names(Some(&["dev", "optional", "peer"])),
        expect("a", 8, "")
    );

    let omitted = |test: &mut Test| test.run().unwrap().omitted;
    test.options.omit = None;
    test.environment
        .insert("NODE_ENV".into(), "production".into());
    assert_eq!(omitted(&mut test), 1);
    test.directory
        .write(&[("home/.npmrc", "omit[]=dev\nomit[]=optional")]);
    assert_eq!(omitted(&mut test), 7);
    test.directory.write(&[("p/.npmrc", "omit=peer")]);
    assert_eq!(omitted(&mut test), 1);
    test.directory.write(&[("p/.npmrc", "omit=all")]);
    assert!(test.run().unwrap_err().contains(".npmrc: omit is"));
}

#[test]
fn archives_have_to_be_the_right_ones() {
    let other = archive(&[("index.js", "other")]);
    for (reply, why) in [
        (
            Reply::Archive(other.clone()),
            "registry.npmjs.org has for b@1.0.0 is not what",
        ),
        (Reply::Cut(other), "cut off"),
        (Reply::Status(404), "does not have b@1.0.0"),
        (Reply::Status(401), "belongs into ~/.npmrc"),
        (Reply::Status(500), "answers 500"),
        (Reply::Redirect("http://h.example/b"), "without https"),
        (Reply::Redirect(""), "too many redirects"),
    ] {
        let mut test = Test::with(&["a", "b", "c"]);
        test.run().unwrap();
        let bytes = archive(&[("index.js", "new")]);
        test.change("b", "integrity", json!(sha512(&bytes)));
        test.registry.replies.insert(at_npm("b"), reply);
        let error = test.refused();
        assert!(error.contains(why), "{error}");
        // The right one, after it failed twice.
        test.registry
            .replies
            .insert(at_npm("b"), Reply::Fails(2, bytes));
        test.run().unwrap();
        assert_eq!(fs::read_to_string(test.at("b/index.js")).unwrap(), "new");
    }
}

#[test]
fn sha1_is_taken_when_it_is_allowed() {
    let mut test = Test::with(&["a", "b"]);
    let Some(Reply::Archive(bytes)) = test.registry.replies.get(&at_npm("a")).cloned() else {
        panic!("no archive");
    };
    let weak = format!("sha1-{}", base64::encode(&Sha1::digest(&bytes)));
    test.change("a", "integrity", json!(weak));
    test.options.allow_sha1 = true;
    assert_eq!(test.run().unwrap().sha1, 1);
    // It never decides where there is a better one.
    let both = format!("{weak} {}", sha512(b"other"));
    test.change("a", "integrity", json!(both));
    assert!(test.refused().contains("is not what"));
}

#[test]
fn registries_and_tokens() {
    let mut test = Test::with(&["a", "b"]);
    let mirror = "https://m.example/npm/a/-/a-1.0.0.tgz";
    let reply = test.registry.replies.remove(&at_npm("a")).unwrap();
    test.registry
        .replies
        .insert(mirror.to_string(), Reply::Redirect("https://cdn.example/a"));
    test.registry
        .replies
        .insert("https://cdn.example/a".to_string(), reply);
    test.change("b", "resolved", json!("https://other.example/b.tgz"));
    let reply = test.registry.replies.remove(&at_npm("b")).unwrap();
    test.registry
        .replies
        .insert("https://other.example/b.tgz".to_string(), reply);
    test.environment.insert("T".into(), "secret".into());
    test.directory.write(&[
        (
            "home/.npmrc",
            "//m.example/npm/:_authToken=${T}\n//registry.npmjs.org/:_authToken=x",
        ),
        (
            "p/.npmrc",
            "registry=https://m.example/npm\n//other.example/:_authToken=mine\nallow-scripts=a",
        ),
    ]);
    let report = test.run().unwrap();
    assert_eq!(report.project_registries, ["https://m.example/npm"]);
    assert!(report.ignored_token);
    let mut asked = test.asked();
    asked.sort();
    let to = |address: &str, token: Option<&str>| (address.to_string(), token.map(str::to_string));
    assert_eq!(
        asked,
        [
            to("https://cdn.example/a", None),
            to(mirror, Some("Bearer secret")),
            to("https://other.example/b.tgz", None),
        ]
    );
}

#[test]
fn the_store_knows_where_an_archive_came_from() {
    let mut test = Test::with(&["a"]);
    test.run().unwrap();
    let hash = test.packages["node_modules/a"]["integrity"]
        .as_str()
        .unwrap()
        .to_string();
    let store = crate::store::Store::new(test.directory.path("cache/js-install/archives"));
    let hash = crate::plan::Hash::parse(&hash).unwrap();
    assert!(store.open(&hash).is_some() && store.came_from(&hash, &at_npm("a")));
    assert!(!store.came_from(&hash, &at_npm("b")));
    // One that was changed is not used.
    let files = tree(&test.directory.path("cache/js-install/archives"));
    let file = files
        .iter()
        .find(|name| name.len() > 100 && !name.contains('.'))
        .unwrap();
    fs::write(
        test.directory.path("cache/js-install/archives").join(file),
        "bad",
    )
    .unwrap();
    assert!(store.open(&hash).is_none());
    test.run().unwrap();
    assert_eq!(test.asked().len(), 2);
    assert!(store.open(&hash).is_some());
}

#[test]
fn what_killed_installs_left_in_the_store_goes_after_a_day() {
    let mut test = Test::with(&["a"]);
    let archives = "cache/js-install/archives";
    let (old, new) = (
        format!("{archives}/part-1-0"),
        format!("{archives}/part-2-0"),
    );
    test.directory.write(&[(&old, ""), (&new, "")]);
    let long_ago = std::time::SystemTime::now() - Duration::from_hours(25);
    let path = test.directory.path(&old);
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(long_ago).unwrap();
    test.run().unwrap();
    let is_there = |name: &str| test.directory.path(name).exists();
    assert_eq!((is_there(&old), is_there(&new)), (false, true));
}

#[test]
fn package_json_has_to_fit() {
    let mut test = Test::with(&["a"]);
    test.root = json!({"dependencies": {"a": "1"}});
    test.write();
    let run = |test: &mut Test, text: &str| {
        // As `write` would undo it.
        let root = test.root.clone();
        let lock = fs::read_to_string(test.directory.path("p/package-lock.json")).unwrap();
        test.root = serde_json::from_str(text).unwrap();
        test.packages.clear();
        test.write();
        test.directory.write(&[("p/package-lock.json", &lock)]);
        test.root = root;
        let around = Around {
            home: None,
            cache: test.directory.path("cache"),
            environment: Environment::new(),
            network: Arc::new(Registry::default()),
            interrupted: Arc::default(),
            say: Said::default().say(),
        };
        crate::install(
            &test.directory.path("p"),
            &Options::default(),
            &around,
            &|_, _| {},
        )
    };
    let error = run(&mut test, r#"{"dependencies": {"a": "2"}}"#)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("package.json and package-lock.json do not fit: dependencies of 'a'"),
        "{error}"
    );
    fs::remove_file(test.directory.path("p/package-lock.json")).unwrap();
    test.directory.write(&[("p/pnpm-lock.yaml", "")]);
    let around = Around {
        home: None,
        cache: test.directory.path("cache"),
        environment: Environment::new(),
        network: Arc::new(Registry::default()),
        interrupted: Arc::default(),
        say: Said::default().say(),
    };
    let error = crate::install(
        &test.directory.path("p"),
        &Options::default(),
        &around,
        &|_, _| {},
    );
    assert!(error.unwrap_err().to_string().contains("pnpm install"));
}

#[test]
fn what_somebody_put_there_is_kept() {
    let mut test = Test::with(&["a"]);
    test.directory.write(&[
        ("p/node_modules/mine/x", ""),
        ("p/node_modules/.cache/x", ""),
    ]);
    assert!(test.refused().contains("--replace"));
    test.options.replace = true;
    assert!(test.run().unwrap().kept_old);
    assert_eq!(test.installed(), [".package-lock.json", "a/", "a/index.js"]);
    let old = tree(&test.directory.path("p/node_modules.old"));
    assert_eq!(old, [".cache/", ".cache/x", "mine/", "mine/x"]);
    assert!(!test.run().unwrap().kept_old);
    test.directory.write(&[("p/node_modules/mine/x", "")]);
    assert!(test.refused().contains("node_modules.old already"));
}

#[test]
fn an_archive_may_bring_packages() {
    let mut test = Test::new();
    let files = [
        ("index.js", ""),
        ("node_modules/b/x", ""),
        ("node_modules/c/x", ""),
        ("node_modules/d/old", ""),
    ];
    test.add("node_modules/a", "a", &files, &json!({}));
    test.packages.insert(
        "node_modules/a/node_modules/b".into(),
        json!({"version": "1.0.0", "inBundle": true}),
    );
    test.add(
        "node_modules/a/node_modules/d",
        "d",
        &[("new", "")],
        &json!({}),
    );
    assert_eq!(test.run().unwrap().installed, 3);
    let installed = test.installed();
    assert!(installed.contains(&"a/node_modules/d/new".to_string()));
    assert!(!installed.contains(&"a/node_modules/d/old".to_string()));
    // Nobody listed `c`, but it is not taken for the person's next time.
    test.run().unwrap();
}

#[test]
fn an_interruption_changes_nothing_even_if_a_server_hangs() {
    let mut test = Test::with(&["a", "b"]);
    test.registry.replies.insert(at_npm("b"), Reply::Hangs);
    let flag = Arc::clone(&test.interrupted);
    let waits = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    assert_eq!(test.refused(), "Interrupted");
    waits.join().unwrap();
}

#[test]
fn an_interruption_is_told_as_one_when_all_threads_end_first() {
    for _ in 0..20 {
        let mut test = Test::with(&["a"]);
        test.interrupted.store(true, Ordering::Relaxed);
        assert_eq!(test.refused(), "Interrupted");
    }
}

#[test]
fn every_way_of_breaking_off_is_repaired_by_the_next_install() {
    for has_old in [false, true] {
        for limit in 0.. {
            let mut test = Test::with(&["a"]);
            if has_old {
                test.run().unwrap();
                test.add("node_modules/a", "a", &[("new.js", "")], &json!({}));
            }
            let left = Cell::new(limit);
            let result = test.run_with(&|_| match left.get() {
                0 => Err(Error::Interrupted),
                steps => {
                    left.set(steps - 1);
                    Ok(())
                }
            });
            let repaired = test.run().unwrap().repaired;
            let file = if has_old { "a/new.js" } else { "a/index.js" };
            assert_eq!(test.installed(), [".package-lock.json", "a/", file]);
            if result.is_ok() {
                assert_eq!(repaired, Repaired::Nothing);
                assert!(limit >= 4);
                break;
            }
        }
    }
}

#[test]
fn two_installs_do_not_run_at_once() {
    let mut test = Test::with(&["a"]);
    let project = fs::canonicalize(test.directory.path("p")).unwrap();
    let held =
        crate::journal::Journal::open(&test.directory.path("cache/js-install"), &project).unwrap();
    assert!(test.refused().contains("Another install is running"));
    drop(held);
    test.run().unwrap();
}

/// A clone can bring links and states under the names that this uses itself. What they lead to is
/// a made-up home beside the project.
#[cfg(unix)]
#[test]
fn a_project_cannot_pass_a_home_for_an_old_directory() {
    let mut test = Test::with(&["a"]);
    test.directory
        .write(&[("home/.ssh/key", "secret"), ("home/.config/x", "")]);
    let state = r#"{"scripts_due":false,"keep_old":false}"#;
    test.directory
        .write(&[("p/node_modules/.bmux-install", state)]);
    let old = test.directory.path("p/.node_modules.bmux-old");
    std::os::unix::fs::symlink("../home", old).unwrap();
    let home = tree(&test.directory.path("home"));
    let error = test.refused();
    assert!(error.contains(".node_modules.bmux-old"), "{error}");
    assert_eq!(tree(&test.directory.path("home")), home);
}

#[cfg(unix)]
#[test]
fn one_name_in_two_spellings_is_refused_at_every_level() {
    let same = crate::files::Same {
        ignores_case: true,
        normalizes: true,
    };
    for folders in [
        &["node_modules/A", "node_modules/a/node_modules/b"][..],
        &["node_modules/@S/x", "node_modules/@s/y"],
        &[
            "node_modules/x/node_modules/a",
            "node_modules/X/node_modules/b",
        ],
    ] {
        let error = crate::one_name(folders.iter().copied(), same).unwrap_err();
        assert!(error.to_string().contains("are one name here"), "{error}");
        crate::one_name(folders.iter().copied(), crate::files::Same::default()).unwrap();
    }
    let good = [
        "node_modules/a",
        "node_modules/a/node_modules/b",
        "node_modules/a/node_modules/a",
    ];
    crate::one_name(good.into_iter(), same).unwrap();
}

#[cfg(unix)]
#[test]
fn a_command_of_a_workspace_changes_nothing_outside() {
    use std::os::unix::fs::PermissionsExt as _;
    let mut test = Test::with(&["a"]);
    let link = json!({"resolved": "own", "link": true});
    test.packages.insert("node_modules/own".into(), link);
    let bin = json!({"bin": {"evil": "evil", "dir": "d/f", "good": "good"}});
    test.packages.insert("own".into(), bin);
    test.directory.write(&[
        ("p/own/package.json", "{}"),
        ("p/own/real", ""),
        ("home/f", ""),
    ]);
    let own = |name: &str| test.directory.path(&format!("p/own/{name}"));
    std::os::unix::fs::symlink("../../home/f", own("evil")).unwrap();
    std::os::unix::fs::symlink("../../home", own("d")).unwrap();
    std::os::unix::fs::symlink("real", own("good")).unwrap();
    test.run().unwrap();
    let mode = fs::metadata(test.directory.path("home/f"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0);
    let bins: Vec<_> = test
        .installed()
        .into_iter()
        .filter(|n| n.starts_with(".bin/"))
        .collect();
    assert_eq!(bins, [".bin/", ".bin/good>../own/good"]);
}
