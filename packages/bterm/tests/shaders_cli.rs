//! `bterm shaders`, which bmux runs for its own `bmux shaders list` and `check` and before it
//! publishes a package.

use std::path::Path;
use std::process::{Command, Output};

use bmux_cli::shader_packs::{Files, ask};

const BTERM: &str = env!("CARGO_BIN_EXE_bterm");

fn bterm(home: &Path, arguments: &[&str]) -> Output {
    Command::new(BTERM)
        .arg("shaders")
        .args(arguments)
        .env("HOME", home)
        .env("BMUX_CONFIG_DIR", home.join("config"))
        .env("BMUX_DATA_DIR", home.join("data"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap()
}

#[test]
fn shaders_are_listed_and_checked_without_a_window() {
    let home = bmux_test_tmp::FixtureDir::create("bterm-shaders").unwrap();
    let own = home.path().join("config/shaders");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join("bad.glsl"), "nonsense").unwrap();

    let listed = bterm(home.path(), &["list", "--json"]);
    assert!(listed.status.success(), "{listed:?}");
    let listed: Vec<serde_json::Value> = serde_json::from_slice(&listed.stdout).unwrap();
    let works = |name: &str| {
        let shader = listed.iter().find(|shader| shader["name"] == name);
        shader.unwrap_or_else(|| panic!("no {name}"))["ok"].as_bool()
    };
    assert_eq!(works("crt"), Some(true));
    assert_eq!(works("bad"), Some(false));

    // As bmux asks.
    let checked = bterm(home.path(), &["check", "--", "crt"]);
    assert!(checked.status.success(), "{checked:?}");
    assert!(checked.stdout.starts_with(b"crt: ok"), "{checked:?}");
    let checked = bterm(home.path(), &["check", "--", "crt", "bad"]);
    assert_eq!(checked.status.code(), Some(1), "{checked:?}");
}

#[test]
fn a_package_is_checked_for_bmux() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/shader-pack");
    let mut pack = Files::new();
    for path in [
        "plugin.toml",
        "shaders/dusk.wgsl",
        "shaders/paper/shader.toml",
        "shaders/paper/paper.wgsl",
    ] {
        pack.insert(path.to_owned(), std::fs::read(example.join(path)).unwrap());
    }
    let said = ask(Path::new(BTERM), &pack).unwrap();
    assert_eq!(said.problems, [""; 0]);
    assert_eq!(said.notes, [""; 0]);
    assert!(said.built_in.iter().any(|name| name == "crt"));

    let bad = b"fn effect(pixel: FxPixel) -> nonsense {}".to_vec();
    pack.insert("shaders/dusk.wgsl".to_owned(), bad);
    let said = ask(Path::new(BTERM), &pack).unwrap();
    assert!(said.problems[0].contains("dusk.wgsl"), "{said:?}");
}
