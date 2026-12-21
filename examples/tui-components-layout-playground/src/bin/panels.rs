//! An interactive `PanelLayout`: drag dividers and titles, use the window controls, and the
//! `ctrl+w` keys. Narrower than 120 columns the outline moves under the editor; narrower than
//! 80 the files panel hides unless F4 showed it; shorter than 12 rows the editor shows alone
//! without chrome. F2 toggles the accordion mode, F3 the zoom mode (`esc` leaves it). `q` quits.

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
    Direction, PanelContent, PanelEvent, PanelLayout, PanelLayoutComponent, PanelLayoutOptions,
    PanelMode, PanelSpec, Size, Target, column, panel, row, stack,
};

fn layout() -> PanelLayout<&'static str> {
    let mut layout = PanelLayout::new(row([
        panel("files").size(Size::cells(24)),
        column([
            panel("editor").fill(),
            stack(["terminal", "problems", "output"]),
        ])
        .grow_focused(3)
        .fill(),
        panel("outline").size(Size::cells(22)),
    ]))
    .with_options(PanelLayoutOptions {
        focus_only_below_height: Some(12),
        bare_when_alone: true,
        ..PanelLayoutOptions::default()
    })
    .with_spec(
        &"editor",
        PanelSpec::new().closable(false).min(20, 4).primary(true),
    )
    .with_spec(
        &"files",
        PanelSpec::new().auto_hide_below(80).hide_below(50),
    )
    .relocate_below(
        &"outline",
        120,
        Target::Edge {
            of: "editor",
            side: Direction::Down,
        },
    );
    // Eight rows under the editor, until the user resizes it there.
    let rule = layout
        .relocation(&"outline")
        .cloned()
        .map(|rule| rule.size(Size::cells(8)));
    layout.set_relocation(&"outline", rule);
    layout
}

fn body(key: &str) -> String {
    format!(
        "{key}\n\nDrag the title to move this panel:\n- onto a title to stack it\n- near an \
         edge to dock it there\n- in the middle to swap\n\nctrl+w then h/j/k/l, H/J/K/L,\n<, >, \
         -, +, z, m, c, t, R\n\nF2 accordion, F3 zoom, F4 files"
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
                    Event::Key(stroke) if is_layout_key(stroke) => {
                        let mut layout = layout.borrow_mut();
                        match stroke.key {
                            KeyCode::F(2) => {
                                let mode = if layout.mode() == PanelMode::Normal {
                                    PanelMode::Accordion { hide: false }
                                } else {
                                    PanelMode::Normal
                                };
                                layout.set_mode(mode);
                            }
                            KeyCode::F(3) => {
                                let mode = if layout.mode() == PanelMode::Zoom {
                                    PanelMode::Normal
                                } else {
                                    PanelMode::Zoom
                                };
                                layout.set_mode(mode);
                            }
                            KeyCode::F(4) => {
                                if layout.is_shown(&"files") {
                                    let _ = layout.close(&"files");
                                } else {
                                    let _ = layout.reveal(&"files");
                                }
                            }
                            _ => {}
                        }
                    }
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

fn is_layout_key(stroke: KeyStroke) -> bool {
    stroke.modifiers == Modifiers::NONE && matches!(stroke.key, KeyCode::F(2..=4))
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
