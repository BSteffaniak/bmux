mod lifecycle;
mod stable_executable;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Bounds a wait for something that must eventually happen. Never a budget:
/// reaching it means a hang, however loaded the machine.
pub const HANG_GUARD: Duration = Duration::from_secs(120);
const SERVER_READY_TIMEOUT: Duration = HANG_GUARD;
/// One handshake attempt with a server that may still be starting: short, so an
/// attempt made before it listens is retried promptly. Not a request deadline.
pub const HANDSHAKE_ATTEMPT: Duration = Duration::from_secs(1);
/// The response deadline for requests a test sends once connected. Like
/// [`HANG_GUARD`] it is never a budget: these requests do real work (creating a
/// session spawns its pane's process and durably commits its records, which a
/// loaded host stretches to seconds), the server bounds the request's nested
/// calls by it, and a timed-out request has an unknown outcome and is never
/// retried. Behaviour assertions keep their own windows.
pub const REQUEST_DEADLINE: Duration = HANG_GUARD;
/// Above the product's own owned-stop exit bound (120 s), so a stuck stop is
/// reported by the product rather than cut short by the fixture.
const SERVER_STOP_TIMEOUT: Duration = Duration::from_secs(180);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// `PATH` for a test's server and its panes: the conventional system
/// directories first, then the caller's `PATH`, so a system without them
/// (NixOS) still finds `sh`, `cat` and the like.
#[must_use]
pub fn system_path() -> std::ffi::OsString {
    let mut path = std::ffi::OsString::from("/usr/bin:/bin:/usr/sbin:/sbin");
    if let Some(caller) = std::env::var_os("PATH").filter(|caller| !caller.is_empty()) {
        path.push(":");
        path.push(caller);
    }
    path
}

/// Gives playbooks `command` runs [`HANG_GUARD`] wherever they state no budget
/// (the playbook's and each waiting step's), instead of the short defaults
/// meant for an interactive user, which a loaded machine can exhaust.
#[cfg(feature = "bundled-plugin-playbook")]
pub fn hang_guard_playbook_budgets(command: &mut Command) -> &mut Command {
    command.env(
        bmux_cli::playbook::types::DEFAULT_BUDGET_OVERRIDE_ENV,
        HANG_GUARD.as_millis().to_string(),
    )
}

#[must_use]
pub fn bmux_binary() -> PathBuf {
    stable_executable::cargo_bin(env!("CARGO_BIN_EXE_bmux"))
}

/// Root for isolated process trees: `/tmp` unless `BMUX_TEST_TMP_ROOT` names another
/// directory, for volumes where `/tmp` can't hold a full run. Its length does not
/// matter: socket paths too long for an address are aliased.
fn test_tmp_root() -> PathBuf {
    bmux_test_tmp::root()
}

/// 64 random bits: unique per run, and short enough to keep fixture paths readable.
fn short_unique_suffix() -> String {
    let simple = switchy_uuid::Uuid::new_v4().simple();
    simple[..16].to_owned()
}

#[derive(Debug)]
pub struct TempDirGuard {
    path: PathBuf,
    dir: bmux_test_tmp::FixtureDir,
    preserve_runtime: bool,
    retirement_fence: Option<std::fs::File>,
}

