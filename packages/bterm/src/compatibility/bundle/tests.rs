use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::process::Command;

use super::*;
use crate::compatibility::{
    BUNDLE_MANIFEST, BundleArtifact, BundleManifest, COMPATIBILITY_ID, LaunchImage,
    VerifiedCompanion, hex_digest, native_target,
};

/// A bundle whose companion is a copy of the system shell, in a directory another user of
/// its parent could rename.
pub(crate) struct Bundle {
    _temporary: switchy_fs::standard::temp_dir::TempDir,
    parent: PathBuf,
    root: PathBuf,
}

impl Bundle {
    pub(crate) fn new() -> Self {
        Self::with_companion(&std::fs::read("/bin/sh").unwrap())
    }

    fn with_companion(companion: &[u8]) -> Self {
        let temporary = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let parent = temporary.path().canonicalize().unwrap();
        let bundle = Self {
            _temporary: temporary,
            root: parent.join("bundle"),
            parent,
        };
        bundle.write(&bundle.root, companion);
        bundle
    }

    fn write(&self, root: &Path, companion: &[u8]) {
        std::fs::create_dir(root).unwrap();
        let artifacts = [
            ("frontend", "bterm", &b"frontend"[..]),
            ("companion", "bmux", companion),
            ("runtime-payload", "artifacts.json", b"{}"),
        ]
        .map(|(role, path, bytes)| {
            executable(&root.join(path), bytes);
            BundleArtifact {
                role: role.into(),
                path: path.into(),
                sha256: hex_digest(&switchy_digest::sha256(bytes)),
                pieces: None,
            }
        });
        let manifest = BundleManifest {
            schema_version: 1,
            compatibility_id: COMPATIBILITY_ID.into(),
            target: native_target(),
            artifacts: artifacts.into(),
        };
        std::fs::write(
            root.join(BUNDLE_MANIFEST),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    pub(crate) fn companion(&self) -> PathBuf {
        self.root.join("bmux")
    }

    fn verified(&self) -> VerifiedCompanion {
        VerifiedCompanion::load_for_frontend(self.companion(), &self.root.join("bterm")).unwrap()
    }

    pub(crate) fn admitted(&self) -> LaunchImage {
        self.verified().admit().unwrap()
    }

    /// An executable that says it is the wrong one.
    pub(crate) fn impostor(&self) -> PathBuf {
        let path = self.parent.join("impostor");
        executable(&path, b"#!/bin/sh\necho impostor\n");
        path
    }
}

fn executable(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    // A child another test starts meanwhile holds a copy of the file just written
    // until it executes, which would make this one busy to run and to lease.
    let file = File::open(path).unwrap();
    // SAFETY: fcntl on a borrowed open descriptor with integer arguments.
    let lease = |kind| unsafe {
        libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::c_int::from(kind)) == 0
    };
    bmux_test_support::wait::until("the new file to have no writer", || {
        // Any other error: a file system without leases.
        lease(libc::F_RDLCK)
            || std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock
    });
    // Not by closing it: a copy of this file would keep the lease as well.
    lease(libc::F_UNLCK);
}

fn output(program: &Path) -> String {
    let output = Command::new(program)
        .args(["-c", "echo verified"])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

fn reads(image: &LaunchImage) -> Vec<usize> {
    let bundle = image.0.lock().unwrap();
    bundle.artifacts.iter().map(|file| file.reads).collect()
}

fn forget_leases(image: &LaunchImage) {
    for file in &mut image.0.lock().unwrap().artifacts {
        file.forget_lease();
    }
}

fn leased(image: &LaunchImage) -> bool {
    let bundle = image.0.lock().unwrap();
    bundle.artifacts.iter().all(HeldArtifact::leased)
}

#[test]
fn a_launch_reads_each_artifact_once_where_leases_work() {
    let bundle = Bundle::new();
    let image = bundle.admitted();
    let vouched = leased(&image);
    image.verified_program().unwrap();
    if vouched {
        assert_eq!(reads(&image), [1, 1, 1]);
    } else {
        eprintln!("no leases on this file system");
    }
    // Without the kernel's word the bytes are read again each time they matter.
    forget_leases(&image);
    let before = reads(&image);
    image.verified_program().unwrap();
    assert!(before.iter().zip(reads(&image)).all(|(a, b)| a + 1 == b));
}

#[test]
fn a_companion_that_launched_is_verified_from_scratch_for_the_next_launch() {
    let bundle = Bundle::new();
    let companion = bundle.verified();
    drop(companion.admit().unwrap());
    // From scratch includes the running frontend, which here is not the bundle's.
    let error = companion.clone().admit().unwrap_err();
    assert!(error.to_string().contains("frontend"), "{error}");
}

#[test]
fn what_runs_is_what_was_verified_whatever_replaces_it() {
    type Swap = fn(&Bundle);
    let swaps: [(&str, Swap); 4] = [
        ("companion renamed over", |bundle| {
            std::fs::rename(bundle.impostor(), bundle.companion()).unwrap();
        }),
        ("companion replaced by a link", |bundle| {
            std::fs::remove_file(bundle.companion()).unwrap();
            std::os::unix::fs::symlink(bundle.impostor(), bundle.companion()).unwrap();
        }),
        ("bundle directory swapped in its parent", |bundle| {
            std::fs::rename(&bundle.root, bundle.parent.join("moved")).unwrap();
            bundle.write(&bundle.root, b"#!/bin/sh\necho impostor\n");
        }),
        ("bundle directory replaced by a link", |bundle| {
            std::fs::rename(&bundle.root, bundle.parent.join("moved")).unwrap();
            let other = bundle.parent.join("other");
            bundle.write(&other, b"#!/bin/sh\necho impostor\n");
            std::os::unix::fs::symlink(other, &bundle.root).unwrap();
        }),
    ];
    for (name, swap) in swaps {
        let bundle = Bundle::new();
        let image = bundle.admitted();
        let program = image.verified_program().unwrap().expect("an ELF companion");
        swap(&bundle);
        assert_eq!(output(&bundle.companion()), "impostor\n", "{name}");
        assert_eq!(output(&program), "verified\n", "{name}");
        // A launch that has not checked yet refuses instead.
        assert!(image.verified_program().is_err(), "{name}");
    }
}

#[test]
fn a_swap_between_selection_and_launch_is_refused() {
    let bundle = Bundle::new();
    let companion = bundle.verified();
    std::fs::rename(bundle.impostor(), bundle.companion()).unwrap();
    assert!(companion.admit().is_err());

    let bundle = Bundle::new();
    let companion = bundle.verified();
    std::fs::rename(&bundle.root, bundle.parent.join("moved")).unwrap();
    bundle.write(&bundle.root, b"#!/bin/sh\necho impostor\n");
    assert!(companion.admit().is_err(), "another consistent bundle");
}

#[test]
fn the_same_bytes_put_back_are_read_again_and_accepted() {
    let bundle = Bundle::new();
    let image = bundle.admitted();
    let copy = bundle.parent.join("copy");
    executable(&copy, &std::fs::read(bundle.companion()).unwrap());
    std::fs::rename(&copy, bundle.companion()).unwrap();
    let before = reads(&image)[1];
    let program = image.verified_program().unwrap().unwrap();
    assert_eq!(reads(&image)[1], before + 1);
    assert_eq!(output(&program), "verified\n");
}

/// Overwrite `path` in place with as many other bytes, and put its times back.
fn tamper(path: &Path) {
    let before = std::fs::metadata(path).unwrap();
    let mut bytes = std::fs::read(path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&file, &bytes, 0).unwrap();
    file.set_times(
        std::fs::FileTimes::new()
            .set_accessed(before.accessed().unwrap())
            .set_modified(before.modified().unwrap()),
    )
    .unwrap();
    let after = std::fs::metadata(path).unwrap();
    assert_eq!(
        (before.ino(), before.len(), before.modified().unwrap()),
        (after.ino(), after.len(), after.modified().unwrap())
    );
}

#[test]
fn a_write_in_place_with_the_size_and_time_kept_is_found() {
    for artifact in ["bmux", "artifacts.json"] {
        let bundle = Bundle::new();
        let image = bundle.admitted();
        forget_leases(&image);
        tamper(&bundle.root.join(artifact));
        let error = image.verified_program().unwrap_err();
        assert!(error.to_string().contains("hash mismatch"), "{error}");
    }
}

#[test]
fn a_writer_waits_for_the_launch_and_ends_its_trust() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let bundle = Bundle::new();
    let image = bundle.admitted();
    if !leased(&image) {
        eprintln!("no leases on this file system");
        return;
    }
    let refused = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(bundle.companion())
        .unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::WouldBlock);
    assert!(!leased(&image), "a pending writer breaks the lease");
    image.verified_program().unwrap();
    assert_eq!(reads(&image), [1, 2, 1], "only the file asked for");
    // Once the launch is over it can be written, and is no longer the verified bundle.
    drop(image);
    tamper(&bundle.companion());
    assert!(
        VerifiedCompanion::load_for_frontend(bundle.companion(), &bundle.root.join("bterm"))
            .is_err()
    );
}

