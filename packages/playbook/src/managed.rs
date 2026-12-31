//! Private managed-runner adapter. Never acquires a terminal or installs signals.
//!
//! The owner is the playbook plugin. A retained control file contains sticky
//! cancellation and a monotonically increasing one-action permit count. Polling
//! never consumes commands, so a missed poll cannot lose stop or step intent.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use bmux_error::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use switchy_fs::sync as fs;
use switchy_thread::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

/// Set to `stdin` by an owner that holds the run's standard input open for as long as it lives.
/// Its end tells the run that nobody is left to stop it, however the owner ended.
pub const OWNER_ENV: &str = "BMUX_PLAYBOOK_MANAGED_OWNER";
pub const OWNER_STDIN: &str = "stdin";

#[derive(Debug, Default, Deserialize)]
struct Control {
    generation: u64,
    paused: bool,
    permits: u64,
    stop: bool,
    finish: bool,
    #[serde(default)]
    playback_speed: String,
}

#[derive(Debug, Serialize)]
struct Snapshot<'a> {
    generation: u64,
    phase: &'a str,
    step: usize,
    playback_speed: &'a str,
    current_action: &'a str,
    action_count: usize,
    typing_done: u64,
    typing_total: u64,
    session_id: Option<String>,
    cleanup_acknowledged: bool,
    diagnostic: Option<&'a str>,
}

/// Whether a run's owner is gone.
#[derive(Clone, Debug, Default)]
pub struct OwnerGone(Arc<AtomicBool>);

impl OwnerGone {
    /// Learn from the end of `stream`, which the owner holds open. Returns at that end.
    pub fn watch(&self, mut stream: impl std::io::Read) {
        let mut unused = [0; 64];
        loop {
            match stream.read(&mut unused) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        self.set();
    }

    /// The owner is gone.
    pub fn set(&self) {
        self.0.store(true, Ordering::Release);
    }

    fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// This process's owner; an older one that promises nothing is never taken for gone.
    fn of_process() -> Result<Self> {
        // simulation-safe: of a real process; simulated ones make their runs with `new`.
        static OWNER: OnceLock<OwnerGone> = OnceLock::new();
        if switchy_env::var_os(OWNER_ENV).is_none_or(|value| value != OWNER_STDIN) {
            return Ok(Self::default());
        }
        if let Some(owner) = OWNER.get() {
            return Ok(owner.clone());
        }
        let owner = Self::default();
        let watching = owner.clone();
        switchy_thread::thread::Builder::new()
            .name("playbook-owner-watch".into())
            .spawn(move || watching.watch(switchy_process::stdin()))
            .context("cannot watch the playbook's owner")?;
        // Another caller may have been first: both watch the same stream.
        Ok(OWNER.get_or_init(|| owner).clone())
    }
}

/// What the owner left in a run's runtime directory to tell whose it is.
#[derive(Deserialize)]
struct RuntimeOwner {
    generation: u64,
}

pub struct ManagedRun {
    root: PathBuf,
    runtime: Option<PathBuf>,
    owner: OwnerGone,
    generation: u64,
    consumed_permits: AtomicU64,
    stepping: AtomicBool,
    current_action: &'static str,
    action_count: usize,
    typing_done: AtomicU64,
    typing_total: AtomicU64,
    progress_context: Mutex<(usize, Option<switchy_uuid::Uuid>)>,
}

impl ManagedRun {
    pub fn from_env() -> Result<Option<Self>> {
        let Some(root) = switchy_env::var_os("BMUX_PLAYBOOK_MANAGED_ROOT") else {
            return Ok(None);
        };
        let generation = switchy_env::var("BMUX_PLAYBOOK_MANAGED_GENERATION")?
            .parse()
            .context("invalid managed generation")?;
        let runtime = switchy_env::var_os("BMUX_PLAYBOOK_MANAGED_RUNTIME_DIR").map(PathBuf::from);
        let owner = OwnerGone::of_process()?;
        Self::new(PathBuf::from(root), runtime, generation, owner).map(Some)
    }

    /// The run `generation`, whose owner uses the directory `root` and removes `runtime`.
    ///
    /// # Errors
    /// Fails unless `root` is absolute.
    pub fn new(
        root: PathBuf,
        runtime: Option<PathBuf>,
        generation: u64,
        owner: OwnerGone,
    ) -> Result<Self> {
        ensure!(
            switchy_fs::is_absolute(&root),
            "managed root must be absolute"
        );
        Ok(Self {
            root,
            runtime,
            owner,
            generation,
            consumed_permits: AtomicU64::new(0),
            stepping: AtomicBool::new(false),
            current_action: "",
            action_count: 0,
            typing_done: AtomicU64::new(0),
            typing_total: AtomicU64::new(0),
            progress_context: Mutex::new((0, None)),
        })
    }