impl TempDirGuard {
    #[must_use]
    pub fn new(label: &str) -> Self {
        let dir = bmux_test_tmp::FixtureDir::create(&format!(
            "bmux-cp-{label}-{}",
            short_unique_suffix()
        ))
        .expect("create isolated process root");
        Self {
            path: dir.path().to_path_buf(),
            dir,
            preserve_runtime: false,
            retirement_fence: None,
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if lifecycle::keep_artifacts() {
            if let Err(error) = self.dir.keep() {
                eprintln!("failed marking {} kept: {error}", self.path.display());
            }
            eprintln!("test runtime artifacts retained at {}", self.path.display());
            return;
        }
        if self.preserve_runtime {
            // A later run's first fixture sweeps it once its server's lifetime lock
            // (a declared fence) is free.
            eprintln!(
                "test runtime retained until its server is gone: {}",
                self.path.display()
            );
            return;
        }
        if std::thread::panicking()
            && let Err(error) = lifecycle::retain_diagnostics(&self.path)
        {
            eprintln!("failed retaining bounded diagnostics: {error}");
            return;
        }
        if let Err(error) = self.dir.remove() {
            eprintln!("failed removing fixture {}: {error}", self.path.display());
        }
    }
}

/// The private shell-callback image root shared by fixture servers (see
/// [`ServerEnv::share_shell_callback_images`]). Images of earlier builds are removed
/// once per test process: each pins its executable's old bytes on disk.
#[allow(dead_code)] // This shared fixture module is compiled separately by each integration target.
fn shared_shell_callback_images() -> &'static Path {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        #[cfg(unix)]
        let user = {
            // SAFETY: geteuid only reads the effective user identity.
            unsafe { libc::geteuid() }
        };
        #[cfg(not(unix))]
        let user = 0;
        let root = test_tmp_root().join(format!("bmux-shell-images-{user}"));
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        match builder.create(&root) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("create shared shell-callback image root: {error}"),
        }
        let root = root
            .canonicalize()
            .expect("canonical shell-callback image root");
        let built = std::fs::metadata(bmux_binary())
            .and_then(|metadata| metadata.modified())
            .expect("bmux binary modification time");
        let stale = |path: &Path| {
            std::fs::symlink_metadata(path)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|created| created < built)
        };
        // Images live at <root>/<owner digest (64 hex)>/<image digest>/bmux; the
        // servers' per-pane shell startup files share the root.
        for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_name().len() == 64 {
                for image in std::fs::read_dir(&path).into_iter().flatten().flatten() {
                    if stale(&image.path()) {
                        let _ = std::fs::remove_dir_all(image.path());
                    }
                }
            } else if stale(&path) {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
        root
    })
}

/// Whether the durable execution domain `domain` holds anything a later server would
/// have to recover. Launches that ended (`exited`) or were retired are history, not
/// recovery state, and so are their capture and receipt files (named by the launch's
/// execution token); everything else counts.
fn unresolved_executions(domain: &Path) -> std::io::Result<bool> {
    let entries = match std::fs::read_dir(domain) {
        Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut resolved_tokens = Vec::new();
    let mut others = Vec::new();
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "targets" {
            // Each managed server's own domain.
            for target in std::fs::read_dir(entry.path())? {
                if unresolved_executions(&target?.path())? {
                    return Ok(true);
                }
            }
        } else if name == "owner.lock" || name == "managed-target.json" {
            // Who owns a domain, not something that ran in it.
        } else if name.starts_with("launch-") && name.ends_with(".json") {
            let record: serde_json::Value = serde_json::from_slice(&std::fs::read(entry.path())?)?;
            let receipt = &record["receipt"];
            match (
                receipt["phase"].as_str(),
                receipt["reservation"]["execution"]["execution_token"].as_str(),
            ) {
                (Some("exited" | "retired"), Some(token)) => resolved_tokens.push(token.to_owned()),
                _ => return Ok(true),
            }
        } else {
            others.push(name);
        }
    }
    Ok(!others.iter().all(|name| {
        resolved_tokens
            .iter()
            .any(|token| name.contains(token.as_str()))
    }))
}

