//! That nothing gets past the permissions.
#![allow(clippy::disallowed_methods)] // One test reads the sources.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use bmux_js_resolve::FileKind;

use super::{Failure, Machine};
use crate::access::{Access, Need, Permissions, Place};
use crate::system::{Stream, System};

/// A system that has some files and links, and notes what is read.
#[derive(Default)]
struct Pretend {
    files: Vec<&'static str>,
    links: BTreeMap<&'static str, &'static str>,
    read: RefCell<Vec<PathBuf>>,
}

impl Pretend {
    fn note(&self, path: &Path) {
        self.read.borrow_mut().push(path.to_path_buf());
    }
}

impl System for Pretend {
    fn write(&self, _: Stream, _: &[u8]) -> io::Result<()> {
        Ok(())
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        self.note(path);
        Ok(String::new())
    }

    fn read_start(&self, path: &Path, _: usize) -> io::Result<Vec<u8>> {
        self.note(path);
        Ok(Vec::new())
    }

    fn kind(&self, path: &Path) -> Option<FileKind> {
        let mut files = self.files.iter().map(Path::new);
        files.any(|file| file == path).then_some(FileKind::File)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        if let Some(target) = self.link(path) {
            if path.ends_with(&target) {
                return Err(io::Error::other("a circle"));
            }
            return self.canonicalize(&path.parent().unwrap().join(target));
        }
        let mut files = self.files.iter().map(Path::new);
        if files.any(|file| file.starts_with(path)) {
            return Ok(path.to_path_buf());
        }
        Err(io::ErrorKind::NotFound.into())
    }

    fn link(&self, path: &Path) -> Option<PathBuf> {
        self.links.get(path.to_str()?).map(PathBuf::from)
    }

    fn wall_ms(&self) -> f64 {
        0.0
    }

    fn elapsed(&self) -> Duration {
        Duration::ZERO
    }

    fn sleep(&self, _: Duration) {}

    fn random_seed(&self) -> u64 {
        1
    }

    fn time_zone(&self) -> Option<String> {
        None
    }
}

/// The public methods of [`Machine`], and whether their description names a permission.
fn methods() -> BTreeMap<String, bool> {
    let source = include_str!("../machine.rs");
    let mut found = BTreeMap::new();
    let mut described = String::new();
    for line in source.lines().map(str::trim) {
        if let Some(text) = line.strip_prefix("///") {
            described.push_str(text);
            continue;
        }
        if line.starts_with("#[") {
            continue;
        }
        let function = line.strip_prefix("pub ").and_then(|line| {
            let line = line.strip_prefix("const ").unwrap_or(line);
            line.strip_prefix("fn ")
        });
        if let Some(function) = function {
            let name = function.split('(').next().unwrap();
            let needs = described.contains("Needs [`Need::");
            assert!(
                name == "new" || needs || described.contains("Needs nothing"),
                "{name} does not say what it needs"
            );
            found.insert(name.to_string(), needs);
        }
        described.clear();
    }
    found
}

#[test]
fn every_method_that_needs_a_permission_refuses_without() {
    let system = Rc::new(Pretend {
        files: vec!["/p/main.js", "/p/other.js"],
        ..Pretend::default()
    });
    let closed = Access::Restricted(Permissions::default());
    let machine = Machine::new(
        Rc::clone(&system) as Rc<dyn System>,
        &closed,
        Path::new("/p"),
    );
    machine.program_file(Path::new("/p/main.js")).unwrap();
    let other = Path::new("/p/other.js");

    let failed = |failure: Failure| match failure {
        Failure::Denied(denied) => denied,
        Failure::System(error) => panic!("not denied: {error}"),
    };
    let mut parent = 1;
    if parent == i32::try_from(std::process::id()).unwrap() {
        parent = 2;
    }
    // Signal 0 and the priority of a process that is not there: harmless if they get through.
    let refused = [
        ("read", failed(machine.read(other).unwrap_err())),
        (
            "read_start",
            failed(machine.read_start(other, 1).unwrap_err()),
        ),
        ("kind", machine.kind(other).unwrap_err()),
        (
            "canonicalize",
            failed(machine.canonicalize(other).unwrap_err()),
        ),
        ("kill", machine.kill(parent, 0).unwrap_err()),
        (
            "set_priority",
            machine.set_priority(i32::MAX, 0).unwrap_err(),
        ),
    ];
    assert!(system.read.borrow().is_empty());
    for (name, denied) in &refused {
        let need = match *name {
            "kill" | "set_priority" => Need::ChildProcess,
            _ => Need::Read,
        };
        assert_eq!(denied.need, need, "{name}");
        assert_eq!(denied.path.is_some(), need == Need::Read, "{name}");
    }

    let tested: BTreeSet<_> = refused
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    let needing = methods().into_iter().filter(|(_, needs)| *needs);
    assert_eq!(
        needing.map(|(name, _)| name).collect::<BTreeSet<_>>(),
        tested
    );

    // What needs none: a new one is looked at here.
    let free = methods().into_iter().filter(|(_, needs)| !needs);
    assert_eq!(
        free.map(|(name, _)| name).collect::<Vec<_>>(),
        [
            "elapsed",
            "is_in_project",
            "is_own_manifest",
            "is_restricted",
            "new",
            "own_manifest",
            "permits",
            "priority",
            "program_file",
            "random_seed",
            "sleep",
            "time_zone",
            "unread_module",
            "wall_ms",
            "write",
        ]
    );
}

