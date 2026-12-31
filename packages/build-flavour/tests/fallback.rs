//! Flavour builds of small throwaway programs: a profile that applies makes `speed`; a stale or
//! foreign profile, a broken one, or `llvm-profdata` of another LLVM falls back to `plain`
//! with a warning (or fails when strict), and the program reports what it became.

use std::path::{Path, PathBuf};

use bmux_build_flavour::{Error, Flavour, Options, tools};

/// Writes a one-binary package called `name` whose hot loop calls functions named after it,
/// and which prints its flavour label.
fn program(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [workspace]\n\n[profile.release]\ncodegen-units = 1\n"
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.rs"),
        format!(
            r#"
#[inline(never)]
fn {name}_step(x: u64, i: u64) -> u64 {{
    if i % 7 == 3 {{ x.rotate_left(5) ^ i }} else {{ x.wrapping_mul(6364136223846793005).wrapping_add(i) }}
}}

#[inline(never)]
fn {name}_rare(x: u64) -> u64 {{
    x.count_ones() as u64 * 31
}}

fn main() {{
    let n: u64 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(0);
    let mut x = 1u64;
    for i in 0..n {{
        x = {name}_step(x, i);
        if x == 42 {{ x = {name}_rare(x); }}
    }}
    println!("{{}} {{x}}", option_env!("FIXTURE_FLAVOUR").unwrap_or("unlabelled"));
}}
"#
        ),
    )
    .unwrap();
    dir
}

fn options(root: &Path, dir: &Path, flavour: Flavour) -> Options {
    let mut options = Options::new(vec!["build".to_string(), "--release".to_string()]);
    options.flavour = flavour;
    options.dir = dir.to_path_buf();
    options.label_env = "FIXTURE_FLAVOUR".to_string();
    options.train = vec!["\"$BIN\" 200000".to_string()];
    options.target_dir = Some(root.join("target/flavour"));
    options.plain_target_dir = Some(root.join("target/plain"));
    options
}

