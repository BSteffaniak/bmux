//! The actions on the whole server, which take it to themselves (see [`Kind::exclusive`](crate::profile::Kind::exclusive)): a
//! crash, a power loss and a pane runtime activated beside it; and the final check that
//! nothing is left.

use std::{
    sync::{Arc, atomic::Ordering}, // simulation-safe: the run's own server generation
    time::Duration,
};

use bmux_pane_runtime_plugin::simulation::{Execution, Pane, Panes, Restarted};
use bmux_simvar_tui::Tone;
use sim_support::{
    invariants::checked,
    kernel::{detached, killed_by_fault, live_threads, running_in, running_process},
};
use switchy_pty::simulator::{self, ProcessState};

use super::{
    Shared, draw, event,
    ledger::{Opened, State, Witness},
};
use crate::{invariants::Invariant, telemetry::Board};

/// The drivers paused for an exclusive action (see [`Shared::pause`]): they start nothing new
/// until it is resumed or dropped, and no other exclusive action begins until it is dropped.
struct Paused<'a> {
    shared: &'a Shared,
    resumed: bool,
    _one_at_a_time: switchy_async::sync::MutexGuard<'a, ()>,
}

impl Paused<'_> {
    /// Wait until no action is under way (each ends, or is cancelled by a crash).
    async fn drained(&self) {
        while self.shared.lock().busy > 0 {
            switchy_async::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Let drivers start actions again (with `state`, the shared state, locked), while this
    /// exclusive action goes on checking what it did.
    const fn resume(&mut self, state: &mut State) {
        state.paused = false;
        self.resumed = true;
    }
}

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        if !self.resumed {
            self.shared.lock().paused = false;
        }
    }
}

// Each locked section is a deliberate unit (see the workload's other `impl Shared`).
#[allow(clippy::significant_drop_tightening)]
impl Shared {
    /// Pause the drivers for an exclusive action (see [`Kind::exclusive`](crate::profile::Kind::exclusive)), one at a time, if
    /// `wanted` (given the state) says there is anything for it to do. Returns the pause, which
    /// lets drivers go on when dropped (or [`Paused::resume`]d), and the server's panes.
    async fn pause(&self, wanted: impl FnOnce(&State) -> bool) -> Option<(Paused<'_>, Arc<Panes>)> {
        let one_at_a_time = self.exclusive.lock().await;
        let mut state = self.lock();
        if !wanted(&state) {
            return None;
        }
        state.paused = true;
        let panes = Arc::clone(&state.panes);
        drop(state);
        let paused = Paused {
            shared: self,
            resumed: false,
            _one_at_a_time: one_at_a_time,
        };
        Some((paused, panes))
    }

    /// Activate a second pane runtime on the server's runtime directory while the server runs
    /// (as a command run in a client does), checking invariant 12: it kills nothing the server
    /// runs. Drivers pause meanwhile, so no close or restart of theirs kills a program.
    pub(super) async fn bystander(&self, driver: u64) {
        let Some((paused, panes)) = self.pause(|state| !state.open.is_empty()).await else {
            return;
        };
        paused.drained().await;
        let message = format!("d{driver}: a command activated the pane runtime beside the server");
        event("bystander", message, Tone::Info);
        // The programs of the server's live panes.
        let programs: Vec<u64> = self
            .lock()
            .open
            .keys()
            .filter_map(|pane| panes.program_serial(*pane))
            .filter(|serial| running_process(*serial).is_some())
            .collect();
        let before = simulator::signal_log().len();
        let bystander = super::server(&self.profile, &self.records);
        bystander.shut_down();
        drop(bystander);
        // 12. It killed none of them (the kill fault aside).
        checked(Invariant::BystanderHarmless);
        let killed: Vec<u64> = simulator::signal_log()
            .get(before..)
            .unwrap_or_default()
            .iter()
            .filter(|record| {
                record.signal == switchy_pty::Signal::Kill
                    && !record.by_fault
                    && programs.contains(&record.serial)
            })
            .map(|record| record.serial)
            .collect();
        if !killed.is_empty() {
            self.violated(
                Invariant::BystanderHarmless,
                format!(
                    "a pane runtime activated beside the running server killed its panes' \
                 programs {killed:?}"
                ),
            );
        }
        drop(paused);
    }