#[test]
fn a_file_open_for_writing_is_never_vouched_for() {
    let bundle = Bundle::new();
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .open(bundle.companion())
        .unwrap();
    let image = bundle.admitted();
    assert!(!image.0.lock().unwrap().companion().leased());
    std::os::unix::fs::FileExt::write_all_at(&writer, b"\x7fELG", 0).unwrap();
    assert!(image.verified_program().is_err());
}

#[test]
fn a_script_companion_runs_by_its_path_after_the_same_check() {
    let bundle = Bundle::with_companion(b"#!/bin/sh\necho verified\n");
    let image = bundle.admitted();
    assert_eq!(image.verified_program().unwrap(), None);
    assert_eq!(output(&bundle.companion()), "verified\n");
    std::fs::rename(bundle.impostor(), bundle.companion()).unwrap();
    assert!(image.verified_program().is_err());
}

#[test]
fn every_reader_sees_a_mismatch_in_any_artifact() {
    for tampered in ["bterm", "bmux", "artifacts.json"] {
        let bundle = Bundle::new();
        tamper(&bundle.root.join(tampered));
        assert!(
            VerifiedCompanion::load_for_frontend(bundle.companion(), &bundle.root.join("bterm"))
                .is_err()
        );
    }
}

/// Bytes of the frontend that `entry.json` lists in pieces of 1000: 1000, 1000 and 500.
fn in_pieces() -> Vec<u8> {
    (0..=u8::MAX).cycle().take(2500).collect()
}

