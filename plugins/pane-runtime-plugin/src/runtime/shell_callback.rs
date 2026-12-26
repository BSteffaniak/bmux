//! Shell-owned selection and lifetime policy; publication uses the host's generic
//! executable-retention primitive.
use bmux_error::{Context as _, Result};
use std::path::{Path, PathBuf};

pub(super) fn prepare(root: &Path) -> Result<PathBuf> {
    // Prepare before the first pane. Later panes must not reopen build outputs
    // which may have been removed or replaced since this process started.
    // Process-wide by design (one per simulated run): it pins this process's own executable
    // images.
    enum Images {}
    let images = crate::run_shared::run_shared::<Images, _>(|| {
        switchy_thread::sync::Mutex::new(std::collections::BTreeMap::<PathBuf, Image>::new())
    });
    let mut images = images
        .lock()
        .map_err(|_| bmux_error::err!("shell callback image lock poisoned"))?;
    switchy_fs::sync::create_dir_all(root)?;
    let root = switchy_fs::sync::canonicalize(root)?;
    let directory = root.join("callback-images");
    if let Some(image) = images.get_mut(&root) {
        // Every pane spawns with the manager held, so re-hashing a large
        // executable per pane stalls everything else. The verified file,
        // unchanged since (same identity), needs no fresh digest.
        if image.identity.is_some_and(|identity| {
            crate::platform::files::file_identity(&image.path) == Some(identity)
        }) {
            return Ok(image.path.clone());
        }
        // Reuse the expected identity, not a fresh digest of possibly corrupt
        // cached bytes. This also works after the original executable is gone.
        let path = crate::platform::files::retain_executable(
            &image.path,
            &directory,
            "shell-callback",
            &image.hash,
        )
        .map_err(bmux_error::Error::msg)?;
        image.identity = crate::platform::files::file_identity(&path);
        image.pin = pin(&path);
        image.path.clone_from(&path);
        return Ok(path);
    }
    let source = switchy_fs::sync::canonicalize(
        crate::platform::files::current_executable().context("locate shell callback executable")?,
    )?;
    // A managed launch already attested this image's digest before activation;
    // retention still verifies the copied bytes against it, so reuse it rather
    // than reading the whole executable an extra time on the startup path.
    let attested = if crate::platform::files::EXECUTABLE_MAPPED {
        None
    } else {
        crate::readiness::running_executable_sha256()
    };
    // Otherwise the copy is named by its own bytes: one read of a possibly
    // very large executable instead of hashing it and then verifying the copy.
    let (path, hash) = match attested {
        Some(hash) => (
            crate::platform::files::retain_executable(&source, &directory, "shell-callback", &hash)
                .map_err(bmux_error::Error::msg)?,
            hash,
        ),
        None => crate::platform::files::retain_executable_snapshot(
            &source,
            &directory,
            "shell-callback",
        )
        .map_err(bmux_error::Error::msg)?,
    };
    // Images outlive this manager: nested shells and recovery can still need
    // them. Pruning is deliberately not part of pane teardown; images of other
    // builds go once, here, when nothing still uses them.
    let identity = crate::platform::files::file_identity(&path);
    if crate::platform::files::PRUNES_RETAINED_IMAGES {
        let (image, digest) = (path.clone(), hash.clone());
        // Off the startup path: deciding reads every process's files.
        if let Err(error) = switchy_thread::thread::Builder::new()
            .name("bmux-callback-prune".into())
            .spawn(move || prune_other_images(&image, &digest))
        {
            switchy_log::warn!(%error, "failed starting shell callback image pruning");
        }
    }
    images.insert(
        root,
        Image {
            pin: pin(&path),
            path: path.clone(),
            hash,
            identity,
        },
    );
    Ok(path)
}

/// Hold `image` open for this process's lifetime, so another server pruning
/// images (see [`prune_other_images`]) sees it in use.
fn pin(image: &Path) -> Option<switchy_fs::sync::File> {
    switchy_fs::sync::File::open(image).ok()
}

