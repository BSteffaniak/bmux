//! Where Cargo put the running test, and the programs built beside it.
//!
//! An integration test names a program with `env!("CARGO_BIN_EXE_<name>")`. Unit tests
//! and test libraries have no such variable: they start from the running executable's
//! own path. Everything that does so goes through here, since where Cargo puts a test
//! executable below the profile directory depends on its version.
use std::path::{Path, PathBuf};

/// The profile directory (`<target>/<profile>`) of a Cargo-built `executable`: where
/// Cargo puts the programs themselves, such as `bmux`.
///
/// * `<profile>/deps/<test>`: a test or bench, in Cargo's older layout;
/// * `<profile>/build/<package>/<hash>/out/<test>`: the same, in the newer one (seen with Rust 1.101);
/// * `<profile>/examples/<example>`;
/// * `<profile>/<program>`.
#[must_use]
pub fn profile_dir_of(executable: &Path) -> Option<&Path> {
    let directory = executable.parent()?;
    let named = |directory: &Path, name: &str| directory.file_name().is_some_and(|it| it == name);
    if named(directory, "deps") || named(directory, "examples") {
        return directory.parent();
    }
    if named(directory, "out")
        && let Some(build) = directory.ancestors().nth(3)
        && named(build, "build")
    {
        return build.parent();
    }
    Some(directory)
}

/// The profile directory of the running executable: see [`profile_dir_of`].
///
/// # Errors
/// When the running executable's path is unknown or names no directory.
pub fn profile_dir() -> std::io::Result<PathBuf> {
    let executable = std::env::current_exe()?;
    profile_dir_of(&executable)
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            std::io::Error::other(format!(
                "{} is in no profile directory",
                executable.display()
            ))
        })
}

/// The program `name` of the running test's own build, for a test without
/// `CARGO_BIN_EXE_<name>`.
///
/// # Panics
/// When the program is not there: Cargo builds a package's programs for its
/// integration tests, not for its unit tests alone.
#[must_use]
pub fn program(name: &str) -> PathBuf {
    let directory = profile_dir().unwrap_or_else(|error| panic!("find {name}: {error}"));
    let program = directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    assert!(
        program.is_file(),
        "{} is not built; run `cargo build --bin {name}` for this profile first",
        program.display()
    );
    program
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile_of(executable: &str) -> Option<&str> {
        profile_dir_of(Path::new(executable))?.to_str()
    }

    #[test]
    fn a_test_is_found_in_both_cargo_layouts() {
        for (executable, profile) in [
            ("/t/debug/deps/bmux_cli-8b3a", "/t/debug"),
            ("/t/debug/build/bmux_cli/8b3a/out/bmux_cli-8b3a", "/t/debug"),
            (
                "/t/x86_64-unknown-linux-gnu/release/deps/a-1",
                "/t/x86_64-unknown-linux-gnu/release",
            ),
            (
                "/t/x86_64-unknown-linux-gnu/release/build/a/1/out/a-1",
                "/t/x86_64-unknown-linux-gnu/release",
            ),
        ] {
            assert_eq!(profile_of(executable), Some(profile), "{executable}");
        }
    }

    #[test]
    fn a_program_or_example_is_found_too() {
        assert_eq!(profile_of("/t/release/bmux"), Some("/t/release"));
        assert_eq!(profile_of("/t/debug/examples/demo"), Some("/t/debug"));
    }

    /// Only the whole shape is the new layout: a target directory may have any name.
    #[test]
    fn a_directory_that_only_shares_a_name_is_no_layout() {
        assert_eq!(profile_of("/work/out/bmux"), Some("/work/out"));
        assert_eq!(profile_of("/build/debug/bmux"), Some("/build/debug"));
        assert_eq!(profile_of("/"), None);
    }

    /// Whatever layout the Cargo that built this test uses, the function knows it:
    /// a profile directory holds Cargo's `build` directory.
    #[test]
    fn the_running_test_is_in_a_known_layout() {
        let profile = profile_dir().unwrap();
        assert!(profile.join("build").is_dir(), "{}", profile.display());
        assert_ne!(
            Some(profile.as_path()),
            std::env::current_exe().unwrap().parent(),
            "a test executable is never beside the programs"
        );
    }
}