    /// Where this run's attach frames go.
    #[must_use]
    pub fn export(&self) -> crate::host::ManagedExport {
        crate::host::ManagedExport {
            root: self.root.clone(),
            generation: self.generation,
        }
    }

    fn control(&self) -> Result<Control> {
        use std::io::Read;
        let mut bytes = Vec::new();
        fs::File::open(self.root.join("control.json"))?
            .take(4097)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4096, "oversized managed control");
        let mut control: Control = serde_json::from_slice(&bytes)?;
        ensure!(
            control.generation == self.generation,
            "stale managed generation"
        );
        // Nobody can ask any more.
        control.stop |= self.owner.get();
        Ok(control)
    }

    /// Remove the runtime directory, which the owner would have done.
    fn remove_runtime(&self, runtime: &Path) -> Result<()> {
        let marker = fs::read(runtime.join("playbook-owner.json"))?;
        let marker: RuntimeOwner = serde_json::from_slice(&marker)?;
        ensure!(
            marker.generation == self.generation,
            "the managed runtime directory is another run's"
        );
        fs::remove_dir_all(runtime)?;
        Ok(())
    }

    pub fn publish_failure(&self, diagnostic: &str) -> Result<()> {
        // Marker is set BEFORE spawning and removed only after spawn rejection
        // or successful wait/reaping. Absence is therefore positive ownership
        // evidence in this worker, not a guess based on runtime unreachability.
        let owned = fs::symlink_metadata(self.root.join("sandbox-child-owned"));
        let acknowledged = match owned {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(error.into()),
        };
        self.publish(
            if acknowledged {
                "failed"
            } else {
                "cleanup-failed"
            },
            0,
            None,
            acknowledged,
            Some(diagnostic),
        )
    }

    pub fn action(&mut self, label: &'static str, count: usize) {
        self.typing_done.store(0, Ordering::Relaxed);
        self.typing_total.store(0, Ordering::Relaxed);
        self.current_action = label;
        self.action_count = count;
        self.stepping.store(false, Ordering::Relaxed);
    }

    pub fn typing_progress(&self, done: usize, total: usize) -> Result<()> {
        self.typing_done.store(done as u64, Ordering::Relaxed);
        self.typing_total.store(total as u64, Ordering::Relaxed);
        let (step, session) = *self
            .progress_context
            .lock()
            .map_err(|_| bmux_error::err!("progress context poisoned"))?;
        self.publish("running", step, session, false, None)
    }

    pub fn speed(&self) -> Result<crate::PlaybackSpeed> {
        let control = self.control()?;
        ensure!(!control.stop, "managed playbook stopped");
        if control.playback_speed.is_empty() {
            return Ok(crate::PlaybackSpeed::Instant);
        }
        crate::PlaybackSpeed::parse(&control.playback_speed)
            .context("invalid managed playback speed")
    }

    pub async fn permission(&mut self) -> Result<()> {
        self.checkpoint().await
    }

    pub async fn checkpoint(&self) -> Result<()> {
        loop {
            let control = self.control()?;
            ensure!(!control.stop, "managed playbook stopped");
            if !control.paused {
                self.consumed_permits
                    .store(control.permits, Ordering::Relaxed);
                self.stepping.store(false, Ordering::Relaxed);
                return Ok(());
            }
            if self.stepping.load(Ordering::Relaxed) {
                return Ok(());
            }
            if control.permits > self.consumed_permits.load(Ordering::Relaxed) {
                self.consumed_permits.fetch_add(1, Ordering::Relaxed);
                self.stepping.store(true, Ordering::Relaxed);
                return Ok(());
            }
            crate::rt::sleep(Duration::from_millis(25)).await;
        }
    }

    pub async fn cancelled(&self) {
        loop {
            match self.control() {
                Ok(control) if !control.stop => {}
                _ => return,
            }
            crate::rt::sleep(Duration::from_millis(25)).await;
        }
    }

