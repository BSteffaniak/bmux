//! The look of an attached `bmux`: someone tries themes in the Appearance panel, and keeps one or
//! not.

use std::time::Duration;

use bmux_simvar_tui::Tone;
use sim_support::invariants::checked;

use crate::{
    Invariant,
    person::{Person, wait},
    tabs::settles,
    window::Window,
};

/// Opens the Appearance panel (Ctrl+Alt+T).
const APPEARANCE: &str = "\x1b\x14";
/// What the panel shows as long as it is open.
const PANEL: &str = "Appearance";
/// How long someone takes between two presses of the escape key.
const MOMENT: Duration = Duration::from_millis(300);
/// The smallest window the panel is used in, in columns and rows.
const ROOM: (usize, usize) = (60, 16);

/// A theme that comes with `bmux`.
#[derive(Debug, PartialEq, Eq)]
pub struct Theme {
    /// What someone types to find it.
    name: &'static str,
    /// What the panel calls it.
    title: &'static str,
    /// The background of the tab bar, which no other of [`THEMES`] has.
    bar: (u8, u8, u8),
}

const THEMES: [Theme; 7] = [
    // Lua draws the borders of these two, again and again.
    Theme {
        name: "pulse",
        title: "Pulse Border",
        bar: (0x00, 0x00, 0x00),
    },
    Theme {
        name: "rainbow",
        title: "Rainbow Snake",
        bar: (0x09, 0x0a, 0x14),
    },
    Theme {
        name: "harbor",
        title: "Harbor",
        bar: (0x0a, 0x10, 0x1a),
    },
    Theme {
        name: "dune",
        title: "Dune",
        bar: (0xec, 0xdf, 0xc6),
    },
    Theme {
        name: "meadow",
        title: "Meadow",
        bar: (0xe3, 0xee, 0xdd),
    },
    Theme {
        name: "rosewater",
        title: "Rosewater",
        bar: (0xf6, 0xe5, 0xe8),
    },
    Theme {
        name: "retro",
        title: "Retro",
        bar: (0x1d, 0x10, 0x00),
    },
];

/// The theme windows at a server start with: `None` is what is configured.
pub type Kept = Option<&'static Theme>;

/// What someone did with the themes they tried.
pub enum Tried {
    /// They left the panel, and this is what windows start with now.
    Left(Kept),
    /// The panel still shows one they did not keep.
    Trying,
}

fn below(n: u64) -> u64 {
    switchy_simulation::stream("bmux_themes")
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .below(n)
}

/// Whether someone tries themes in `window` now.
pub fn wanted(window: &Window) -> bool {
    window.width() >= ROOM.0 && window.height() >= ROOM.1 && below(4) == 0
}

/// `window` has the look `kept`.
pub async fn look(person: &Person<'_>, window: &Window, kept: Kept) -> Option<()> {
    checked(Invariant::Looks);
    if wait(|| shown(window) == kept).await {
        return Some(());
    }
    person.wrong(
        Invariant::Looks,
        format!(
            "the look kept is {}, and shown is {}, with the backgrounds {:x?}: {:#?}",
            named(kept),
            named(shown(window)),
            window.backgrounds(),
            window.lines()
        ),
    );
    None
}

/// Try a few themes in `window`, which has the look `kept`.
pub async fn tries(person: &Person<'_>, window: &mut Window, kept: Kept) -> Option<Tried> {
    checked(Invariant::Looks);
    sim_support::event("themes", "opens the panel", Tone::Info);
    person.does(Invariant::Looks, window.press(APPEARANCE))?;
    person.shows(window, PANEL, Invariant::Looks).await?;
    let mut tried = None;
    for turn in 0..=below(2) {
        if turn > 0 {
            // The first press takes back what was searched for.
            person.does(Invariant::Looks, window.press("\x1b"))?;
            switchy_async::time::sleep(MOMENT).await;
        }
        let theme = &THEMES[usize::try_from(below(THEMES.len() as u64)).ok()?];
        sim_support::event("themes", format!("tries {}", theme.name), Tone::Info);
        person.does(Invariant::Looks, window.press(theme.name))?;
        person.shows(window, theme.title, Invariant::Looks).await?;
        settles(window).await;
        tried = Some(theme);
    }
    let left = match below(3) {
        0 => {
            sim_support::event("themes", "closes the window meanwhile", Tone::Warn);
            return Some(Tried::Trying);
        }
        1 => {
            sim_support::event("themes", "keeps it", Tone::Good);
            person.does(Invariant::Looks, window.press("\r"))?;
            tried
        }
        _ => {
            sim_support::event("themes", "keeps none", Tone::Info);
            for _ in 0..2 {
                person.does(Invariant::Looks, window.press("\x1b"))?;
                switchy_async::time::sleep(MOMENT).await;
            }
            kept
        }
    };
    if !wait(|| !window.lines().iter().any(|line| line.contains(PANEL))).await {
        person.wrong(
            Invariant::Looks,
            format!("the panel is still there: {:#?}", window.lines()),
        );
        return None;
    }
    look(person, window, left).await?;
    Some(Tried::Left(left))
}

/// The theme whose tab bar `window` shows, if it is one of [`THEMES`].
fn shown(window: &Window) -> Kept {
    let backgrounds = window.backgrounds();
    THEMES.iter().find(|theme| backgrounds.contains(&theme.bar))
}

fn named(kept: Kept) -> &'static str {
    kept.map_or("what is configured", |theme| theme.name)
}
