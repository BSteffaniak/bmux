//! A real private launch image for the managed-startup integration test.
use std::path::{Path, PathBuf};

pub(super) struct Image {
    path: PathBuf,
    pub(super) identity: String,
    pub(super) sha256: String,
}

fn digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(64);
    for byte in switchy_digest::sha256(bytes) {
        write!(&mut result, "{byte:02x}").unwrap();
    }
    result
}

impl Image {
    pub(super) fn new(root: &Path) -> Self {
        let directory = root.join("launch-image");
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join(format!("bmux{}", std::env::consts::EXE_SUFFIX));
        #[cfg(target_os = "macos")]
        Self::strip_sign_and_warm(&path);
        #[cfg(windows)]
        std::fs::copy(super::support::bmux_binary(), &path).unwrap();
        let sha256 = bmux_plugin::executable_sha256(&path.canonicalize().unwrap()).unwrap();
        // The frontend is never executed in this server-side handshake test.
        std::fs::write(directory.join("frontend"), b"test frontend").unwrap();
        // Match startup_ownership's canonical struct field order for identity hashing.
        #[derive(serde::Serialize)]
        struct Artifact<'a> {
            role: &'a str,
            path: String,
            sha256: String,
        }
        #[derive(serde::Serialize)]
        struct Manifest<'a> {
            schema_version: u32,
            compatibility_id: &'a str,
            target: String,
            artifacts: Vec<Artifact<'a>>,
        }
        let manifest = Manifest {
            schema_version: 1,
            compatibility_id: "bterm-bmux-v1",
            target: format!(
                "{}-{}",
                std::env::consts::ARCH,
                if cfg!(windows) {
                    "pc-windows-msvc"
                } else {
                    "apple-darwin"
                }
            ),
            artifacts: vec![
                Artifact {
                    role: "companion",
                    path: path.file_name().unwrap().to_str().unwrap().to_owned(),
                    sha256: sha256.clone(),
                },
                Artifact {
                    role: "frontend",
                    path: "frontend".to_owned(),
                    sha256: digest(b"test frontend"),
                },
            ],
        };
        let bytes = serde_json::to_vec(&manifest).unwrap();
        std::fs::write(directory.join("bterm-bundle.json"), &bytes).unwrap();
        let identity = serde_json::json!({
            "companion_sha256": sha256,
            "artifact_set_sha256": digest(&bytes),
        })
        .to_string();
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd as _;
            let file = std::fs::File::open(&path).unwrap();
            file.sync_all().unwrap();
            // SAFETY: pins only the new fixture-owned copy, never a build artifact.
            assert_eq!(
                unsafe { libc::fchflags(file.as_raw_fd(), libc::UF_IMMUTABLE) },
                0
            );
        }
        Self {
            path,
            identity,
            sha256,
        }
    }

    /// Put a companion at `path` that the system has already accepted.
    #[cfg(target_os = "macos")]
    fn strip_sign_and_warm(path: &Path) {
        // Exercise a packaged companion, not a fresh 2 GiB debug-symbol image.
        // Darwin validates the new Mach-O before main; the server then hashes
        // the whole immutable artifact again as part of managed admission.
        // Only transform the fixture copy, before signing, hashing and pinning it.
        assert!(
            std::process::Command::new("/usr/bin/strip")
                .arg("-o")
                .arg(path)
                .arg(super::support::bmux_binary())
                .status()
                .expect("strip fixture companion")
                .success()
        );
        assert!(
            std::process::Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(path)
                .status()
                .expect("sign fixture companion")
                .success()
        );
        // Launch the new image once here, outside the test's hang guard:
        // Darwin's first-launch validation of a fresh Mach-O queues behind
        // every other fresh binary a full test suite is launching, and has
        // outlasted the guard while the server never reached main.
        let warmed = std::process::Command::new(path)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("launch fixture companion");
        assert!(warmed.status.success(), "{warmed:?}");
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(target_os = "macos")]
impl Drop for Image {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd as _;
        let file = std::fs::File::open(&self.path).unwrap();
        // SAFETY: only unpins this fixture after its child has been killed and reaped.
        assert_eq!(unsafe { libc::fchflags(file.as_raw_fd(), 0) }, 0);
    }
}