    pub fn publish(
        &self,
        phase: &str,
        step: usize,
        session_id: Option<switchy_uuid::Uuid>,
        cleanup_acknowledged: bool,
        diagnostic: Option<&str>,
    ) -> Result<()> {
        *self
            .progress_context
            .lock()
            .map_err(|_| bmux_error::err!("progress context poisoned"))? = (step, session_id);
        let diagnostic = diagnostic.map(|value| value.chars().take(2048).collect::<String>());
        let speed = self.control()?.playback_speed;
        let snapshot = Snapshot {
            generation: self.generation,
            phase,
            step,
            playback_speed: &speed,
            current_action: self.current_action,
            action_count: self.action_count,
            typing_done: self.typing_done.load(Ordering::Relaxed),
            typing_total: self.typing_total.load(Ordering::Relaxed),
            session_id: session_id.map(|id| id.to_string()),
            cleanup_acknowledged,
            diagnostic: diagnostic.as_deref(),
        };
        let pending = self.root.join("runner.pending");
        fs::write(&pending, serde_json::to_vec(&snapshot)?)?;
        fs::rename(pending, self.root.join("runner.json"))?;
        if cleanup_acknowledged
            && self.owner.get()
            && let Some(runtime) = &self.runtime
        {
            self.remove_runtime(runtime)
                .context("failed removing the runtime directory of an owner that is gone")?;
        }
        Ok(())
    }

    /// Keep the actual sandbox alive after script completion for presentation.
    /// Finishing or cancelling is explicit; there is no fake seek/replay.
    pub async fn hold(&self) -> Result<()> {
        loop {
            let control = self.control()?;
            if control.stop || control.finish {
                return Ok(());
            }
            crate::rt::sleep(Duration::from_millis(25)).await;
        }
    }
}

