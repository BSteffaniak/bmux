//! Frozen wire fixtures: declared values whose encoded bytes are checked in.
//!
//! Each protocol declares one table of `(name, value)` pairs and one
//! [`WireCodec`] holding the encode and decode functions production uses on
//! the wire. [`verify`] checks the table against a directory that holds
//! exactly one `<name>.<extension>` file per entry, so a codec, discriminant
//! or field change that alters the wire fails until the fixtures are
//! regenerated on purpose with `BMUX_BLESS=1`.

use crate::bless::{BLESS_ENV, blessing};
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::fs;
use std::path::Path;

/// The wire encoding of one protocol: the functions production sends and
/// receives these values with.
pub struct WireCodec<T> {
    /// File extension of this protocol's fixtures (`bin`, `json`).
    pub extension: &'static str,
    /// Production's encoder.
    pub encode: fn(&T) -> Vec<u8>,
    /// Production's decoder; the error is shown when a fixture fails to decode.
    pub decode: fn(&[u8]) -> Result<T, String>,
}

/// Check (or, under [`BLESS_ENV`], rewrite) the fixtures in `dir`.
///
/// For every declared fixture the frozen file must decode, re-encode to the
/// same bytes, and decode to the declared value. Those two together mean the
/// declared value encodes to the frozen bytes. `dir` must hold no file that
/// is not declared, so removed fixtures cannot linger.
///
/// Blessing creates `dir`, writes every declared fixture and deletes files
/// that are not declared; checking never writes.
///
/// # Panics
///
/// Panics on any mismatch, a missing or undeclared file, a duplicate name or
/// an I/O failure, naming the fixture and how to regenerate it.
pub fn verify<T: PartialEq + Debug>(dir: &Path, codec: &WireCodec<T>, fixtures: &[(&str, T)]) {
    let mut declared = BTreeSet::new();
    for (name, _) in fixtures {
        assert!(
            declared.insert(format!("{name}.{}", codec.extension)),
            "fixture {name} is declared twice"
        );
    }

    if blessing() {
        bless(dir, codec, fixtures, &declared);
        return;
    }

    let undeclared: Vec<String> = file_names(dir)
        .into_iter()
        .filter(|file| !declared.contains(file))
        .collect();
    assert!(
        undeclared.is_empty(),
        "{} holds fixtures no test declares: {undeclared:?}; delete them or run with {BLESS_ENV}=1",
        dir.display()
    );

    for (name, value) in fixtures {
        let path = dir.join(format!("{name}.{}", codec.extension));
        let frozen = fs::read(&path).unwrap_or_else(|err| {
            panic!(
                "missing wire fixture {} ({err}); run with {BLESS_ENV}=1",
                path.display()
            )
        });
        let decoded = (codec.decode)(&frozen)
            .unwrap_or_else(|err| panic!("frozen fixture {name} no longer decodes: {err}"));
        assert_eq!(
            (codec.encode)(&decoded),
            frozen,
            "frozen fixture {name} re-encodes to different bytes"
        );
        assert_eq!(
            &decoded, value,
            "frozen fixture {name} decodes to a different value than declared; \
             if the wire change is intended, run with {BLESS_ENV}=1"
        );
    }
}

fn bless<T>(dir: &Path, codec: &WireCodec<T>, fixtures: &[(&str, T)], declared: &BTreeSet<String>) {
    fs::create_dir_all(dir).unwrap_or_else(|err| panic!("create {}: {err}", dir.display()));
    for file in file_names(dir) {
        if !declared.contains(&file) {
            let path = dir.join(file);
            fs::remove_file(&path).unwrap_or_else(|err| panic!("remove {}: {err}", path.display()));
        }
    }
    for (name, value) in fixtures {
        let path = dir.join(format!("{name}.{}", codec.extension));
        fs::write(&path, (codec.encode)(value))
            .unwrap_or_else(|err| panic!("write {}: {err}", path.display()));
    }
}

/// Names of the regular files in `dir` (none when it does not exist).
fn file_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap_or_else(|err| panic!("list {}: {err}", dir.display())))
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const CODEC: WireCodec<u32> = WireCodec {
        extension: "bin",
        encode: |value| value.to_le_bytes().to_vec(),
        decode: |bytes| {
            bytes
                .try_into()
                .map(u32::from_le_bytes)
                .map_err(|_| format!("{} bytes, expected 4", bytes.len()))
        },
    };
    const FIXTURES: &[(&str, u32)] = &[("one", 1), ("two", 2)];

    /// A fresh, not yet created directory, removed when dropped.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(test: &str) -> Self {
            let dir = bmux_test_tmp::root()
                .join(format!("bmux-wire-fixture-{test}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn blessed(test: &str) -> ScratchDir {
        let dir = ScratchDir::new(test);
        let declared = FIXTURES
            .iter()
            .map(|(name, _)| format!("{name}.{}", CODEC.extension))
            .collect();
        bless(&dir.0, &CODEC, FIXTURES, &declared);
        dir
    }

    #[test]
    fn blessed_fixtures_verify() {
        let dir = blessed("verify");
        verify(&dir.0, &CODEC, FIXTURES);
    }

    #[test]
    fn blessing_removes_undeclared_files() {
        let dir = blessed("remove");
        fs::write(dir.0.join("stale.bin"), b"old").unwrap();
        let declared = BTreeSet::from(["one.bin".to_owned()]);
        bless(&dir.0, &CODEC, &FIXTURES[..1], &declared);
        assert_eq!(file_names(&dir.0), ["one.bin"]);
    }

    #[test]
    #[should_panic(expected = "fixtures no test declares")]
    fn undeclared_file_fails() {
        let dir = blessed("undeclared");
        fs::write(dir.0.join("stale.bin"), b"old").unwrap();
        verify(&dir.0, &CODEC, FIXTURES);
    }

    #[test]
    #[should_panic(expected = "decodes to a different value")]
    fn changed_value_fails() {
        let dir = blessed("changed");
        verify(&dir.0, &CODEC, &[("one", 1), ("two", 3)]);
    }

    #[test]
    fn checking_never_creates_the_directory() {
        let dir = ScratchDir::new("absent");
        let missing = std::panic::catch_unwind(|| verify(&dir.0, &CODEC, FIXTURES));
        assert!(missing.is_err(), "a missing fixture must fail");
        assert!(!dir.0.exists());
    }
}
