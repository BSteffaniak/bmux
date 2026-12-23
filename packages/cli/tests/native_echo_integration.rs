//! Real daemon + native key reducer + retained headless sink. No window/GPU/display claim.
#![cfg(unix)]
#[allow(dead_code)] // Reuse paths/binary selection, not the ambient-environment startup helpers.
mod support;

use bmux_cli::attach::{
    AttachExitReason, NativeAttachEvent, NativeAttachHost, initialize_native_runtime_state,
    run_native_with_client,
};
use bmux_config::{BmuxConfig, ConfigLoadOverrides, ConfigPaths};
use bmux_error::{Context, Result, bail, ensure};
use bmux_frontend_runtime::{
    input::{InputEvent, KeyEvent, KeyPhase, LogicalKey, Modifiers, NamedKey, PhysicalKey},
    presentation::{PreparedDelivery, PresentationIdentity, PresentationReceipt},
};
use bmux_pane_runtime_plugin_api::{
    attach_runtime_state::client as runtime_state, pane_runtime_commands::client as panes,
    pane_runtime_state::client as pane_state,
};
use std::{
    io::{Read as _, Seek as _, SeekFrom},
    os::unix::fs::PermissionsExt as _,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

static NATIVE_RUNTIME: Mutex<()> = Mutex::new(());

const DEADLINE: Duration = support::HANG_GUARD;
/// The variables that turn latency tracing on, forwarded to the owned daemon.
const TRACE_ENV: [&str; 3] = [
    "BMUX_LATENCY_TRACE",
    "BMUX_PHASE_TIMING_MODE",
    "BMUX_PHASE_TIMING_BUFFER_LIMIT",
];
const WORKLOAD: &str = r#"#!/bin/sh
exec 2> "$0.stderr"
printf 'started pid=%s argv0=%s cwd=%s\n' "$$" "$0" "$PWD" > "$0.progress"
stty -echo -icanon min 1 time 0 || exit 1
printf 'ready\n' >> "$0.progress"
printf '\033[2J\033[HECHO_READY\r\n'
n=0
while [ "$n" -lt 128 ] && IFS= read -r token; do
    [ "${#token}" -eq 1 ] || { printf 'invalid token length=%s\n' "${#token}" >&2; exit 2; }
    n=$((n + 1))
    printf '\033[2;1H\033[2KACK:%06d:%s\r\n' "$n" "$token"
done
"#;

/// A raw-mode echo program: no line discipline, no Enter, no process per key. Each byte the
/// pane reads is echoed at once as `ACK:<count>:<byte>` on row 2, so one native key is one
/// sample. Bash for `read -n 1` (one character, not one line); its `printf` is a builtin.
const RAW_ECHO_WORKLOAD: &str = r#"#!/usr/bin/env bash
exec 2> "$0.stderr"
printf 'started pid=%s argv0=%s cwd=%s\n' "$$" "$0" "$PWD" > "$0.progress"
stty raw -echo min 1 time 0 || exit 1
printf 'ready\n' >> "$0.progress"
printf '\033[2J\033[HECHO_READY\r\n'
n=0
while IFS= read -r -s -n 1 -d '' token; do
    n=$((n + 1))
    printf '\033[2;1H\033[2KACK:%06d:%s' "$n" "$token"
done
"#;

/// Prints 60 lines, about one every 10 ms, once a key was read.
const STREAM_WORKLOAD: &str = r#"#!/bin/sh
exec 2> "$0.stderr"
printf '\033[2J\033[HSTREAM_READY\r\n'
read -r _
n=0
while [ "$n" -lt 60 ]; do
    n=$((n + 1))
    printf 'line %s\r\n' "$n"
    sleep 0.01
done
printf 'STREAM_DONE\r\n'
exec cat > /dev/null
"#;

/// How long the presenter of [`Scenario::SlowPresenter`] draws each frame: several of the
/// program's lines, and well within the time an unsettled frame holds the next.
const SLOW_PRESENT: Duration = Duration::from_millis(40);

/// The flooding pane of [`Contention::Flood`]: writes lines as fast as the PTY takes them.
const FLOOD_PROGRAM: &str =
    "exec yes 'flood ################################################################'";

/// A program that asks for kitty keyboard key releases (`CSI > 3 u`, when `PUSH` is kept) and
/// records the next `LENGTH` bytes it reads, raw, as the pane received them.
const KEYS_WORKLOAD: &str = r#"#!/bin/sh
exec 2> "$0.stderr"
stty raw -echo min 1 time 0 || exit 1
PUSH
printf '\033[2J\033[HKEYS_READY\r\n'
head -c LENGTH > "$0.keys" || exit 3
printf '\033[2;1HKEYS_DONE\r\n'
exec cat > /dev/null
"#;

/// The bytes a pane reads for W press, D press, D release, W release, Enter: as kitty sends
/// them when the program pushed flags 3 (disambiguate, event types), legacy bytes otherwise.
const KITTY_HELD_KEYS: &[u8] = b"wd\x1b[100;1:3u\x1b[119;1:3u\r";
const LEGACY_HELD_KEYS: &[u8] = b"wd\r";

/// What a run exercises.
#[derive(Clone, Copy)]
enum Scenario {
    /// Key (or paste) echoes, timed.
    Echo {
        samples: usize,
        warmup: usize,
        paste: bool,
        /// Settle no presentation receipt, as a window still drawing would not: keys must
        /// still reach the program and later frames the presenter.
        withhold_receipts: bool,
    },
    /// The program prints a line about every 10 ms ([`STREAM_WORKLOAD`]) to a presenter that
    /// takes [`SLOW_PRESENT`] to show a frame, on a thread of its own.
    SlowPresenter,
    /// Held keys, with or without the program asking for releases.
    HeldKeys { push_flags: bool },
    /// One native key per sample into [`RAW_ECHO_WORKLOAD`], traced when latency tracing is
    /// on, under `contention`.
    Latency {
        samples: usize,
        warmup: usize,
        contention: Contention,
    },
}

/// What else the server is doing while keys are timed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Contention {
    /// Nothing.
    Plain,
    /// A second visible pane of the session floods output ([`FLOOD_PROGRAM`]).
    Flood,
    /// A second client keeps asking for the echo pane's layout and retained output, back to
    /// back ([`slow_commands`]): state the input path's locks also guard.
    SlowCommand,
}

