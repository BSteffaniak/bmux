//! The client that makes, names, moves and closes tabs, and the programs their status asks.

use std::time::Duration;

use bmux_snapshot_plugin_api::snapshot_commands;
use bmux_tabs_plugin_api::{
    tabs_commands::{self, TabMovePlacement},
    tabs_state,
};
use sim_support::invariants::checked;
use switchy_pty::simulator::Process;
use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};
use switchy_uuid::Uuid;

use crate::{
    Connected, Invariant, Machine, connect, draw,
    host::SETTLE,
    one_in,
    panes::{Lost, lost, no_process},
};

/// `git status` in a repository with one change; one in ten never answers.
pub fn git(process: &mut Process) -> i32 {
    if one_in(10) {
        // Until the plugin gives up on it.
        while process
            .write(
                b"# still looking
",
            )
            .is_ok()
        {
            switchy_thread::thread::sleep(Duration::from_millis(100));
        }
        return 1;
    }
    let status = b"# branch.oid 0123456789\n# branch.head main\n# branch.ab +1 -0\n1 .M file\n";
    i32::from(process.write(status).is_err())
}

/// `hostname`.
pub fn hostname(process: &mut Process) -> i32 {
    i32::from(process.write(b"machine\n").is_err())
}

/// A tab, and the name it was last given.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Tab {
    id: Uuid,
    name: String,
}

/// An order (and the names) the tabs may have.
type Arrangement = Vec<Tab>;

/// A moment in what the client saw.
#[derive(Clone, Copy)]
pub struct Seen(usize);

/// The tabs the machine's tab client made.
#[derive(Default)]
pub struct Tabs {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// [`Machine::downs`] of the server the client last saw its tabs on.
    downs: u64,
    /// Every arrangement the client saw, and those its changes were to make: a server that
    /// went away may have made the change it was asked for or not.
    history: Vec<Arrangement>,
    /// The one in `history` it saw last.
    seen: usize,
    /// The one in `history` it had when everything was last saved. A server that starts has
    /// the saved tabs, as they were then or in one since.
    saved: Option<usize>,
    /// How many changes were answered.
    changes: u64,
    /// The client is done.
    done: bool,
}

impl State {
    /// The client saw `tabs` on the server that was up when `downs` was read.
    fn sees(&mut self, tabs: Arrangement, downs: u64) {
        self.downs = downs;
        self.seen = self.history.len();
        self.history.push(tabs);
    }

    /// The tabs the client may have now.
    fn known(&self) -> Vec<Uuid> {
        let mut known = Vec::new();
        let since = self.saved.unwrap_or(self.seen);
        for tab in self.history.iter().skip(since).flatten() {
            if !known.contains(&tab.id) {
                known.push(tab.id);
            }
        }
        known
    }
}

impl Tabs {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the client last saw, if on the server that is up since `downs` was read.
    pub fn seen(&self, downs: u64) -> Option<Seen> {
        let state = self.state();
        (state.downs == downs && !state.history.is_empty()).then_some(Seen(state.seen))
    }

    /// What was `seen` is saved: every server from now on has it.
    pub fn keep(&self, seen: Option<Seen>) {
        if let Some(Seen(seen)) = seen {
            let mut state = self.state();
            state.saved = state.saved.max(Some(seen));
        }
    }
}