#[derive(Debug)]
pub struct ServerEnv {
    root: TempDirGuard,
    pub runtime_dir: PathBuf,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub log_dir: PathBuf,
    server_stdout: PathBuf,
    server_stderr: PathBuf,
    server_child: Option<Child>,
    shell_home: Option<PathBuf>,
    /// Bounds how long the server waits for plugins to stop.
    pub teardown_timeout_secs: Option<u64>,
    /// What the server logs, if not its default level.
    pub log_level: Option<&'static str>,
    /// The manifest of a slot called `dev` that all commands run in.
    pub slot_manifest: Option<PathBuf>,
    /// What the environment of this machine's bmux processes has besides.
    pub variables: Vec<(&'static str, std::ffi::OsString)>,
}

impl ServerEnv {
    #[must_use]
    pub fn new(label: &str) -> Self {
        let mut root = TempDirGuard::new(label);
        // Cleared only after this fixture verifies retirement, not merely process exit.
        root.preserve_runtime = true;
        // An abandoned root is swept only once no server holds this lock.
        root.dir
            .fence("runtime/server-lifetime.lock")
            .expect("declare server lifetime fence");
        let runtime_dir = root.path().join("runtime");
        let config_dir = root.path().join("config");
        let data_dir = root.path().join("data");
        let state_dir = root.path().join("state");
        let log_dir = root.path().join("logs");
        for path in [&runtime_dir, &config_dir, &data_dir, &state_dir, &log_dir] {
            let builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt as _;
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            builder
                .create(path)
                .expect("create isolated private bmux directory");
        }
        let server_stdout = root.path().join("server.stdout.log");
        let server_stderr = root.path().join("server.stderr.log");
        Self {
            root,
            runtime_dir,
            config_dir,
            data_dir,
            state_dir,
            log_dir,
            server_stdout,
            server_stderr,
            server_child: None,
            shell_home: None,
            teardown_timeout_secs: None,
            log_level: None,
            slot_manifest: None,
            variables: Vec::new(),
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        self.root.path()
    }

    /// Where this server listens: its socket, or its named pipe on Windows.
    #[allow(dead_code)] // This shared fixture module is compiled separately by each integration target.
    #[must_use]
    pub fn endpoint(&self) -> bmux_ipc::IpcEndpoint {
        bmux_client::endpoint_from_paths(&bmux_config::ConfigPaths::new(
            self.config_dir.clone(),
            self.runtime_dir.clone(),
            self.data_dir.clone(),
            self.state_dir.clone(),
        ))
    }

    pub fn write_config(&self, contents: &str) {
        std::fs::write(self.config_dir.join("bmux.toml"), contents)
            .expect("write isolated bmux config");
    }

    #[must_use]
    pub fn command(&self, args: &[&str]) -> Command {
        self.command_with_binary(&bmux_binary(), args)
    }

    /// Retain the server's shell-callback image (the bmux executable nested shells
    /// run) in one directory shared by every fixture server, instead of a fresh copy
    /// per server.
    ///
    /// macOS assesses an executable the first time it runs from a new path, which for
    /// a debug bmux (over a gigabyte) takes seconds: a nested shell's first prompt
    /// waited on it for each new server. Images are content-addressed and published
    /// without clobbering, so concurrent servers share one safely. Opt in only where
    /// nested shells run the callback. (Elsewhere each server's image is a hard link
    /// of the first verified one, so it is cheap on Linux, but a new path.)
    #[allow(dead_code)] // This shared fixture module is compiled separately by each integration target.
    pub fn share_shell_callback_images(&mut self) {
        let shared = shared_shell_callback_images();
        let runtime = self.state_dir.join("runtime");
        std::fs::create_dir_all(&runtime).expect("create state runtime directory");
        #[cfg(unix)]
        std::os::unix::fs::symlink(shared, runtime.join("shell-integration"))
            .expect("link the shared shell-callback image root");
        // Directory symlinks need a privilege on Windows: keep one image per server.
        #[cfg(not(unix))]
        let _ = shared;
    }

    #[allow(dead_code)] // This shared fixture module is compiled separately by each integration target.
    pub fn isolate_shell_config(&mut self) {
        let home = self.root().join("home");
        std::fs::create_dir_all(home.join(".config")).unwrap();
        // Ubuntu's /etc/zsh/zshrc loads completions for everybody, and where others may write to
        // their directories (as on GitHub's machines) zsh asks about it before its first prompt.
        std::fs::write(home.join(".zshenv"), "skip_global_compinit=1\n").unwrap();
        self.shell_home = Some(home);
    }

    pub fn command_with_binary(&self, binary: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(binary);
        for (key, _) in std::env::vars_os() {
            // The executable digest cache is shared by the whole run (see
            // scripts/nextest-test-tmpdir.sh): it holds proofs, not configuration.
            if key.to_string_lossy().starts_with("BMUX_") && key != "BMUX_EXECUTABLE_DIGEST_CACHE" {
                command.env_remove(key);
            }
        }
        // Where copies go depends on these; where the tests are started must not matter.
        for name in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "DISPLAY"] {
            command.env_remove(name);
        }
        if let Some(home) = &self.shell_home {
            command
                .env("HOME", home)
                .env("XDG_CONFIG_HOME", home.join(".config"));
        }
        if let Some(seconds) = self.teardown_timeout_secs {
            command.env("BMUX_TEARDOWN_TIMEOUT_SECS", seconds.to_string());
        }
        command
            .args(args)
            .env("BMUX_NO_BASE_CONFIG", "1")
            .env("BMUX_RUNTIME_NAME", "default")
            .env("BMUX_TARGET", "local")
            .env("BMUX_RUNTIME_DIR", &self.runtime_dir)
            .env("BMUX_CONFIG_DIR", &self.config_dir)
            .env("BMUX_DATA_DIR", &self.data_dir)
            .env("BMUX_STATE_DIR", &self.state_dir)
            .env("BMUX_LOG_DIR", &self.log_dir)
            .envs(self.variables.iter().cloned());
        if let Some(manifest) = &self.slot_manifest {
            // The slot has a directory of its own, and may have a shared file under it.
            command
                .env_remove("BMUX_CONFIG_DIR")
                .env_remove("BMUX_NO_BASE_CONFIG")
                .env("BMUX_SLOTS_MANIFEST", manifest)
                .env("BMUX_SLOT_NAME", "dev");
        }
        command
    }