impl Contention {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "plain" => Self::Plain,
            "flood" => Self::Flood,
            "slow-command" => Self::SlowCommand,
            other => {
                bail!("unknown echo benchmark scenario {other:?}: plain, flood or slow-command")
            }
        })
    }
}

impl Scenario {
    fn workload(self) -> String {
        match self {
            Self::Echo { .. } => WORKLOAD.to_owned(),
            Self::Latency { .. } => RAW_ECHO_WORKLOAD.to_owned(),
            Self::SlowPresenter => STREAM_WORKLOAD.to_owned(),
            Self::HeldKeys { push_flags } => KEYS_WORKLOAD
                .replace(
                    "PUSH",
                    if push_flags {
                        "printf '\\033[>3u'"
                    } else {
                        ":"
                    },
                )
                .replace("LENGTH", &held_keys_expected(push_flags).len().to_string()),
        }
    }

    const fn paste(self) -> bool {
        matches!(self, Self::Echo { paste: true, .. })
    }

    const fn withhold_receipts(self) -> bool {
        matches!(
            self,
            Self::Echo {
                withhold_receipts: true,
                ..
            }
        )
    }

    const fn ready_marker(self) -> &'static str {
        match self {
            Self::Echo { .. } | Self::Latency { .. } => "ECHO_READY",
            Self::HeldKeys { .. } => "KEYS_READY",
            Self::SlowPresenter => "STREAM_READY",
        }
    }
}

const fn held_keys_expected(push_flags: bool) -> &'static [u8] {
    if push_flags {
        KITTY_HELD_KEYS
    } else {
        LEGACY_HELD_KEYS
    }
}

struct Daemon {
    env: support::ServerEnv,
    child: Child,
}

fn isolated_command(env: &support::ServerEnv, args: &[&str]) -> Command {
    let mut command = env.command(args);
    // env_clear also removes inherited BMUX targets, overlays, attachment tokens,
    // shell startup hooks, and managed-bundle authority. Never mutate test-process env.
    command
        .env_clear()
        // Executable digests are proofs shared by the run, not configuration.
        .envs(
            std::env::var_os("BMUX_EXECUTABLE_DIGEST_CACHE")
                .map(|cache| ("BMUX_EXECUTABLE_DIGEST_CACHE", cache)),
        )
        // Latency tracing (a benchmark's choice, not configuration) reaches the daemon too,
        // so its marks join this process's.
        .envs(
            TRACE_ENV
                .iter()
                .filter_map(|name| std::env::var_os(name).map(|value| (*name, value))),
        )
        .current_dir(env.root())
        // The caller's PATH: the workload needs `stty`, which is not under the
        // FHS directories on every system (NixOS).
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        )
        .env("HOME", env.root().join("home"))
        .env("TMPDIR", env.root().join("tmp"))
        .env("XDG_CONFIG_HOME", &env.config_dir)
        .env("XDG_RUNTIME_DIR", &env.runtime_dir)
        .env("XDG_DATA_HOME", &env.data_dir)
        .env("XDG_STATE_HOME", &env.state_dir)
        .env("XDG_CACHE_HOME", env.root().join("cache"))
        .env("BMUX_CONFIG_DIR", &env.config_dir)
        .env("BMUX_RUNTIME_DIR", &env.runtime_dir)
        .env("BMUX_DATA_DIR", &env.data_dir)
        .env("BMUX_STATE_DIR", &env.state_dir)
        .env("BMUX_LOG_DIR", &env.log_dir)
        .env("BMUX_CONFIG", env.config_dir.join("bmux.toml"))
        .env("BMUX_NO_BASE_CONFIG", "1")
        .env("BMUX_RUNTIME_NAME", "default")
        .env("BMUX_TARGET", "local")
        .env("TERM", "xterm-256color")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    command
}

fn bounded_tail(path: &std::path::Path) -> String {
    let read = || -> std::io::Result<String> {
        let mut file = std::fs::File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(8192)))?;
        let mut bytes = Vec::new();
        file.take(8192).read_to_end(&mut bytes)?;
        Ok(format!("{:?}", String::from_utf8_lossy(&bytes)))
    };
    read().unwrap_or_else(|error| format!("unavailable: {error}"))
}