/// `clippy.toml` refuses the functions of `std`, but not those of other crates.
#[test]
fn only_the_machine_uses_the_crates_that_reach_the_system() {
    fn look(directory: &Path, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                look(&path, found);
            } else if path.extension().is_some_and(|end| end == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                let crates = ["rustix", "sysinfo", "libc", "windows_sys"];
                if crates
                    .iter()
                    .any(|name| source.contains(&format!("{name}::")))
                {
                    found.insert(path.file_name().unwrap().to_string_lossy().into_owned());
                }
            }
        }
    }
    let mut found = BTreeSet::new();
    look(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut found,
    );
    assert_eq!(found.into_iter().collect::<Vec<_>>(), ["os.rs"]);
}

#[test]
fn a_program_reads_itself_and_may_end_itself() {
    let system = Rc::new(Pretend {
        files: vec!["/p/main.js", "/p/package.json", "/p/a/package.json"],
        ..Pretend::default()
    });
    let closed = Access::Restricted(Permissions::default());
    let machine = Machine::new(system, &closed, Path::new("/"));
    let main = Path::new("/p/main.js");
    machine.program_file(main).unwrap();
    assert!(machine.read(main).is_ok());
    assert!(!machine.permits(Need::Write, Some(main)));
    assert_eq!(
        machine
            .kill(i32::try_from(std::process::id()).unwrap(), 0)
            .ok(),
        Some(if cfg!(unix) {
            Ok(())
        } else {
            super::os::kill(0, 0)
        })
    );
    // The resolver sees its package.json, scripts do not.
    let manifest = Path::new("/p/package.json");
    assert!(machine.read(manifest).is_err());
    assert!(matches!(machine.own_manifest(manifest, 1), Some(Ok(_))));
    assert!(
        machine
            .own_manifest(Path::new("/p/a/package.json"), 1)
            .is_none()
    );
    assert!(machine.own_manifest(main, 1).is_none());
}

#[test]
fn paths_count_where_links_lead() {
    let system = Rc::new(Pretend {
        files: vec!["/in/a", "/out/secret", "/in/deep/b"],
        links: BTreeMap::from([
            ("/in/link", "/out/secret"),
            ("/in/up", "../out"),
            ("/in/new", "/out/new"),
            ("/in/hop", "hop2"),
            ("/in/hop2", "../out/x/y"),
            ("/in/circle", "circle"),
            ("/out/back", "/in/a"),
            ("/granted", "/in/deep"),
        ]),
        ..Pretend::default()
    });
    let access = |read: &[&str]| {
        Access::Restricted(Permissions {
            read: read.iter().map(|path| Place::Under(path.into())).collect(),
            ..Permissions::default()
        })
    };
    let machine = Machine::new(
        Rc::clone(&system) as Rc<dyn System>,
        &access(&["/in"]),
        Path::new("/"),
    );
    for (path, may) in [
        ("/in/a", true),
        ("/in/missing", true),
        ("/in/missing/deeper", true),
        ("/out/back", true),
        ("/inside", false),
        ("/out/secret", false),
        ("/in/link", false),
        ("/in/up", false),
        ("/in/up/secret", false),
        ("/in/up/missing", false),
        ("/in/new", false),
        ("/in/hop", false),
        ("/in/circle", false),
        ("/in/missing/..", false),
        ("/in/missing/../../out/secret", false),
    ] {
        let path = Path::new(path);
        assert_eq!(
            machine.permits(Need::Read, Some(path)),
            may,
            "{}",
            path.display()
        );
        assert_eq!(!matches!(machine.read(path), Err(Failure::Denied(_))), may);
    }
    // What is read is where the link led when it was checked.
    let read = system.read.borrow();
    assert!(read.iter().all(|path| path.starts_with("/in")), "{read:?}");

    // A granted link opens what it leads to.
    let machine = Machine::new(
        Rc::clone(&system) as Rc<dyn System>,
        &access(&["/granted"]),
        Path::new("/"),
    );
    assert!(machine.permits(Need::Read, Some(Path::new("/in/deep/b"))));
    assert!(!machine.permits(Need::Read, Some(Path::new("/in/a"))));
}

