//! A shader pack from its folder to a window's list of shaders and back.
//!
//! `examples/shader-pack` is published and signed, installed into an empty
//! bmux home without a server, updated, rolled back and removed, with the
//! commands a person uses. Its shaders have to be listed and load each time.
#![cfg(feature = "bundled-plugin-marketplace")]
#[allow(dead_code)] // Reuse isolated directories and binary selection only.
mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use bmux_plugin_repository::{Clock, Keep, PublishOptions, publish, read_key_file};
use bmux_render_shaders::{Catalog, Source};

const PACK: &str = "example.shader_pack";

/// An empty bmux home, a copy of the pack and a repository.
struct Home {
    root: support::TempDirGuard,
}

/// What a command printed, and whether it said all went well.
struct Ran {
    good: bool,
    output: String,
    errors: String,
}

impl Home {
    fn new() -> Self {
        let home = Self {
            root: support::TempDirGuard::new("shader-pack"),
        };
        for directory in ["config", "data", "state", "logs", "runtime"] {
            let path = home.path(directory);
            std::fs::create_dir(&path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/shader-pack");
        copy(&example, &home.path("pack"));
        home
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn run(&self, arguments: &[&str]) -> Ran {
        let mut command = Command::new(support::bmux_binary());
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("BMUX_") {
                command.env_remove(key);
            }
        }
        for (key, directory) in [
            ("HOME", ""),
            ("BMUX_CONFIG_DIR", "config"),
            ("BMUX_DATA_DIR", "data"),
            ("BMUX_STATE_DIR", "state"),
            ("BMUX_LOG_DIR", "logs"),
            ("BMUX_RUNTIME_DIR", "runtime"),
        ] {
            command.env(key, self.path(directory));
        }
        let output = command
            .env("BMUX_NO_BASE_CONFIG", "1")
            .current_dir(self.root.path())
            .args(arguments)
            .output()
            .unwrap();
        Ran {
            good: output.status.success(),
            output: String::from_utf8(output.stdout).unwrap(),
            errors: String::from_utf8(output.stderr).unwrap(),
        }
    }

    fn bmux(&self, arguments: &[&str]) -> String {
        let ran = self.run(arguments);
        assert!(ran.good, "{arguments:?}: {} {}", ran.output, ran.errors);
        ran.output
    }

    /// As `bmux plugin repository publish` does, without looking at the shaders: bterm does
    /// that, whose tests have it.
    fn publish(&self) {
        let options = PublishOptions {
            output: self.path("site"),
            sources: Vec::new(),
            resources: vec![self.path("pack")],
            check: None,
            name: "Example".to_owned(),
            description: String::new(),
            publisher: "Somebody".to_owned(),
            revision: None,
            lifetime: Duration::from_secs(60 * 60),
            successor: None,
            featured: Vec::new(),
            keep: Keep::Nothing,
            clock: Clock::default(),
        };
        let key = read_key_file(&self.path("signing.key")).unwrap();
        let runtime = switchy_async::runtime::Builder::new().build().unwrap();
        runtime.block_on(publish(options, vec![key])).unwrap();
    }

    /// Give the pack this version, and `dusk` this description.
    fn change(&self, version: &str, description: &str) {
        for (file, old, new) in [
            ("pack/plugin.toml", "1.0.0", version),
            (
                "pack/shaders/dusk.wgsl",
                "Evening light: warm highlights, blue shadows and a glow from below",
                description,
            ),
        ] {
            let path = self.path(file);
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains(old));
            std::fs::write(&path, text.replace(old, new)).unwrap();
        }
    }
}

/// The pack's shaders as a window lists them, with their descriptions.
fn shaders(window: &Catalog) -> Vec<(String, String)> {
    window
        .list()
        .into_iter()
        .filter(|shader| shader.source == Source::Plugin(PACK.to_owned()))
        .map(|shader| {
            let description = shader.load().unwrap().manifest.description;
            (shader.name, description)
        })
        .collect()
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn a_shader_pack_is_published_installed_updated_rolled_back_and_removed() {
    let home = Home::new();
    // A window's catalogue, made before anything is installed.
    let mut window = Catalog::default();
    window.add_installed(
        home.path("data").join("installed-plugins"),
        bmux_cli::shader_packs::installed,
    );
    let description = || {
        let shader = window.find("dusk")?;
        assert_eq!(shader.source, Source::Plugin(PACK.to_owned()));
        Some(shader.load().unwrap().manifest.description)
    };
    assert_eq!(description(), None);
    assert_eq!(shaders(&window), []);

    let key = home.bmux(&["plugin", "repository", "key", "signing.key"]);
    let fingerprint = key
        .lines()
        .find_map(|line| line.strip_prefix("fingerprint"))
        .unwrap()
        .trim();

    home.publish();
    home.bmux(&["plugin", "repository", "add", "site", "--key", fingerprint]);
    let info = home.bmux(&["plugin", "info", PACK]);
    assert!(info.contains("no program code"), "{info}");
    assert!(!info.contains("native code"), "{info}");

    let installed = home.bmux(&["plugin", "install", PACK, "--yes"]);
    assert!(installed.contains("runs no program code"), "{installed}");
    assert!(!installed.contains("native code"), "{installed}");
    let listed = shaders(&window);
    assert_eq!(
        listed.iter().map(|(name, _)| &name[..]).collect::<Vec<_>>(),
        ["dusk", "paper"]
    );
    let first = description().unwrap();
    assert_eq!(first, listed[0].1);
    assert!(window.find("paper").unwrap().load().is_ok());

    home.change("1.1.0", "A later evening");
    // This version also has a shader with the name of a built-in one.
    let dusk = home.path("pack/shaders/dusk.wgsl");
    std::fs::copy(&dusk, home.path("pack/shaders/vignette.wgsl")).unwrap();
    std::fs::copy(&dusk, home.path("pack/shaders/Late dusk.wgsl")).unwrap();
    let full = format!("{PACK}/vignette");
    home.publish();
    let updated = home.bmux(&["plugin", "update", "--yes"]);
    assert!(updated.contains("1.0.0 -> 1.1.0"), "{updated}");
    assert_eq!(description().as_deref(), Some("A later evening"));
    assert_eq!(window.find("vignette").unwrap().source, Source::BuiltIn);
    assert_eq!(
        window.find(&full).unwrap().source,
        Source::Plugin(PACK.to_owned())
    );
    assert!(shaders(&window).iter().any(|(name, _)| *name == full));
    for name in [full.as_str(), "Late dusk", &format!("{PACK}/Late dusk")] {
        assert!(window.find(name).unwrap().load().is_ok(), "{name}");
    }
    let plugins = home.bmux(&["plugin", "installed"]);
    assert!(plugins.contains(&format!("{PACK} 1.1.0")), "{plugins}");

    home.bmux(&["plugin", "rollback", PACK]);
    assert_eq!(description().as_ref(), Some(&first));
    assert_eq!(window.find(&full), None);

    home.bmux(&["plugin", "remove", PACK, "--yes"]);
    assert_eq!(description(), None);
    assert_eq!(shaders(&window), []);
}
