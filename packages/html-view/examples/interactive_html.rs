//! Run an HTML page with scripts in the terminal and forward keys and the
//! mouse to it, for manual checks.
//!
//! ```sh
//! cargo run -p bmux_html_view --example interactive_html -- page.html
//! ```
//!
//! * Tab and Shift+Tab move focus through the page's focus targets.
//! * Other keys, typing, clicks, and the wheel go to the page (the wheel
//!   scrolls). Ctrl+C quits.
//! * The bottom row shows what the page asked the host to do (links, form
//!   submissions, navigation, bridge messages on `window.host`) and its
//!   latest console message.
//!
//! Relative assets resolve against the file's directory. Network requests are
//! denied. Islands (canvases, SVG, images) show their text fallback.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_html::models::{
    Activation, InputEvent, Modifiers, PagePolicy, PointerAction, PointerButton, Viewport,
};
use bmux_html::{AssetRequest, BridgeConfig, Document, HtmlEngine};
use bmux_html_view::{HtmlView, HtmlViewOptions, HtmlViewState};
use bmux_keyboard::KeyCode;
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::terminal_io::{TerminalGuard, poll_event, terminal_size};
use bmux_tui::text::Line;

/// The DOM key value for a key press, if the page should see it (keys are in
/// typed notation, so Shift+A is already `A`).
fn dom_key(code: KeyCode) -> Option<String> {
    Some(match code {
        KeyCode::Char(ch) => ch.to_string(),
        KeyCode::Space => " ".into(),
        KeyCode::Enter => "Enter".into(),
        KeyCode::Backspace => "Backspace".into(),
        KeyCode::Delete => "Delete".into(),
        KeyCode::Escape => "Escape".into(),
        KeyCode::Up => "ArrowUp".into(),
        KeyCode::Down => "ArrowDown".into(),
        KeyCode::Left => "ArrowLeft".into(),
        KeyCode::Right => "ArrowRight".into(),
        KeyCode::Home => "Home".into(),
        KeyCode::End => "End".into(),
        _ => return None,
    })
}

fn describe(activation: &Activation) -> String {
    match activation {
        Activation::Link { href, .. } => format!("link: {href}"),
        Activation::Toggled { open, .. } => {
            format!("toggled: {}", if *open { "open" } else { "closed" })
        }
        Activation::Submit {
            method,
            action,
            fields,
            ..
        } => {
            format!(
                "submit {method} {}: {fields:?}",
                action.as_deref().unwrap_or("(no action)")
            )
        }
        Activation::Navigate { href, .. } => format!("navigate: {href}"),
        Activation::Traverse { delta } => format!("history: {delta}"),
        Activation::OpenWindow {
            href,
            target,
            noopener,
            ..
        } => format!(
            "open {target}: {href}{}",
            if *noopener { " (noopener)" } else { "" }
        ),
        Activation::PostMessage { handle, data, .. } => format!("post to window {handle}: {data}"),
        Activation::CloseWindow { handle } => format!("close window {handle}"),
        Activation::HostMessage {
            bridge,
            method,
            payload,
        } => format!("{bridge}.{method}({payload})"),
    }
}

fn load(path: &PathBuf) -> Result<Document, Box<dyn std::error::Error>> {
    let source = std::fs::read_to_string(path)?;
    let dir = path
        .canonicalize()?
        .parent()
        .map(PathBuf::from)
        .ok_or("the page has no directory")?;
    let base = format!("file://{}/", dir.display());
    let resolver = move |request: &AssetRequest| {
        let relative = request.relative_path.as_deref()?;
        if relative.split('/').any(|part| part == "..") {
            return None;
        }
        std::fs::read(dir.join(relative)).ok()
    };
    Ok(HtmlEngine::native()
        .with_resolver(Arc::new(resolver))
        .with_bridge(BridgeConfig::new("host", ["send"]))
        .load(&source, Some(&base), PagePolicy::default())?)
}

