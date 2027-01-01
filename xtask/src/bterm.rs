//! Immutable Bterm product bundles. Staging never installs into a user runtime.
//! Hashes detect incomplete/corrupt bundles; they are not signatures or provenance.
use crate::artifacts::{Result, error};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};
use switchy_digest::Sha256;

const MANIFEST: &str = "bterm-bundle.json";
const COMPATIBILITY: &str = "bterm-bmux-v1";
/// The schema of the manifests written here: 1 with pieces of large files.
const SCHEMA: u32 = 2;
/// Small enough to share a frontend among cores, large enough to list one of gigabytes.
const PIECE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: u32,
    compatibility_id: String,
    target: String,
    artifacts: Vec<Artifact>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    role: String,
    path: PathBuf,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pieces: Option<Pieces>,
}

/// A file as consecutive pieces of `bytes` bytes, of which the last may be shorter: what
/// several cores can verify at once.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pieces {
    bytes: u64,
    count: u64,
    /// The file's exact length.
    length: u64,
    sha256: Vec<String>,
}

impl Artifact {
    /// List the file at `path` within `root` as it is now.
    fn of(root: &Path, path: &Path, role: &str) -> Result<Self> {
        let (sha256, pieces) = digests(&root.join(path), PIECE_BYTES)?;
        // A file of one piece gains nothing.
        let pieces = (pieces.count > 1).then_some(pieces);
        Ok(Self {
            role: role.into(),
            path: path.into(),
            sha256,
            pieces,
        })
    }
}

/// The digest of the file at `path`, and those of its pieces of `piece` bytes, from the same
/// read: Bterm verifies only the pieces, and relies on both describing the same bytes.
fn digests(path: &Path, piece: u64) -> Result<(String, Pieces)> {
    if piece == 0 {
        return Err(error("bundle pieces must have a size"));
    }
    let hex = |hasher: Sha256| switchy_digest::hex(&hasher.finalize());
    let mut file = fs::File::open(path)?;
    let mut whole = Sha256::new();
    let mut length = 0;
    let mut sha256 = Vec::new();
    let mut buffer = [0_u8; 65536];
    loop {
        let mut hasher = Sha256::new();
        let mut left = piece;
        while left > 0 {
            let most = usize::try_from(left).map_or(buffer.len(), |left| left.min(buffer.len()));
            let read = file.read(&mut buffer[..most])?;
            if read == 0 {
                break;
            }
            whole.update(&buffer[..read]);
            hasher.update(&buffer[..read]);
            left -= read as u64;
        }
        if left < piece {
            sha256.push(hex(hasher));
            length += piece - left;
        }
        // Only the end of the file leaves a piece short.
        if left > 0 {
            break;
        }
    }
    let pieces = Pieces {
        bytes: piece,
        count: sha256.len() as u64,
        length,
        sha256,
    };
    Ok((hex(whole), pieces))
}

fn regular(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(error(format!(
            "bundle requires regular file: {}",
            path.display()
        )));
    }
    Ok(())
}

fn copy(source: &Path, root: &Path, path: &Path, role: &str) -> Result<Artifact> {
    regular(source)?;
    let destination = root.join(path);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(source, &destination)?;
    Artifact::of(root, path, role)
}

