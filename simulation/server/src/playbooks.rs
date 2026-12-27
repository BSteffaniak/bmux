//! A client that has the server run playbooks, and the bmux program that plays them.

use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    pin::pin,
    time::Duration,
};

use bmux_playbook::{
    managed::{ManagedRun, OWNER_ENV, OWNER_STDIN, OwnerGone},
    parser,
};
use bmux_playbook_plugin_api::{
    playbook_commands, playbook_state,
    playbook_types::{Attempt, Preparation},
};
use sim_support::invariants::checked;
use switchy_async::runtime::Runtime;
use switchy_fs::sync as fs;
use switchy_pty::simulator::Process;
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};
use switchy_uuid::Uuid;

use crate::{
    Connected, Invariant, Machine, connect,
    host::SETTLE,
    one_in_of,
    panes::{Lost, lost},
};

/// The program that plays them, which the client names.
const PROGRAM: &str = "/usr/bin/bmux";
/// The part of it that learns when its owner is gone.
pub const WATCH: &str = "bmux-watch";
/// Where the client keeps its playbooks, and the server what it runs.
const KEPT: &str = "/state/playbooks";
/// Longer than a server waits for a program that hangs.
const HANGS_FOR: Duration = Duration::from_mins(1);
const PROTOCOL: &[u8] = b"bmux-playbook-worker-v1";

/// A number below `bound` for playbooks, drawn apart from the rest of the workload.
fn draw(bound: u64) -> u64 {
    crate::draw_from("server_playbooks", bound)
}

fn one_in(n: u64) -> bool {
    one_in_of("server_playbooks", n)
}

fn text(error: impl std::fmt::Display) -> String {
    format!("{error:#}")
}

/// What becomes of the program that is to play an attempt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Fate {
    /// It plays, and does what it is told.
    #[default]
    Plays,
    /// It is a bmux that knows no managed runs.
    Old,
    /// It does not answer whether it knows them, for a minute.
    Silent,
    /// It ends while it plays, without a word.
    Dies,
    /// It hangs for a minute while it plays.
    Hangs,
}

impl Fate {
    fn drawn() -> Self {
        match draw(16) {
            0 => Self::Old,
            1 => Self::Silent,
            2 => Self::Dies,
            3 => Self::Hangs,
            _ => Self::Plays,
        }
    }

    /// Whether nothing tells the server that the program cleaned up.
    const fn leaves_a_mess(self) -> bool {
        matches!(self, Self::Dies | Self::Hangs)
    }
}

/// The playbooks of a machine's client, and the programs that play them.
#[derive(Default)]
pub struct Playbooks {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// By attempt; one that is missing [`Fate::Plays`].
    fates: BTreeMap<u64, Fate>,
    /// How many actions of an attempt were played.
    played: BTreeMap<u64, u64>,
    /// How many programs run.
    running: u64,
    /// The runs whose owners are watched, by the program that watches.
    owners: BTreeMap<String, OwnerGone>,
    /// [`Machine::downs`] of the servers that have an attempt that was never cleaned up.
    messes: Vec<u64>,
}

/// A program that runs.
struct Running<'a>(&'a Playbooks);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.state().running -= 1;
    }
}

impl Playbooks {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn runs(&self) -> Running<'_> {
        self.state().running += 1;
        Running(self)
    }

    fn played(&self, attempt: u64) -> u64 {
        self.state().played.get(&attempt).copied().unwrap_or(0)
    }

    /// Whether the server that went down as the `downs`th may say that it could not clean up.
    pub fn may_leave_a_mess(&self, downs: u64) -> bool {
        self.state().messes.contains(&downs)
    }

    /// Whether every program ends by itself now that its server is gone.
    async fn end(&self) -> bool {
        let deadline = switchy_time::Instant::now() + SETTLE;
        while self.state().running > 0 {
            if deadline.remaining().is_zero() {
                return false;
            }
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
        true
    }
}

/// `bmux playbook run`, as a managed run's owner starts it: it plays through the real control
/// channel, and each action takes a moment and does nothing else.
pub fn bmux(process: &mut Process, playbooks: &Playbooks) -> i32 {
    let _running = playbooks.runs();
    let played = play(process, playbooks);
    match played {
        Ok(()) => 0,
        Err(error) => {
            let _ = process.write_fd(2, error.as_bytes());
            1
        }
    }
}