/// A bundle whose frontend is listed as `xtask bterm stage` lists a large one (its tests
/// write the same entry), after `change` had its way with the manifest.
fn pieced(change: impl FnOnce(&mut BundleManifest)) -> Bundle {
    let bundle = Bundle::new();
    executable(&bundle.root.join("bterm"), &in_pieces());
    let path = bundle.root.join(BUNDLE_MANIFEST);
    let mut manifest: BundleManifest =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest.schema_version = 2;
    manifest.artifacts[0] = serde_json::from_str(include_str!("entry.json")).unwrap();
    change(&mut manifest);
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    bundle
}

fn refusal(bundle: &Bundle) -> String {
    let error =
        VerifiedCompanion::load_for_frontend(bundle.companion(), &bundle.root.join("bterm"))
            .unwrap_err();
    format!("{error:#}")
}

#[test]
fn a_file_listed_in_pieces_as_the_writer_lists_it_is_accepted() {
    let bundle = pieced(|_| ());
    let image = bundle.admitted();
    image.verified_program().unwrap().expect("an ELF companion");
    if leased(&image) {
        assert_eq!(reads(&image), [1, 1, 1]);
    }
    // Pieces are part of what identifies a bundle.
    let other = pieced(|manifest| manifest.artifacts[0].pieces = None);
    assert_ne!(
        bundle.verified().artifact_set_sha256,
        other.verified().artifact_set_sha256
    );
}

#[test]
fn a_running_frontend_elsewhere_is_compared_piece_by_piece() {
    let bundle = pieced(|_| ());
    let elsewhere = bundle.parent.join("bterm");
    executable(&elsewhere, &in_pieces());
    VerifiedCompanion::load_for_frontend(bundle.companion(), &elsewhere).unwrap();
    tamper(&elsewhere);
    let error = VerifiedCompanion::load_for_frontend(bundle.companion(), &elsewhere).unwrap_err();
    assert!(error.to_string().contains("running frontend"), "{error}");
}

#[test]
fn a_changed_byte_in_any_piece_is_found() {
    for at in [0, 999, 1000, 1500, 1999, 2000, 2499] {
        let bundle = pieced(|_| ());
        let mut bytes = in_pieces();
        bytes[at] ^= 1;
        executable(&bundle.root.join("bterm"), &bytes);
        let refusal = refusal(&bundle);
        assert!(refusal.contains("hash mismatch"), "byte {at}: {refusal}");
    }
}

#[test]
fn a_shorter_or_longer_file_is_refused() {
    let bytes = in_pieces();
    let longer = |more: usize| [&bytes[..], &vec![0; more]].concat();
    for changed in [
        bytes[..2499].to_vec(),
        bytes[..2000].to_vec(),
        Vec::new(),
        longer(1),
        longer(500),
        longer(1500),
    ] {
        let bundle = pieced(|_| ());
        executable(&bundle.root.join("bterm"), &changed);
        let refusal = refusal(&bundle);
        assert!(
            refusal.contains("length mismatch"),
            "{} bytes: {refusal}",
            changed.len()
        );
    }
}