pub async fn cancellation(control: Option<&ManagedRun>) {
    if let Some(control) = control {
        control.cancelled().await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// Managed decks cannot replace the selected runtime environment.
pub fn validate_environment(playbook: &super::types::Playbook) -> Result<()> {
    for key in playbook.config.env.keys() {
        if key.starts_with("BMUX_") || key.starts_with("XDG_") {
            bail!("managed playbook cannot override runtime selector {key}");
        }
    }
    ensure!(
        playbook.config.sandbox_config_file.is_none(),
        "managed execution requires generated isolated configuration"
    );
    ensure!(
        matches!(
            playbook.config.driver,
            super::types::PlaybookDriver::Sandbox
        ),
        "managed execution uses the real sandbox action driver; CLI attach simulation/interactive drivers are not embedded"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(feature = "simulator"))]
    use crate::pacing;

    #[test]
    fn managed_attach_keeps_deck_driver_and_config_restrictions() {
        let (valid, _) = crate::parse_dsl::parse_dsl("new-session\n").unwrap();
        assert!(validate_environment(&valid).is_ok());
        let (driver, _) =
            crate::parse_dsl::parse_dsl("@driver real-attach\nnew-session\n").unwrap();
        assert!(validate_environment(&driver).is_err());
        let (config, _) =
            crate::parse_dsl::parse_dsl("@sandbox-config /tmp/bmux.toml\nnew-session\n").unwrap();
        assert!(validate_environment(&config).is_err());
    }

    fn fixture() -> (switchy_fs::TempDir, ManagedRun) {
        let root = switchy_fs::tempdir().unwrap();
        let run = ManagedRun {
            root: root.path().into(),
            runtime: None,
            owner: OwnerGone::default(),
            generation: 7,
            consumed_permits: AtomicU64::new(0),
            stepping: AtomicBool::new(false),
            current_action: "send-keys",
            action_count: 1,
            typing_done: AtomicU64::new(0),
            typing_total: AtomicU64::new(0),
            progress_context: Mutex::new((0, None)),
        };
        write_control(&run, false, 0, false, 7, "normal");
        (root, run)
    }

    fn write_control(
        run: &ManagedRun,
        paused: bool,
        permits: u64,
        stop: bool,
        generation: u64,
        speed: &str,
    ) {
        let value = serde_json::json!({
            "generation": generation, "paused": paused, "permits": permits,
            "stop": stop, "finish": false, "playback_speed": speed,
        });
        switchy_fs::sync::write(
            run.root.join("control.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }

    // Not in simulator builds: their clock cannot be paused.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test(start_paused = true)]
    async fn a_run_whose_owner_is_gone_stops_and_removes_its_runtime_directory() {
        let (root, mut run) = fixture();
        let runtime = root.path().join("runtime");
        fs::create_dir(&runtime).unwrap();
        fs::write(runtime.join("playbook-owner.json"), r#"{"generation":8}"#).unwrap();
        run.runtime = Some(runtime.clone());
        run.checkpoint().await.unwrap();
        run.publish("settled", 1, None, true, None).unwrap();
        assert!(fs::metadata(&runtime).is_ok(), "its owner removes it");
        run.owner.watch(std::io::empty());
        assert!(run.checkpoint().await.is_err());
        run.hold().await.unwrap();
        assert!(
            run.publish("settled", 1, None, true, None).is_err(),
            "another run's"
        );
        assert!(fs::metadata(&runtime).is_ok());
        fs::write(runtime.join("playbook-owner.json"), r#"{"generation":7}"#).unwrap();
        run.publish("settled", 1, None, true, None).unwrap();
        assert!(fs::metadata(&runtime).is_err());
    }

    #[test]
    fn typing_progress_preserves_session_and_action_context() {
        let (_root, mut run) = fixture();
        run.action("send-keys", 5);
        let session = switchy_uuid::Uuid::new_v4();
        run.publish("running", 2, Some(session), false, None)
            .unwrap();
        run.typing_progress(3, 10).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&switchy_fs::sync::read(run.root.join("runner.json")).unwrap())
                .unwrap();
        assert_eq!(value["typing_done"], 3);
        assert_eq!(value["typing_total"], 10);
        assert_eq!(value["step"], 2);
        assert_eq!(value["session_id"], session.to_string());
        run.action("wait-for", 5);
        assert_eq!(run.typing_done.load(Ordering::Relaxed), 0);
    }
    // Not in simulator builds: their clock cannot be paused.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test(start_paused = true)]
    async fn partial_typing_pause_resume_never_replays_or_enters_early() {
        let (_root, mut run) = fixture();
        run.action("send-keys", 1);
        run.permission().await.unwrap();
        let payload = "printf '👩‍💻e\u{301}'\r".as_bytes();
        let chunks = pacing::chunks(payload);
        assert!(chunks.len() > 3);
        assert_eq!(chunks.last().copied(), Some(b"\r".as_slice()));
        let mut sent = chunks[0].to_vec();
        write_control(&run, true, 0, false, 7, "normal");
        let credit = AtomicU64::new(0);
        let delay = pacing::wait(Some(&run), crate::PlaybackSpeed::Instant, true, &credit);
        switchy_async::pin!(delay);
        switchy_async::select! {
            result = &mut delay => panic!("paused typing advanced: {result:?}"),
            () = switchy_async::time::sleep(Duration::from_millis(100)) => {}
        }
        assert_eq!(sent, chunks[0]);
        assert_eq!(pacing::overhead(&credit), Duration::ZERO);
        write_control(&run, false, 0, false, 7, "double");
        delay.await.unwrap();
        for chunk in &chunks[1..] {
            run.checkpoint().await.unwrap();
            sent.extend_from_slice(chunk);
        }
        assert_eq!(sent, payload);
    }

    // Not in simulator builds: their clock cannot be paused.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test(start_paused = true)]
    async fn step_permit_covers_whole_action_not_each_chunk() {
        let (_root, mut run) = fixture();
        write_control(&run, true, 1, false, 7, "normal");
        run.action("send-keys", 2);
        run.permission().await.unwrap();
        let credit = AtomicU64::new(0);
        for _ in 0..3 {
            pacing::wait(Some(&run), crate::PlaybackSpeed::Instant, true, &credit)
                .await
                .unwrap();
        }
        run.action("send-keys", 2);
        let next = run.permission();
        switchy_async::pin!(next);
        switchy_async::select! {
            result = &mut next => panic!("permit leaked into next action: {result:?}"),
            () = switchy_async::time::sleep(Duration::from_millis(100)) => {}
        }
    }

    // Not in simulator builds: their clock cannot be paused.
    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test(start_paused = true)]
    async fn stop_and_generation_change_cancel_retained_partial_action() {
        let (_root, run) = fixture();
        let credit = AtomicU64::new(0);
        let delay = pacing::wait(Some(&run), crate::PlaybackSpeed::Instant, true, &credit);
        switchy_async::pin!(delay);
        switchy_async::select! {
            result = &mut delay => panic!("delay completed early: {result:?}"),
            () = switchy_async::time::sleep(Duration::from_millis(10)) => {}
        }
        write_control(&run, false, 0, true, 7, "normal");
        assert!(delay.await.is_err());
        write_control(&run, false, 0, false, 8, "normal");
        assert!(run.checkpoint().await.is_err());
        assert!(run.speed().is_err());
    }
}
