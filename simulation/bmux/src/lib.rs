//! Deterministic simulation testing for all of bmux, as people run it.
//!
//! Each simvar run has one to three machines, each with its own disk, processes and place on the
//! network, where someone at each, all at once, runs the real `bmux` program: every command goes through its real entry point
//! (`bmux_cli::program::main`), in a simulated process with arguments, an environment, standard
//! streams and process-wide state of its own. `bmux server start` starts the server as another
//! such process, as it does on a real machine. The seed decides every interleaving, fault and
//! delay.
//!
//! Invariants checked:
//!
//! 1. A command does what it was asked, says so, and exits with 0.
//! 2. A server that was started runs until it is asked to stop.
//! 3. A server that was stopped is gone, with everything it ran, and another one can start.
//! 4. The tabs a server lists are those people created and did not kill, also after a restart.
//!    A crash may undo what changed in its last seconds. A session has the workspaces and tabs
//!    people made in it, by name and by id, and ends with all of them and none of another's.
//! 5. What someone types into an attached tab reaches its shell, and the screen shows the
//!    answer; attaching again shows what was there. Nothing is left of what was drawn before.
//! 6. An attached `bmux` ends when it is detached or its window is closed, and leaves the
//!    terminal as it found it. The server then counts it as attached no more.
//! 7. Someone paired with a host reaches its tabs from another machine, as if there.
//! 8. A host serves nobody it revoked, and a cluster no machine that left it.
//! 9. Someone attached from another machine goes on after broken links, failed relays, and a
//!    server or machine that went down and came back, without doing anything about it. What they
//!    type reaches the shell at most once, in order, and all of it does if the network fails for
//!    a few seconds only.
//! 10. Machines that joined are one cluster: each lists the same members and workspaces, and what
//!     someone types into a workspace at any of them reaches its shell, on whichever it runs.
//! 11. Every simulated thread ends with the run.
//! 12. What someone copies from a tab is on the clipboard of the machine they sit at, or given
//!     to their terminal if that machine has none.
//! 13. The tab bar of an attached `bmux` names the tab it shows, and clicking another one there
//!     shows that one, as it was left.
//! 14. The theme someone keeps is that of the window, and of every one opened later, also after the
//!     server was started again. One they only tried is gone once they leave the panel, also if
//!     their window closes meanwhile.
//! 15. Someone who asks for a tab by name, in the finder or the form of an action, comes to it as it
//!     was left. Who leaves either stays where they were.
//! 16. The sidebar someone opens is there in every later window at that machine too, until they
//!     close it, also after the server was started again. It lists the tabs, and clicking one
//!     there shows that one, as it was left.
//! 17. Someone who closes the tab they are in comes to another one, as it was left, and the closed
//!     one is gone. Who thinks better of it stays where they were.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod clipboard;
mod closing;
mod effects;
mod finder;
mod gathering;
mod machine;
mod person;
mod plugins;
mod sidebar;
mod ssh;
mod tabs;
mod themes;
mod trouble;
mod visit;
mod whole;
mod window;

use std::{io, time::Duration};

use machine::{Machine, System};
use person::Person;
use sim_support::invariants::{checked, violated};
use simvar::{Sim, SimBootstrap, SimConfig};
use switchy_thread::sync::{Mutex, PoisonError};
use trouble::Relays;

/// The invariants a run checks (see the crate documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Invariant {
    /// 1.
    Answers,
    /// 2.
    StaysUp,
    /// 3.
    Stops,
    /// 4.
    Sessions,
    /// 5.
    Shows,
    /// 6.
    Detaches,
    /// 7.
    Reaches,
    /// 8.
    ShutOut,
    /// 9.
    Holds,
    /// 10.
    Gathers,
    /// 11.
    ThreadsEnd,
    /// 12.
    Copies,
    /// 13.
    Tabs,
    /// 14.
    Looks,
    /// 15.
    Finds,
    /// 16.
    Lists,
    /// 17.
    Closes,
    /// 18.
    Plugins,
}

impl sim_support::invariants::Invariant for Invariant {
    const ALL: &'static [Self] = &[
        Self::Answers,
        Self::StaysUp,
        Self::Stops,
        Self::Sessions,
        Self::Shows,
        Self::Detaches,
        Self::Reaches,
        Self::ShutOut,
        Self::Holds,
        Self::Gathers,
        Self::ThreadsEnd,
        Self::Copies,
        Self::Tabs,
        Self::Looks,
        Self::Finds,
        Self::Lists,
        Self::Closes,
        Self::Plugins,
    ];

    fn statement(self) -> &'static str {
        match self {
            Self::Answers => "a command does what it was asked, and says so",
            Self::StaysUp => "a started server runs until it is asked to stop",
            Self::Stops => "a stopped server is gone, and another one can start",
            Self::Sessions => "the sessions and tabs listed are those there are",
            Self::Shows => "an attached session shows what was typed and answered",
            Self::Detaches => "an attached bmux ends when asked, leaving the terminal as it was",
            Self::Reaches => "someone paired with a host reaches its sessions",
            Self::ShutOut => "a host or cluster serves nobody who is out",
            Self::Holds => "someone attached from another machine goes on after trouble",
            Self::Gathers => "machines that joined are one cluster",
            Self::ThreadsEnd => "every simulated thread ends with the run",
            Self::Copies => "what someone copies is on their clipboard",
            Self::Tabs => "the tab bar names the tab shown, and shows the one clicked",
            Self::Looks => "a theme someone keeps stays, and one they only try does not",
            Self::Finds => "who asks for a tab by name gets it, and who does not keeps theirs",
            Self::Lists => {
                "the sidebar stays open or closed, lists the tabs, and shows the one clicked"
            }
            Self::Closes => "who closes the tab they are in comes to another one",
            Self::Plugins => "the plugins someone installed are those there are",
        }
    }

    fn numbered(self) -> bool {
        true
    }
}

