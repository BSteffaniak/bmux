//! An interactive `PanelLayout`: drag dividers and titles, use the window controls, and the
//! `ctrl+w` keys. `q` quits.

use std::cell::RefCell;
use std::io::{Stdout, stdout};
use std::time::Duration;

use bmux_error::Result;
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx};
use bmux_tui::composition::TextBlock;
use bmux_tui::event::Event;
use bmux_tui::geometry::{Rect, Size as CellSize};
use bmux_tui::terminal::Terminal;
use bmux_tui::terminal_io::{TerminalGuard, poll_event};
use bmux_tui_components::panel_layout::{
    PanelContent, PanelEvent, PanelLayout, PanelLayoutComponent, PanelSpec, Size, column, panel,
    row, stack,
};

fn layout() -> PanelLayout<&'static str> {
    PanelLayout::new(row([
        panel("files").size(Size::cells(24)),
        column([
            panel("editor").fill(),
            stack(["terminal", "problems", "output"]),
        ])
        .fill(),
        panel("outline").size(Size::cells(22)),
    ]))
    .with_spec(&"editor", PanelSpec::new().closable(false).min(20, 4))
    .with_spec(&"outline", PanelSpec::new().hide_below(90).priority(1))
}

fn body(key: &str) -> String {
    format!(
        "{key}\n\nDrag the title to move this panel:\n- onto a title to stack it\n- near an \
         edge to dock it there\n- in the middle to swap\n\nctrl+w then h/j/k/l, H/J/K/L,\n<, >, \
         -, +, z, m, c, t, R"
    )
}

fn main() -> Result<()> {
    let layout = RefCell::new(layout());
    let mut area = Rect::new(0, 0, 100, 30);
    let mut status = String::from("q quits");
    let mut guard = TerminalGuard::enter(stdout())?;
    let result = {
        let writer = guard.writer_mut().expect("guard should own stdout");
        let mut terminal = Terminal::new(writer, area);
        let component = |status: &str| {
            let _ = status;
            PanelLayoutComponent::new("panels", &layout)
                .contents(|key| PanelContent::new(*key, TextBlock::new(body(key))))
        };
        let result = (|| -> Result<()> {
            let mut dirty = true;
            loop {
                let footer = status.clone();
                if dirty {
                    dirty = false;
                    terminal.draw(|cx| {
                        let component = component(&footer);
                        let node = component.layout(
                            Constraints::tight(CellSize::new(area.width, area.height)),
                            &mut LayoutCx::new(),
                        );
                        component.paint(&node, cx);
                    })?;
                }
                let Some(event) = poll_event(Duration::from_millis(100))? else {
                    continue;
                };
                dirty = true;
                terminal.observe_event(&event);
                match event {
                    Event::Key(stroke) if should_quit(stroke) => break,
                    Event::Resize(size) => {
                        area = Rect::new(0, 0, size.width, size.height);
                        terminal.resize(area);
                    }
                    event => {
                        let component = component(&status);
                        let node = component.layout(
                            Constraints::tight(CellSize::new(area.width, area.height)),
                            &mut LayoutCx::new(),
                        );
                        let mut cx = EventCx::new(&node);
                        component.event(&event, &node, &mut cx);
                    }
                }
                let mut layout = layout.borrow_mut();
                if let Some(refusal) = layout.take_refusal() {
                    status = refusal.message().to_owned();
                }
                for event in layout.drain_events() {
                    if let PanelEvent::Closed(key) = event {
                        status = format!("closed {key}; ctrl+w R resets");
                    }
                }
            }
            Ok(())
        })();
        combine(result, terminal.restore_pointer().map_err(Into::into))
    };
    let restoration = guard.leave().map(|_stdout: Stdout| ()).map_err(Into::into);
    combine(result, restoration)
}

fn combine(result: Result<()>, restoration: Result<()>) -> Result<()> {
    match (result, restoration) {
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn should_quit(stroke: KeyStroke) -> bool {
    stroke.key == KeyCode::Char('q')
        || (stroke.key == KeyCode::Char('c')
            && stroke.modifiers
                == Modifiers {
                    ctrl: true,
                    ..Modifiers::NONE
                })
}
