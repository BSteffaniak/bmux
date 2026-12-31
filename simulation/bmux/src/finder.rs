//! The finder of an attached `bmux`, and an action they configured that asks for a name: someone
//! says which tab they want and goes to it, or leaves without.

use std::time::Duration;

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;

use crate::{
    Invariant,
    person::{Person, wait},
    tabs::settles,
    window::Window,
};

/// Opens the finder (the prefix, then F).
const FINDER: &str = "\x01F";
/// Opens the command palette (Ctrl+Shift+P, as terminals that tell it apart from Ctrl+P do).
const PALETTE: &str = "\x1b[112;6u";
/// What the palette shows as long as it is open.
const PALETTE_TITLE: &str = "Command Palette";
/// What someone types into the palette to find the finder, which has no other name there.
const FINDER_COMMAND: &str = "Search tabs across workspaces";
/// What the finder shows as long as it is open.
const TITLE: &str = "Find Tab";
/// Runs the action configured on every machine (Ctrl+Alt+G).
const ACTION: &str = "\x1b\x07";
/// What the form of that action shows as long as it is open.
const FORM: &str = "Go to tab";
/// How long someone takes between two presses of the escape key.
const MOMENT: Duration = Duration::from_millis(300);
/// The smallest window the finder is used in, in columns and rows.
const ROOM: (usize, usize) = (60, 16);

fn below(n: u64) -> u64 {
    switchy_simulation::stream("bmux_finder")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(n)
}

/// Whether someone uses the finder in `window` now, to go to another tab.
pub fn wanted(window: &Window) -> bool {
    window.width() >= ROOM.0 && window.height() >= ROOM.1 && below(2) == 0
}

/// Where someone who used the finder is now.
#[derive(Default)]
pub struct Found<'a> {
    /// The id of the tab gone to, or none if they left the finder instead.
    pub tab: Option<&'a String>,
    /// Whether they type on at once, as they did in the finder.
    pub hurries: bool,
}

/// Search for one of the `others`, tabs by id and name.
pub async fn finds<'a>(
    person: &Person<'_>,
    window: &mut Window,
    others: &[(&'a String, &'a String)],
) -> Option<Found<'a>> {
    if others.is_empty() {
        return Some(Found::default());
    }
    checked(Invariant::Finds);
    let (id, name) = *others.get(usize::try_from(below(others.len() as u64)).ok()?)?;
    // Some know what comes, and type it all without a look at the screen.
    let hurries = below(3) == 0;
    if hurries {
        sim_support::event("finder", "types ahead", Tone::Info);
    }
    let title = match below(3) {
        0 => {
            sim_support::event("finder", "opens it from the palette", Tone::Info);
            person.does(Invariant::Finds, window.press(PALETTE))?;
            if !hurries {
                person
                    .shows(window, PALETTE_TITLE, Invariant::Finds)
                    .await?;
            }
            person.does(Invariant::Finds, window.press(FINDER_COMMAND))?;
            person.does(Invariant::Finds, window.press("\r"))?;
            TITLE
        }
        1 => {
            sim_support::event("finder", "opens it", Tone::Info);
            person.does(Invariant::Finds, window.press(FINDER))?;
            TITLE
        }
        _ => {
            sim_support::event("finder", "runs the action", Tone::Info);
            person.does(Invariant::Finds, window.press(ACTION))?;
            FORM
        }
    };
    if !hurries {
        person.shows(window, title, Invariant::Finds).await?;
    }
    sim_support::event("finder", format!("searches {name}"), Tone::Info);
    person.does(Invariant::Finds, window.press(name))?;
    // Some look at what was found first.
    if !hurries && below(2) == 0 {
        settles(window).await;
    }
    let found = if !hurries && below(3) == 0 {
        sim_support::event("finder", "leaves it", Tone::Info);
        // The first press may only take back what was searched for.
        for _ in 0..2 {
            if window.lines().iter().any(|line| line.contains(title)) {
                person.does(Invariant::Finds, window.press("\x1b"))?;
                switchy_async::time::sleep(MOMENT).await;
            }
        }
        None
    } else {
        sim_support::event("finder", format!("goes to {name}"), Tone::Good);
        person.does(Invariant::Finds, window.press("\r"))?;
        if hurries {
            return Some(Found {
                tab: Some(id),
                hurries,
            });
        }
        Some(id)
    };
    let open = || {
        let lines = window.lines();
        let shows = |title| lines.iter().any(|line: &String| line.contains(title));
        shows(title) || shows(PALETTE_TITLE)
    };
    if !wait(|| !open()).await {
        person.wrong(
            Invariant::Finds,
            format!("the finder is still there: {:#?}", window.lines()),
        );
        return None;
    }
    Some(Found {
        tab: found,
        hurries,
    })
}