#[allow(clippy::too_many_lines)]
// One event loop: input, ticks, layout, and painting in order.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = PathBuf::from(
        std::env::args()
            .nth(1)
            .ok_or("usage: interactive_html PAGE.html")?,
    );
    let document = load(&path)?;
    let options = HtmlViewOptions {
        fallback_hint: Some("open in a browser to see it".to_string()),
        ..HtmlViewOptions::new("example")
    };
    let mut state = HtmlViewState::default();
    let mut status = String::from("Tab: focus · Ctrl+C: quit");
    let mut guard = TerminalGuard::enter(std::io::stdout())?;
    let started = Instant::now();
    let mut snapshot: Option<Arc<bmux_html::models::LayoutSnapshot>> = None;
    let mut dirty = true;
    loop {
        let size = terminal_size()?;
        let view_rows = size.height.saturating_sub(1).max(1);
        let viewport = Viewport::new(size.width.max(1), view_rows);
        if dirty
            || snapshot
                .as_ref()
                .is_none_or(|s: &Arc<_>| s.viewport != Some(viewport))
        {
            snapshot = Some(document.layout(viewport));
            dirty = false;
        }
        let Some(current) = snapshot.clone() else {
            continue;
        };
        let mut buffer = Buffer::empty(Rect::new(0, 0, size.width, size.height));
        {
            let mut frame = Frame::new(&mut buffer);
            let mut cx = PaintCx::new(&mut frame);
            cx.paint_component(
                &HtmlView::new(&current, &state, &options),
                Rect::new(0, 0, size.width, view_rows),
            );
        }
        buffer.write_line(
            Rect::new(0, size.height.saturating_sub(1), size.width, 1),
            &Line::from(status.as_str()),
        );
        if let Some(writer) = guard.writer_mut() {
            write!(writer, "\x1b[H")?;
            bmux_tui::ansi::write_ansi_frame(writer, &buffer, None)?;
            writer.flush()?;
        }

        let changed = document.tick(started.elapsed())?;
        dirty |= changed.layout || changed.paint;
        let mut outcome = None;
        match poll_event(Duration::from_millis(16))? {
            Some(Event::Key(stroke)) => {
                let m = stroke.modifiers;
                if m.ctrl && stroke.key == KeyCode::Char('c') {
                    break;
                }
                if stroke.key == KeyCode::Tab {
                    let focus = state.focus_next(&current, u32::from(view_rows), m.shift);
                    outcome = Some(document.dispatch(InputEvent::Focus { node: focus })?);
                } else if let Some(key) = dom_key(stroke.key) {
                    outcome = Some(document.dispatch(InputEvent::Key {
                        key,
                        modifiers: Modifiers {
                            shift: m.shift,
                            ctrl: m.ctrl,
                            alt: m.alt,
                            meta: m.meta || m.super_key,
                        },
                    })?);
                }
            }
            Some(Event::Paste(text)) => {
                outcome = Some(document.dispatch(InputEvent::Text { text })?);
            }
            Some(Event::Mouse(mouse)) => {
                let point = state.document_point(mouse.position);
                let modifiers = Modifiers {
                    shift: mouse.modifiers.shift,
                    ctrl: mouse.modifiers.ctrl,
                    alt: mouse.modifiers.alt,
                    meta: false,
                };
                let button = |button: MouseButton| match button {
                    MouseButton::Left => PointerButton::Primary,
                    MouseButton::Right => PointerButton::Secondary,
                    MouseButton::Middle | MouseButton::Other(_) => PointerButton::Auxiliary,
                };
                let event = match mouse.kind {
                    MouseEventKind::Down(b) => Some((PointerAction::Down, button(b))),
                    MouseEventKind::Up(b) => Some((PointerAction::Up, button(b))),
                    MouseEventKind::Move | MouseEventKind::Drag(_) => {
                        Some((PointerAction::Move, PointerButton::Primary))
                    }
                    // The page scrolls its scroll containers; what they leave comes back
                    // as unconsumed scroll for the view.
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        let delta_rows = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                            -bmux_html_view::WHEEL_ROWS
                        } else {
                            bmux_html_view::WHEEL_ROWS
                        };
                        outcome = Some(document.dispatch(InputEvent::Wheel {
                            point,
                            delta_cols: 0,
                            delta_rows,
                            modifiers,
                        })?);
                        None
                    }
                    _ => None,
                };
                if let Some((action, button)) = event {
                    outcome = Some(document.dispatch(InputEvent::Pointer {
                        action,
                        point,
                        button,
                        modifiers,
                    })?);
                }
            }
            _ => {}
        }
        let mut activations = document.take_activations()?;
        if let Some(outcome) = outcome {
            state.focus = outcome.focus;
            if let Some(request) = outcome.unconsumed_scroll {
                state.scroll_request(&current, u32::from(view_rows), request);
            }
            if let Some(rect) = outcome.reveal {
                state.scroll_to(&current, u32::from(view_rows), rect);
            }
            dirty |= outcome.dirty.layout || outcome.dirty.paint;
            activations.splice(0..0, outcome.activations);
        }
        if let Some(last) = activations.last() {
            status = describe(last);
            dirty = true;
        }
        if let Some(message) = document.take_console()?.last() {
            status = format!("console: {}", message.text.lines().next().unwrap_or(""));
            dirty = true;
        }
    }
    drop(guard);
    Ok(())
}
