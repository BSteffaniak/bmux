//! Someone closes the tab an attached `bmux` shows, from there, and comes to another one.

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;

use crate::{
    Invariant,
    person::{Person, wait},
    window::Window,
};

/// Closes the pane someone is in (the prefix, then x).
const CLOSE: &str = "\x01x";
/// What `bmux` asks then, if it is the tab's last pane and there is another tab.
const QUESTION: &str = "Close this pane and switch to";
/// The smallest window someone does it in, in columns and rows: a smaller one cuts the question.
const ROOM: (usize, usize) = (60, 16);

fn below(n: u64) -> u64 {
    switchy_simulation::stream("bmux_closing")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(n)
}

/// Whether someone closes the tab `window` shows now.
pub fn wanted(window: &Window) -> bool {
    window.width() >= ROOM.0 && window.height() >= ROOM.1 && below(2) == 0
}

/// Ask to close the tab shown, which is not the last one, and answer what `bmux` asks. Returns
/// whether they went through with it.
pub async fn closes(person: &Person<'_>, window: &mut Window) -> Option<bool> {
    checked(Invariant::Closes);
    sim_support::event("close-tab", "asks for it", Tone::Info);
    person.does(Invariant::Closes, window.press(CLOSE))?;
    person.shows(window, QUESTION, Invariant::Closes).await?;
    let sure = below(3) != 0;
    let says = if sure { "is sure" } else { "is not" };
    sim_support::event("close-tab", says, Tone::Warn);
    let answer = if sure { "y" } else { "\x1b" };
    person.does(Invariant::Closes, window.press(answer))?;
    let asks = || window.lines().iter().any(|line| line.contains(QUESTION));
    if !wait(|| !asks()).await {
        person.wrong(
            Invariant::Closes,
            format!("it still asks: {:#?}", window.lines()),
        );
        return None;
    }
    Some(sure)
}
