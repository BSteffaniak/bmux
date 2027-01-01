//! The effects that bterm's windows draw with the graphics card, as someone finds them whose terminal
//! has none: nothing is drawn, and `bmux` says so.

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;

use crate::{
    Invariant,
    person::{Person, wait},
    themes,
    window::Window,
};

/// What the Appearance panel shows where effects are chosen.
const NONE_HERE: &str = "This terminal cannot draw effects";
/// Goes from there to the panel's part before, the themes (Shift+Tab).
const PART_BEFORE: &str = "\x1b[Z";
/// What `bmux shaders status` says.
const NO_WINDOW: &str = "No window that draws shaders is attached.";

fn below(n: u64) -> u64 {
    switchy_simulation::stream("bmux_effects")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(n)
}

/// Whether someone looks for effects now, while `window` shows a tab.
pub fn wanted(window: &Window) -> bool {
    themes::room(window) && below(5) == 0
}

/// From a shell in another window, ask which effects are drawn, and open the panel for them in
/// `window`, the only one attached, which has the look `kept`. It opens there, and leaving it
/// changes nothing.
pub async fn looks(person: &Person<'_>, window: &mut Window, kept: themes::Kept) -> Option<()> {
    checked(Invariant::Looks);
    if below(2) == 0 {
        person.says(&["shaders", "status"], NO_WINDOW).await?;
    }
    sim_support::event("effects", "opens the panel from a shell", Tone::Info);
    person.says(&["shaders", "panel"], "").await?;
    person.shows(window, NONE_HERE, Invariant::Looks).await?;
    // The panel opens again at the part it was left at.
    person.does(Invariant::Looks, window.press(PART_BEFORE))?;
    gone(person, window, NONE_HERE).await?;
    // Nothing was searched for, so one press leaves it. The shell would get another.
    person.does(Invariant::Looks, window.press("\x1b"))?;
    gone(person, window, themes::PANEL).await?;
    themes::look(person, window, kept).await
}

/// `window` shows `text` no more.
async fn gone(person: &Person<'_>, window: &Window, text: &str) -> Option<()> {
    if wait(|| !window.lines().iter().any(|line| line.contains(text))).await {
        return Some(());
    }
    person.wrong(
        Invariant::Looks,
        format!("{text:?} is still there: {:#?}", window.lines()),
    );
    None
}
