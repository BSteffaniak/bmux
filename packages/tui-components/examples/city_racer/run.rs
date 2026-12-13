//! The racer's runtime loop: the BMUX runtime over the terminal, a keyed frame timer, and the
//! terminal's raw input packets, so key releases and auto-repeats reach the game.
//!
//! The runtime's ordinary input stream turns repeats into presses and drops releases; a game
//! that holds keys reads the raw packets instead (`ManagedTerminalInput::start_raw_packets`,
//! Unix). Every key and mouse event goes through one ordered channel (the program's messages),
//! so a release never overtakes its press; resizes go through the runtime's terminal channel,
//! which resizes the presenter. Other systems read ordinary events (presses only: the game
//! holds keys for a while after each press, see `game::input`).

use std::cell::OnceCell;
use std::io::{self, Write};
use std::rc::Rc;
use std::time::Instant;

use bmux_keyboard::KeyStroke;
use bmux_keyboard::csi_u::KeyEventKind;
use bmux_tui::event::Event;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::terminal::Terminal;
use bmux_tui::terminal_io::{TerminalGuard, terminal_size};
use bmux_tui_runtime::terminal_presenter::BorrowedTerminalPresenter;
use bmux_tui_runtime::{
    PresentReport, Program, Runtime, RuntimeConfig, RuntimeEvent, RuntimeHandle, TimerId, Update,
};

use crate::racer::{Handled, Racer};

const FRAME_TIMER: &str = "city_racer.frame";
/// Ask the terminal to report focus changes (`CSI ? 1004 h`).
const FOCUS_REPORTS_ON: &[u8] = b"\x1b[?1004h";
/// Stop the focus reports again (`CSI ? 1004 l`).
const FOCUS_REPORTS_OFF: &[u8] = b"\x1b[?1004l";

/// What reaches the program besides timers and resizes.
#[derive(Debug)]
pub enum Message {
    /// The input reader failed.
    InputFailed(io::Error),
    /// A terminal event (key presses, the mouse, focus), in arrival order.
    Event(Event),
    /// A key's auto-repeat or release.
    Key(KeyStroke, KeyEventKind),
}

struct App {
    racer: Racer,
    handle: Rc<OnceCell<RuntimeHandle<Message>>>,
}

impl App {
    fn handle(&self) -> &RuntimeHandle<Message> {
        self.handle
            .get()
            .expect("runtime handle attached before running")
    }

    fn present<W: Write>(&mut self, terminal: &mut Terminal<W>) -> io::Result<PresentReport> {
        let racer = &mut self.racer;
        let stats = terminal.draw(|cx| {
            let area = cx.area();
            racer.render(cx, Rect::new(0, 0, area.width, area.height));
        })?;
        Ok(PresentReport {
            changed_cells: stats.changed_cells,
            full_repaint: stats.full_repaint,
        })
    }
}

impl Program for App {
    type Message = Message;
    type Error = io::Error;

    fn update(&mut self, event: RuntimeEvent<Message>) -> io::Result<Update<Message>> {
        let now = self.handle().now();
        let handled = match event {
            RuntimeEvent::Message(Message::InputFailed(error)) => return Err(error),
            RuntimeEvent::Message(Message::Event(event)) | RuntimeEvent::Terminal(event) => {
                self.racer.handle(&event, now)
            }
            RuntimeEvent::Message(Message::Key(stroke, kind)) => self.racer.key(stroke, kind, now),
            RuntimeEvent::Timer(id) if id.as_str() == FRAME_TIMER => {
                Handled::animate(self.racer.frame(now))
            }
            RuntimeEvent::Timer(_) => Handled::NONE,
        };
        if handled.quit {
            return Ok(Update::exit());
        }
        if let Some(next) = handled.next_frame {
            self.handle()
                .schedule_timer(TimerId::new(FRAME_TIMER), next);
        }
        Ok(if handled.redraw {
            Update::redraw()
        } else {
            Update::none()
        })
    }
}

