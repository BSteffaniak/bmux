//! The runtime loop the rendering showcases share: the BMUX runtime over a borrowed terminal
//! (so a scene can configure it and read its counters), a keyed animation timer, and the
//! terminal guard that restores the terminal on exit.

use std::cell::OnceCell;
use std::io::{self, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

use bmux_tui::event::Event;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui::terminal::Terminal;
use bmux_tui::terminal_io::{TerminalGuard, terminal_size};
use bmux_tui_runtime::terminal_presenter::BorrowedTerminalPresenter;
use bmux_tui_runtime::{
    PresentReport, Program, Runtime, RuntimeConfig, RuntimeEvent, RuntimeHandle, TerminalInput,
    TimerId, Update,
};

use crate::support::Handled;

const FRAME_TIMER: &str = "showcase.frame";

/// A showcase scene the runtime drives.
pub trait Demo {
    /// Paint the whole screen, `area`.
    fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect);

    /// Handle one terminal event at `now`.
    fn handle(&mut self, event: &Event, now: Instant) -> Handled;

    /// The first animation frame, when the scene animates from the start.
    fn start(&mut self, now: Instant) -> Option<Instant> {
        let _ = now;
        None
    }

    /// An animation frame fired at `now`; returns when the next one is due.
    fn frame(&mut self, now: Instant) -> Option<Instant> {
        let _ = now;
        None
    }

    /// Configure the terminal before a frame is drawn.
    fn prepare<W: Write>(&mut self, terminal: &mut Terminal<W>) {
        let _ = terminal;
    }

    /// A frame was presented: its paint took `paint`, and drawing it (paint, diff and output)
    /// took `draw`.
    fn presented<W: Write>(&mut self, terminal: &Terminal<W>, paint: Duration, draw: Duration) {
        let _ = (terminal, paint, draw);
    }
}

#[derive(Debug)]
enum Message {
    InputFailed(io::Error),
}

struct App<D> {
    demo: D,
    handle: Rc<OnceCell<RuntimeHandle<Message>>>,
}

impl<D: Demo> App<D> {
    fn handle(&self) -> &RuntimeHandle<Message> {
        self.handle
            .get()
            .expect("runtime handle attached before running")
    }

    fn schedule(&self, next: Option<Instant>) {
        if let Some(next) = next {
            self.handle()
                .schedule_timer(TimerId::new(FRAME_TIMER), next);
        }
    }

    fn present<W: Write>(&mut self, terminal: &mut Terminal<W>) -> io::Result<PresentReport> {
        self.demo.prepare(terminal);
        let mut paint = Duration::ZERO;
        let started = Instant::now();
        let demo = &mut self.demo;
        let stats = terminal.draw(|cx| {
            let area = cx.area();
            let painting = Instant::now();
            demo.render(cx, Rect::new(0, 0, area.width, area.height));
            paint = painting.elapsed();
        })?;
        let draw = started.elapsed();
        self.demo.presented(terminal, paint, draw);
        Ok(PresentReport {
            changed_cells: stats.changed_cells,
            full_repaint: stats.full_repaint,
        })
    }
}

impl<D: Demo> Program for App<D> {
    type Message = Message;
    type Error = io::Error;

    fn update(&mut self, event: RuntimeEvent<Message>) -> io::Result<Update<Message>> {
        let handled = match event {
            RuntimeEvent::Message(Message::InputFailed(error)) => return Err(error),
            RuntimeEvent::Timer(id) if id.as_str() == FRAME_TIMER => {
                let now = self.handle().now();
                Handled::animate(self.demo.frame(now))
            }
            RuntimeEvent::Timer(_) => Handled::NONE,
            RuntimeEvent::Terminal(event) => {
                let now = self.handle().now();
                self.demo.handle(&event, now)
            }
        };
        if handled.quit {
            return Ok(Update::exit());
        }
        self.schedule(handled.next_frame);
        Ok(if handled.redraw {
            Update::redraw()
        } else {
            Update::none()
        })
    }
}

// The runtime runs on one thread: nothing here crosses threads.
#[allow(clippy::future_not_send)]
async fn run_in<D: Demo>(mut demo: D, writer: &mut impl Write, size: Size) -> io::Result<()> {
    let handle = Rc::new(OnceCell::new());
    // The runtime's clock is the system clock.
    let first = demo.start(Instant::now());
    let mut terminal = Terminal::new(writer, Rect::new(0, 0, size.width, size.height));
    let presenter = BorrowedTerminalPresenter::new(
        &mut terminal,
        |app: &mut App<D>, terminal: &mut Terminal<_>| app.present(terminal),
    );
    let app = App {
        demo,
        handle: Rc::clone(&handle),
    };
    let (runtime, runtime_handle) = Runtime::new(app, presenter, RuntimeConfig::default());
    let _ = handle.set(runtime_handle.clone());
    if let Some(first) = first {
        runtime_handle.schedule_timer(TimerId::new(FRAME_TIMER), first);
    }
    let mut input = TerminalInput::start::<App<D>>(runtime_handle, Message::InputFailed);
    let result = runtime.run().await;
    input.shutdown().await;
    match result {
        Ok(_) => Ok(()),
        Err(
            bmux_tui_runtime::RuntimeError::Program { error, .. }
            | bmux_tui_runtime::RuntimeError::Presenter { error, .. },
        ) => Err(error),
    }
}

/// Run `demo` full screen until it quits.
///
/// # Errors
///
/// Returns terminal and input errors.
pub fn run<D: Demo>(demo: D) -> io::Result<()> {
    let tasks = switchy_async::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let size = terminal_size()?;
    let mut guard = TerminalGuard::enter(io::stdout())?;
    let result = tasks.block_on(run_in(
        demo,
        guard.writer_mut().expect("guard owns stdout"),
        size,
    ));
    let restored = guard.leave().map(|_| ());
    result.and(restored)
}