/// The simvar bootstrap: one client per run drives the workload.
#[derive(Debug, Default, Clone, Copy)]
pub struct BmuxBootstrap;

impl SimBootstrap for BmuxBootstrap {
    fn build_sim(&self, mut config: SimConfig) -> SimConfig {
        config.duration = Duration::from_hours(24);
        config
    }

    fn on_start(&self, sim: &mut impl Sim) {
        sim.client("bmux-workload", async move {
            run_workload().await.map_err(|violations| {
                Box::new(io::Error::other(violations.join("\n")))
                    as Box<dyn std::error::Error + Send>
            })
        });
    }
}

fn draw(bound: u64) -> u64 {
    switchy_simulation::stream("bmux_workload")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(bound.max(1))
}

/// Whether something that happens one time in `n` happens now.
fn one_in(n: u64) -> bool {
    draw(n) == 0
}

/// What went wrong in a run.
#[derive(Default)]
struct Violations(Mutex<Vec<String>>);

impl Violations {
    fn add(&self, invariant: Invariant, what: impl std::fmt::Display) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(violated(invariant, what));
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The run's machines, in the order they are there.
const MACHINES: [&str; 3] = ["desktop", "laptop", "studio"];

/// How many machines the run has: `SIMULATOR_BMUX_MACHINES`, or drawn (apart from everything else, so
/// that a seed does the same on one machine as before there were several).
fn machine_count() -> usize {
    let most = MACHINES.len();
    switchy_env::var("SIMULATOR_BMUX_MACHINES")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| {
            1 + switchy_simulation::stream("bmux_machines")
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .index(most)
        })
        .clamp(1, most)
}

/// Drive one run.
///
/// # Errors
///
/// * Every invariant the run violated
pub async fn run_workload() -> Result<(), Vec<String>> {
    let system = System::draw();
    let machines = MACHINES[..machine_count()]
        .iter()
        .map(|name| Machine::install(name))
        .collect::<io::Result<Vec<_>>>()
        .map_err(|error| vec![format!("the machines: {error}")])?;
    let violations = Violations::default();
    let servers = 1 + draw(3);
    sim_support::shape(vec![
        format!("system:{}", system.name()),
        format!("machines:{}", machines.len()),
        format!("servers:{servers}"),
    ]);
    // Each machine has someone at it, all at once.
    let mut people: Vec<Person<'_>> = machines
        .iter()
        .map(|machine| Person::new(machine, &violations))
        .collect();
    let worked = futures::future::join_all(people.iter_mut().map(|person| async move {
        for _ in 0..servers {
            person.serve_once().await?;
        }
        Some(())
    }))
    .await;
    if people.len() > 1 && worked.iter().all(Option::is_some) {
        trouble::draw_links();
        together(&mut people, &mut Relays::start()).await;
    }
    drop(people);
    if switchy_env::var_os("SIMULATOR_BMUX_LOGS").is_some() {
        sim_support::say!("threads: {:#?}", sim_support::kernel::live_threads());
        for machine in &machines {
            sim_support::say!("==== {}\n{}", machine.name(), machine.logs());
        }
    }
    machine::power_off();
    drain_threads(&violations).await;
    sim_support::finish_run();
    let violations = violations.take();
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// What `people` at several machines do with each other's `bmux`. `None` if something went wrong.
async fn together(people: &mut [Person<'_>], relays: &mut Relays) -> Option<()> {
    let [host, guest, ..] = people else {
        return Some(());
    };
    visit::visit(host, guest, relays).await?;
    if gathering::one_in(2) {
        gathering::gather(people, relays).await?;
    }
    Some(())
}

/// Wait for the run's threads to end.
async fn drain_threads(violations: &Violations) {
    checked(Invariant::ThreadsEnd);
    let deadline = switchy_time::Instant::now() + Duration::from_mins(2);
    while !sim_support::kernel::live_threads().is_empty() {
        if deadline.remaining().is_zero() {
            violations.add(
                Invariant::ThreadsEnd,
                format!("still there: {:?}", sim_support::kernel::live_threads()),
            );
            return;
        }
        switchy_async::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use sim_support::invariants::Invariant as _;

    use super::Invariant;

    #[test]
    fn the_documentation_lists_every_invariant_in_order() {
        let docs = include_str!("lib.rs");
        for invariant in Invariant::ALL {
            if let Some(number) = invariant.number() {
                assert!(docs.contains(&format!("//! {number}. ")), "{invariant:?}");
            }
        }
    }
}