/// Stage an immutable, explicit companion bundle. Destination must not exist.
/// macOS produces a real .app hierarchy; Linux and Windows produce relocatable roots.
/// No command runs either executable and no service or live configuration is touched.
pub fn stage(workspace: &Path, source: &Path, destination: &Path, target: &str) -> Result<()> {
    let unix = crate::artifacts::unix_target(target)?;
    if destination.exists() {
        return Err(error("bundle destination already exists"));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| error("destination requires a parent"))?;
    fs::create_dir_all(parent)?;
    let staging = switchy_fs::standard::temp_dir::tempdir_in(parent)?;
    let payload = staging.path().join("payload");
    let mac = target.contains("apple-darwin");
    let root = if mac {
        payload.join("Contents/MacOS")
    } else {
        payload.clone()
    };
    // Use the same companion payload as the normal BMUX product.
    crate::artifacts::stage(source, &root, target)?;
    let inventory = crate::artifacts::verify(&root)?;
    let mut artifacts = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        if entry.file_name() != "bmux" && entry.file_name() != "bmux.exe" {
            artifacts.push(Artifact::of(
                &root,
                Path::new(&entry.file_name()),
                "runtime-payload",
            )?);
        }
    }
    artifacts.sort_by(|left, right| left.path.cmp(&right.path));
    if inventory.target != target {
        return Err(error("companion inventory target mismatch"));
    }
    for (name, role) in [("bterm", "frontend"), ("bmux", "companion")] {
        let name = if unix {
            name.into()
        } else {
            format!("{name}.exe")
        };
        artifacts.push(copy(&source.join(&name), &root, Path::new(&name), role)?);
        #[cfg(unix)]
        if unix {
            use std::os::unix::fs::PermissionsExt as _;
            if fs::metadata(source.join(&name))?.permissions().mode() & 0o111 == 0 {
                return Err(error("bundled executable is not executable"));
            }
        }
    }
    let fonts = workspace.join("packages/fonts");
    for name in ["Regular", "Bold", "Italic", "BoldItalic"] {
        let name = format!("JetBrainsMonoNerdFont-{name}.ttf");
        artifacts.push(copy(
            &fonts.join("assets/nerd-fonts").join(&name),
            &root,
            // Manifest paths always use `/`, whatever the host separator.
            Path::new(&format!("resources/fonts/{name}")),
            "font",
        )?);
    }
    for (source, name) in [
        (workspace.join("LICENSE"), "BMUX-LICENSE"),
        (
            fonts.join("licenses/NERD_FONTS_LICENSE"),
            "NERD_FONTS_LICENSE",
        ),
        (
            fonts.join("licenses/JETBRAINS_MONO_OFL.txt"),
            "JETBRAINS_MONO_OFL.txt",
        ),
        (fonts.join("THIRD_PARTY_FONTS.md"), "THIRD_PARTY_FONTS.md"),
    ] {
        artifacts.push(copy(
            &source,
            &root,
            Path::new(&format!("notices/{name}")),
            "notice",
        )?);
    }
    let manifest = Manifest {
        schema_version: SCHEMA,
        compatibility_id: COMPATIBILITY.into(),
        target: target.into(),
        artifacts,
    };
    fs::write(root.join(MANIFEST), serde_json::to_vec_pretty(&manifest)?)?;
    if mac {
        fs::write(
            payload.join("Contents/Info.plist"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\"><plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>bterm</string><key>CFBundleIdentifier</key><string>dev.bmux.bterm</string><key>CFBundleName</key><string>Bterm</string><key>CFBundlePackageType</key><string>APPL</string><key>NSHighResolutionCapable</key><true/></dict></plist>",
        )?;
    } else if unix {
        fs::create_dir_all(payload.join("share/applications"))?;
        fs::write(
            payload.join("share/applications/bterm.desktop"),
            "[Desktop Entry]\nType=Application\nName=Bterm\nComment=BMUX native terminal\nExec=bterm\nTryExec=bterm\nTerminal=false\nCategories=System;TerminalEmulator;\n",
        )?;
    }
    verify(&root, target)?;
    fs::rename(payload, destination)?;
    Ok(())
}