/// Forward raw packets until the reader ends, then wait forever (the runtime decides when the
/// game ends).
#[cfg(unix)]
#[allow(clippy::future_not_send)] // Runs on the runtime's one thread.
async fn forward(handle: RuntimeHandle<Message>) {
    use bmux_tui::terminal_io::input::RawInputPacket;
    use bmux_tui_runtime::ManagedTerminalInput;

    let mut input = match ManagedTerminalInput::start_raw_packets(64) {
        Ok(input) => input,
        Err(error) => {
            let _ = handle.send(Message::InputFailed(error)).await;
            return std::future::pending().await;
        }
    };
    while let Some(packet) = input.recv().await {
        let sent = match packet {
            Ok(RawInputPacket::Event(event @ Event::Resize(_))) => {
                let _ = handle.send_latest_terminal(event);
                true
            }
            Ok(RawInputPacket::Event(event)) => handle.send(Message::Event(event)).await.is_ok(),
            Ok(RawInputPacket::Key { stroke, kind }) => {
                handle.send(Message::Key(stroke, kind)).await.is_ok()
            }
            // Unmatched bytes: wiped, not kept.
            Ok(opaque @ RawInputPacket::Opaque(_)) => {
                let _ = opaque.into_event();
                true
            }
            Err(error) => {
                let _ = handle.send(Message::InputFailed(error)).await;
                false
            }
        };
        if !sent {
            break;
        }
    }
    input.shutdown().await;
    std::future::pending::<()>().await;
}

/// Forward ordinary events (no releases on this system).
#[cfg(not(unix))]
#[allow(clippy::future_not_send)] // Runs on the runtime's one thread.
async fn forward(handle: RuntimeHandle<Message>) {
    let _input = bmux_tui_runtime::TerminalInput::start::<App>(handle, Message::InputFailed);
    std::future::pending().await
}

// The runtime runs on one thread: nothing here crosses threads.
#[allow(clippy::future_not_send)]
async fn run_in(racer: Racer, writer: &mut impl Write, size: Size) -> io::Result<()> {
    let handle = Rc::new(OnceCell::new());
    let mut racer = racer;
    let first = racer.start(Instant::now());
    let mut terminal = Terminal::new(writer, Rect::new(0, 0, size.width, size.height));
    let presenter = BorrowedTerminalPresenter::new(
        &mut terminal,
        |app: &mut App, terminal: &mut Terminal<_>| app.present(terminal),
    );
    let app = App {
        racer,
        handle: Rc::clone(&handle),
    };
    let (runtime, runtime_handle) = Runtime::new(app, presenter, RuntimeConfig::default());
    let _ = handle.set(runtime_handle.clone());
    runtime_handle.schedule_timer(TimerId::new(FRAME_TIMER), first);
    let input = forward(runtime_handle);
    let result = switchy_async::select! {
        result = runtime.run() => result,
        () = input => unreachable!("the input forwarder never ends"),
    };
    match result {
        Ok(_) => Ok(()),
        Err(
            bmux_tui_runtime::RuntimeError::Program { error, .. }
            | bmux_tui_runtime::RuntimeError::Presenter { error, .. },
        ) => Err(error),
    }
}

/// Run `racer` full screen until it quits.
///
/// # Errors
///
/// Returns terminal and input errors.
pub fn run(racer: Racer) -> io::Result<()> {
    let tasks = switchy_async::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let size = terminal_size()?;
    let mut guard = TerminalGuard::enter(io::stdout())?;
    // Focus reports (the guard does not ask for them): a key held when the window loses focus
    // releases elsewhere, so the game releases every key on `FocusEvent::Lost`.
    let writer = guard.writer_mut().expect("guard owns stdout");
    let result = writer
        .write_all(FOCUS_REPORTS_ON)
        .and_then(|()| writer.flush())
        .and_then(|()| tasks.block_on(run_in(racer, writer, size)));
    // The terminal hides the cursor while it draws and the guard does not show it again.
    let shown = guard.writer_mut().map_or(Ok(()), |writer| {
        writer
            .write_all(FOCUS_REPORTS_OFF)
            .and_then(|()| writer.write_all(b"\x1b[?25h"))
            .and_then(|()| writer.flush())
    });
    let restored = guard.leave().map(|_| ()).and(shown);
    result.and(restored)
}