    pub fn run(&self, args: &[&str]) -> Output {
        lifecycle::run(&mut self.command(args), self.root(), HANG_GUARD)
            .expect("run isolated bmux command")
    }

    fn retire(&mut self) -> std::io::Result<()> {
        let Some(mut child) = self.server_child.take() else {
            return Err(std::io::Error::other(
                "no owned server handle; retirement unconfirmed",
            ));
        };
        let retired = self.retire_server(&mut child);
        self.server_child = Some(child);
        retired
    }

    /// Retire `server`, an isolated server the test spawned itself under this
    /// fixture's directories, and release the fixture root. Call it only once
    /// the test has passed: a failed test skips it, and the root, with the
    /// server's logs and state, stays for diagnosis.
    ///
    /// # Errors
    /// Returns why retirement could not be confirmed; the root is then kept.
    #[allow(dead_code)] // Used by integration targets that spawn their own server.
    pub fn retire_spawned(&mut self, server: &mut Child) -> std::io::Result<()> {
        assert!(
            self.server_child.is_none(),
            "fixture already owns a started server"
        );
        self.retire_server(server)
    }

    fn retire_server(&mut self, child: &mut Child) -> std::io::Result<()> {
        let pid = child.id();
        if child.try_wait()?.is_some() {
            return Err(std::io::Error::other(
                "server exited before execution retirement",
            ));
        }
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(self.runtime_dir.join("server-meta.json"))?)?;
        if metadata["pid"].as_u64() != Some(u64::from(pid)) {
            return Err(std::io::Error::other(
                "server identity does not match owned handle",
            ));
        }
        // Only the isolated, still-owned server can retire its execution domain.
        let killed = lifecycle::run(
            &mut self.command(&["session", "kill-all", "--force-local"]),
            self.root(),
            SERVER_STOP_TIMEOUT,
        )?;
        if !killed.status.success() {
            return Err(std::io::Error::other("execution retirement failed"));
        }
        let stopped = lifecycle::run(
            &mut self.command(&["server", "stop"]),
            self.root(),
            SERVER_STOP_TIMEOUT,
        )?;
        if !stopped.status.success() {
            return Err(std::io::Error::other("shutdown completion unverified"));
        }
        let deadline = Instant::now() + SERVER_STOP_TIMEOUT;
        while child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                return Err(std::io::Error::other("server process exit unconfirmed"));
            }
            thread::sleep(POLL_INTERVAL);
        }
        self.verify_retirement(&metadata)
    }

    fn verify_retirement(&mut self, metadata: &serde_json::Value) -> std::io::Result<()> {
        let receipt: serde_json::Value = serde_json::from_slice(&std::fs::read(
            self.runtime_dir.join("shutdown-result.json"),
        )?)?;
        if receipt["pid"] != metadata["pid"]
            || receipt["started_at_epoch_ms"] != metadata["started_at_epoch_ms"]
            || receipt.get("error") != Some(&serde_json::Value::Null)
        {
            return Err(std::io::Error::other(
                "matching successful shutdown receipt missing",
            ));
        }
        if unresolved_executions(&self.state_dir.join("pane-executions-v4"))? {
            return Err(std::io::Error::other("execution recovery records remain"));
        }
        let fence = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.runtime_dir.join("server-lifetime.lock"))?;
        fence.try_lock().map_err(std::io::Error::other)?;
        self.root.retirement_fence = Some(fence);
        self.root.preserve_runtime = false;
        Ok(())
    }

    pub fn start(&mut self) {
        self.start_with(|_| {});
    }

    /// Start the server with what `prepare` changes about its command.
    pub fn start_with(&mut self, prepare: impl FnOnce(&mut Command)) {
        self.root.retirement_fence = None;
        self.root.preserve_runtime = true;
        assert!(
            self.server_child.is_none(),
            "isolated server already started"
        );
        let stdout = std::fs::File::create(&self.server_stdout).expect("create server stdout log");
        let stderr = std::fs::File::create(&self.server_stderr).expect("create server stderr log");
        // An argument, not the environment, which panes would inherit.
        let level = self.log_level.map(|level| ["--log-level", level]);
        let mut args: Vec<_> = level.iter().flatten().copied().collect();
        args.extend(["server", "start", "--foreground-internal"]);
        let mut command = self.command(&args);
        prepare(&mut command);
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .expect("spawn isolated server");
        self.server_child = Some(child);
        self.wait_until_ready(SERVER_READY_TIMEOUT);
    }

    /// Final teardown, unlike stop(), retires sessions instead of preserving restart state.
    #[allow(dead_code)] // Shared support is compiled separately by integration tests without final teardown calls.
    pub fn finish(&mut self) {
        self.retire().unwrap_or_else(|error| {
            panic!(
                "fixture retirement failed: {error}; root={}",
                self.root().display()
            )
        });
        self.server_child.take();
    }

    pub fn stop(&mut self) {
        let Some(mut child) = self.server_child.take() else {
            return;
        };
        let stop = self.run(&["server", "stop"]);
        if !stop.status.success() {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "isolated server stop failed with {:?}: {}; root={}",
                stop.status.code(),
                combined_output(&stop),
                self.root().display()
            );
        }
        let deadline = Instant::now() + SERVER_STOP_TIMEOUT;
        loop {
            if child.try_wait().expect("inspect stopping server").is_some() {
                // A plugin left behind fails no stop, but it is a fault here.
                let receipt: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(self.runtime_dir.join("shutdown-result.json"))
                        .expect("read the shutdown record"),
                )
                .expect("a shutdown record");
                assert!(
                    receipt["error"].is_null(),
                    "the server left something behind: {receipt}; root={}",
                    self.root().display()
                );
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "isolated server exit unconfirmed; root={}",
                    self.root().display()
                );
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    #[must_use]
    #[allow(dead_code)] // Used by hang diagnostics, not every consumer of this shared fixture.
    pub fn server_pid(&self) -> Option<u32> {
        self.server_child.as_ref().map(Child::id)
    }

    pub fn kill(&mut self) {
        if let Some(mut child) = self.server_child.take() {
            child.kill().expect("kill isolated server");
            child.wait().expect("reap killed isolated server");
        }
    }

    /// Send the server `signal` and return how it exited.
    #[cfg(unix)]
    #[allow(dead_code)] // This shared fixture module is compiled separately by each integration target.
    pub fn end_with(&mut self, signal: i32) -> std::process::ExitStatus {
        let mut child = self.server_child.take().expect("a started server");
        let pid = i32::try_from(child.id()).expect("a process id");
        // SAFETY: the child is not reaped, so the id is still its own.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "signal the server");
        let deadline = Instant::now() + SERVER_STOP_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait().expect("inspect signalled server") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "the server did not exit after signal {signal}; output={}",
                    self.server_output_and_logs()
                );
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn restart(&mut self) {
        self.kill();
        self.start();
    }

    #[must_use]
    pub fn is_running(&mut self) -> bool {
        self.server_child
            .as_mut()
            .is_some_and(|child| child.try_wait().expect("inspect isolated server").is_none())
    }

    #[must_use]
    pub fn server_output(&self) -> String {
        format!(
            "{}{}",
            std::fs::read_to_string(&self.server_stdout).unwrap_or_default(),
            std::fs::read_to_string(&self.server_stderr).unwrap_or_default()
        )
    }

    /// The server's output and every log file it wrote under `log_dir`:
    /// informational lines reach only the log files.
    pub fn server_output_and_logs(&self) -> String {
        fn collect(dir: &Path, out: &mut String) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            let mut paths = entries
                .flatten()
                .map(|entry| entry.path())
                .collect::<Vec<_>>();
            paths.sort();
            for path in paths {
                if path.is_dir() {
                    collect(&path, out);
                } else if let Ok(text) = std::fs::read_to_string(&path) {
                    out.push_str(&text);
                }
            }
        }
        let mut output = self.server_output();
        collect(&self.log_dir, &mut output);
        output
    }

    fn wait_until_ready(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut last_probe = None;
        while Instant::now() < deadline {
            let probe = self.run(&["server", "status"]);
            if probe.status.success() {
                return;
            }
            last_probe = Some(probe);
            let child = self.server_child.as_mut().expect("server child retained");
            if let Some(status) = child.try_wait().expect("inspect isolated server") {
                panic!(
                    "isolated server exited before readiness with {status}; root={}; output={}",
                    self.root().display(),
                    self.server_output()
                );
            }
            thread::sleep(POLL_INTERVAL);
        }
        panic!(
            "isolated server did not become ready; root={}; last_probe={last_probe:?}; output={}",
            self.root().display(),
            self.server_output()
        );
    }
}