/// Wait for the end of the owner of the attempt that is the first argument.
pub fn watch(process: &mut Process, playbooks: &Playbooks) -> i32 {
    let _running = playbooks.runs();
    let watched = process.args().get(1).cloned().unwrap_or_default();
    let owner = playbooks.state().owners.get(&watched).cloned();
    let mut unused = [0; 64];
    while process.read(&mut unused).is_ok_and(|read| read > 0) {}
    if let Some(owner) = owner {
        owner.set();
    }
    0
}

fn play(process: &mut Process, playbooks: &Playbooks) -> Result<(), String> {
    let variable = |name: &str| {
        process
            .env(name)
            .map(ToOwned::to_owned)
            .ok_or_else(|| format!("no {name}"))
    };
    let attempt = variable("BMUX_PLAYBOOK_MANAGED_GENERATION")?
        .parse()
        .map_err(text)?;
    let fate = playbooks.state().fates.get(&attempt).copied();
    let fate = fate.unwrap_or_default();
    if let Ok(probe) = variable("BMUX_PLAYBOOK_PROTOCOL_PROBE") {
        process.sleep(Duration::from_millis(draw(100)));
        return match fate {
            Fate::Old => Err("no such file".to_owned()),
            Fate::Silent => {
                process.sleep(HANGS_FOR);
                Err("it hung".to_owned())
            }
            Fate::Plays | Fate::Dies | Fate::Hangs => fs::write(probe, PROTOCOL).map_err(text),
        };
    }
    let root = PathBuf::from(variable("BMUX_PLAYBOOK_MANAGED_ROOT")?);
    let allowed = PathBuf::from(variable("BMUX_PLAYBOOK_ALLOWED_ROOT")?);
    let source = PathBuf::from(process.args().get(3).ok_or("no playbook")?);

    // From here on as the engine does.
    let runtime = Runtime::new();
    let runtime_dir = variable("BMUX_PLAYBOOK_MANAGED_RUNTIME_DIR")?;
    let owner = OwnerGone::default();
    if variable(OWNER_ENV).is_ok_and(|stream| stream == OWNER_STDIN) {
        // Another process of the program, as a process here has one thread.
        let watched = attempt.to_string();
        playbooks
            .state()
            .owners
            .insert(watched.clone(), owner.clone());
        process.spawn(&[WATCH, &watched], false).map_err(text)?;
    }
    let mut control =
        ManagedRun::new(root, Some(runtime_dir.into()), attempt, owner).map_err(text)?;
    control
        .publish("starting", 0, None, false, None)
        .map_err(text)?;
    let playbook = parser::parse_file_scoped(&source, Some(&allowed)).map_err(text)?;
    let count = playbook.steps.len();
    let session = Some(Uuid::new_v4());
    let ends_at = usize::try_from(draw(count as u64)).unwrap_or(0);
    let mut stopped = None;
    for (number, step) in playbook.steps.iter().enumerate() {
        control.action(step.action.name(), count);
        control
            .publish("running", number, session, false, None)
            .map_err(text)?;
        if let Err(error) = until(process, &runtime, control.permission()) {
            stopped = Some(text(error));
            break;
        }
        if number == ends_at {
            match fate {
                Fate::Dies => return Err("it broke".to_owned()),
                Fate::Hangs => {
                    process.sleep(HANGS_FOR);
                    return Err("it hung".to_owned());
                }
                Fate::Plays | Fate::Old | Fate::Silent => {}
            }
        }
        *playbooks.state().played.entry(attempt).or_default() += 1;
        process.sleep(Duration::from_millis(draw(40)));
    }
    let stopped = stopped.as_deref();
    control
        .publish("script-complete", count, session, false, stopped)
        .map_err(text)?;
    if stopped.is_none() {
        until(process, &runtime, control.hold()).map_err(text)?;
    }
    control
        .publish("stopping", count, session, false, stopped)
        .map_err(text)?;
    process.sleep(Duration::from_millis(draw(100)));
    control
        .publish("settled", count, session, true, stopped)
        .map_err(text)
}

/// What comes of `future`, or the end of the process when it is killed meanwhile.
fn until<T>(process: &mut Process, runtime: &Runtime, future: impl Future<Output = T>) -> T {
    runtime.block_on(async {
        let mut future = pin!(future);
        loop {
            let moment = Duration::from_millis(20);
            if let Ok(done) = switchy_async::time::timeout(moment, &mut future).await {
                return done;
            }
            // A killed process ends here.
            process.signals();
        }
    })
}

/// Install the program.
///
/// # Errors
///
/// * If its files cannot be made
pub fn install() -> std::io::Result<()> {
    fs::create_dir_all("/usr/bin")?;
    fs::write(PROGRAM, "the program")?;
    fs::create_dir_all(KEPT)?;
    for directory in ["/usr/bin", "/usr", KEPT, "/state", "/"] {
        fs::sync_directory(directory)?;
    }
    Ok(())
}

