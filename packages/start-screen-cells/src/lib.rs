//! bmux's start screen in a terminal: the same choices and answers as in a window
//! (`bmux_start_screen`), drawn with character cells.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

mod canvas;
mod sky;
mod view;

use std::io::{self, Write};
use std::time::Duration;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_start_screen::{Input, Outcome, StartScreen};
use bmux_terminal::event::EventStream;
use bmux_tui::capabilities::TerminalCapabilities;
use bmux_tui::event::{Event, MouseButton, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::terminal::Terminal;
use bmux_tui::terminal_io::{TerminalGuard, event_from_terminal, terminal_size};
use switchy_async::stream::StreamExt as _;

pub use sky::NAMES as SCENES;
use view::{Spot, View};

/// Between two pictures while something moves.
const FRAME: Duration = Duration::from_millis(16);
/// Between two pictures of a sky that drifts.
const DRIFT: Duration = Duration::from_millis(80);
/// How long the sky drifts after somebody did something: a screen that is left alone is no
/// work for anybody.
const LIVELY: Duration = Duration::from_secs(20);

/// How much may move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Full,
    /// The sky stands still, as over a slow line.
    Calm,
    Off,
}

/// What a key or the mouse asks for.
enum Asked {
    To(Input),
    Leave,
    /// The mouse is elsewhere, or the terminal has another size.
    Look,
    Nothing,
}

/// Show `screen` until somebody decided. The outcome is `None` for somebody who leaves; the
/// scene they were in comes with it.
///
/// # Errors
/// The terminal cannot be read or written.
pub async fn choose<W: Write>(
    writer: W,
    mut screen: StartScreen,
    motion: Motion,
) -> io::Result<(Option<Outcome>, usize)> {
    let mut guard = TerminalGuard::enter(writer)?;
    let out = guard
        .writer_mut()
        .ok_or_else(|| io::Error::other("no terminal"))?;
    let outcome = show(out, &mut screen, motion).await;
    guard.leave()?;
    Ok((outcome?, screen.scene()))
}

async fn show<W: Write>(
    out: &mut W,
    screen: &mut StartScreen,
    motion: Motion,
) -> io::Result<Option<Outcome>> {
    let size = terminal_size()?;
    let mut terminal = Terminal::new(out, Rect::new(0, 0, size.width, size.height));
    terminal.set_color_depth(TerminalCapabilities::detect().color_depth);
    let mut events = EventStream::new();
    let mut view = View::new();
    let mut last = switchy_time::instant_now();
    let mut touched = last;
    loop {
        let now = switchy_time::instant_now();
        let drifts = motion == Motion::Full && now.duration_since(touched) < LIVELY;
        let seconds = now.duration_since(last).as_secs_f32().min(0.1);
        last = now;
        let mut moves = view.advance(screen, seconds, drifts);
        if motion == Motion::Off {
            view.settle();
            moves = false;
        }
        terminal.draw(|cx| {
            let area = cx.area();
            view.draw(screen, area.width, area.height).paint(cx);
        })?;
        let pause = if moves {
            Some(FRAME)
        } else {
            drifts.then_some(DRIFT)
        };
        let event = switchy_async::select! {
            event = events.next() => event,
            () = async {
                match pause {
                    Some(pause) => switchy_async::time::sleep(pause).await,
                    None => std::future::pending().await,
                }
            } => continue,
        };
        // The terminal is gone.
        let Some(event) = event else { return Ok(None) };
        let Some(event) = event_from_terminal(event?) else {
            continue;
        };
        touched = switchy_time::instant_now();
        if !moves {
            // What rested begins to move now, not when it was drawn last.
            last = touched;
        }
        if let Event::Resize(size) = event {
            terminal.resize(Rect::new(0, 0, size.width, size.height));
            continue;
        }
        match asked(&event, screen, &mut view) {
            Asked::To(input) => {
                if let Some(outcome) = screen.handle(input) {
                    return Ok(Some(outcome));
                }
            }
            Asked::Leave => return Ok(None),
            Asked::Look | Asked::Nothing => {}
        }
    }
}

fn asked(event: &Event, screen: &StartScreen, view: &mut View) -> Asked {
    match event {
        Event::Key(key) => key_asks(*key, screen),
        Event::Paste(text) => Asked::To(Input::Type(text.clone())),
        Event::Mouse(mouse) => {
            let over = view.spot(mouse.position.x, mouse.position.y);
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => match over {
                    // The one in the middle is what one looks at: a click goes in.
                    Some(Spot::Card(at)) if at == screen.selected() => Asked::To(Input::Accept),
                    Some(Spot::Card(at)) => Asked::To(Input::Choose(at)),
                    Some(Spot::Accept) => Asked::To(Input::Accept),
                    Some(Spot::Always) => Asked::To(Input::ToggleAlways),
                    None => Asked::Nothing,
                },
                MouseEventKind::ScrollUp | MouseEventKind::ScrollLeft => Asked::To(Input::Previous),
                MouseEventKind::ScrollDown | MouseEventKind::ScrollRight => Asked::To(Input::Next),
                MouseEventKind::Move => {
                    view.over = over;
                    Asked::Look
                }
                _ => Asked::Nothing,
            }
        }
        _ => Asked::Look,
    }
}

fn key_asks(key: KeyStroke, screen: &StartScreen) -> Asked {
    let empty = screen.filter().is_empty();
    let input = match (key.modifiers.ctrl, key.key) {
        (true, KeyCode::Char('c' | 'd' | 'q')) => return Asked::Leave,
        (true, KeyCode::Char('a')) => Input::ToggleAlways,
        (true, KeyCode::Char('r')) => Input::Move,
        (true, KeyCode::Char('p')) | (_, KeyCode::Left | KeyCode::Up) => Input::Previous,
        (true, KeyCode::Char('n')) | (_, KeyCode::Right | KeyCode::Down) => Input::Next,
        (_, KeyCode::Home) => Input::Choose(0),
        (_, KeyCode::End) => Input::Choose(usize::MAX),
        (_, KeyCode::Enter) => Input::Accept,
        (_, KeyCode::Tab) => Input::NextScene,
        (_, KeyCode::Backspace) => Input::Erase,
        (_, KeyCode::Escape) if empty && !screen.peeks() => return Asked::Leave,
        (_, KeyCode::Escape) => Input::Cancel,
        (_, KeyCode::Space) if empty => Input::Peek(!screen.peeks()),
        (_, KeyCode::Space) => Input::Type(" ".into()),
        (false, KeyCode::Char(letter)) if !key.modifiers.alt => Input::Type(letter.into()),
        _ => return Asked::Nothing,
    };
    Asked::To(input)
}

#[cfg(test)]
mod tests;