impl ServerEnv {
    /// Who led the cluster of this server in which term, and since when: a cluster test that waited
    /// in vain mostly met an election.
    fn print_leadership(&self) {
        let logs = self.server_output_and_logs();
        let changes: BTreeSet<_> = logs
            .lines()
            .filter(|line| line.contains("consensus leadership changed"))
            .collect();
        if !changes.is_empty() {
            let changes = changes.into_iter().collect::<Vec<_>>().join("\n");
            eprintln!("leadership as {} saw it:\n{changes}", self.root().display());
        }
    }
}

impl Drop for ServerEnv {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.print_leadership();
        }
        if self.server_child.is_some()
            && let Err(error) = self.retire()
        {
            eprintln!(
                "fixture retirement unconfirmed at {}: {error}",
                self.root().display()
            );
        }
        if let Some(mut child) = self.server_child.take() {
            if child.try_wait().ok().flatten().is_none() {
                // Only our child handle, never a PID-file-selected process.
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

#[derive(Debug)]
pub struct ClusterProcessHarness {
    nodes: Vec<ServerEnv>,
}

impl ClusterProcessHarness {
    #[must_use]
    pub fn new(labels: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        Self {
            nodes: labels
                .into_iter()
                .map(|label| ServerEnv::new(label.as_ref()))
                .collect(),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    #[must_use]
    pub fn node(&self, index: usize) -> &ServerEnv {
        &self.nodes[index]
    }

    #[must_use]
    pub fn node_mut(&mut self, index: usize) -> &mut ServerEnv {
        &mut self.nodes[index]
    }

    pub fn start_all(&mut self) {
        for node in &mut self.nodes {
            node.start();
        }
    }

    pub fn stop_all(&mut self) {
        for node in self.nodes.iter_mut().rev() {
            node.finish();
        }
    }
}

pub struct ProcessGuard {
    child: Child,
}

impl ProcessGuard {
    #[must_use]
    pub const fn new(child: Child) -> Self {
        Self { child }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[must_use]
pub fn combined_output(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The path of a shell a test needs: systems keep it in different places. A
/// machine without it fails at once and by name: bmux runs another shell in the
/// place of one that is missing, so a test would only see what never comes.
#[allow(dead_code)] // This shared fixture module is compiled separately by each integration target.
pub fn shell_path(shell: &str) -> String {
    let resolved = Command::new("which")
        .arg(shell)
        .output()
        .expect("run which");
    assert!(resolved.status.success(), "this test needs {shell}");
    String::from_utf8(resolved.stdout)
        .expect("shell path is UTF-8")
        .trim()
        .to_owned()
}

pub fn assert_success(output: &Output, operation: &str) {
    assert!(
        output.status.success(),
        "{operation} failed with {:?}: {}",
        output.status.code(),
        combined_output(output)
    );
}

/// Run `work` on a fresh multi-thread runtime of `worker_threads` workers
/// whose owner is handed to it, as a native attach host hands its runtime's
/// owner to the attachments it runs; the runtime is shut down after.
///
/// # Errors
/// `work`'s error, or the runtime failing to start or shut down.
pub fn on_owned_runtime<T, F>(
    worker_threads: usize,
    work: impl FnOnce(bmux_cli::runtime_owner::RuntimeOwner) -> F,
) -> bmux_error::Result<T>
where
    F: std::future::Future<Output = bmux_error::Result<T>>,
{
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()?;
    let driver = bmux_cli::runtime_owner::RuntimeDriver::new(runtime)?;
    let owner = driver.owner();
    let result = owner.handle().block_on(work(owner.clone()));
    drop(owner);
    driver
        .shutdown()
        .map_err(|error| bmux_error::err!("runtime shutdown: {error}"))?;
    result
}