/// End every program, as a power cut does.
pub async fn lose_power(machine: &Machine) {
    switchy_pty::simulator::kill_all();
    checked(Invariant::Played);
    if !machine.playbooks.end().await {
        machine.fail(Invariant::Played, "a program outlived a power cut");
    }
}

/// Whether the programs of servers that are gone are gone too: invariant 13.
pub async fn check_gone(machine: &Machine) {
    checked(Invariant::Played);
    if !machine.playbooks.end().await {
        machine.fail(
            Invariant::Played,
            format!(
                "a program still plays for a server that is gone: {:#?}",
                switchy_pty::simulator::snapshot().processes
            ),
        );
        switchy_pty::simulator::kill_all();
    }
}

/// One client that has `count` playbooks run.
pub async fn client(machine: Arc<Machine>, count: u64) {
    let mut connection: Option<Connected> = None;
    let mut number = 0;
    while number < count {
        let mut current = match connection.take() {
            Some(current) => current,
            None => match connect(&machine, "player").await {
                Some(connected) => connected,
                None => return,
            },
        };
        match run(&machine, &mut current, number).await {
            Ok(()) => connection = Some(current),
            Err(Lost::Server) => {}
            Err(Lost::Violated) => return,
        }
        number += 1;
    }
}

/// An attempt the client looks at.
struct Watched {
    attempt: u64,
    fate: Fate,
    actions: u64,
}

fn wrong(machine: &Machine, current: &Connected, what: impl std::fmt::Debug) -> Lost {
    lost(machine, Invariant::Played, current, "a playbook", what)
}

fn answered<R: std::fmt::Debug, E: std::fmt::Debug>(
    machine: &Machine,
    current: &Connected,
    what: &str,
    answer: Result<Result<Attempt, R>, E>,
) -> Result<Attempt, Lost> {
    match answer {
        Ok(Ok(attempt)) => Ok(attempt),
        Ok(Err(refused)) => Err(lost(machine, Invariant::Played, current, what, refused)),
        Err(error) => Err(lost(machine, Invariant::Played, current, what, error)),
    }
}

impl Watched {
    /// Look at it until `enough`.
    async fn until(
        &self,
        machine: &Machine,
        current: &mut Connected,
        what: &str,
        enough: impl Fn(&Attempt) -> bool,
    ) -> Result<Attempt, Lost> {
        let deadline = switchy_time::Instant::now() + SETTLE;
        loop {
            let answer = playbook_state::client::status(&mut current.client, self.attempt).await;
            let seen = answered(machine, current, "looking at a playbook", answer)?;
            if seen.phase == "cleanup-failed" && !self.fate.leaves_a_mess() {
                return Err(wrong(machine, current, (self.fate, seen)));
            }
            if seen.cleanup_acknowledged && switchy_fs::exists(&seen.runtime_dir) {
                return Err(wrong(machine, current, ("its directory is left", seen)));
            }
            if enough(&seen) {
                return Ok(seen);
            }
            if deadline.remaining().is_zero() {
                return Err(wrong(machine, current, (what, self.fate, seen)));
            }
            switchy_async::time::sleep(Duration::from_millis(1 + draw(40))).await;
        }
    }

    /// Whether as many actions were played as were allowed one by one, and not one more.
    async fn steps(&self, machine: &Machine, current: &mut Connected) -> Result<(), Lost> {
        for allowed in 1..=1 + draw(self.actions) {
            let answer =
                playbook_commands::client::next_step(&mut current.client, self.attempt).await;
            answered(machine, current, "stepping a playbook", answer)?;
            let deadline = switchy_time::Instant::now() + SETTLE;
            while machine.playbooks.played(self.attempt) < allowed {
                if deadline.remaining().is_zero() {
                    return Err(wrong(machine, current, "a step was never played"));
                }
                if !machine.unbroken_since(current.downs) {
                    return Err(Lost::Server);
                }
                switchy_async::time::sleep(Duration::from_millis(10)).await;
            }
            switchy_async::time::sleep(Duration::from_millis(draw(200))).await;
            let played = machine.playbooks.played(self.attempt);
            if played != allowed {
                let what = format!("{played} actions were played, and {allowed} allowed");
                return Err(wrong(machine, current, what));
            }
        }
        Ok(())
    }