#[test]
fn errors_tell_nothing_about_closed_places() {
    let system = Rc::new(Pretend {
        files: vec![
            "/home/me/package.json",
            "/home/me/loose/main.js",
            "/home/me/p/package.json",
            "/home/me/p/src/main.js",
            "/home/me/p/node_modules/d/package.json",
            "/home/me/p/node_modules/d/i.js",
            "/home/me/q/package.json",
            "/home/me/q/node_modules/e/package.json",
            "/home/me/q/node_modules/e/i.js",
            "/home/me/q/lib/m.js",
        ],
        links: BTreeMap::from([
            ("/home/me/p/out", "/home/me/q/lib"),
            ("/home/me/p/node_modules/w", "/home/me/q/lib"),
            ("/home/me/p/node_modules/@s/w", "/home/me/q/lib"),
            ("/home/me/in", "/home/me/p/src"),
        ]),
        ..Pretend::default()
    });
    let closed = Access::Restricted(Permissions {
        home: Some("/home/me".into()),
        ..Permissions::default()
    });
    let opening = |main: &str, path: &str, module: bool| {
        let machine = Machine::new(
            Rc::clone(&system) as Rc<dyn System>,
            &closed,
            Path::new("/"),
        );
        machine.program_file(Path::new(main)).unwrap();
        let path = Path::new(path);
        let denied = if module {
            machine.unread_module(path)
        } else {
            machine.kind(path).unwrap_err()
        };
        assert_eq!(denied.path.as_deref(), Some(path));
        denied.opening.unwrap()
    };
    let main = "/home/me/p/src/main.js";
    for (main, path, module, expected) in [
        (main, "/home/me/p/x", false, "/home/me/p"),
        (main, "/home/me/p/node_modules/d/i.js", true, "/home/me/p"),
        // The project of the program is no secret, also when a link leads there.
        (main, "/home/me/in/main2.js", false, "/home/me/p"),
        // Not where links lead, nor that there is a package.json above.
        (main, "/home/me/p/out", false, "/home/me/p/out"),
        (main, "/home/me/p/out/m.js", true, "/home/me/p/out"),
        (
            main,
            "/home/me/p/node_modules/w/m.js",
            true,
            "/home/me/p/node_modules/w",
        ),
        (
            main,
            "/home/me/p/node_modules/@s/w/m.js",
            true,
            "/home/me/p/node_modules/@s/w",
        ),
        (
            main,
            "/home/me/q/node_modules/e/i.js",
            true,
            "/home/me/q/node_modules/e",
        ),
        (main, "/home/me/node_modules", true, "/home/me/node_modules"),
        (main, "/home/me/q/lib/m.js", true, "/home/me/q/lib"),
        (main, "/home/me/q/x", false, "/home/me/q/x"),
        (main, "/home/me/q/none/../x", false, "/home/me/q/x"),
        (main, "/home/me/x.js", true, "/home/me/x.js"),
        (main, "/etc/x", false, "/etc/x"),
        (
            "/home/me/loose/main.js",
            "/home/me/loose/x",
            true,
            "/home/me/loose",
        ),
        ("/home/me/package.json", "/home/me/x", true, "/home/me/x"),
    ] {
        assert_eq!(opening(main, path, module), Path::new(expected), "{path}");
    }
}