#[test]
fn pieces_that_do_not_make_up_the_file_are_refused() {
    use crate::compatibility::Pieces;
    type Change = fn(&mut Pieces);
    let cases: [(&str, &str, Change); 11] = [
        ("missing", "add up", |pieces| {
            pieces.sha256.remove(1);
        }),
        ("missing and not counted", "add up", |pieces| {
            pieces.sha256.pop();
            pieces.count -= 1;
        }),
        (
            "missing, and the length to match",
            "length mismatch",
            |pieces| {
                pieces.sha256.pop();
                pieces.count -= 1;
                pieces.length = 2000;
            },
        ),
        ("extra", "add up", |pieces| {
            pieces.sha256.push("0".repeat(64));
        }),
        ("extra and counted", "add up", |pieces| {
            pieces.sha256.push("0".repeat(64));
            pieces.count += 1;
        }),
        ("reordered", "hash mismatch", |pieces| {
            pieces.sha256.swap(0, 1)
        }),
        ("wrong count", "add up", |pieces| pieces.count += 1),
        ("smaller", "add up", |pieces| pieces.bytes = 500),
        ("as many, of another size", "hash mismatch", |pieces| {
            pieces.bytes = 1001;
        }),
        ("empty", "add up", |pieces| pieces.bytes = 0),
        ("not a digest", "hexadecimal", |pieces| {
            pieces.sha256[0].truncate(63);
        }),
    ];
    for (name, reason, change) in cases {
        let bundle = pieced(|manifest| change(manifest.artifacts[0].pieces.as_mut().unwrap()));
        let refusal = refusal(&bundle);
        assert!(refusal.contains(reason), "{name}: {refusal}");
    }
}

/// Lists the companion in pieces of 1000 bytes, as `xtask bterm stage` does a large one.
fn companion_in_pieces(manifest: &mut BundleManifest) {
    let bytes = std::fs::read("/bin/sh").unwrap();
    manifest.artifacts[1].pieces = Some(Pieces {
        bytes: 1000,
        count: bytes.len().div_ceil(1000) as u64,
        length: bytes.len() as u64,
        sha256: bytes
            .chunks(1000)
            .map(|piece| hex_digest(&switchy_digest::sha256(piece)))
            .collect(),
    });
}

#[test]
fn a_companion_in_pieces_is_launched_and_known_by_its_whole_digest() {
    let bundle = pieced(companion_in_pieces);
    assert_eq!(
        bundle.verified().sha256,
        hex_digest(&switchy_digest::sha256(std::fs::read("/bin/sh").unwrap()))
    );
    let image = bundle.admitted();
    let program = image.verified_program().unwrap().expect("an ELF companion");
    assert_eq!(output(&program), "verified\n");
    if leased(&image) {
        assert_eq!(reads(&image), [1, 1, 1]);
    }
}

#[test]
fn a_changed_companion_in_pieces_is_refused_before_and_after_its_selection() {
    let bundle = pieced(companion_in_pieces);
    let image = bundle.admitted();
    forget_leases(&image);
    tamper(&bundle.companion());
    let error = image.verified_program().unwrap_err();
    assert!(error.to_string().contains("hash mismatch"), "{error}");
    assert!(refusal(&bundle).contains("hash mismatch"));
}

#[test]
fn a_bundle_without_pieces_is_verified_as_a_whole() {
    let old = pieced(|manifest| {
        manifest.schema_version = 1;
        manifest.artifacts[0].pieces = None;
    });
    old.verified();
    tamper(&old.root.join("bterm"));
    assert!(refusal(&old).contains("hash mismatch"));
    // Its digest, which running servers have, is the one it always had.
    let manifest = std::fs::read(old.root.join(BUNDLE_MANIFEST)).unwrap();
    assert!(!String::from_utf8(manifest).unwrap().contains("pieces"));
    // Schema 1 readers knew no pieces: a manifest of it that has some is not theirs.
    let mixed = pieced(|manifest| manifest.schema_version = 1);
    assert!(refusal(&mixed).contains("no artifact pieces"));
}

/// Whatever else a later manifest has, its version is what is reported.
#[test]
fn a_later_schema_is_refused_by_its_number() {
    let bundle = Bundle::new();
    let path = bundle.root.join(BUNDLE_MANIFEST);
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["schema_version"] = 3.into();
    manifest["artifacts"][0]["unheard_of"] = true.into();
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(refusal(&bundle).contains("unsupported bundle schema 3"));
}

/// A file replaced by a changed one stays refused, however often a launch asks.
#[test]
fn a_replaced_file_that_failed_its_check_is_not_trusted_later() {
    let bundle = pieced(|_| ());
    let image = bundle.admitted();
    let mut bytes = in_pieces();
    bytes[1500] ^= 1;
    let other = bundle.parent.join("changed");
    executable(&other, &bytes);
    std::fs::rename(&other, bundle.root.join("bterm")).unwrap();
    for _ in 0..2 {
        let error = image.verified_program().unwrap_err();
        assert!(error.to_string().contains("hash mismatch"), "{error}");
    }
}