    /// Close every terminal the dead server still held, as the operating system does, whatever
    /// its threads' unwinding dropped: a thread killed inside a destructor (releasing a lock, say)
    /// unwinds from it, and Rust then leaks the value its function was returning
    /// (rust-lang/rust#47949), such as a pane's waiter work taken from its slot. The outsiders'
    /// terminals are theirs (and after a power loss, nothing is).
    fn close_dead_terminals(&self, power_loss: bool) {
        let witnesses: Vec<String> = if power_loss {
            Vec::new()
        } else {
            self.lock()
                .witnesses
                .iter()
                .map(|w| w.terminal.clone())
                .collect()
        };
        let held: Vec<String> = simulator::snapshot()
            .terminals
            .into_iter()
            .filter(|t| t.master_handles > 0 && !witnesses.contains(&t.name))
            .map(|t| t.name)
            .collect();
        simulator::close_masters(&held);
    }

    /// Crash the server, start processes it never owned, then start a new server on the same
    /// runtime directory, checking invariant 6.
    pub(super) async fn crash(&self, driver: u64, power_loss: bool) {
        let Some((mut paused, panes)) = self
            .pause(|state| !state.open.is_empty() || state.opening != 0)
            .await
        else {
            return;
        };
        if power_loss {
            event("power", format!("d{driver}: the power failed"), Tone::Warn);
        } else {
            event(
                "crash",
                format!("d{driver}: the server crashed"),
                Tone::Warn,
            );
        }
        // The drivers' work under way stops with the server.
        self.generation.fetch_add(1, Ordering::SeqCst);
        paused.drained().await;
        // Die: every task and thread of the server stops where it is.
        panes.crash();
        drop(panes);
        self.close_dead_terminals(power_loss);
        let filesystem = switchy_fs::simulator::current_filesystem();
        if power_loss {
            // Every process dies, and the disk keeps what was made durable and a random part
            // of the rest.
            simulator::kill_all();
            self.lock().witnesses.clear();
            filesystem.crash(&switchy_fs::simulator::CrashPolicy::power_loss());
        } else {
            // The dead server's open files close; what it wrote stays.
            filesystem.crash(&switchy_fs::simulator::CrashPolicy::process_crash());
        }
        // Everything running now that no outsider started belongs to the dead server.
        // (So do the daemons panes' programs detached, by design.)
        let outsiders = self.outsiders();
        let owned: Vec<u64> = simulator::snapshot()
            .processes
            .iter()
            .filter(|p| p.state == ProcessState::Running && !outsiders.contains(&p.serial))
            .map(|p| p.session_serial)
            .collect();
        // Processes started while the crashed sessions linger (their ids may be reused).
        let witnesses = start_witnesses();
        let fresh = Arc::new(super::server(&self.profile, &self.records));
        // Restored as it activates, before it serves anything.
        let restored = self.resurrect(&fresh).await;
        let outside: Vec<u64> = {
            let mut state = self.lock();
            for pane in state.open.keys() {
                Board::closed(&format!("{pane:?}"));
            }
            state.open.clear();
            for (pane, opened) in restored {
                // A new incarnation of the pane: its exits so far were the old one's.
                state.exits.remove(&pane);
                state.order.push(pane);
                state.open.insert(pane, opened);
            }
            state.opening = 0;
            state.panes = fresh;
            paused.resume(&mut state);
            state.stats.crashed += 1;
            state.witnesses.extend(witnesses);
            state.witnesses.iter().map(|w| w.serial).collect()
        };
        // 6. Nothing the crashed server owned runs; everything else does.
        checked(Invariant::CrashSessionsEnd);
        // (Programs the dead server's closed terminals hung up on take a moment to end.)
        let ended = self.settle(|| running_in(&owned).is_empty()).await;
        let survivors = running_in(&owned);
        if !ended {
            self.violated(
                Invariant::CrashSessionsEnd,
                format!("the crashed server's sessions still run {survivors:?} after recovery"),
            );
        }
        let running: Vec<u64> = simulator::snapshot()
            .processes
            .iter()
            .filter(|p| p.state == ProcessState::Running)
            .map(|p| p.serial)
            .collect();
        for serial in outside {
            if !running.contains(&serial) && !killed_by_fault(serial) {
                self.violated(
                    Invariant::CrashSessionsEnd,
                    format!("recovery ended process serial {serial} it never owned"),
                );
            }
        }
        self.check_orphaned_executions().await;
    }

