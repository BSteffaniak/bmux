//! The sidebar of an attached `bmux`, which lists the tabs there are: someone opens it, clicks a
//! tab in it, and closes it.

use std::collections::BTreeMap;

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;

use crate::{
    Invariant,
    machine::Machine,
    person::{Person, wait},
    tabs::settles,
    window::Window,
};

/// Opens or closes the sidebar (Ctrl+Alt+S).
const TOGGLE: &str = "\x1b\x13";
/// What the sidebar begins with, at the top left of the window.
const HEADING: &str = " TABS ";
/// How many columns it takes.
const WIDTH: usize = 28;
/// How many rows it takes for each tab.
const CARD: usize = 2;
/// The smallest window it is used in, in columns and rows: a narrower one has a strip instead.
const ROOM: (usize, usize) = (80, 12);

fn below(n: u64) -> u64 {
    switchy_simulation::stream("bmux_sidebar")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(n)
}

/// Whether `window` has room for it.
fn fits(window: &Window) -> bool {
    window.width() >= ROOM.0 && window.height() >= ROOM.1
}

/// Whether someone opens or closes it in `window` now.
pub fn wanted(window: &Window) -> bool {
    fits(window) && below(2) == 0
}

/// Whether someone who goes to another tab clicks it here in `window`, not on the tab bar.
pub fn clicked(window: &Window) -> bool {
    open(window) && below(2) == 0
}

/// Whether `window` shows it.
fn open(window: &Window) -> bool {
    fits(window)
        && window
            .lines()
            .first()
            .is_some_and(|line| line.starts_with(HEADING))
}

/// `window`, at the machine `at`, shows it if the last one there did.
pub async fn stands(person: &Person<'_>, at: &Machine, window: &Window) -> Option<()> {
    if !fits(window) {
        return Some(());
    }
    let Some(kept) = at.sidebar() else {
        // A crash may have undone what was done last.
        settles(window).await;
        at.keep_sidebar(Some(open(window)));
        return Some(());
    };
    is(person, window, kept).await
}

/// `window` shows it, or does not, as `kept` says.
async fn is(person: &Person<'_>, window: &Window, kept: bool) -> Option<()> {
    checked(Invariant::Lists);
    if wait(|| open(window) == kept).await {
        return Some(());
    }
    let should = if kept { "open" } else { "closed" };
    person.wrong(
        Invariant::Lists,
        format!("the sidebar is not {should}: {:#?}", window.lines()),
    );
    None
}

/// Open or close it in `window`, at the machine `at`. Open, it lists the `tabs` by id and name.
pub async fn toggles(
    person: &Person<'_>,
    at: &Machine,
    window: &mut Window,
    tabs: &BTreeMap<String, String>,
) -> Option<()> {
    // Right after a resize the window may not show it yet, though it is open.
    let kept = at.sidebar().unwrap_or_else(|| open(window));
    is(person, window, kept).await?;
    let opens = !kept;
    let does = if opens { "opens it" } else { "closes it" };
    sim_support::event("sidebar", does, Tone::Info);
    person.does(Invariant::Lists, window.press(TOGGLE))?;
    is(person, window, opens).await?;
    at.keep_sidebar(Some(opens));
    if !opens || 1 + tabs.len() * CARD >= window.height() {
        return Some(());
    }
    let missing = || tabs.values().find(|name| find(window, name).is_none());
    if !wait(|| missing().is_none()).await {
        person.wrong(
            Invariant::Lists,
            format!(
                "the sidebar does not list {:?}: {:#?}",
                missing(),
                window.lines()
            ),
        );
        return None;
    }
    Some(())
}

/// The column and row at which the sidebar of `window` lists `name`.
pub fn find(window: &Window, name: &str) -> Option<(usize, usize)> {
    let lines = window.lines();
    lines.iter().enumerate().skip(1).find_map(|(row, line)| {
        let listed: String = line.chars().take(WIDTH).collect();
        let at = listed.find(name)?;
        // `work-1` is not `work-10`.
        let ends = !listed[at + name.len()..].starts_with(|next: char| next.is_ascii_digit());
        ends.then(|| (listed[..at].chars().count(), row))
    })
}
