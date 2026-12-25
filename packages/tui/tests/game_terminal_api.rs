//! The terminal input and lifetime API a game outside this repository builds on (its drawing
//! API is `bmux_tui_components`' `raster3d_game_api` test). Compiled, not run: it needs a
//! terminal. A rename, a removal or a changed signature here breaks that game's build.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::io::{self, Write};
use std::time::{Duration, Instant};

use bmux_keyboard::csi_u::{self, KeyEventKind};
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers, legacy};
use bmux_tui::event::{Event, FocusEvent, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Size};
use bmux_tui::terminal_io::{TerminalGuard, poll_event, terminal_size};

/// What the game makes of one event.
fn describe(event: &Event, kind: KeyEventKind) -> Option<(Point, &'static str)> {
    let at = Point::new(0, 0);
    Some(match event {
        Event::Key(KeyStroke {
            key: KeyCode::Escape,
            modifiers: Modifiers::NONE,
        }) if kind != KeyEventKind::Release => (at, "quit"),
        Event::Focus(FocusEvent::Gained) => (at, "resume"),
        Event::Focus(FocusEvent::Lost) => (at, "pause"),
        Event::Mouse(MouseEvent { kind, position, .. }) => (
            *position,
            match kind {
                MouseEventKind::Down(MouseButton::Left) => "fire",
                MouseEventKind::Down(MouseButton::Right | MouseButton::Middle)
                | MouseEventKind::Drag(_)
                | MouseEventKind::Move => "aim",
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => "weapon",
                _ => return None,
            },
        ),
        _ => return None,
    })
}

/// A session, from entering the terminal to leaving it.
fn session() -> io::Result<Size> {
    let mut guard = TerminalGuard::enter(io::stdout())?;
    guard
        .writer_mut()
        .expect("the guard owns it")
        .write_all(b"\x1b[?1004h")?;
    let mut size = terminal_size()?;
    #[cfg(unix)]
    {
        use bmux_tui::terminal_io::input::{RawInput, RawInputPacket};
        let mut reader = RawInput::open_stdout_tty()?;
        while let Some(packet) = reader.read_ready(Instant::now())? {
            match packet {
                RawInputPacket::Key { stroke, kind } => {
                    describe(&Event::Key(stroke), kind);
                }
                RawInputPacket::Event(event) => {
                    describe(&event, KeyEventKind::Press);
                }
                packet @ RawInputPacket::Opaque(_) => drop(packet.into_event()),
            }
        }
    }
    while let Some(event) = poll_event(Duration::ZERO)? {
        if let Event::Resize(new) = event {
            size = new;
        }
    }
    guard.leave()?;
    Ok(size)
}

#[test]
fn a_game_can_read_a_terminal() {
    let _: fn() -> io::Result<Size> = session;
    let (tab, raw) = legacy::decode_single(b'\t');
    assert_eq!((tab.key, raw), (KeyCode::Tab, vec![b'\t']));
    let escape = KeyStroke::simple(KeyCode::Escape);
    assert_eq!(
        describe(&Event::Key(escape), KeyEventKind::Press).map(|(_, does)| does),
        Some("quit")
    );
    let up = legacy::decode_escape(b"\x1b[A").expect("an arrow");
    assert_eq!((up.stroke.key, up.consumed), (KeyCode::Up, 3));
    let release = csi_u::decode(b"\x1b[97;1:3u").expect("a release");
    assert_eq!((release.kind, release.consumed), (KeyEventKind::Release, 9));
}