fn root(test: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("build-flavour")
        .join(test);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn label_of(exe: &Path) -> String {
    let out = std::process::Command::new(exe).arg("10").output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    text.rsplit_once(' ').unwrap().0.to_string()
}

/// Whether this machine can make `speed` builds at all (rustc's `llvm-profdata`), and whether
/// this run lets them: under `cargo llvm-cov` the programs would be instrumented for coverage
/// too, which rustc refuses together with a profile, and their profiles would go to its
/// `LLVM_PROFILE_FILE`. CI's flavour job runs these tests without coverage.
fn speed_available() -> bool {
    if std::env::var_os("CARGO_LLVM_COV").is_some() {
        eprintln!("skipped: no speed builds under coverage");
        return false;
    }
    let rustc = tools::rustc().unwrap();
    let explicit = std::env::var_os("LLVM_PROFDATA").map(PathBuf::from);
    match tools::profdata(&rustc, explicit.as_deref()) {
        Ok(_) => true,
        Err(reason) => unavailable(&format!("speed builds: {reason}")),
    }
}

/// Skips a test whose tools are missing, unless `BMUX_FLAVOUR_TESTS_REQUIRE` asks for them
/// (CI).
fn unavailable(what: &str) -> bool {
    assert!(
        std::env::var_os("BMUX_FLAVOUR_TESTS_REQUIRE").is_none(),
        "unavailable: {what}"
    );
    eprintln!("skipped, unavailable here: {what}");
    false
}

/// Builds a program called alpha as `speed` in `root`, training its profile.
fn trained_alpha(root: &Path) -> bmux_build_flavour::Outcome {
    let alpha = program(root, "alpha");
    let mut log = Vec::new();
    let outcome =
        bmux_build_flavour::build(&options(root, &alpha, Flavour::Speed), &mut |l: &str| {
            log.push(l.to_string());
        })
        .unwrap();
    assert_eq!(outcome.flavour, Flavour::Speed, "{log:#?}");
    outcome
}

#[test]
fn a_profile_that_applies_makes_speed() {
    if !speed_available() {
        return;
    }
    let root = root("applies");
    let outcome = trained_alpha(&root);
    assert_eq!(label_of(&outcome.executable), "speed");
    assert!(root.join("target/flavour/speed.profdata").is_file());
    let told = if cfg!(target_os = "linux") {
        " bytes hot, "
    } else {
        "not checked (not an ELF executable)"
    };
    assert!(outcome.check.contains(told), "{}", outcome.check);
}

#[test]
fn a_given_profile_makes_speed() {
    if !speed_available() {
        return;
    }
    let root = root("given");
    trained_alpha(&root);
    let mut options = options(&root, &program(&root, "alpha"), Flavour::Speed);
    options.profile = Some(root.join("target/flavour/speed.profdata"));
    options.target_dir = Some(root.join("target/given-flavour"));
    // Falling back would fail.
    options.strict = true;
    let outcome = bmux_build_flavour::build(&options, &mut |_: &str| {}).unwrap();
    assert_eq!(label_of(&outcome.executable), "speed");
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "only an ELF executable keeps its hot code apart, which tells whether a profile applied"
)]
fn a_foreign_profile_falls_back() {
    if !speed_available() {
        return;
    }
    let root = root("foreign");
    trained_alpha(&root);

    // A different program given alpha's profile: nothing of its own matches.
    let beta = program(&root, "beta");
    let mut beta_options = options(&root, &beta, Flavour::Speed);
    beta_options.profile = Some(root.join("target/flavour/speed.profdata"));
    beta_options.target_dir = Some(root.join("target/beta-flavour"));
    let mut log = Vec::new();
    let outcome = bmux_build_flavour::build(&beta_options, &mut |l: &str| {
        log.push(l.to_string());
    })
    .unwrap();
    assert_eq!(outcome.flavour, Flavour::Plain, "{log:#?}");
    let reason = outcome.fallback.unwrap();
    assert!(reason.contains("not applied"), "{reason}");
    assert!(
        log.iter()
            .any(|l| l.starts_with("warning: the speed flavour did not apply")),
        "{log:#?}"
    );
    assert!(
        label_of(&outcome.executable)
            .starts_with("plain (fallback from speed: the profile was not applied"),
    );

    // Strict: the same build fails instead.
    beta_options.strict = true;
    match bmux_build_flavour::build(&beta_options, &mut |_: &str| {}) {
        Err(Error::NotApplied { flavour, reason }) => {
            assert_eq!(flavour, Flavour::Speed);
            assert!(reason.contains("not applied"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// Builds alpha in `root` with a file of `contents` as its profile, which is no profile.
fn build_with_broken_profile(root: &Path, contents: &[u8]) {
    let alpha = program(root, "alpha");
    let profile = root.join("broken.profdata");
    std::fs::write(&profile, contents).unwrap();
    let mut options = options(root, &alpha, Flavour::Speed);
    options.profile = Some(profile);
    let mut log = Vec::new();
    let outcome =
        bmux_build_flavour::build(&options, &mut |l: &str| log.push(l.to_string())).unwrap();
    assert_eq!(outcome.flavour, Flavour::Plain, "{log:#?}");
    assert!(label_of(&outcome.executable).starts_with("plain (fallback from speed:"));
}

#[test]
fn a_broken_profile_falls_back() {
    build_with_broken_profile(&root("broken"), b"not a profile");
}

#[test]
fn a_profile_that_breaks_off_falls_back() {
    if speed_available() {
        // The start of an indexed profile alone.
        build_with_broken_profile(&root("breaks-off"), b"\xfflprofi\x81");
    }
}

#[test]
fn only_the_training_is_profiled_not_programs_the_build_runs() {
    if !speed_available() {
        return;
    }
    let root = root("build-script");
    let alpha = program(&root, "alpha");
    // Instrumented like the program: running it writes a raw profile during the build. It
    // leaves another file there too, which is not the build's to remove.
    std::fs::write(
        alpha.join("build.rs"),
        r#"
#[inline(never)]
fn build_script_step(x: u64) -> u64 { x.rotate_left(3) ^ 7 }

fn main() {
    let x = (0..1000).fold(1, |x, _| build_script_step(x));
    println!("cargo::warning=ran {x}");
    let raw = std::env::var("FIXTURE_RAW").unwrap();
    std::fs::create_dir_all(&raw).unwrap();
    std::fs::write(std::path::Path::new(&raw).join("kept.txt"), "kept").unwrap();
}
"#,
    )
    .unwrap();
    let raw = root.join("target/flavour/raw");
    let mut options = options(&root, &alpha, Flavour::Speed);
    // Cargo's `--config env.*` reaches build scripts.
    options.cargo_args.extend([
        "--config".to_string(),
        format!("env.FIXTURE_RAW={:?}", raw.display().to_string()),
    ]);
    options.strict = true;
    let mut log = Vec::new();
    let outcome =
        bmux_build_flavour::build(&options, &mut |l: &str| log.push(l.to_string())).unwrap();
    assert_eq!(outcome.flavour, Flavour::Speed, "{log:#?}");
    assert!(
        log.iter().any(|l| l.contains(" 1 raw profiles, ")),
        "{log:#?}"
    );
    assert!(raw.join("kept.txt").is_file());

    let rustc = tools::rustc().unwrap();
    let explicit = std::env::var_os("LLVM_PROFDATA").map(PathBuf::from);
    let (profdata, _) = tools::profdata(&rustc, explicit.as_deref()).unwrap();
    let shown = std::process::Command::new(profdata)
        .args(["show", "--all-functions"])
        .arg(root.join("target/flavour/speed.profdata"))
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&shown.stdout);
    assert!(shown.contains("alpha_step"), "{shown}");
    assert!(!shown.contains("build_script_step"), "{shown}");
}

#[test]
fn llvm_profdata_of_another_llvm_falls_back() {
    let root = root("mismatch");
    let alpha = program(&root, "alpha");
    let fake = root.join("llvm-profdata");
    std::fs::write(
        &fake,
        "#!/bin/sh\necho 'LLVM (http://llvm.org/):'\necho '  LLVM version 1.0.0'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut options = options(&root, &alpha, Flavour::Speed);
    options.profdata = Some(fake);
    let mut log = Vec::new();
    let outcome =
        bmux_build_flavour::build(&options, &mut |l: &str| log.push(l.to_string())).unwrap();
    assert_eq!(outcome.flavour, Flavour::Plain, "{log:#?}");
    let reason = outcome.fallback.unwrap();
    assert!(reason.contains("LLVM \"1.0.0\""), "{reason}");
    // The instrumented build never ran.
    assert!(!root.join("target/flavour/gen").exists());
}

#[test]
fn failed_training_falls_back() {
    if !speed_available() {
        return;
    }
    let root = root("training");
    let alpha = program(&root, "alpha");
    let mut options = options(&root, &alpha, Flavour::Speed);
    options.train = vec!["exit 3".to_string()];
    let mut log = Vec::new();
    let outcome =
        bmux_build_flavour::build(&options, &mut |l: &str| log.push(l.to_string())).unwrap();
    assert_eq!(outcome.flavour, Flavour::Plain, "{log:#?}");
    assert!(
        outcome
            .fallback
            .unwrap()
            .contains("every training command failed")
    );
}

#[test]
fn lean_orders_the_hot_functions_first_or_falls_back() {
    let root = root("lean");
    let alpha = program(&root, "alpha");
    let mut log = Vec::new();
    let outcome =
        bmux_build_flavour::build(&options(&root, &alpha, Flavour::Lean), &mut |l: &str| {
            log.push(l.to_string());
        })
        .unwrap();
    if tools::valgrind().is_err() || !cfg!(target_os = "linux") {
        assert_eq!(outcome.flavour, Flavour::Plain, "{log:#?}");
        unavailable(&format!("lean builds: {:?}", outcome.fallback));
        return;
    }
    if outcome.flavour == Flavour::Plain
        && outcome
            .fallback
            .as_deref()
            .is_some_and(|r| r.contains("not lld"))
    {
        unavailable("lean builds: the linker is not lld");
        return;
    }
    assert_eq!(outcome.flavour, Flavour::Lean, "{log:#?}");
    assert_eq!(label_of(&outcome.executable), "lean");
    assert!(
        outcome.check.contains("found at the start of .text"),
        "{}",
        outcome.check
    );
    // Stripped like a release build.
    let bytes = std::fs::read(&outcome.executable).unwrap();
    let elf = bmux_build_flavour::elf::Elf::parse(&bytes).unwrap();
    assert!(elf.functions().is_empty());
}