/// Verify installed files without executing them or contacting any runtime.
/// `root` is the executable directory (Contents/MacOS on macOS).
pub fn verify(root: &Path, expected_target: &str) -> Result<()> {
    crate::artifacts::unix_target(expected_target)?;
    regular(&root.join(MANIFEST))?;
    let manifest: Manifest = serde_json::from_reader(fs::File::open(root.join(MANIFEST))?)?;
    if !(1..=SCHEMA).contains(&manifest.schema_version)
        || manifest.compatibility_id != COMPATIBILITY
        || manifest.target != expected_target
    {
        return Err(error(
            "unsupported bundle schema, companion compatibility, or target",
        ));
    }
    let mut paths = BTreeSet::new();
    let mut roles = BTreeSet::new();
    for artifact in &manifest.artifacts {
        if artifact.path.as_os_str().is_empty()
            || artifact
                .path
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(error("bundle path must be relative and traversal-free"));
        }
        // Also reject Windows separators on Unix so a bundle has one interpretation.
        if artifact.path.to_string_lossy().contains('\\')
            || !paths.insert(artifact.path.to_string_lossy().to_ascii_lowercase())
        {
            return Err(error("ambiguous or duplicate bundle path"));
        }
        let mut path = root.to_path_buf();
        for component in artifact.path.components() {
            path.push(component);
            if fs::symlink_metadata(&path)?.file_type().is_symlink() {
                return Err(error("bundle symlinks are unsupported"));
            }
        }
        regular(&path)?;
        let (sha256, pieces) = digests(
            &path,
            artifact
                .pieces
                .as_ref()
                .map_or(PIECE_BYTES, |pieces| pieces.bytes),
        )?;
        if sha256 != artifact.sha256 {
            return Err(error("bundle artifact hash mismatch"));
        }
        if let Some(listed) = &artifact.pieces {
            if manifest.schema_version < 2 {
                return Err(error("bundle artifact must not be listed in pieces"));
            }
            if *listed != pieces {
                return Err(error("bundle artifact pieces mismatch"));
            }
        }
        if matches!(artifact.role.as_str(), "frontend" | "companion")
            && !roles.insert(&artifact.role)
        {
            return Err(error("duplicate required bundle role"));
        }
    }
    if roles.len() != 2 {
        return Err(error("bundle requires frontend and companion"));
    }
    if !paths.contains("artifacts.json") {
        return Err(error("bundle requires companion artifact inventory"));
    }
    let inventory = crate::artifacts::verify_with_extra_members(
        root,
        &[
            "bterm",
            "bterm.exe",
            "bterm-bundle.json",
            "resources",
            "notices",
            "share",
        ],
    )?;
    if inventory.target != expected_target
        || inventory
            .artifacts
            .iter()
            .any(|item| !paths.contains(&item.relative_path.to_ascii_lowercase()))
    {
        return Err(error("companion inventory is not covered by the bundle"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stages_all_platform_layouts_and_detects_corruption() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let dir = switchy_fs::standard::temp_dir::tempdir_in(
            std::env::temp_dir().canonicalize().unwrap(),
        )
        .unwrap();
        let source = dir.path().join("source");
        fs::create_dir(&source).unwrap();
        for name in [
            "bmux",
            "bterm",
            "bmux.exe",
            "bterm.exe",
            "xtask",
            "xtask.exe",
        ] {
            fs::write(source.join(name), name).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(source.join(name), fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        for target in [
            "x86_64-unknown-linux-gnu",
            "aarch64-apple-darwin",
            "x86_64-pc-windows-msvc",
        ] {
            let destination = dir.path().join(target);
            stage(&workspace, &source, &destination, target).unwrap();
            let root = if target.contains("darwin") {
                destination.join("Contents/MacOS")
            } else {
                destination.clone()
            };
            verify(&root, target).unwrap();
            {
                let installer = root.join(if target.contains("windows") {
                    "bmux-install.exe"
                } else {
                    "bmux-install"
                });
                assert!(installer.is_file());
                let bytes = fs::read(&installer).unwrap();
                fs::write(&installer, "corrupt").unwrap();
                assert!(verify(&root, target).is_err());
                fs::remove_file(&installer).unwrap();
                assert!(verify(&root, target).is_err());
                fs::write(&installer, bytes).unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    fs::set_permissions(&installer, fs::Permissions::from_mode(0o755)).unwrap();
                }
                verify(&root, target).unwrap();
            }
            assert!(verify(&root, "wrong-target").is_err());
            assert!(stage(&workspace, &source, &destination, target).is_err());
            fs::write(
                root.join(if target.contains("windows") {
                    "bmux.exe"
                } else {
                    "bmux"
                }),
                "changed",
            )
            .unwrap();
            assert!(verify(&root, target).is_err());
        }
    }
    /// The entry Bterm's own tests load: writer and loader agree on what it means.
    #[test]
    fn writes_the_entry_bterm_reads() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = dir.path().join("bterm");
        fs::write(&path, (0..=u8::MAX).cycle().take(2500).collect::<Vec<_>>()).unwrap();
        let (sha256, pieces) = digests(&path, 1000).unwrap();
        let written = serde_json::to_value(Artifact {
            role: "frontend".into(),
            path: "bterm".into(),
            sha256,
            pieces: Some(pieces),
        })
        .unwrap();
        let read = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../packages/bterm/src/compatibility/bundle/entry.json");
        let read: serde_json::Value = serde_json::from_slice(&fs::read(read).unwrap()).unwrap();
        assert_eq!(written, read, "{written:#}");
    }

    /// The digest of the whole never depends on the pieces, which are those of the bytes.
    #[test]
    fn pieces_and_the_whole_are_of_the_same_bytes() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = dir.path().join("file");
        // Around one and two pieces, and around the read buffer.
        for length in [0, 1, 99_999, 100_000, 100_001, 200_000, 65_536] {
            let bytes: Vec<u8> = (0..251).cycle().take(length).collect();
            fs::write(&path, &bytes).unwrap();
            let hex = |bytes: &[u8]| switchy_digest::hex(&switchy_digest::sha256(bytes));
            let (sha256, pieces) = digests(&path, 100_000).unwrap();
            assert_eq!(sha256, hex(&bytes));
            assert_eq!(
                pieces.sha256,
                bytes.chunks(100_000).map(hex).collect::<Vec<_>>()
            );
            assert_eq!(pieces.length, length as u64);
            assert_eq!(pieces.count, pieces.sha256.len() as u64);
        }
    }

    #[test]
    fn lists_only_large_files_in_pieces() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let file = |name: &str, length| {
            let file = fs::File::create(dir.path().join(name)).unwrap();
            file.set_len(length).unwrap();
        };
        file("large", PIECE_BYTES + 1);
        file("small", PIECE_BYTES);
        let list = |name: &str, role| Artifact::of(dir.path(), Path::new(name), role).unwrap();
        let pieces = list("large", "frontend").pieces.unwrap();
        assert_eq!((pieces.count, pieces.length), (2, PIECE_BYTES + 1));
        assert!(list("small", "frontend").pieces.is_none());
        assert!(list("large", "companion").pieces.is_some());
    }

    /// Both digests are checked: Bterm relies on it when it reads only the pieces.
    #[test]
    fn verify_refuses_pieces_and_a_whole_that_disagree() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = dir.path().join("bterm");
        fs::write(&path, vec![7; 2500]).unwrap();
        let refusal = |schema_version, change: fn(&mut Artifact)| {
            let (sha256, pieces) = digests(&path, 1000).unwrap();
            let mut artifact = Artifact {
                role: "frontend".into(),
                path: "bterm".into(),
                sha256,
                pieces: Some(pieces),
            };
            change(&mut artifact);
            let manifest = Manifest {
                schema_version,
                compatibility_id: COMPATIBILITY.into(),
                target: "x86_64-unknown-linux-gnu".into(),
                artifacts: vec![artifact],
            };
            fs::write(
                dir.path().join(MANIFEST),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
            verify(dir.path(), &manifest.target)
                .unwrap_err()
                .to_string()
        };
        // Passed over for the next check, that both executables are there.
        assert!(refusal(2, |_| ()).contains("frontend and companion"));
        assert!(refusal(1, |_| ()).contains("in pieces"));
        // The companion's digest is what its server is recognized by: as strict for it.
        assert!(
            refusal(2, |file| file.role = "companion".into()).contains("frontend and companion")
        );
        assert!(
            refusal(2, |file| {
                file.role = "companion".into();
                file.sha256 = "0".repeat(64);
            })
            .contains("hash mismatch")
        );
        assert!(refusal(2, |file| file.sha256 = "0".repeat(64)).contains("hash mismatch"));
        for change in [
            (|file| file.pieces.as_mut().unwrap().sha256[1] = "0".repeat(64)) as fn(&mut Artifact),
            |file| file.pieces.as_mut().unwrap().count += 1,
            |file| file.pieces.as_mut().unwrap().length -= 1,
            |file| file.pieces.as_mut().unwrap().bytes = 0,
        ] {
            let refusal = refusal(2, change);
            assert!(refusal.contains("pieces"), "{refusal}");
        }
    }

    #[test]
    fn rejects_traversal_and_duplicate_roles() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        fs::write(dir.path().join("binary"), "fixture").unwrap();
        let make = |path: &str| Artifact {
            role: "frontend".into(),
            path: path.into(),
            sha256: digests(&dir.path().join("binary"), PIECE_BYTES).unwrap().0,
            pieces: None,
        };
        let mut manifest = Manifest {
            schema_version: 1,
            compatibility_id: COMPATIBILITY.into(),
            target: "x86_64-unknown-linux-gnu".into(),
            artifacts: vec![make("../binary")],
        };
        let check = |manifest: &Manifest| {
            fs::write(
                dir.path().join(MANIFEST),
                serde_json::to_vec(manifest).unwrap(),
            )
            .unwrap();
            assert!(verify(dir.path(), &manifest.target).is_err());
        };
        check(&manifest);
        manifest.artifacts = vec![make("binary"), make("binary")];
        check(&manifest);
        manifest.artifacts = vec![make("binary")];
        check(&manifest);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_bundle_artifact() {
        use std::os::unix::fs::symlink;
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        fs::write(dir.path().join("outside"), "fixture").unwrap();
        symlink("outside", dir.path().join("binary")).unwrap();
        let manifest = Manifest {
            schema_version: 1,
            compatibility_id: COMPATIBILITY.into(),
            target: "x86_64-unknown-linux-gnu".into(),
            artifacts: vec![Artifact {
                role: "frontend".into(),
                path: "binary".into(),
                sha256: digests(&dir.path().join("outside"), PIECE_BYTES).unwrap().0,
                pieces: None,
            }],
        };
        fs::write(
            dir.path().join(MANIFEST),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(verify(dir.path(), &manifest.target).is_err());
    }

    #[test]
    fn missing_companion_does_not_publish() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let destination = dir.path().join("bundle");
        assert!(
            stage(
                dir.path(),
                dir.path(),
                &destination,
                "x86_64-unknown-linux-gnu"
            )
            .is_err()
        );
        assert!(!destination.exists());
    }
}
