use super::*;
use std::os::unix::fs::{PermissionsExt as _, symlink};

fn fixture() -> (
    switchy_fs::standard::temp_dir::TempDir,
    PathBuf,
    PathBuf,
    String,
) {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let source = root.path().join("worker");
    let bytes =
        b"#!/bin/sh\nif [ \"$1\" = child ]; then echo retained; else exec \"$0\" child; fi\n";
    std::fs::write(&source, bytes).unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cache = root.path().join("images");
    let hash = hex(&switchy_digest::sha256(bytes));
    (root, source, cache, hash)
}

#[test]
fn malformed_digest_cannot_select_a_path() {
    let (_root, source, cache, _) = fixture();
    for digest in ["../escape", "", &"z".repeat(64)] {
        assert!(retain(&source, &cache, "owner", digest).is_err());
    }
    assert!(!cache.exists());
}

#[test]
fn retained_image_launches_and_reexecutes_after_source_replacement_and_removal() {
    let (_root, source, cache, hash) = fixture();
    let image = retain(&source, &cache, "owner", &hash).unwrap();
    assert_ne!(image, source);
    std::fs::write(&source, b"replacement").unwrap();
    std::fs::remove_file(&source).unwrap();
    let output = std::process::Command::new(&image).output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"retained\n");
    assert_eq!(retain(&source, &cache, "owner", &hash).unwrap(), image);
}

#[test]
fn corrupt_images_and_changed_sources_are_rejected_without_replacement() {
    let (_root, source, cache, hash) = fixture();
    let image = retain(&source, &cache, "owner", &hash).unwrap();
    std::fs::set_permissions(&image, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(&image, b"corrupt").unwrap();
    let error = retain(&source, &cache, "owner", &hash).unwrap_err();
    assert!(error.contains("checksum mismatch"), "{error}");
    assert!(error.contains(image.to_str().unwrap()), "{error}");
    assert_eq!(std::fs::read(image).unwrap(), b"corrupt");
    std::fs::write(&source, b"changed source").unwrap();
    assert!(retain(&source, &cache, "other", &hash).is_err());
}

#[test]
fn concurrent_publication_reuses_verified_image() {
    let (_root, source, cache, hash) = fixture();
    std::thread::scope(|scope| {
        // Spawn every publisher before joining; a lazy iterator would serialize them.
        let threads: [_; 8] = std::array::from_fn(|_| {
            scope.spawn(|| retain(&source, &cache, "owner", &hash).unwrap())
        });
        let images: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert!(images.iter().all(|image| image == &images[0]));
        verify(&images[0], &hash).unwrap();
    });
}

#[test]
fn owner_and_artifact_identity_are_independent() {
    let (_root, source, cache, hash) = fixture();
    let first = retain(&source, &cache, "first", &hash).unwrap();
    let other = retain(&source, &cache, "second", &hash).unwrap();
    assert_ne!(first, other);
    std::fs::write(&source, b"new bytes").unwrap();
    let next_hash = hex(&switchy_digest::sha256(b"new bytes"));
    let next = retain(&source, &cache, "first", &next_hash).unwrap();
    assert_ne!(first, next);
    verify(&first, &hash).unwrap();
}

#[test]
fn unsafe_directories_and_symlink_images_are_rejected() {
    let (root, source, cache, hash) = fixture();
    std::fs::create_dir(&cache).unwrap();
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(retain(&source, &cache, "owner", &hash).is_err());
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o700)).unwrap();
    let image = retain(&source, &cache, "owner", &hash).unwrap();
    std::fs::remove_file(&image).unwrap();
    symlink(&source, &image).unwrap();
    assert!(retain(&source, &cache, "owner", &hash).is_err());
    let linked_cache = root.path().join("linked");
    symlink(&cache, &linked_cache).unwrap();
    assert!(retain(&source, &linked_cache, "owner", &hash).is_err());
    assert!(retain(&source, Path::new("relative"), "owner", &hash).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn immutable_source_retains_a_removable_image() {
    use std::os::macos::fs::MetadataExt as _;
    use std::os::unix::ffi::OsStrExt as _;
    let (_root, source, cache, hash) = fixture();
    let path = std::ffi::CString::new(source.as_os_str().as_bytes()).unwrap();
    let set_flags = |flags| {
        // SAFETY: `path` is a NUL-terminated path owned by this test.
        assert_eq!(unsafe { libc::chflags(path.as_ptr(), flags) }, 0);
    };
    set_flags(libc::UF_IMMUTABLE);
    let image = retain(&source, &cache, "owner", &hash);
    set_flags(0);
    let image = image.unwrap();
    assert_eq!(std::fs::metadata(&image).unwrap().st_flags(), 0);
    assert_eq!(
        std::fs::metadata(&image).unwrap().permissions().mode() & 0o777,
        0o500
    );
    assert_eq!(retain(&source, &cache, "owner", &hash).unwrap(), image);
}

fn inode(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).unwrap().ino()
}