/// Remove the callback images of other builds (other digests beside `image`'s,
/// whose digest is `digest`) that no live process may still use: each is a
/// whole copy of an executable, and every build a server ever ran leaves one.
/// An image a process may still use stays, as does everything when the
/// platform cannot tell (see `platform::files::retained_images_in_use`).
fn prune_other_images(image: &Path, digest: &str) {
    let (Some(owner), Some(file_name)) = (image.parent().and_then(Path::parent), image.file_name())
    else {
        return;
    };
    let Ok(entries) = crate::dir_order::read_dir_sorted(owner) else {
        return;
    };
    let candidates: Vec<(PathBuf, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let is_image = name.len() == 64
                && name.bytes().all(|byte| byte.is_ascii_hexdigit())
                && name != digest;
            is_image.then(|| (entry.path().join(file_name), name))
        })
        .collect();
    if candidates.is_empty() {
        return;
    }
    let Some(in_use) = crate::platform::files::retained_images_in_use(&candidates) else {
        return;
    };
    for ((candidate, _), used) in candidates.iter().zip(in_use) {
        if used {
            continue;
        }
        if let Some(directory) = candidate.parent()
            && let Err(error) = switchy_fs::sync::remove_dir_all(directory)
        {
            switchy_log::warn!(
                %error,
                directory = %directory.display(),
                "failed removing an unused shell callback image"
            );
        }
    }
}

/// A retained callback image: where it is, its expected digest, its file
/// identity when its contents were last verified, and this process's handle
/// on it (see [`pin`]).
struct Image {
    path: PathBuf,
    hash: String,
    identity: Option<crate::platform::FileIdentity>,
    // Only held: dropping it (with this process) is what releases the pin.
    #[allow(dead_code)]
    pin: Option<switchy_fs::sync::File>,
}

#[cfg(all(test, unix))]
// Under the simulator `inject_yields_mod!` re-emits this module's tokens, and clippy then
// reads the `0o700` modes below as decimal literals.
#[cfg_attr(feature = "simulator", allow(clippy::non_octal_unix_permissions))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    /// A verified image is reused while its file is unchanged, and any change
    /// to it is caught again (here, rewriting it with bytes of the same length).
    #[test]
    fn prepared_images_are_reused_until_their_file_changes() {
        bmux_test_support::share_executable_digests();
        let temporary = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let first = super::prepare(&root).unwrap();
        let identity = crate::platform::files::file_identity(&first);
        assert!(identity.is_some());
        assert_eq!(super::prepare(&root).unwrap(), first);
        assert_eq!(crate::platform::files::file_identity(&first), identity);

        let length = usize::try_from(std::fs::metadata(&first).unwrap().len()).unwrap();
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&first, vec![b'x'; length]).unwrap();
        assert_ne!(crate::platform::files::file_identity(&first), identity);
        assert!(super::prepare(&root).is_err());
    }

    /// Images of other builds go unless a live process still uses them; the
    /// running build's image always stays.
    #[test]
    fn prune_removes_only_unused_images_of_other_builds() {
        let temporary = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let owner = temporary.path().canonicalize().unwrap().join("owner");
        let image = |digest: char| {
            let path = owner.join(digest.to_string().repeat(64)).join("bmux");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("build {digest}")).unwrap();
            path
        };
        let current = image('a');
        let stale = image('b');
        let held = image('c');
        let unrelated = owner.join("staging");
        std::fs::create_dir_all(&unrelated).unwrap();
        // A live process (this one) holding an image open keeps it.
        let _open = std::fs::File::open(&held).unwrap();

        super::prune_other_images(&current, &"a".repeat(64));

        assert!(current.exists());
        assert!(held.exists());
        assert!(unrelated.exists());
        assert_eq!(
            stale.exists(),
            !crate::platform::files::PRUNES_RETAINED_IMAGES,
            "an unused image of another build goes where the platform can tell"
        );
    }

    #[test]
    fn cached_callback_survives_source_removal_and_rejects_corruption() {
        bmux_test_support::share_executable_digests();
        let temporary = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let source = root.join("bmux");
        std::fs::write(&source, "#!/bin/sh\nprintf retained-callback").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o700)).unwrap();
        let directory = root.join("callback-images");
        let hash = bmux_plugin::executable_sha256(&source).unwrap();
        let retained =
            bmux_plugin::retain_executable(&source, &directory, "shell-callback", &hash).unwrap();
        std::fs::remove_file(source).unwrap();
        assert_eq!(
            bmux_plugin::retain_executable(&retained, &directory, "shell-callback", &hash).unwrap(),
            retained
        );
        let output = std::process::Command::new(&retained).output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"retained-callback");
        std::fs::set_permissions(&retained, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&retained, "corrupt").unwrap();
        assert!(
            bmux_plugin::retain_executable(&retained, &directory, "shell-callback", &hash).is_err()
        );
    }
}