    /// Persist the server's panes, as the snapshot orchestration does from time to time.
    pub(super) fn persist(&self, driver: u64) {
        let panes = Arc::clone(&self.lock().panes);
        match panes.persist(&self.snapshot) {
            Ok(persisted) => {
                event(
                    "snapshot",
                    format!("d{driver}: the server persisted {} panes", persisted.len()),
                    Tone::Info,
                );
                self.lock().persisted = Some(vec![persisted]);
            }
            // A failing disk may keep it from being written: then the last one stands. Or the
            // write failed after replacing the last one (its directory's sync, say): then
            // either may stand, a power loss deciding which.
            Err(failed) => {
                event(
                    "snapshot",
                    format!("d{driver}: persisting failed: {}", failed.error),
                    Tone::Info,
                );
                if let Some(attempted) = failed.attempted {
                    let mut state = self.lock();
                    // Before any snapshot, there was none: restoring then restores nothing.
                    let candidates = state.persisted.get_or_insert_with(|| vec![Vec::new()]);
                    if !candidates.contains(&attempted) {
                        candidates.push(attempted);
                    }
                }
            }
        }
    }

    /// Check invariant 19 on what a resurrection restored (`got`) and skipped, against what
    /// the snapshots the disk may hold recorded (`candidates`), the shells the workload opened
    /// and the executions it launched: it must have restored one of them.
    fn check_restored(
        &self,
        candidates: &[Vec<Pane>],
        got: &[Pane],
        skipped: &[String],
        shells: &[Pane],
        executions: &[Pane],
    ) {
        let problems: Vec<Vec<String>> = candidates
            .iter()
            .map(|persisted| restore_problems(persisted, got, skipped, shells, executions))
            .collect();
        if !problems.iter().any(Vec::is_empty)
            && let Some(problems) = problems.last()
        {
            for problem in problems {
                self.violated(Invariant::Resurrection, problem);
            }
        }
        // Executions' panes the workload knows of are never restored.
        if let Some(pane) = got.iter().find(|pane| executions.contains(pane)) {
            self.violated(
                Invariant::Resurrection,
                format!("an execution's pane {pane:?} was restored"),
            );
        }
    }

    /// After a crash, have the new server `panes` restore the panes the last snapshot recorded,
    /// checking invariant 19; returns those running, to be taken on as open panes.
    async fn resurrect(&self, panes: &Panes) -> Vec<(Pane, Opened)> {
        let (persisted, executions, shells) = {
            let state = self.lock();
            let executions: Vec<Pane> = state
                .executions
                .values()
                .filter_map(|launch| launch.execution.as_ref().map(Execution::pane))
                .collect();
            (state.persisted.clone(), executions, state.order.clone())
        };
        let Some(candidates) = persisted else {
            return Vec::new();
        };
        // 19. A crashed server's successor restores the panes the last snapshot recorded, but
        // for program executions' (whose process authority died with the server: never
        // replayed), never a shell's. (A failing disk may keep it from reading the snapshot.)
        checked(Invariant::Resurrection);
        let (restored, skipped) = match panes.resurrect(&self.snapshot).await {
            Ok(resurrected) => resurrected,
            Err(problem) => {
                if self.profile.faults.file == 0 {
                    self.violated(
                        Invariant::Resurrection,
                        format!("restoring the last snapshot failed: {problem}"),
                    );
                }
                return Vec::new();
            }
        };
        let got: Vec<Pane> = restored.iter().map(|(pane, _)| *pane).collect();
        self.check_restored(&candidates, &got, &skipped, &shells, &executions);
        event(
            "resurrect",
            format!(
                "the new server restored {} panes, not {} executions'",
                restored.len(),
                skipped.len()
            ),
            Tone::Info,
        );
        let mut running = Vec::new();
        for (pane, started) in restored {
            let pid = match started {
                Restarted::Running(pid) => pid,
                // Its program failed to start (a fault): the pane says so; close it.
                Restarted::Failed => {
                    let _ = panes.close(pane).await;
                    continue;
                }
                // Recorded and restored, yet the new server does not have it.
                Restarted::Gone => {
                    self.violated(
                        Invariant::Resurrection,
                        format!("the snapshot's pane {pane:?} is not on the restored server"),
                    );
                    continue;
                }
            };
            let serial = panes
                .program_serial(pane)
                .or_else(|| simulator::serial_of(pid))
                .unwrap_or(0);
            running.push((
                pane,
                Opened {
                    pid,
                    serial,
                    terminal: super::panes::terminal_by_serial(serial),
                    typed: Vec::new(),
                    programs: 1,
                    restarting: false,
                    resizes: 0,
                    touched: 0,
                },
            ));
        }
        running
    }