#[test]
fn another_root_links_the_verified_image_instead_of_copying() {
    let (root, source, cache, hash) = fixture();
    let first = retain(&source, &cache, "owner", &hash).unwrap();
    let other_cache = root.path().join("other-images");
    let other = retain(&source, &other_cache, "owner", &hash).unwrap();
    assert_ne!(first, other);
    assert_eq!(inode(&first), inode(&other));
    // The link stays verified, and outlives both the first image and the source.
    std::fs::remove_dir_all(&cache).unwrap();
    std::fs::remove_file(&source).unwrap();
    assert_eq!(
        retain(&source, &other_cache, "owner", &hash).unwrap(),
        other
    );
    let output = std::process::Command::new(&other).output().unwrap();
    assert_eq!(output.stdout, b"retained\n");
}

#[test]
fn changed_images_are_never_linked() {
    let (root, source, cache, hash) = fixture();
    let first = retain(&source, &cache, "owner", &hash).unwrap();
    std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(&first, b"corrupt").unwrap();
    let other = retain(&source, &root.path().join("other-images"), "owner", &hash).unwrap();
    assert_ne!(inode(&first), inode(&other));
    verify(&other, &hash).unwrap();
    // Read-only again but still changed: its identity no longer matches its digest.
    std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o500)).unwrap();
    let third = retain(&source, &root.path().join("third-images"), "owner", &hash).unwrap();
    assert_ne!(inode(&first), inode(&third));
}

#[test]
fn snapshots_of_a_known_source_copy_nothing() {
    let (root, source, cache, hash) = fixture();
    let (first, digest) = retain_snapshot(&source, &cache, "owner").unwrap();
    assert_eq!(digest, hash);
    super::digest_cache::tests::record_later(&source, &hash);
    let (other, digest) =
        retain_snapshot(&source, &root.path().join("other-images"), "owner").unwrap();
    assert_eq!(digest, hash);
    assert_eq!(inode(&first), inode(&other));
}

#[test]
fn the_cache_keeps_an_image_linkable_after_its_first_directory_is_removed() {
    let (root, source, cache, hash) = fixture();
    let first = retain(&source, &cache, "owner", &hash).unwrap();
    let first_inode = inode(&first);
    // Let the coarse timestamp clock move on, so removing this link visibly changes
    // the shared inode's status-change time (which an image's identity leaves out).
    std::thread::sleep(std::time::Duration::from_millis(50));
    std::fs::remove_dir_all(&cache).unwrap();
    let other = retain(&source, &root.path().join("other-images"), "owner", &hash).unwrap();
    assert_eq!(inode(&other), first_inode);
    verify(&other, &hash).unwrap();
}

/// Retains an executable printing `text` for `owner`, in a directory removed at once,
/// and returns its digest.
fn retain_and_forget(root: &Path, owner: &str, text: &str) -> String {
    let source = root.join(format!("worker-{text}"));
    let bytes = format!("#!/bin/sh\necho {text}\n");
    std::fs::write(&source, &bytes).unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o700)).unwrap();
    let hash = hex(&switchy_digest::sha256(bytes.as_bytes()));
    let images = root.join("images");
    retain(&source, &images, owner, &hash).unwrap();
    std::fs::remove_dir_all(images).unwrap();
    // Distinct status-change times order the anchors.
    std::thread::sleep(std::time::Duration::from_millis(20));
    hash
}

/// The digests whose anchors `owner` keeps.
fn anchored(owner: &str) -> Vec<String> {
    let suffix = format!(".{}", hex(&switchy_digest::sha256(owner.as_bytes())));
    let mut kept: Vec<_> = std::fs::read_dir(super::digest_cache::tests::isolate().join("anchors"))
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(&suffix).map(str::to_owned)
        })
        .collect();
    kept.sort();
    kept
}

#[test]
fn only_an_owners_most_recent_anchors_are_kept() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let images: Vec<_> = (0..5)
        .map(|build| retain_and_forget(root.path(), "recent-anchors", &format!("recent-{build}")))
        .collect();
    let mut expected = images[2..].to_vec();
    expected.sort();
    assert_eq!(anchored("recent-anchors"), expected);
}

/// A server that loads several dynamic plugins still links its own executable's image.
#[test]
fn other_owners_images_do_not_push_out_an_anchor() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let executable = retain_and_forget(root.path(), "anchored-executable", "executable");
    for plugin in 0..5 {
        retain_and_forget(root.path(), "anchored-plugins", &format!("plugin-{plugin}"));
    }
    assert_eq!(anchored("anchored-executable"), [executable.as_str()]);

    // Linked, not copied: the source is gone.
    std::fs::remove_file(root.path().join("worker-executable")).unwrap();
    let source = root.path().join("worker-executable");
    let image = retain(
        &source,
        &root.path().join("other"),
        "anchored-executable",
        &executable,
    );
    let output = std::process::Command::new(image.unwrap()).output().unwrap();
    assert_eq!(output.stdout, b"executable\n");
}

