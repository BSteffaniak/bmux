//! The tab bar of an attached `bmux`, which names the tabs there are and shows the one
//! someone clicks.

use std::time::Duration;

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;

use crate::{
    Invariant,
    person::{PATIENCE, Person, wait},
    window::Window,
};

/// How many columns the bar's workspace and status take at most.
const STATUS: usize = 60;

/// How long the screen stays as it is before someone clicks what they see on it.
const LOOK: Duration = Duration::from_millis(300);

fn below(n: u64) -> u64 {
    switchy_simulation::stream("bmux_tabs")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(n)
}

/// Whether someone goes to another tab, or makes one, now.
pub fn wanted() -> bool {
    below(2) == 0
}

/// The bar in `window` names the tab shown, `shown`.
pub async fn named(person: &Person<'_>, window: &Window, shown: &str) -> Option<()> {
    checked(Invariant::Tabs);
    if wait(|| find(window, shown).is_some()).await {
        return Some(());
    }
    person.wrong(
        Invariant::Tabs,
        format!("the tab bar does not name {shown:?}: {:#?}", window.lines()),
    );
    None
}

/// Whether the bar in `window` has room to name all of `tabs` beside what else it shows.
pub fn room<'a>(window: &Window, tabs: impl Iterator<Item = &'a String>) -> bool {
    let names: usize = tabs.map(|name| name.len() + 5).sum();
    names + STATUS <= window.width()
}

/// Where a window shows a name: the column and row.
pub type Find = fn(&Window, &str) -> Option<(usize, usize)>;

/// Click one of the `others`, tabs by id and name, where `find` sees it in `window`: on the bar,
/// or in the sidebar. Returns its id, or `None` if there is no room for any.
pub async fn click<'a>(
    person: &Person<'_>,
    window: &mut Window,
    others: &[(&'a String, &'a String)],
    find: Find,
) -> Option<&'a String> {
    settles(window).await;
    let seen_at: Vec<_> = others
        .iter()
        .filter_map(|(id, name)| Some((*id, *name, find(window, name)?)))
        .collect();
    if seen_at.is_empty() {
        return None;
    }
    let which = usize::try_from(below(seen_at.len() as u64)).ok()?;
    let (id, name, (column, row)) = *seen_at.get(which)?;
    sim_support::event("click", format!("the tab {name}"), Tone::Info);
    // As terminals tell it (SGR), counted from 1: the button goes down, and up again.
    let (column, row) = (column + 1, row + 1);
    let clicked = window.press(&format!("\x1b[<0;{column};{row}M\x1b[<0;{column};{row}m"));
    person.does(Invariant::Tabs, clicked)?;
    Some(id)
}

/// What `window` says stays as it is for a moment: a new tab or size may move what is on the bar.
pub async fn settles(window: &Window) {
    let deadline = switchy_time::Instant::now() + PATIENCE;
    let mut seen = words(window);
    while !deadline.remaining().is_zero() {
        switchy_async::time::sleep(LOOK).await;
        let shown = words(window);
        if shown == seen {
            return;
        }
        seen = shown;
    }
}

/// The lines of `window` without anything drawn: the borders of some themes never stand still.
fn words(window: &Window) -> Vec<String> {
    let word = |letter: char| {
        if letter.is_alphanumeric() {
            letter
        } else {
            ' '
        }
    };
    let lines = window.lines();
    lines
        .iter()
        .map(|line| line.chars().map(word).collect())
        .collect()
}

/// The column and row at which `window` shows `name`, on the bar if it has room for it: below everything the shell shows.
pub fn find(window: &Window, name: &str) -> Option<(usize, usize)> {
    let lines = window.lines();
    lines.iter().enumerate().rev().find_map(|(row, line)| {
        line.match_indices(name).find_map(|(at, _)| {
            // `work-1` is not `work-10`.
            let ends = !line[at + name.len()..].starts_with(|next: char| next.is_ascii_digit());
            ends.then(|| (line[..at].chars().count(), row))
        })
    })
}
