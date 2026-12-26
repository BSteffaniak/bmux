//! A real terminal for an attach client, driven by `bmux drive`.
use std::path::PathBuf;
use std::process::{Command, Output};

/// `bmux drive`'s own private directories.
pub struct Drive {
    root: PathBuf,
}

impl Drive {
    #[must_use]
    pub fn new() -> Self {
        // Short: the drive server's socket path must fit a Unix socket address.
        let id = switchy_uuid::Uuid::new_v4().simple();
        let root = bmux_test_tmp::root().join(format!("brc-{}", &id[..8]));
        for dir in ["config", "runtime", "data", "state", "logs", "drive"] {
            let path = root.join(dir);
            std::fs::create_dir_all(&path).expect("create drive directory");
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                .expect("make drive directory private");
        }
        Self { root }
    }

    pub fn run(&self, args: &[&str]) -> Output {
        Command::new(super::support::bmux_binary())
            .arg("drive")
            .args(args)
            .current_dir(&self.root)
            .env("BMUX_CONFIG_DIR", self.root.join("config"))
            .env("BMUX_RUNTIME_DIR", self.root.join("runtime"))
            .env("BMUX_DATA_DIR", self.root.join("data"))
            .env("BMUX_STATE_DIR", self.root.join("state"))
            .env("BMUX_LOG_DIR", self.root.join("logs"))
            .env("BMUX_DRIVE_HOME", self.root.join("drive"))
            .env("BMUX_LOG_LEVEL", "error")
            .output()
            .expect("run bmux drive")
    }

    pub fn ok(&self, args: &[&str], what: &str) -> String {
        let output = self.run(args);
        let report = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{what} failed: {report}");
        report
    }

    /// Attach a 100x30 terminal to `session` of `server`, which sees exactly
    /// that server's directories, with `extra` environment.
    pub fn attach(
        &self,
        server: &super::support::ServerEnv,
        session: &str,
        extra: &[(&str, &str)],
    ) {
        let env = [
            ("BMUX_NO_BASE_CONFIG", "1".to_owned()),
            ("BMUX_RUNTIME_NAME", "default".to_owned()),
            ("BMUX_TARGET", "local".to_owned()),
            ("BMUX_RUNTIME_DIR", server.runtime_dir.display().to_string()),
            ("BMUX_CONFIG_DIR", server.config_dir.display().to_string()),
            ("BMUX_DATA_DIR", server.data_dir.display().to_string()),
            ("BMUX_STATE_DIR", server.state_dir.display().to_string()),
            ("BMUX_LOG_DIR", server.log_dir.display().to_string()),
        ]
        .into_iter()
        .chain(extra.iter().map(|(key, value)| (*key, (*value).to_owned())))
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>();
        let binary = super::support::bmux_binary();
        // A killed test cannot run `drop`: the session ends with this process.
        let owner = std::process::id().to_string();
        let mut start = vec![
            "start",
            "--owner-pid",
            &owner,
            "--name",
            "attach",
            "--size",
            "100x30",
            "--timeout",
            "60",
            "--no-screen",
        ];
        for entry in &env {
            start.extend(["--env", entry.as_str()]);
        }
        start.extend([
            "--",
            binary.to_str().expect("utf-8 binary path"),
            "attach",
            session,
        ]);
        self.ok(&start, "start the attach client");
    }
}

impl Drop for Drive {
    fn drop(&mut self) {
        let _ = self.run(&["stop", "--no-screen"]);
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}