    /// Have it play, and stop it.
    async fn plays(
        &self,
        machine: &Machine,
        current: &mut Connected,
        paused: bool,
    ) -> Result<Attempt, Lost> {
        let started = |seen: &Attempt| !matches!(seen.phase.as_str(), "probing" | "starting");
        let seen = self.until(machine, current, "starting", started).await?;
        if matches!(self.fate, Fate::Old | Fate::Silent) {
            if seen.phase != "failed" && seen.phase != "stopping" {
                return Err(wrong(machine, current, (self.fate, seen)));
            }
            let failed = |seen: &Attempt| seen.phase == "failed" && seen.cleanup_acknowledged;
            return self.until(machine, current, "failing", failed).await;
        }
        if paused {
            if self.fate == Fate::Plays {
                self.steps(machine, current).await?;
            }
            let answer =
                playbook_commands::client::resume_script(&mut current.client, self.attempt).await;
            answered(machine, current, "resuming a playbook", answer)?;
        }
        if self.fate == Fate::Plays && one_in(2) {
            let complete = |seen: &Attempt| seen.phase == "script-complete";
            self.until(machine, current, "playing", complete).await?;
            if machine.playbooks.played(self.attempt) != self.actions {
                return Err(wrong(machine, current, "it did not play every action"));
            }
        } else {
            switchy_async::time::sleep(Duration::from_millis(draw(200))).await;
        }
        let answer = playbook_commands::client::stop(&mut current.client, self.attempt).await;
        answered(machine, current, "stopping a playbook", answer)?;
        let messy = self.fate.leaves_a_mess();
        // One that was to break may have been stopped before.
        let ended = |seen: &Attempt| {
            (seen.phase == "settled" && seen.cleanup_acknowledged)
                || (messy && seen.phase == "cleanup-failed")
        };
        self.until(machine, current, "ending", ended).await
    }
}

/// Write a playbook, and have the server run it: invariant 13.
async fn run(machine: &Machine, current: &mut Connected, number: u64) -> Result<(), Lost> {
    checked(Invariant::Played);
    let actions = 1 + draw(4);
    let source = Path::new(KEPT).join(format!("{number}.playbook"));
    let script: String = (0..actions).map(|_| "new-session\n").collect();
    let approved = fs::write(&source, script)
        .map_err(text)
        .and_then(|()| parser::source_closure_sha256(&source, Path::new(KEPT)).map_err(text));
    let approved = match approved {
        Ok(approved) => approved,
        Err(error) => {
            machine.fail(Invariant::Played, format!("writing a playbook: {error}"));
            return Err(Lost::Violated);
        }
    };
    let preparation = Preparation {
        request_id: Uuid::new_v4().to_string(),
        source: source.display().to_string(),
        allowed_root: KEPT.to_owned(),
        executable: PROGRAM.to_owned(),
        attempts_root: KEPT.to_owned(),
        trusted_executable_input: true,
        expected_closure_sha256: approved,
        playback_speed: String::new(),
    };
    let answer = playbook_commands::client::prepare(&mut current.client, preparation.clone()).await;
    let prepared = answered(machine, current, "preparing a playbook", answer)?;
    if one_in(3) {
        // As a client does that never heard the answer.
        let answer = playbook_commands::client::prepare(&mut current.client, preparation).await;
        let again = answered(machine, current, "preparing it again", answer)?;
        if again.generation != prepared.generation {
            return Err(wrong(machine, current, "one request made two attempts"));
        }
    }
    let mut watched = Watched {
        attempt: prepared.generation,
        fate: Fate::drawn(),
        actions,
    };
    {
        let mut state = machine.playbooks.state();
        state.fates.insert(watched.attempt, watched.fate);
        if watched.fate.leaves_a_mess() {
            state.messes.push(current.downs);
        }
    }
    let paused = one_in(2);
    if paused {
        let answer =
            playbook_commands::client::pause_script(&mut current.client, watched.attempt).await;
        answered(machine, current, "pausing a playbook", answer)?;
    }
    let answer = playbook_commands::client::start(&mut current.client, watched.attempt).await;
    answered(machine, current, "starting a playbook", answer)?;
    let ended = watched.plays(machine, current, paused).await?;
    let again = playbook_commands::client::restart(&mut current.client, watched.attempt).await;
    if !ended.cleanup_acknowledged {
        return match again {
            Ok(Err(_refused)) => Ok(()),
            other => Err(wrong(
                machine,
                current,
                ("restarted what was not cleaned up", other),
            )),
        };
    }
    let again = answered(machine, current, "restarting a playbook", again)?;
    // The program is the same, and this time it plays.
    watched.attempt = again.generation;
    watched.fate = Fate::Plays;
    watched.plays(machine, current, false).await.map(drop)
}
