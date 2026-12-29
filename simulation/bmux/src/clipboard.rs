//! Copying what a session shows.

use std::time::Duration;

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;

use crate::{
    Invariant,
    machine::{Machine, PROMPT},
    person::{PATIENCE, Person},
    window::Window,
};

/// Looks back over what was shown, with the cursor where it is typed, and selects the line above.
const SELECT_LINE_ABOVE: [&str; 3] = ["\x01[", "k", "V"];
/// Copies it, and goes back to typing.
const COPY_AND_LEAVE: &str = "\r";
/// Copies it, and goes on looking.
const COPY: &str = "y";
/// Drops what is selected, and then goes back to typing.
const LEAVE: [&str; 2] = ["\x01]"; 2];
/// What another program copied before.
const BEFORE: &str = "something else";
/// How often someone looks whether it is done.
const GLANCE: Duration = Duration::from_millis(20);

/// Whether something that happens one time in `n` happens now (drawn apart from everything else).
pub fn one_in(n: u64) -> bool {
    switchy_simulation::stream("bmux_clipboard")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(n)
        == 0
}

/// Copy `line`, the last answer in `window`, which is at the machine `at`: it is on the clipboard
/// there, or given to the terminal if that machine has none.
pub async fn copy(
    person: &Person<'_>,
    at: &Machine,
    window: &mut Window,
    line: &str,
) -> Option<()> {
    checked(Invariant::Copies);
    let clipboard = || at.on(bmux_clipboard::native_text::read);
    if at.desktop() {
        let copied = at.on(|| bmux_clipboard::native_text::write(BEFORE));
        person.does(Invariant::Copies, copied.map_err(std::io::Error::other))?;
    }
    // The shell asks for the next line right below.
    let asks = |window: &Window| {
        let lines = window.lines();
        lines
            .iter()
            .rposition(|shown| shown.contains(line))
            .and_then(|at| lines.get(at + 1))
            .is_some_and(|next| next.contains(PROMPT.trim_end()))
    };
    wait(|| asks(window)).await;
    sim_support::event("copy", line.to_owned(), Tone::Info);
    let leaves = one_in(2);
    let copy = if leaves { COPY_AND_LEAVE } else { COPY };
    for keys in SELECT_LINE_ABOVE.into_iter().chain(std::iter::once(copy)) {
        person.does(Invariant::Copies, window.press(keys))?;
    }
    let there = || {
        if at.desktop() {
            matches!(clipboard(), Ok(Some(text)) if text.trim_end() == line)
        } else {
            window.copied(line)
        }
    };
    if !wait(there).await {
        person.wrong(
            Invariant::Copies,
            format!(
                "{line:?} was copied at {}, and its clipboard has {:?}: {:#?}",
                at.name(),
                clipboard(),
                window.lines()
            ),
        );
        return None;
    }
    if !leaves {
        for keys in LEAVE {
            person.does(Invariant::Copies, window.press(keys))?;
        }
    }
    Some(())
}

/// Wait until it is `done`. False if that takes too long.
async fn wait(done: impl Fn() -> bool) -> bool {
    let deadline = switchy_time::Instant::now() + PATIENCE;
    while !done() {
        if deadline.remaining().is_zero() {
            return false;
        }
        switchy_async::time::sleep(GLANCE).await;
    }
    true
}
