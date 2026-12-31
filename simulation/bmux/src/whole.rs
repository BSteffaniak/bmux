//! Whole sessions: each has workspaces and tabs of its own, and ends with all of them.

use std::collections::BTreeSet;

use sim_support::invariants::checked;

use crate::{
    Invariant,
    person::{Person, after},
};

/// What `bmux list-sessions --json` says of one.
#[derive(Debug, serde::Deserialize)]
struct Listed {
    id: String,
    label: String,
    workspace_ids: Vec<String>,
    tab_ids: BTreeSet<String>,
}

fn below(n: u64) -> u64 {
    switchy_simulation::stream("bmux_whole_sessions")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(n)
}

/// Whether someone uses a session of its own now.
pub fn wanted() -> bool {
    below(4) == 0
}

/// Someone makes a session, more tabs in it, perhaps gives it another name, and ends it. What
/// else there is stays as it was.
pub async fn comes_and_goes(person: &mut Person<'_>) -> Option<()> {
    checked(Invariant::Sessions);
    let before = listed(person).await?;
    let mut name = format!("whole-{}", person.next_whole());
    let said = person
        .says(&["new-session", "--name", &name], "created session: ")
        .await?;
    let id = after(&said, "created session: ");
    let first = one(person, &id, &name, 1).await?;
    // The first tab is called as the session is.
    for tab in &first.tab_ids {
        person.changed(tab.clone(), name.clone());
    }
    let more = below(3);
    for made in 0..more {
        let tab = format!("{name}-tab-{made}");
        let within = if below(2) == 0 { &id } else { &name };
        let said = person
            .says(
                &["new-tab", "--name", &tab, "--session", within],
                "created tab context: ",
            )
            .await?;
        person.changed(after(&said, "created tab context: "), tab);
    }
    if below(2) == 0 {
        let other = format!("{name}-renamed");
        person.says(&["rename-session", &name, &other], "").await?;
        name = other;
    }
    let has = one(person, &id, &name, usize::try_from(more).ok()? + 1).await?;
    if has.workspace_ids.len() != 1 {
        person.wrong(
            Invariant::Sessions,
            format!("a new session has one workspace, and this one is {has:?}"),
        );
        return None;
    }
    let target = if below(2) == 0 { &id } else { &name };
    let said = person
        .says(&["kill-session", target], "killed session: ")
        .await?;
    for tab in has.tab_ids {
        person.killed(&tab);
    }
    let left = listed(person).await?;
    let known = |sessions: &[Listed]| -> Vec<(String, BTreeSet<String>)> {
        let mut known: Vec<_> = sessions
            .iter()
            .map(|session| (session.id.clone(), session.tab_ids.clone()))
            .collect();
        known.sort();
        known
    };
    if after(&said, "killed session: ") != id || known(&left) != known(&before) {
        person.wrong(
            Invariant::Sessions,
            format!("{name} ({id}) was killed, and of {before:?} there is {left:?}"),
        );
        return None;
    }
    Some(())
}

/// The session `id`, which is called `name` and has `tabs` tabs.
async fn one(person: &Person<'_>, id: &str, name: &str, tabs: usize) -> Option<Listed> {
    let mut sessions = listed(person).await?;
    let at = sessions.iter().position(|session| {
        session.id == id && session.label == name && session.tab_ids.len() == tabs
    });
    if let Some(at) = at {
        return Some(sessions.swap_remove(at));
    }
    person.wrong(
        Invariant::Sessions,
        format!("{name} ({id}) with {tabs} tabs is not listed: {sessions:?}"),
    );
    None
}

async fn listed(person: &Person<'_>) -> Option<Vec<Listed>> {
    let said = person.says(&["list-sessions", "--json"], "[").await?;
    match serde_json::from_str(&said) {
        Ok(sessions) => Some(sessions),
        Err(error) => {
            person.wrong(
                Invariant::Answers,
                format!("bmux list-sessions --json said {said:?}: {error}"),
            );
            None
        }
    }
}