/// Wait until the tab client was answered once more, or is done: a crash is worth more then.
pub async fn progress(machine: &Machine) {
    let before = machine.tabs.state().changes;
    let deadline = switchy_time::Instant::now() + SETTLE;
    while !deadline.remaining().is_zero() {
        let ended = {
            let state = machine.tabs.state();
            state.done || state.changes > before
        };
        if ended {
            return;
        }
        switchy_async::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The client's tabs as the server lists them.
async fn listed(
    machine: &Machine,
    current: &mut Connected,
    known: &[Uuid],
) -> Result<Arrangement, Lost> {
    let entries = match tabs_state::client::list_tabs(&mut current.client, None).await {
        Ok(entries) => entries,
        Err(error) => {
            return Err(lost(
                machine,
                Invariant::Arranged,
                current,
                "listing tabs",
                error,
            ));
        }
    };
    Ok(entries
        .into_iter()
        .filter_map(|entry| {
            let id = Uuid::parse_str(&entry.id).ok()?;
            known.contains(&id).then_some(Tab {
                id,
                name: entry.name,
            })
        })
        .collect())
}

/// Whether a server that starts may have the tabs `listed`, of those `saved`, after the client
/// had these arrangements. The order of the tabs is saved apart from their sessions: one closed
/// just before a crash may return with its session, but its place is gone and it comes last.
fn may_be_kept(since_saved: &[Arrangement], saved: &[Uuid], listed: &[Tab]) -> bool {
    since_saved.iter().enumerate().any(|(at, arrangement)| {
        let kept: Vec<&Tab> = arrangement
            .iter()
            .filter(|tab| saved.contains(&tab.id))
            .collect();
        let Some((in_place, returned)) = listed.split_at_checked(kept.len()) else {
            return false;
        };
        in_place.iter().eq(kept.iter().copied())
            && returned.iter().all(|tab| {
                !arrangement.iter().any(|open| open.id == tab.id)
                    && since_saved[..at].iter().flatten().any(|had| had == tab)
            })
    })
}

/// Whether a server that just started has the tabs it should: invariant 11.
pub async fn check_kept(machine: &Machine) {
    let saved = {
        let state = machine.tabs.state();
        state
            .saved
            .map(|saved| (saved, state.history[saved].clone()))
    };
    let Some((since, saved)) = saved.filter(|(_, saved)| !saved.is_empty()) else {
        return;
    };
    let Some(mut current) = connect(machine, "tabs returning").await else {
        return;
    };
    checked(Invariant::Arranged);
    let ids: Vec<Uuid> = saved.iter().map(|tab| tab.id).collect();
    let Ok(listed) = listed(machine, &mut current, &ids).await else {
        return;
    };
    // Those saved, as they were at any moment since, up to now: the client may already change
    // them on this server. Later tabs are gone with the server that had them.
    let since_saved = machine.tabs.state().history[since..].to_vec();
    let allowed = may_be_kept(&since_saved, &ids, &listed);
    if !allowed {
        machine.fail(
            Invariant::Arranged,
            format!("a new server has the tabs {listed:?}, of {since_saved:?}"),
        );
    }
}

/// One client that changes its tabs `changes` times.
pub async fn client(machine: switchy_thread::sync::Arc<Machine>, changes: u64) {
    arrange(&machine, changes).await;
    machine.tabs.state().done = true;
}

async fn arrange(machine: &Machine, changes: u64) {
    let mut connection = None;
    for number in 0..changes {
        let mut current = match connection.take() {
            Some(current) => current,
            None => match connect(machine, "arranger").await {
                Some(current) => current,
                None => return,
            },
        };
        match change(machine, &mut current, number).await {
            Ok(()) => connection = Some(current),
            Err(Lost::Server) => {}
            Err(Lost::Violated) => return,
        }
        if one_in(2) {
            switchy_async::time::sleep(Duration::from_millis(draw(60))).await;
        }
    }
}

/// What the server answered to `what`, which it can only fail to by going away.
fn done<T, R: std::fmt::Debug, E: std::fmt::Debug>(
    machine: &Machine,
    current: &Connected,
    what: &str,
    answer: Result<Result<T, R>, E>,
) -> Result<T, Lost> {
    match answer {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(refused)) => Err(lost(machine, Invariant::Arranged, current, what, refused)),
        Err(error) => Err(lost(machine, Invariant::Arranged, current, what, error)),
    }
}

/// Whether a tab that could not be made is not there: invariant 11.
async fn not_listed(machine: &Machine, current: &mut Connected, name: &str) -> Result<(), Lost> {
    match tabs_state::client::list_tabs(&mut current.client, None).await {
        Ok(entries) if entries.iter().any(|entry| entry.name == name) => Err(lost(
            machine,
            Invariant::Arranged,
            current,
            "refusing a tab",
            entries,
        )),
        Ok(_) => Ok(()),
        Err(error) => Err(lost(
            machine,
            Invariant::Arranged,
            current,
            "listing tabs",
            error,
        )),
    }
}

/// Make, name, move or close a tab, and see the server list what it answered: invariant 11.
async fn change(machine: &Machine, current: &mut Connected, number: u64) -> Result<(), Lost> {
    let known = machine.tabs.state().known();
    // What this server has: after a restart, what was saved.
    let mut expected = listed(machine, current, &known).await?;
    machine.tabs.state().sees(expected.clone(), current.downs);
    checked(Invariant::Arranged);
    let name = format!("tab-{number}");
    let made = expected.len() < 2 || one_in(3);
    if made {
        let ack = loop {
            let answer =
                tabs_commands::client::new_tab(&mut current.client, Some(name.clone())).await;
            match answer {
                // Its shell could not start: it is not there, and somebody asks again.
                Ok(Err(refused)) if no_process(&refused) => {
                    not_listed(machine, current, &name).await?;
                }
                answer => break done(machine, current, "a new tab", answer)?,
            }
        };
        let Some(id) = ack.id.as_deref().and_then(|id| Uuid::parse_str(id).ok()) else {
            return Err(lost(
                machine,
                Invariant::Arranged,
                current,
                "a new tab's id",
                ack,
            ));
        };
        expected.push(Tab { id, name });
    } else if one_in(2) {
        let index = usize::try_from(draw(expected.len() as u64)).unwrap_or(0);
        let id = expected[index].id;
        expected[index].name.clone_from(&name);
        machine.tabs.state().history.push(expected.clone());
        let answer = tabs_commands::client::rename_tab_by_id(&mut current.client, id, name).await;
        done(machine, current, "naming a tab", answer)?;
    } else {
        let source = usize::try_from(draw(expected.len() as u64)).unwrap_or(0);
        let moved = expected.remove(source);
        let target = usize::try_from(draw(expected.len() as u64)).unwrap_or(0);
        let after = one_in(2);
        let placement = if after {
            TabMovePlacement::After
        } else {
            TabMovePlacement::Before
        };
        let (id, beside) = (moved.id, expected[target].id);
        // Rather than before the one it is before already. Taken from the draws there are, so
        // that recorded seeds keep theirs.
        let closes = target == source && !after;
        if !closes {
            expected.insert(target + usize::from(after), moved);
        }
        machine.tabs.state().history.push(expected.clone());
        if closes {
            // Its session ends with it, maybe while a save reads one plugin after the other.
            let answer =
                tabs_commands::client::kill_tab(&mut current.client, id.to_string(), false).await;
            done(machine, current, "closing a tab", answer)?;
        } else {
            let answer =
                tabs_commands::client::move_tab(&mut current.client, id, beside, placement).await;
            done(machine, current, "moving a tab", answer)?;
        }
    }
    let ids: Vec<Uuid> = expected.iter().map(|tab| tab.id).collect();
    let mut seen = listed(machine, current, &ids).await?;
    if made {
        // Where a new tab goes is the plugin's choice.
        let same = |tabs: &Arrangement| {
            let mut tabs = tabs.clone();
            tabs.sort_by_key(|tab| tab.id);
            tabs
        };
        if same(&seen) == same(&expected) {
            expected = std::mem::take(&mut seen);
            seen.clone_from(&expected);
        }
    }
    if seen != expected {
        machine.fail(
            Invariant::Arranged,
            format!("the server answered {expected:?} and lists {seen:?}"),
        );
        return Err(Lost::Violated);
    }
    {
        let mut state = machine.tabs.state();
        state.sees(expected, current.downs);
        state.changes += 1;
    }
    if one_in(2) {
        let answer = snapshot_commands::client::save_now(&mut current.client).await;
        done(machine, current, "saving", answer)?;
        let mut state = machine.tabs.state();
        state.saved = Some(state.seen);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Arrangement, Tab, Uuid, may_be_kept};

    fn tabs(names: &str) -> Arrangement {
        let tab = |name: char| Tab {
            id: Uuid::from_u128(u128::from(name.to_ascii_lowercase())),
            name: name.to_string(),
        };
        names.chars().map(tab).collect()
    }

    /// Upper case is the same tab under another name.
    fn kept(since_saved: &[&str], listed: &str) -> bool {
        let since_saved: Vec<_> = since_saved.iter().map(|names| tabs(names)).collect();
        let saved: Vec<_> = since_saved[0].iter().map(|tab| tab.id).collect();
        may_be_kept(&since_saved, &saved, &tabs(listed))
    }

    #[test]
    fn a_tab_closed_before_a_crash_is_gone_in_its_place_or_last() {
        for listed in ["abc", "ac", "acb"] {
            assert!(kept(&["abc", "ac"], listed), "{listed}");
        }
        // Also when others changed after it.
        assert!(kept(&["abc", "ac", "ca"], "cab"));
        assert!(kept(&["abc", "ac", "acd"], "acb"));
    }

    #[test]
    fn every_other_tab_keeps_its_place_and_name() {
        for listed in ["bac", "ab", "acB", "abcb", "a", "", "bca"] {
            assert!(!kept(&["abc", "ac"], listed), "{listed}");
        }
        // Nothing was closed: the last one did not lose its place.
        assert!(!kept(&["abc"], "acb"));
        assert!(!kept(&["abc", "abC"], "acb"));
    }
}