    /// The serials of running processes no server owns: those outsiders started, the daemons
    /// panes' programs detached (by design), and the jobs the runtime released (left running
    /// with `sweep_on_exit` off once their pane's terminal reached end of file, as documented).
    fn outsiders(&self) -> Vec<u64> {
        let (mut outsiders, panes) = {
            let state = self.lock();
            let witnesses: Vec<u64> = state.witnesses.iter().map(|w| w.serial).collect();
            (witnesses, Arc::clone(&state.panes))
        };
        // Not under the state's lock: the record's own lock is a switch point.
        let released = panes.released_sessions();
        outsiders.extend(detached());
        outsiders.extend(
            simulator::snapshot()
                .processes
                .iter()
                .filter(|p| released.contains(&p.session_serial))
                .map(|p| p.serial),
        );
        outsiders
    }

    /// Invariant 9: with every pane closed, nothing the runtime had is left: no terminal's
    /// master side open, no process running but those started outside it, no session record.
    pub(super) async fn check_nothing_leaks(&self) {
        checked(Invariant::NothingLeft);
        let outsiders = self.outsiders();
        let strays = || -> Vec<String> {
            simulator::snapshot()
                .processes
                .into_iter()
                .filter(|p| p.state == ProcessState::Running && !outsiders.contains(&p.serial))
                .map(|p| format!("{} ({})", p.pid, p.program))
                .collect()
        };
        // Processes a close or a crash ended may take a moment to exit.
        if !self.settle(|| strays().is_empty()).await {
            self.violated(
                Invariant::NothingLeft,
                format!("processes still run with every pane closed: {:?}", strays()),
            );
        }
        let outsider_terminals: Vec<String> = self
            .lock()
            .witnesses
            .iter()
            .map(|w| w.terminal.clone())
            .collect();
        let open = || -> Vec<String> {
            simulator::snapshot()
                .terminals
                .into_iter()
                // The outsiders' own terminals stay open until the run ends.
                .filter(|t| t.master_handles > 0 && !outsider_terminals.contains(&t.name))
                .map(|t| format!("{} ({} master handles)", t.name, t.master_handles))
                .collect()
        };
        if !self.settle(|| open().is_empty()).await {
            self.violated(
                Invariant::NothingLeft,
                format!(
                    "terminals' master sides still open with every pane closed: {:?} (threads: \
                 {:?})",
                    open(),
                    live_threads()
                ),
            );
        }
        let records: Vec<String> = switchy_fs::sync::read_dir_sorted(&self.records)
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        if !records.is_empty() && self.profile.faults.file == 0 {
            self.violated(
                Invariant::NothingLeft,
                format!("session records left with every pane closed: {records:?}"),
            );
        }
    }
}

/// Start processes outside the pane runtime, each on a terminal of its own (as a crashed
/// server's sessions linger, so their ids may be reused).
fn start_witnesses() -> Vec<Witness> {
    let mut witnesses = Vec::new();
    for _ in 0..=draw(2) {
        let Ok(pair) = switchy_pty::PtyPair::open(switchy_pty::PtySize::new(80, 24)) else {
            continue;
        };
        let Ok(child) = pair
            .slave
            .spawn(switchy_pty::SpawnCommand::new("sleep").arg("3600000"))
        else {
            continue;
        };
        let terminal = simulator::process_io(child.id())
            .and_then(|io| io.terminal)
            .unwrap_or_default();
        if let Some(serial) = simulator::serial_of(child.id()) {
            witnesses.push(Witness {
                serial,
                terminal,
                _child: child,
                _pair: pair,
            });
        }
    }
    witnesses
}

/// How a resurrection that restored `got` and skipped `skipped` departs from restoring the
/// snapshot that recorded `persisted`, given the shells the workload opened and the executions
/// it launched (invariant 19): nothing when it restored that snapshot.
fn restore_problems(
    persisted: &[Pane],
    got: &[Pane],
    skipped: &[String],
    shells: &[Pane],
    executions: &[Pane],
) -> Vec<String> {
    let mut problems = Vec::new();
    for id in skipped {
        let shell = shells.iter().any(|pane| pane.has_id(id))
            && !executions.iter().any(|pane| pane.has_id(id));
        if shell || !persisted.iter().any(|pane| pane.has_id(id)) {
            problems.push(format!(
                "restoring the last snapshot skipped pane {id}, not an execution's"
            ));
        }
    }
    let expected: Vec<Pane> = persisted
        .iter()
        .filter(|pane| !skipped.iter().any(|id| pane.has_id(id)))
        .copied()
        .collect();
    if got != expected.as_slice() {
        problems.push(format!(
            "the snapshot recorded panes {persisted:?} (executions' {skipped:?}), but {got:?} \
             were restored"
        ));
    }
    problems
}
