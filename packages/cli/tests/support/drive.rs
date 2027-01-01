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

    /// Attach a 100x30 terminal to `session` of `server`, with exactly the environment of that
    /// server's commands and `extra`.
    pub fn attach(
        &self,
        server: &super::support::ServerEnv,
        session: &str,
        extra: &[(&str, &str)],
    ) {
        self.start(server, &["attach", session], extra);
    }

    /// Run bmux with `args` in a 100x30 terminal, with exactly the environment of `server`'s
    /// commands and `extra`.
    pub fn start(&self, server: &super::support::ServerEnv, args: &[&str], extra: &[(&str, &str)]) {
        let mut command = server.command(args);
        command.envs(extra.iter().copied());
        let text = |word: &std::ffi::OsStr| word.to_str().expect("utf-8").to_owned();
        // A killed test cannot run `drop`: the session ends with this process.
        let owner = std::process::id().to_string();
        let mut words = ["start", "--owner-pid", &owner, "--name", "attach"]
            .into_iter()
            .chain(["--size", "100x30", "--timeout", "60", "--no-screen"])
            .chain(["--", "env"])
            .map(str::to_owned)
            .collect::<Vec<_>>();
        // `env` takes what to leave out first. The drive has directories of its own there.
        let unset = command.get_envs().filter(|(_, value)| value.is_none());
        words.extend(unset.flat_map(|(name, _)| ["-u".to_owned(), text(name)]));
        let set = command
            .get_envs()
            .filter_map(|(name, value)| Some((name, value?)));
        words.extend(set.map(|(name, value)| format!("{}={}", text(name), text(value))));
        // Its process id, for a test that signals it.
        let pid = self.root.join("pid");
        let pid = pid.to_str().expect("utf-8").to_owned();
        let script = "echo $$ > \"$0\"; exec \"$@\"";
        words.extend(["/bin/sh", "-c", script, &pid].map(str::to_owned));
        words.push(text(command.get_program()));
        words.extend(command.get_args().map(text));
        let words = words.iter().map(String::as_str).collect::<Vec<_>>();
        self.ok(&words, "start the attach client");
    }
}

impl Drive {
    /// Send the client started by [`Self::start`] `signal`.
    #[allow(dead_code)] // Each integration target compiles this module; not all send signals.
    pub fn signal(&self, signal: i32) {
        let pid = std::fs::read_to_string(self.root.join("pid")).expect("the client's process id");
        let pid = pid.trim().parse().expect("a process id");
        // SAFETY: the client runs, so the id is its own.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "signal the client");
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