/// A process loads a library an earlier one loaded from a link of the same image, though
/// that process's directory is gone, and nothing remembers where its own link was.
#[test]
fn a_process_links_the_image_another_process_loaded() {
    let (_root, source, _, hash) = fixture();
    let first = process_directory().unwrap();
    let (image, digest) =
        retain_process_snapshot(&source, first.directory.path(), "owner").unwrap();
    assert_eq!(digest, hash);
    let shared = inode(&image);
    super::digest_cache::tests::record_later(&source, &hash);
    drop(first);
    assert!(!image.exists());

    let second = process_directory().unwrap();
    let (image, digest) =
        retain_process_snapshot(&source, second.directory.path(), "owner").unwrap();
    assert_eq!((inode(&image), digest), (shared, hash.clone()));
    verify(&image, &hash).unwrap();
    let anchors = super::digest_cache::tests::isolate().join("anchors");
    for known in super::digest_cache::known_images(&hash) {
        assert_eq!(known.parent().unwrap(), anchors);
    }

    // A library installed in its place has an image of its own.
    std::fs::remove_file(&source).unwrap();
    std::fs::write(&source, b"replacement").unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o755)).unwrap();
    let third = process_directory().unwrap();
    let (replaced, digest) =
        retain_process_snapshot(&source, third.directory.path(), "owner").unwrap();
    assert_eq!(digest, hex(&switchy_digest::sha256(b"replacement")));
    assert_eq!(std::fs::read(replaced).unwrap(), b"replacement");
    verify(&image, &hash).unwrap();
}

/// An image that was written to is copied from the source again, not loaded.
#[test]
fn a_process_never_links_a_changed_image() {
    let (_root, source, _, hash) = fixture();
    let first = process_directory().unwrap();
    let (image, _) = retain_process_snapshot(&source, first.directory.path(), "owner").unwrap();
    super::digest_cache::tests::record_later(&source, &hash);
    std::fs::set_permissions(&image, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(&image, b"corrupt").unwrap();
    std::fs::set_permissions(&image, std::fs::Permissions::from_mode(0o500)).unwrap();

    let second = process_directory().unwrap();
    let (fresh, digest) =
        retain_process_snapshot(&source, second.directory.path(), "owner").unwrap();
    assert_eq!(digest, hash);
    assert_ne!(inode(&fresh), inode(&image));
    verify(&fresh, &hash).unwrap();
    assert_links_again(&source, &fresh);
}

/// Another process links `image`, so one that was copied took the place of the image
/// that could not be linked.
fn assert_links_again(source: &Path, image: &Path) {
    let process = process_directory().unwrap();
    let (linked, _) = retain_process_snapshot(source, process.directory.path(), "owner").unwrap();
    assert_eq!(inode(&linked), inode(image));
}

/// The cache drops old entries. An image it no longer has one for is copied once.
#[test]
fn an_image_without_an_entry_is_replaced() {
    let (_root, source, _, hash) = fixture();
    let first = process_directory().unwrap();
    let (image, _) = retain_process_snapshot(&source, first.directory.path(), "owner").unwrap();
    super::digest_cache::tests::record_later(&source, &hash);
    for entry in std::fs::read_dir(super::digest_cache::tests::isolate()).unwrap() {
        let entry = entry.unwrap();
        if entry
            .file_name()
            .to_str()
            .unwrap()
            .starts_with("image-identity-")
        {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }

    let second = process_directory().unwrap();
    let (fresh, _) = retain_process_snapshot(&source, second.directory.path(), "owner").unwrap();
    assert_ne!(inode(&fresh), inode(&image));
    assert_links_again(&source, &fresh);
}

#[test]
fn directories_of_processes_that_ended_are_removed_and_others_are_not() {
    let running = process_directory().unwrap();
    let running = (running.directory.path().to_path_buf(), running);
    let parent = running.0.parent().unwrap();
    let killed = parent.join("process-killed");
    std::fs::create_dir(&killed).unwrap();
    std::fs::write(killed.join("image"), b"left").unwrap();

    remove_abandoned(parent, ABANDONED_AFTER);
    assert!(killed.exists(), "it may be about to take its lock");
    remove_abandoned(parent, std::time::Duration::ZERO);
    assert!(!killed.exists());
    assert!(running.0.exists(), "its process holds the lock");
}

/// A first copy of a source whose digest is already recorded is not hashed again, and names
/// the image by that digest; a source changed since is copied by its own bytes.
#[test]
fn a_recorded_source_is_copied_under_its_recorded_digest() {
    let (root, source, cache, hash) = fixture();
    super::digest_cache::tests::record_later(&source, &hash);
    let (image, digest) = retain_snapshot(&source, &cache, "owner").unwrap();
    assert_eq!(digest, hash);
    assert_ne!(inode(&image), inode(&source));
    assert_eq!(
        std::fs::read(&image).unwrap(),
        std::fs::read(&source).unwrap()
    );

    let changed = b"#!/bin/sh\necho changed\n";
    std::fs::write(&source, changed).unwrap();
    let (image, digest) =
        retain_snapshot(&source, &root.path().join("changed-images"), "owner").unwrap();
    assert_eq!(digest, hex(&switchy_digest::sha256(changed)));
    assert_eq!(std::fs::read(&image).unwrap(), changed);
}
