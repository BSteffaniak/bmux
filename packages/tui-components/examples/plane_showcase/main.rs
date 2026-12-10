//! A plane of live components: tables, charts, code viewers and text arranged by
//! `bmux_arrange`, zooming from points through labels and reflowed widgets to live ones you can
//! click into and drive with the keyboard.
//!
//! Run with
//! `cargo run -p bmux_tui_components --example plane_showcase --features plane-arrange,table,chart,source-viewer,text-view`.
//!
//! Mouse: the wheel zooms around the pointer, dragging pans, a click selects, a click on the
//! selected item zooms to it, and a click inside a live item hands it the mouse and keyboard.
//! Keys: Tab selects the next item, Enter zooms to it (or, when it is live, hands it the keys),
//! Esc hands the keys back to the plane (or clears the selection), arrows pan, `+` / `-` zoom,
//! `f` fits the whole plane, and `q` or Ctrl-C quits.

mod scene;

use std::cell::OnceCell;
use std::io::{self, Write};
use std::rc::Rc;

use bmux_keyboard::KeyCode;
use bmux_tui::event::Event;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui::terminal::Terminal;
use bmux_tui::terminal_io::{TerminalGuard, terminal_size};
use bmux_tui_runtime::{
    Program, Runtime, RuntimeConfig, RuntimeEvent, RuntimeHandle, TerminalInput, TerminalPresenter,
    TimerId, Update,
};

use scene::Showcase;

const FRAME_TIMER: &str = "plane.frame";

#[derive(Debug)]
enum Message {
    InputFailed(io::Error),
}

struct App {
    showcase: Showcase,
    handle: Rc<OnceCell<RuntimeHandle<Message>>>,
}

impl App {
    fn handle(&self) -> &RuntimeHandle<Message> {
        self.handle
            .get()
            .expect("runtime handle attached before running")
    }

    fn render(&mut self, cx: &mut PaintCx<'_, '_>) {
        let area = cx.area();
        self.showcase
            .render(cx, Rect::new(0, 0, area.width, area.height));
    }

    fn schedule(&self, next: Option<std::time::Instant>) {
        if let Some(next) = next {
            self.handle()
                .schedule_timer(TimerId::new(FRAME_TIMER), next);
        }
    }
}

impl Program for App {
    type Message = Message;
    type Error = io::Error;

    fn update(&mut self, event: RuntimeEvent<Message>) -> io::Result<Update<Message>> {
        match event {
            RuntimeEvent::Message(Message::InputFailed(error)) => Err(error),
            RuntimeEvent::Timer(id) if id.as_str() == FRAME_TIMER => {
                let now = self.handle().now();
                let next = self.showcase.frame(now);
                self.schedule(next);
                Ok(Update::redraw())
            }
            RuntimeEvent::Timer(_) => Ok(Update::none()),
            RuntimeEvent::Terminal(event) => {
                if let Event::Key(key) = &event
                    && self.showcase.live.focused().is_none()
                    && (key.key == KeyCode::Char('q')
                        || (key.key == KeyCode::Char('c') && key.modifiers.ctrl))
                {
                    return Ok(Update::exit());
                }
                let now = self.handle().now();
                let handled = self.showcase.handle(&event, now);
                self.schedule(handled.next_frame);
                Ok(if handled.redraw {
                    Update::redraw()
                } else {
                    Update::none()
                })
            }
        }
    }
}

async fn run(writer: &mut impl Write, size: Size) -> io::Result<()> {
    let handle = Rc::new(OnceCell::new());
    let terminal = Terminal::new(writer, Rect::new(0, 0, size.width, size.height));
    let presenter = TerminalPresenter::new(terminal, App::render);
    let app = App {
        showcase: Showcase::new(),
        handle: Rc::clone(&handle),
    };
    let (runtime, runtime_handle) = Runtime::new(app, presenter, RuntimeConfig::default());
    let _ = handle.set(runtime_handle.clone());
    let mut input = TerminalInput::start::<App>(runtime_handle, Message::InputFailed);
    let result = runtime.run().await;
    input.shutdown().await;
    match result {
        Ok(_) => Ok(()),
        Err(bmux_tui_runtime::RuntimeError::Program { error, .. }) => Err(error),
        Err(bmux_tui_runtime::RuntimeError::Presenter { error, .. }) => Err(error),
    }
}

fn main() -> io::Result<()> {
    let tasks = switchy_async::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let size = terminal_size()?;
    let mut guard = TerminalGuard::enter(io::stdout())?;
    let result = tasks.block_on(run(guard.writer_mut().expect("guard owns stdout"), size));
    let restored = guard.leave().map(|_| ());
    result.and(restored)
}