fn wait_child(child: &mut Child, deadline: Duration) -> Result<std::process::ExitStatus> {
    let until = Instant::now() + deadline;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= until {
            bail!("owned child exit deadline expired");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Daemon {
    fn evidence(&self) -> String {
        let mut reports = [
            "echo-server.stdout",
            "echo-server.stderr",
            "echo-stop.stdout",
            "echo-stop.stderr",
            "echo-workload.stderr",
            "echo-workload.progress",
        ]
        .into_iter()
        .map(|name| format!("{name}: {}", bounded_tail(&self.env.root().join(name))))
        .collect::<Vec<_>>();
        if let Ok(entries) = std::fs::read_dir(&self.env.log_dir) {
            for entry in entries.take(4).flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                    reports.push(format!(
                        "log {:?}: {}",
                        entry.file_name(),
                        bounded_tail(&entry.path())
                    ));
                }
            }
        }
        reports.join("\n")
    }

    fn start(scenario: Scenario) -> Result<Self> {
        let env = support::ServerEnv::new("native-echo");
        std::fs::set_permissions(env.root(), std::fs::Permissions::from_mode(0o700))?;
        for name in ["home", "tmp", "cache"] {
            let path = env.root().join(name);
            std::fs::create_dir(&path)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
        let workload = env.root().join("echo-workload");
        std::fs::write(&workload, scenario.workload())?;
        std::fs::set_permissions(&workload, std::fs::Permissions::from_mode(0o700))?;
        env.write_config(&format!(
            "[general]\ndefault_shell = {}\n[behavior]\nrestore_last_layout = false\npane_shell_integration = false\n",
            serde_json::to_string(&workload.to_string_lossy())?,
        ));
        let child = isolated_command(
            &env,
            &[
                "--runtime",
                "default",
                "--target",
                "local",
                "server",
                "start",
                "--foreground-internal",
            ],
        )
        .stdout(std::fs::File::create(
            env.root().join("echo-server.stdout"),
        )?)
        .stderr(std::fs::File::create(
            env.root().join("echo-server.stderr"),
        )?)
        .spawn()?;
        Ok(Self { env, child })
    }

    fn paths(&self) -> ConfigPaths {
        ConfigPaths::new(
            self.env.config_dir.clone(),
            self.env.runtime_dir.clone(),
            self.env.data_dir.clone(),
            self.env.state_dir.clone(),
        )
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            ensure!(status.success(), "owned daemon exited unsuccessfully");
            return Ok(());
        }
        let mut stop = isolated_command(
            &self.env,
            &[
                "--runtime",
                "default",
                "--target",
                "local",
                "server",
                "stop",
            ],
        )
        .stdout(std::fs::File::create(
            self.env.root().join("echo-stop.stdout"),
        )?)
        .stderr(std::fs::File::create(
            self.env.root().join("echo-stop.stderr"),
        )?)
        .spawn()?;
        let result = wait_child(&mut stop, DEADLINE).context("stage=stop-command-exit");
        if result.is_err() {
            let _ = stop.kill();
            let _ = stop.wait();
        }
        ensure!(result?.success(), "owned server stop failed");
        ensure!(
            wait_child(&mut self.child, DEADLINE)
                .context("stage=daemon-exit")?
                .success(),
            "owned daemon failed"
        );
        Ok(())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.stop().is_err() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn key(logical: LogicalKey, text: Option<String>) -> NativeAttachEvent {
    key_in_phase(logical, KeyPhase::Press, text)
}

fn key_in_phase(logical: LogicalKey, phase: KeyPhase, text: Option<String>) -> NativeAttachEvent {
    NativeAttachEvent::Input(InputEvent::Key(KeyEvent {
        physical: PhysicalKey::Unidentified,
        location: bmux_frontend_runtime::input::KeyLocation::Standard,
        unmodified: None,
        logical,
        phase,
        modifiers: Modifiers::default(),
        text,
    }))
}

/// Hold W, then D; release D, then W; press Enter: real native key events, presses and
/// releases. The pane's program records what it reads; it must be exactly `expected`.
async fn held_keys_controller(
    handle: &bmux_cli::attach::NativeAttachHandle,
    expected: &Mutex<Option<Expected>>,
    accepted: &mut switchy_async::sync::mpsc::BoundedReceiver<Acceptance>,
    committed: switchy_async::sync::oneshot::Receiver<()>,
    keys_file: &std::path::Path,
    push_flags: bool,
) -> Result<Vec<u64>> {
    switchy_async::time::timeout(DEADLINE, committed)
        .await
        .context("stage=attach-committed timeout")?
        .context("stage=attach-committed sender dropped")?;
    switchy_async::time::timeout(DEADLINE, accepted.recv())
        .await
        .context("stage=ready-retained-output timeout waiting KEYS_READY")?
        .context("stage=ready-retained-output channel closed")?;
    *expected
        .lock()
        .map_err(|_| bmux_error::err!("expectation poisoned"))? = Some(Expected {
        text: "KEYS_DONE".into(),
        admitted: Instant::now(),
        trace: None,
    });
    let character = |text: &str| LogicalKey::Character(text.to_owned());
    for event in [
        key(character("w"), Some("w".into())),
        key(character("d"), Some("d".into())),
        key_in_phase(character("d"), KeyPhase::Release, None),
        key_in_phase(character("w"), KeyPhase::Release, None),
        key(LogicalKey::Named(NamedKey::Enter), None),
    ] {
        handle.try_send(event).context("stage=key-admission")?;
    }
    switchy_async::time::timeout(DEADLINE, accepted.recv())
        .await
        .context("stage=keys-recorded timeout waiting KEYS_DONE")?
        .context("stage=keys-recorded channel closed")?;
    let received = std::fs::read(keys_file).context("stage=keys-file")?;
    let wanted = held_keys_expected(push_flags);
    ensure!(
        received == wanted,
        "the pane read {:?}, not {:?}",
        String::from_utf8_lossy(&received),
        String::from_utf8_lossy(wanted)
    );
    Ok(Vec::new())
}

struct Expected {
    text: String,
    admitted: Instant,
    /// The traced key this output answers, marked `latency.key.accepted` when it is shown.
    trace: Option<bmux_plugin_sdk::perf_telemetry::trace::KeyTrace>,
}

type Acceptance = (PresentationIdentity, u64);

struct SinkEvidence {
    attempts: u64,
    last_identity: Option<PresentationIdentity>,
    last_rows: Vec<String>,
    last_rejection: Option<String>,
}

struct RetainedSink {
    expected_session: switchy_uuid::Uuid,
    viewport_generation: u64,
    expected: Arc<Mutex<Option<Expected>>>,
    accepted: switchy_async::sync::mpsc::BoundedSender<Acceptance>,
    retained: Option<PreparedDelivery>,
    evidence: Arc<Mutex<SinkEvidence>>,
}

fn contains_exact_marker(row: &str, marker: &str) -> bool {
    row.split(|character: char| {
        !character.is_ascii_alphanumeric() && character != ':' && character != '_'
    })
    .any(|word| word == marker)
}

impl RetainedSink {
    fn accept(&mut self, delivery: PreparedDelivery) -> Result<()> {
        let result = self.accept_inner(delivery);
        if let Err(error) = &result
            && let Ok(mut evidence) = self.evidence.lock()
        {
            evidence.last_rejection = Some(format!("{error:#}"));
        }
        result
    }

    fn accept_inner(&mut self, delivery: PreparedDelivery) -> Result<()> {
        {
            let mut evidence = self
                .evidence
                .lock()
                .map_err(|_| bmux_error::err!("sink evidence poisoned"))?;
            evidence.attempts = evidence.attempts.saturating_add(1);
            evidence.last_identity = Some(delivery.identity);
            let buffer = delivery.prepared.buffer();
            evidence.last_rows = (buffer.area().y..buffer.area().bottom())
                .take(24)
                .filter_map(|y| buffer.row_symbols(y))
                .map(|row| row.chars().take(160).collect())
                .collect();
        }
        ensure!(
            delivery.identity.attached_id == self.expected_session,
            "wrong attached resource: expected={} actual={:?}",
            self.expected_session,
            delivery.identity
        );
        ensure!(
            delivery.identity.viewport_generation == self.viewport_generation,
            "wrong viewport"
        );
        if let Some(last) = self.retained.as_ref().map(|delivery| delivery.identity) {
            ensure!(
                delivery.identity.epoch == last.epoch,
                "unexpected reconnect"
            );
            ensure!(
                delivery.identity.revision > last.revision,
                "non-advancing output"
            );
        }
        // Inspect the canonical complete retained output, not a parallel screen model.
        let buffer = delivery.prepared.buffer();
        ensure!(buffer.cells().len() <= 80 * 24, "unbounded prepared output");
        let mut pending = self
            .expected
            .lock()
            .map_err(|_| bmux_error::err!("expectation poisoned"))?;
        let matched = pending.as_ref().is_some_and(|wanted| {
            (buffer.area().y..buffer.area().bottom()).any(|y| {
                buffer
                    .row_symbols(y)
                    .is_some_and(|row| contains_exact_marker(&row, &wanted.text))
            })
        });
        let identity = delivery.identity;
        // One complete immutable retained delivery is the actual headless sink.
        // No pixels or metadata become an independent scene authority.
        let notification = if matched {
            let wanted = pending.as_ref().context("matched expectation missing")?;
            let permit = self
                .accepted
                .try_reserve()
                .context("bounded acceptance notification unavailable")?;
            if let Some(trace) = wanted.trace {
                trace.mark("key.accepted", |fields| {
                    fields.insert("revision".into(), identity.revision.into());
                });
            }
            Some((permit, wanted.admitted))
        } else {
            None
        };
        // No fallible operation follows replacing the retained sink output.
        self.retained = Some(delivery);
        if let Some((permit, admitted)) = notification {
            let elapsed = u64::try_from(admitted.elapsed().as_nanos()).unwrap_or(u64::MAX);
            *pending = None;
            permit.send((identity, elapsed));
        }
        // Same-thread controller cannot consume notification until this returns.
        Ok(())
    }
}

/// What a [`slow_presenter`] saw.
#[derive(Default)]
struct FrameOverlaps {
    frames: u64,
    /// Frames handed over while the one before was still being drawn, and had been for less
    /// than [`SLOW_PRESENT`] (a stalled machine may stretch a frame past the hold's bound).
    overlapping: u64,
}

/// A presenter that shows each frame [`SLOW_PRESENT`] after taking it, on its own thread, and
/// only then settles its receipt.
fn slow_presenter(
    mut sink: RetainedSink,
    overlaps: Arc<Mutex<FrameOverlaps>>,
) -> Result<(bmux_cli::attach::NativeAttachHandle, NativeAttachHost)> {
    let (frames, drawn) = std::sync::mpsc::channel::<PresentationReceipt>();
    let drawing = Arc::new(Mutex::new(None::<(u64, Instant)>));
    let presenter = Arc::clone(&drawing);
    std::thread::spawn(move || {
        while let Ok(receipt) = drawn.recv() {
            std::thread::sleep(SLOW_PRESENT);
            let revision = receipt.identity().revision;
            {
                let mut drawing = presenter.lock().unwrap();
                if drawing.is_some_and(|(last, _)| last == revision) {
                    *drawing = None;
                }
            }
            receipt.presented();
        }
    });
    NativeAttachHost::channel_with_receipts(80, 24, 1, move |delivery, receipt| {
        let now = Instant::now();
        let last = drawing
            .lock()
            .unwrap()
            .replace((delivery.identity.revision, now));
        {
            let mut overlaps = overlaps.lock().unwrap();
            overlaps.frames += 1;
            if last.is_some_and(|(_, since)| now.duration_since(since) < SLOW_PRESENT) {
                overlaps.overlapping += 1;
            }
        }
        sink.accept(delivery)?;
        frames
            .send(receipt)
            .map_err(|_| bmux_error::err!("slow presenter gone"))
    })
}

/// Start the stream and wait for its end; returns how many frames it took and how many of
/// them were handed over while the presenter still drew the one before.
async fn stream_controller(
    handle: &bmux_cli::attach::NativeAttachHandle,
    expected: &Mutex<Option<Expected>>,
    accepted: &mut switchy_async::sync::mpsc::BoundedReceiver<Acceptance>,
    committed: switchy_async::sync::oneshot::Receiver<()>,
    overlaps: &Mutex<FrameOverlaps>,
) -> Result<Vec<u64>> {
    switchy_async::time::timeout(DEADLINE, committed)
        .await
        .context("stage=attach-committed timeout")?
        .context("stage=attach-committed sender dropped")?;
    switchy_async::time::timeout(DEADLINE, accepted.recv())
        .await
        .context("stage=ready-retained-output timeout waiting STREAM_READY")?
        .context("stage=ready-retained-output channel closed")?;
    *expected
        .lock()
        .map_err(|_| bmux_error::err!("expectation poisoned"))? = Some(Expected {
        text: "STREAM_DONE".into(),
        admitted: Instant::now(),
        trace: None,
    });
    // Attaching draws complete frames as it hydrates, without waiting; count from here.
    *overlaps.lock().unwrap() = FrameOverlaps::default();
    handle
        .try_send(key(LogicalKey::Named(NamedKey::Enter), None))
        .context("stage=stream-start admission")?;
    switchy_async::time::timeout(DEADLINE, accepted.recv())
        .await
        .context("stage=stream timeout waiting STREAM_DONE")?
        .context("stage=stream channel closed")?;
    let overlaps = overlaps.lock().unwrap();
    Ok(vec![overlaps.frames, overlaps.overlapping])
}

async fn echo_controller(
    handle: &bmux_cli::attach::NativeAttachHandle,
    expected: &Mutex<Option<Expected>>,
    accepted: &mut switchy_async::sync::mpsc::BoundedReceiver<Acceptance>,
    committed: switchy_async::sync::oneshot::Receiver<()>,
    samples: usize,
    warmup: usize,
    paste: bool,
) -> Result<Vec<u64>> {
    switchy_async::time::timeout(DEADLINE, committed)
        .await
        .context("stage=attach-committed timeout")?
        .context("stage=attach-committed sender dropped")?;
    switchy_async::time::timeout(DEADLINE, accepted.recv())
        .await
        .context("stage=ready-retained-output timeout waiting ECHO_READY")?
        .context("stage=ready-retained-output channel closed")?;
    let mut timings = Vec::with_capacity(samples);
    for index in 0..samples + warmup {
        let token = char::from(b'a' + u8::try_from(index % 26)?).to_string();
        *expected
            .lock()
            .map_err(|_| bmux_error::err!("expectation poisoned"))? = Some(Expected {
            text: format!("ACK:{:06}:{token}", index + 1),
            admitted: Instant::now(),
            trace: None,
        });
        if paste {
            handle.try_send(NativeAttachEvent::PasteFromClipboard)?;
        } else {
            // Real native character and Enter events, not direct PTY input.
            handle
                .try_send(key(LogicalKey::Character(token.clone()), Some(token)))
                .with_context(|| format!("stage=character-admission sequence={}", index + 1))?;
            handle
                .try_send(key(LogicalKey::Named(NamedKey::Enter), None))
                .with_context(|| format!("stage=enter-admission sequence={}", index + 1))?;
        }
        let (_, elapsed) = switchy_async::time::timeout(DEADLINE, accepted.recv())
            .await
            .with_context(|| format!("stage=ack-retained-output timeout sequence={}", index + 1))?
            .context("stage=ack-retained-output channel closed")?;
        if index >= warmup {
            timings.push(elapsed);
        }
    }
    Ok(timings)
}

/// One traced native key per sample into the raw echo program; each waits for its echo
/// (`ACK:<n>:<key>`) in an accepted retained frame. Returns admission-to-acceptance times.
async fn latency_controller(
    handle: &bmux_cli::attach::NativeAttachHandle,
    expected: &Mutex<Option<Expected>>,
    accepted: &mut switchy_async::sync::mpsc::BoundedReceiver<Acceptance>,
    committed: switchy_async::sync::oneshot::Receiver<()>,
    samples: usize,
    warmup: usize,
) -> Result<Vec<u64>> {
    switchy_async::time::timeout(DEADLINE, committed)
        .await
        .context("stage=attach-committed timeout")?
        .context("stage=attach-committed sender dropped")?;
    switchy_async::time::timeout(DEADLINE, accepted.recv())
        .await
        .context("stage=ready-retained-output timeout waiting ECHO_READY")?
        .context("stage=ready-retained-output channel closed")?;
    let mut timings = Vec::with_capacity(samples);
    for index in 0..samples + warmup {
        let token = char::from(b'a' + u8::try_from(index % 26)?).to_string();
        // The trace starts where a window's would: at the key's arrival, before admission.
        let trace = bmux_plugin_sdk::perf_telemetry::trace::begin_key(|fields| {
            fields.insert("source".into(), "native-echo".into());
        });
        *expected
            .lock()
            .map_err(|_| bmux_error::err!("expectation poisoned"))? = Some(Expected {
            text: format!("ACK:{:06}:{token}", index + 1),
            admitted: Instant::now(),
            trace,
        });
        handle
            .try_send_traced(
                key(LogicalKey::Character(token.clone()), Some(token)),
                trace,
            )
            .with_context(|| format!("stage=key-admission sequence={}", index + 1))?;
        let (_, elapsed) = switchy_async::time::timeout(DEADLINE, accepted.recv())
            .await
            .with_context(|| format!("stage=ack-retained-output timeout sequence={}", index + 1))?
            .context("stage=ack-retained-output channel closed")?;
        if index >= warmup {
            timings.push(elapsed);
        }
    }
    Ok(timings)
}

/// While `stop` is unset, ask the server about the echo pane back to back on a connection
/// of its own: its layout (`list-panes`) and its whole retained output
/// (`pane-output-cursor-state`), state the input path's locks also guard. This is
/// [`Contention::SlowCommand`]'s competing work. Returns how many rounds completed.
async fn slow_commands(
    paths: &ConfigPaths,
    session: switchy_uuid::Uuid,
    pane: switchy_uuid::Uuid,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<u64> {
    let mut client = bmux_client::BmuxClient::connect_with_paths_and_timeout(
        paths,
        "native-echo-slow-command",
        support::HANDSHAKE_ATTEMPT,
    )
    .await
    .context("stage=slow-command connect")?;
    client.set_request_timeout(support::REQUEST_DEADLINE);
    let mut made = 0;
    while !stop.load(std::sync::atomic::Ordering::Acquire) {
        pane_state::list_panes(&mut client, Some(session))
            .await
            .context("stage=slow-command list transport")?
            .map_err(|error| bmux_error::err!("stage=slow-command list: {error:?}"))?;
        runtime_state::pane_output_cursor_state(&mut client, session, pane, 0, 4 << 20)
            .await
            .context("stage=slow-command output transport")?
            .map_err(|error| bmux_error::err!("stage=slow-command output: {error:?}"))?;
        made += 1;
    }
    Ok(made)
}

/// The first pane of `session`, after starting `contention`'s competing pane (if any) and
/// focusing that first pane again.
async fn prepare_contention(
    client: &mut bmux_client::BmuxClient,
    session: switchy_uuid::Uuid,
    contention: Contention,
) -> Result<switchy_uuid::Uuid> {
    let first = pane_state::list_panes(client, Some(session))
        .await
        .context("stage=list-panes transport")?
        .map_err(|error| bmux_error::err!("stage=list-panes: {error:?}"))?
        .panes
        .first()
        .context("stage=list-panes empty session")?
        .id;
    if contention == Contention::Flood {
        panes::launch_pane(
            client,
            session,
            Some(first),
            "vertical".into(),
            50,
            Some("flood".into()),
            "/bin/sh".into(),
            vec!["-c".into(), FLOOD_PROGRAM.into()],
            None,
        )
        .await
        .context("stage=flood-pane transport")?
        .map_err(|error| bmux_error::err!("stage=flood-pane: {error:?}"))?;
        panes::focus_pane(client, session, Some(first), String::new())
            .await
            .context("stage=refocus transport")?
            .map_err(|error| bmux_error::err!("stage=refocus: {error:?}"))?;
    }
    Ok(first)
}

async fn exercise(
    runtime: bmux_cli::runtime_owner::RuntimeOwner,
    scenario: Scenario,
    resize_at_startup: bool,
) -> Result<Vec<u64>> {
    Ok(exercise_with_marks(runtime, scenario, resize_at_startup)
        .await?
        .0)
}

/// The daemon's latency marks (`[bmux-latency-phase-json]` lines of its stderr).
fn daemon_latency_marks(stderr: &std::path::Path) -> Vec<serde_json::Value> {
    let marker = bmux_plugin_sdk::perf_telemetry::PhaseChannel::Latency.marker();
    std::fs::read_to_string(stderr)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once(marker))
        .filter_map(|(_, payload)| serde_json::from_str(payload.trim()).ok())
        .collect()
}

/// [`exercise`], also returning the daemon's latency marks (read after it stopped, so
/// buffered marks were flushed).
async fn exercise_with_marks(
    runtime: bmux_cli::runtime_owner::RuntimeOwner,
    scenario: Scenario,
    resize_at_startup: bool,
) -> Result<(Vec<u64>, Vec<serde_json::Value>)> {
    match scenario {
        Scenario::Echo {
            samples, warmup, ..
        } => ensure!(
            samples > 0 && samples + warmup < 128,
            "workload sample budget exceeded",
        ),
        Scenario::Latency {
            samples, warmup, ..
        } => ensure!(
            samples > 0 && samples + warmup <= 10_000,
            "latency sample budget exceeded",
        ),
        Scenario::HeldKeys { .. } | Scenario::SlowPresenter => {}
    }
    let mut daemon = Daemon::start(scenario).context("stage=daemon-spawn")?;
    let evidence = Arc::new(Mutex::new(SinkEvidence {
        attempts: 0,
        last_identity: None,
        last_rows: Vec::new(),
        last_rejection: None,
    }));
    let result = exercise_attached(
        &runtime,
        &mut daemon,
        Arc::clone(&evidence),
        scenario,
        resize_at_startup,
    )
    .await;
    // Always observe real stop/exit even when the ready/ACK controller failed.
    // A passing run retires the daemon, releasing its fixture root.
    let teardown = if result.is_ok() {
        daemon
            .env
            .retire_spawned(&mut daemon.child)
            .context("stage=daemon-retirement")
    } else {
        daemon.stop()
    };
    if result.is_err() || teardown.is_err() {
        let failure = format!(
            "echo failure: run={:?}; teardown={:?}; fixture={} binary={}\n{}\n{}",
            result.as_ref().err(),
            teardown.as_ref().err(),
            daemon.env.root().display(),
            support::bmux_binary().display(),
            sink_evidence(&evidence),
            daemon.evidence(),
        );
        if teardown.is_err() {
            let killed = daemon.child.kill();
            let reaped = daemon.child.wait();
            eprintln!("echo fallback daemon cleanup: kill={killed:?} wait={reaped:?}");
        }
        // ServerEnv removes evidence on a returned Err (unlike a panic). The child
        // has been stopped/reaped above; intentionally retain only this failed
        // fixture and its ownership metadata for coordinator inspection.
        std::mem::forget(daemon);
        bail!("{failure}");
    }
    let marks = daemon_latency_marks(&daemon.env.root().join("echo-server.stderr"));
    Ok((result?, marks))
}

fn sink_evidence(evidence: &Mutex<SinkEvidence>) -> String {
    evidence.lock().map_or_else(
        |_| "sink evidence poisoned".into(),
        |evidence| {
            format!(
                "sink attempts={} last_identity={:?} rejection={:?} rows={:?}",
                evidence.attempts,
                evidence.last_identity,
                evidence.last_rejection,
                evidence.last_rows
            )
        },
    )
}

async fn exercise_attached(
    runtime: &bmux_cli::runtime_owner::RuntimeOwner,
    daemon: &mut Daemon,
    evidence: Arc<Mutex<SinkEvidence>>,
    scenario: Scenario,
    resize_at_startup: bool,
) -> Result<Vec<u64>> {
    let paste = scenario.paste();
    let keys_file = daemon.env.root().join("echo-workload.keys");
    let paths = daemon.paths();
    let mut config = BmuxConfig::load_isolated_with_paths_and_overrides(
        &paths,
        &ConfigLoadOverrides::default(),
    )?;
    if paste {
        config.behavior.bracketed_paste = false;
    }
    let until = Instant::now() + DEADLINE;
    let mut client = loop {
        ensure!(
            daemon.child.try_wait()?.is_none(),
            "owned daemon exited during readiness"
        );
        match switchy_async::time::timeout(
            support::HANDSHAKE_ATTEMPT,
            bmux_client::BmuxClient::connect_with_paths_and_timeout(
                &paths,
                "native-echo",
                support::HANDSHAKE_ATTEMPT,
            ),
        )
        .await
        {
            Ok(Ok(client)) => break client,
            _ if Instant::now() < until => {
                switchy_async::time::sleep(Duration::from_millis(25)).await
            }
            _ => bail!("owned daemon handshake deadline expired"),
        }
    };
    client
        .require_service_contracts()
        .context("stage=service-contracts")?;
    client.set_request_timeout(support::REQUEST_DEADLINE);
    let readiness =
        bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::client::runtime_readiness(
            &mut client,
        )
        .await
        .context("stage=helper-readiness query")?;
    ensure!(
        readiness.runtime_dir == paths.runtime_dir.to_string_lossy(),
        "stage=helper-readiness runtime mismatch"
    );
    ensure!(
        readiness.execution_ready,
        "stage=helper-readiness unavailable: {:?}",
        readiness.execution_error
    );
    let session = panes::new_session_with_runtime(&mut client, Some("native-echo".into()))
        .await
        .context("stage=session-create transport")?
        .map_err(|error| bmux_error::err!("stage=session-create: {error:?}"))?
        .session_id;
    let echo_pane = match scenario {
        Scenario::Latency { contention, .. } => {
            Some(prepare_contention(&mut client, session, contention).await?)
        }
        _ => None,
    };
    let expected = Arc::new(Mutex::new(Some(Expected {
        text: scenario.ready_marker().into(),
        admitted: Instant::now(),
        trace: None,
    })));
    let (accepted_tx, mut accepted_rx) = switchy_async::sync::mpsc::channel(1);
    let mut sink = RetainedSink {
        expected_session: session,
        viewport_generation: if resize_at_startup { 3 } else { 1 },
        expected: Arc::clone(&expected),
        accepted: accepted_tx,
        retained: None,
        evidence,
    };
    let overlaps = Arc::new(Mutex::new(FrameOverlaps::default()));
    let (handle, mut host) = if scenario.withhold_receipts() {
        // Frames are admitted but never reported shown, as by a window whose frames are
        // still being drawn: the attachment must not wait for them.
        let mut held = std::collections::VecDeque::new();
        NativeAttachHost::channel_with_receipts(80, 24, 1, move |delivery, receipt| {
            sink.accept(delivery)?;
            if held.len() == 64 {
                held.pop_front();
            }
            held.push_back(receipt);
            Ok(())
        })?
    } else if matches!(scenario, Scenario::SlowPresenter) {
        slow_presenter(sink, Arc::clone(&overlaps))?
    } else {
        NativeAttachHost::channel(80, 24, 1, move |delivery| sink.accept(delivery))?
    };
    if resize_at_startup {
        for viewport_generation in [2, 3] {
            handle.try_send(NativeAttachEvent::Resize {
                columns: 80,
                rows: 24,
                viewport_generation,
            })?;
        }
    }
    if paste {
        host.set_clipboard(|request| {
            ensure!(
                matches!(request, bmux_cli::attach::NativeClipboardRequest::ReadText),
                "unexpected clipboard write"
            );
            Ok(Some("a\n".into()))
        });
    }
    host.set_config_paths(paths.clone());
    let reload_paths = paths.clone();
    host.set_config_loader(move || {
        BmuxConfig::load_isolated_with_paths_and_overrides(
            &reload_paths,
            &ConfigLoadOverrides::default(),
        )
    });
    let (committed_tx, committed_rx) = switchy_async::sync::oneshot::channel();
    host.set_attach_committed(move || {
        let _ = committed_tx.send(());
    });
    initialize_native_runtime_state(&config, &paths, runtime)
        .context("stage=native-plugin-initialization")?;
    let controller = async {
        let result = match scenario {
            Scenario::Echo {
                samples,
                warmup,
                paste,
                ..
            } => {
                echo_controller(
                    &handle,
                    &expected,
                    &mut accepted_rx,
                    committed_rx,
                    samples,
                    warmup,
                    paste,
                )
                .await
            }
            Scenario::Latency {
                samples,
                warmup,
                contention,
            } => {
                let stop = std::sync::atomic::AtomicBool::new(false);
                let timed = async {
                    let result = latency_controller(
                        &handle,
                        &expected,
                        &mut accepted_rx,
                        committed_rx,
                        samples,
                        warmup,
                    )
                    .await;
                    stop.store(true, std::sync::atomic::Ordering::Release);
                    result
                };
                match (contention, echo_pane) {
                    (Contention::SlowCommand, Some(pane)) => {
                        let (timed, made) = switchy_async::join!(
                            timed,
                            slow_commands(&paths, session, pane, &stop)
                        );
                        // No early return: detach below must still be requested.
                        made.and_then(|made| {
                            ensure!(made > 0, "stage=slow-command none completed");
                            timed
                        })
                    }
                    _ => timed.await,
                }
            }
            Scenario::SlowPresenter => {
                stream_controller(
                    &handle,
                    &expected,
                    &mut accepted_rx,
                    committed_rx,
                    &overlaps,
                )
                .await
            }
            Scenario::HeldKeys { push_flags } => {
                held_keys_controller(
                    &handle,
                    &expected,
                    &mut accepted_rx,
                    committed_rx,
                    &keys_file,
                    push_flags,
                )
                .await
            }
        };
        // Even a missing ACK must request detach before surfacing the failure.
        let close = handle.try_send(NativeAttachEvent::Close);
        result.and_then(|timings| {
            close.context("stage=detach-admission")?;
            Ok(timings)
        })
    };
    let target = session.to_string();
    let (attached, timings) = switchy_async::time::timeout(Duration::from_secs(60), async {
        switchy_async::join!(
            run_native_with_client(client, &target, config, host),
            controller
        )
    })
    .await
    .context("stage=attach-run/controller/detach overall deadline expired")?;
    let outcome = attached.with_context(|| {
        format!(
            "stage=attach-run controller_error={:?}",
            timings.as_ref().err()
        )
    })?;
    ensure!(
        outcome.exit_reason == AttachExitReason::Detached,
        "unexpected attach exit"
    );
    ensure!(outcome.status_code == 0, "native attach failed");
    timings
}

fn run(samples: usize, warmup: usize) -> Result<Vec<u64>> {
    // Native configuration/plugin state is thread-local. Poll attach and controller
    // together here, never spawn the attach future onto a migrating executor worker.
    let _guard = NATIVE_RUNTIME.lock().unwrap();
    // Native plugin initialization uses process-global registries. These real
    // runtime exercises must not initialize them concurrently in cargo test.
    support::on_owned_runtime(2, |runtime| {
        exercise(
            runtime,
            Scenario::Echo {
                samples,
                warmup,
                paste: false,
                withhold_receipts: false,
            },
            false,
        )
    })
}

/// One raw-echo latency run: admission-to-acceptance times, and every latency mark (this
/// process's and the daemon's) when tracing is on (`BMUX_LATENCY_TRACE`, buffered).
fn run_latency(
    contention: Contention,
    samples: usize,
    warmup: usize,
) -> Result<(Vec<u64>, Vec<serde_json::Value>)> {
    let _guard = NATIVE_RUNTIME.lock().unwrap();
    let (timings, mut marks) = support::on_owned_runtime(2, |runtime| {
        exercise_with_marks(
            runtime,
            Scenario::Latency {
                samples,
                warmup,
                contention,
            },
            false,
        )
    })?;
    marks.extend(bmux_plugin_sdk::perf_telemetry::take_buffered(
        bmux_plugin_sdk::perf_telemetry::PhaseChannel::Latency,
    ));
    Ok((timings, marks))
}

fn env_usize(name: &str, default: usize) -> Result<usize> {
    std::env::var(name).map_or(Ok(default), |value| {
        value
            .parse()
            .with_context(|| format!("{name} must be a count, not {value:?}"))
    })
}

#[test]
fn retained_markers_match_borders_but_not_other_sequences() {
    assert!(contains_exact_marker(
        "│ECHO_READY                    │",
        "ECHO_READY"
    ));
    assert!(contains_exact_marker(
        "│ACK:000001:a                  │",
        "ACK:000001:a"
    ));
    assert!(!contains_exact_marker("ACK:000002:a", "ACK:000001:a"));
    assert!(!contains_exact_marker("ACK:000001:ab", "ACK:000001:a"));
}

#[test]
fn startup_resize_catches_up_before_native_key_echo() -> Result<()> {
    let _guard = NATIVE_RUNTIME.lock().unwrap();
    let samples = support::on_owned_runtime(2, |runtime| {
        exercise(
            runtime,
            Scenario::Echo {
                samples: 2,
                warmup: 0,
                paste: false,
                withhold_receipts: false,
            },
            true,
        )
    })?;
    ensure!(samples.len() == 2, "missing resized echo samples");
    Ok(())
}

#[test]
fn native_clipboard_paste_reaches_pty_without_outer_capture() -> Result<()> {
    let _guard = NATIVE_RUNTIME.lock().unwrap();
    let samples = support::on_owned_runtime(2, |runtime| {
        exercise(
            runtime,
            Scenario::Echo {
                samples: 1,
                warmup: 0,
                paste: true,
                withhold_receipts: false,
            },
            false,
        )
    })?;
    ensure!(samples.len() == 1, "missing clipboard paste ACK");
    Ok(())
}

/// A program that pushed kitty keyboard flags 3 reads held keys as kitty sends them: W and D
/// pressed (text), then D and W released (`CSI u` releases), in order.
#[test]
fn held_keys_reach_a_kitty_keyboard_program_as_presses_and_releases() -> Result<()> {
    let _guard = NATIVE_RUNTIME.lock().unwrap();
    support::on_owned_runtime(2, |runtime| {
        exercise(runtime, Scenario::HeldKeys { push_flags: true }, false)
    })?;
    Ok(())
}

/// A program that never pushed flags reads the same legacy bytes as before: presses only.
#[test]
fn held_keys_reach_a_legacy_program_without_releases() -> Result<()> {
    let _guard = NATIVE_RUNTIME.lock().unwrap();
    support::on_owned_runtime(2, |runtime| {
        exercise(runtime, Scenario::HeldKeys { push_flags: false }, false)
    })?;
    Ok(())
}

/// Keys reach the program, and its echo the presenter, while no frame's output has been
/// reported: delivery to an asynchronous presenter never holds the attachment.
#[test]
fn native_key_echo_reaches_the_presenter_while_receipts_are_outstanding() -> Result<()> {
    let _guard = NATIVE_RUNTIME.lock().unwrap();
    let samples = support::on_owned_runtime(2, |runtime| {
        exercise(
            runtime,
            Scenario::Echo {
                samples: 3,
                warmup: 0,
                paste: false,
                withhold_receipts: true,
            },
            false,
        )
    })?;
    ensure!(samples.len() == 3, "missing echo samples without receipts");
    Ok(())
}

/// A presenter still drawing a frame is not handed the next one: output that arrives
/// meanwhile is drawn once, from the newest state, when the frame is reported shown.
#[test]
fn output_waits_for_a_presenter_still_drawing_the_last_frame() -> Result<()> {
    let _guard = NATIVE_RUNTIME.lock().unwrap();
    let counts = support::on_owned_runtime(2, |runtime| {
        exercise(runtime, Scenario::SlowPresenter, false)
    })?;
    let [frames, overlapping] = counts[..] else {
        bail!("missing presenter counts: {counts:?}");
    };
    println!("slow presenter: frames={frames} overlapping={overlapping}");
    ensure!(frames > 2, "the stream was not drawn as it ran: {frames}");
    // One may slip in: a layout refresh draws its complete frame at once.
    ensure!(
        overlapping <= 1,
        "{overlapping} of {frames} frames were handed to a presenter still drawing"
    );
    Ok(())
}

#[test]
fn native_key_echo_reaches_complete_retained_acceptance() -> Result<()> {
    ensure!(run(4, 0)?.len() == 4, "missing echo samples");
    Ok(())
}

#[test]
#[ignore = "opt-in real-daemon admission-to-retained-output benchmark; no GPU/display"]
fn native_key_input_admission_to_retained_output_acceptance_benchmark() -> Result<()> {
    let mut samples = run(96, 8)?;
    samples.sort_unstable();
    println!(
        "native_key_admission_to_retained_acceptance samples={} p50_ns={} p95_ns={} p99_ns={}",
        samples.len(),
        samples[47],
        samples[91],
        samples[95],
    );
    Ok(())
}

/// A raw-mode program echoes single native keys (no Enter) into accepted retained frames.
#[test]
fn raw_key_echo_reaches_retained_acceptance() -> Result<()> {
    let (samples, _) = run_latency(Contention::Plain, 3, 0)?;
    ensure!(samples.len() == 3, "missing raw echo samples");
    Ok(())
}

/// Keys still echo while another visible pane floods output.
#[test]
fn raw_key_echo_survives_a_flooding_pane() -> Result<()> {
    let (samples, _) = run_latency(Contention::Flood, 2, 0)?;
    ensure!(samples.len() == 2, "missing flood echo samples");
    Ok(())
}

/// Keys still echo while another client keeps the server busy with slow snapshots.
#[test]
fn raw_key_echo_survives_concurrent_slow_commands() -> Result<()> {
    let (samples, _) = run_latency(Contention::SlowCommand, 2, 0)?;
    ensure!(samples.len() == 2, "missing slow-command echo samples");
    Ok(())
}

/// Keystroke latency benchmark: single native keys into a raw-mode echo program, each
/// timed from admission to the accepted retained frame showing its echo; build it with
/// `--release`. `bmux-perf-tools run-benchmark --manifest perf/bterm-key-latency.toml`
/// runs it per scenario with tracing on and reports the per-stage breakdown.
///
/// `BMUX_ECHO_BENCH_SCENARIO` (`plain`, `flood`, `slow-command`), `BMUX_ECHO_BENCH_SAMPLES`
/// (96) and `BMUX_ECHO_BENCH_WARMUP` (8) choose the run; `BMUX_ECHO_BENCH_OUTPUT` names a
/// JSON file for the samples and every latency mark.
#[test]
#[ignore = "opt-in real-daemon keystroke latency benchmark; no GPU/display"]
fn native_key_latency_benchmark() -> Result<()> {
    let scenario = std::env::var("BMUX_ECHO_BENCH_SCENARIO").unwrap_or_else(|_| "plain".to_owned());
    let contention = Contention::parse(&scenario)?;
    let samples = env_usize("BMUX_ECHO_BENCH_SAMPLES", 96)?;
    let warmup = env_usize("BMUX_ECHO_BENCH_WARMUP", 8)?;
    let (timings, marks) = run_latency(contention, samples, warmup)?;
    let mut sorted = timings.clone();
    sorted.sort_unstable();
    let at = |percent: usize| sorted[(sorted.len() * percent).div_ceil(100).max(1) - 1];
    println!(
        "native_key_latency scenario={scenario} samples={} p50_ns={} p95_ns={} p99_ns={} marks={}",
        sorted.len(),
        at(50),
        at(95),
        at(99),
        marks.len(),
    );
    if let Some(output) = std::env::var_os("BMUX_ECHO_BENCH_OUTPUT") {
        std::fs::write(
            output,
            serde_json::to_vec_pretty(&serde_json::json!({
                "scenario": scenario,
                "samples_ns": timings,
                "warmup": warmup,
                "events": marks,
            }))?,
        )?;
    }
    Ok(())
}
