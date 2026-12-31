//! Terminal lifecycle and event adapter over `bmux_terminal`.

use std::io::{self, Write};
use std::pin::Pin;
// simulation-safe: one simulated process's, or of what runs the simulation
use std::sync::atomic::{AtomicU8, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bmux_terminal::cursor;
use bmux_terminal::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as TerminalEvent, EventStream, KeyEvent as TerminalKeyEvent,
    KeyModifiers as TerminalKeyModifiers, MouseButton as TerminalMouseButton,
    MouseEvent as TerminalMouseEvent, MouseEventKind as TerminalMouseEventKind,
    poll as terminal_poll, read as terminal_read,
};
use bmux_terminal::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    size as terminal_dimensions,
};
use bmux_terminal::{execute, queue};
use switchy_async::stream::{Stream, StreamExt};

use crate::event::{Event, FocusEvent, MouseButton, MouseEvent, MouseEventKind, MouseModifiers};
use crate::geometry::{Point, Size};
use bmux_terminal::keyboard::{key_event_is_release, key_event_to_stroke};

/// Return the current physical terminal size.
///
/// Widgets should consume the bounds supplied by their frame rather than call
/// this function directly. Terminal applications use it at the backend
/// boundary before constructing a [`crate::terminal::Terminal`].
///
/// # Errors
///
/// Returns any error reported while querying terminal dimensions.
pub fn terminal_size() -> io::Result<Size> {
    let (width, height) = terminal_dimensions()?;
    Ok(size_from_dimensions(width, height))
}

const fn size_from_dimensions(width: u16, height: u16) -> Size {
    Size::new(width, height)
}

/// RAII guard for raw mode and alternate-screen lifecycle.
///
/// The guard enables raw mode and enters the alternate screen on creation. On
/// drop it attempts to leave the alternate screen, show the cursor that a drawn
/// frame may have hidden, and disable raw mode.
pub struct TerminalGuard<W: Write> {
    writer: Option<W>,
    active: bool,
    keyboard_enhanced: bool,
}

impl<W: Write> TerminalGuard<W> {
    /// Enter raw-mode alternate-screen terminal lifecycle.
    ///
    /// # Errors
    ///
    /// Returns any error reported while enabling raw mode or entering the
    /// alternate screen.
    pub fn enter(mut writer: W) -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(error) = execute!(
            writer,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            let _ = disable_raw_mode();
            return Err(error);
        }
        let keyboard_enhanced = push_keyboard_enhancement_flags(&mut writer).is_ok();
        Ok(Self {
            writer: Some(writer),
            active: true,
            keyboard_enhanced,
        })
    }

    /// Return the wrapped writer, if the guard has not been consumed by `leave`.
    #[must_use]
    pub const fn writer(&self) -> Option<&W> {
        self.writer.as_ref()
    }

    /// Return the wrapped writer mutably, if the guard has not been consumed by `leave`.
    pub const fn writer_mut(&mut self) -> Option<&mut W> {
        self.writer.as_mut()
    }

    /// Leave alternate screen and raw mode, returning the wrapped writer.
    ///
    /// # Errors
    ///
    /// Returns any error reported while leaving the alternate screen or
    /// disabling raw mode.
    pub fn leave(mut self) -> io::Result<W> {
        self.leave_inner()?;
        self.active = false;
        let Some(writer) = self.writer.take() else {
            return Err(io::Error::other("terminal guard writer already taken"));
        };
        Ok(writer)
    }

    /// Suspend an owned direct terminal without dropping application state.
    /// Async presenters must reclaim pending output before calling this boundary.
    /// # Errors
    /// Reports pointer or terminal cleanup failure; raw-mode cleanup is always attempted.
    pub fn suspend<T: Write>(
        &mut self,
        terminal: &mut crate::terminal::Terminal<T>,
    ) -> io::Result<()> {
        let pointer = terminal.suspend();
        let modes = self.leave_inner();
        if modes.is_ok() {
            self.active = false;
        }
        pointer.and(modes)
    }

    /// Reacquire terminal modes after a successful suspend.
    /// # Errors
    /// Reports acquisition failures without claiming successful restoration.
    pub fn resume<T: Write>(
        &mut self,
        terminal: &mut crate::terminal::Terminal<T>,
    ) -> io::Result<()> {
        if self.active {
            return Err(io::Error::other("terminal modes already active"));
        }
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| io::Error::other("terminal writer unavailable"))?;
        enable_raw_mode()?;
        self.active = true;
        if let Err(error) = execute!(
            writer,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            let _ = self.leave_inner();
            return Err(error);
        }
        self.keyboard_enhanced = push_keyboard_enhancement_flags(writer).is_ok();
        terminal.resume();
        Ok(())
    }

    fn leave_inner(&mut self) -> io::Result<()> {
        let output = (|| {
            if let Some(writer) = &mut self.writer {
                if self.keyboard_enhanced {
                    pop_keyboard_enhancement_flags(writer)?;
                    self.keyboard_enhanced = false;
                }
                execute!(
                    writer,
                    DisableBracketedPaste,
                    DisableMouseCapture,
                    LeaveAlternateScreen,
                    cursor::Show
                )?;
            }
            Ok(())
        })();
        let raw = disable_raw_mode();
        output.and(raw)
    }
}

impl<W: Write> Drop for TerminalGuard<W> {
    fn drop(&mut self) {
        if self.active {
            if let Some(writer) = &mut self.writer {
                if self.keyboard_enhanced {
                    let _ = pop_keyboard_enhancement_flags(writer);
                    self.keyboard_enhanced = false;
                }
                let _ = execute!(
                    writer,
                    DisableBracketedPaste,
                    DisableMouseCapture,
                    LeaveAlternateScreen,
                    cursor::Show
                );
            }
            let _ = disable_raw_mode();
        }
    }
}

fn push_keyboard_enhancement_flags<W: Write>(writer: &mut W) -> io::Result<()> {
    use bmux_terminal::event::{KeyboardEnhancementFlags, PushKeyboardEnhancementFlags};

    queue!(
        writer,
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
        )
    )?;
    writer.flush()
}

fn pop_keyboard_enhancement_flags<W: Write>(writer: &mut W) -> io::Result<()> {
    queue!(writer, bmux_terminal::event::PopKeyboardEnhancementFlags)?;
    writer.flush()
}

#[cfg(any(unix, feature = "simulator"))]
pub mod input;

/// Who reads the process's terminal. 0: no owner, 1: exclusive raw owner, 2: permanent
/// shared-reader owner.
#[derive(Default)]
struct InputOwner(AtomicU8);

/// That of the simulated process, or of what runs the simulation.
#[cfg(feature = "simulator")]
fn input_owner() -> std::sync::Arc<InputOwner> {
    // simulation-safe: only what runs the simulation has this one
    static HOST: std::sync::OnceLock<std::sync::Arc<InputOwner>> = std::sync::OnceLock::new();

    if switchy_process::simulator::current().is_some() {
        switchy_simulation::process::state()
    } else {
        std::sync::Arc::clone(HOST.get_or_init(std::sync::Arc::default))
    }
}

#[cfg(not(feature = "simulator"))]
fn input_owner() -> &'static InputOwner {
    static OWNER: std::sync::OnceLock<InputOwner> = std::sync::OnceLock::new();
    OWNER.get_or_init(InputOwner::default)
}

/// Make `owner` the owner if there is none.
fn claim_input(owner: u8) -> Result<u8, u8> {
    input_owner()
        .0
        .compare_exchange(0, owner, Ordering::SeqCst, Ordering::SeqCst)
}

#[cfg(any(unix, feature = "simulator"))]
pub(super) fn claim_raw_input() -> bool {
    claim_input(1).is_ok()
}
#[cfg(any(unix, feature = "simulator"))]
pub(super) fn release_raw_input() {
    input_owner().0.store(0, Ordering::SeqCst);
}
fn claim_legacy_input() -> bool {
    matches!(claim_input(2), Ok(_) | Err(2))
}

/// Whether the process has initialized the shared `bmux_terminal` input reader.
#[must_use]
pub fn legacy_input_used() -> bool {
    input_owner().0.load(Ordering::SeqCst) == 2
}

/// Async terminal event stream converted into backend-neutral BMUX events.
pub struct TerminalEventStream {
    inner: Option<EventStream>,
}

impl TerminalEventStream {
    /// Create an event stream for the active terminal.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: claim_legacy_input().then(EventStream::new),
        }
    }

    /// Await the next supported terminal event.
    ///
    /// Unsupported terminal event kinds are skipped. Dropping the future or stream cancels the
    /// wait through the shared reader's platform waker.
    ///
    /// # Errors
    ///
    /// Returns any error reported by the terminal event stream.
    pub async fn next_event(&mut self) -> io::Result<Event> {
        loop {
            let event = self
                .inner
                .as_mut()
                .ok_or_else(|| io::Error::other("terminal input already owned"))?
                .next()
                .await
                .transpose()?
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::UnexpectedEof, "terminal event stream closed")
                })?;
            if let Some(event) = event_from_terminal(event) {
                return Ok(event);
            }
        }
    }
}

impl Stream for TerminalEventStream {
    type Item = io::Result<Event>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(inner) = self.inner.as_mut() else {
            return Poll::Ready(Some(Err(io::Error::other("terminal input already owned"))));
        };
        loop {
            match Pin::new(&mut *inner).poll_next(cx) {
                Poll::Ready(Some(Ok(event))) => {
                    if let Some(event) = event_from_terminal(event) {
                        return Poll::Ready(Some(Ok(event)));
                    }
                }
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl Default for TerminalEventStream {
    fn default() -> Self {
        Self::new()
    }
}

/// Poll for a terminal event and convert it to a BMUX TUI event.
///
/// Returns `Ok(None)` when no terminal event is ready before `timeout`, or
/// when the terminal reports an event kind that has no BMUX TUI representation.
///
/// # Errors
///
/// Returns any error reported while polling or reading events.
pub fn poll_event(timeout: Duration) -> io::Result<Option<Event>> {
    if !claim_legacy_input() {
        return Err(io::Error::other("terminal input already owned"));
    }
    if !terminal_poll(timeout)? {
        return Ok(None);
    }
    read_event()
}

/// Read one terminal event and convert it to a BMUX TUI event.
///
/// # Errors
///
/// Returns any error reported while reading events.
pub fn read_event() -> io::Result<Option<Event>> {
    if !claim_legacy_input() {
        return Err(io::Error::other("terminal input already owned"));
    }
    Ok(event_from_terminal(terminal_read()?))
}

/// Convert backend-neutral input into the terminal event vocabulary for existing consumers.
/// Internal tick/user events have no wire equivalent.
#[must_use]
pub fn event_to_terminal(event: crate::event::Event) -> Option<TerminalEvent> {
    use bmux_keyboard::KeyCode;
    use bmux_terminal::event::{
        KeyCode as C, KeyEvent, KeyModifiers as M, MouseButton as B, MouseEvent as Mouse,
        MouseEventKind as K,
    };
    Some(match event {
        crate::event::Event::Key(stroke) => {
            let code = match stroke.key {
                KeyCode::Char(ch) => C::Char(ch),
                KeyCode::Space => C::Char(' '),
                KeyCode::Enter => C::Enter,
                KeyCode::Tab => C::Tab,
                KeyCode::Backspace => C::Backspace,
                KeyCode::Delete => C::Delete,
                KeyCode::Escape => C::Esc,
                KeyCode::Up => C::Up,
                KeyCode::Down => C::Down,
                KeyCode::Left => C::Left,
                KeyCode::Right => C::Right,
                KeyCode::Home => C::Home,
                KeyCode::End => C::End,
                KeyCode::PageUp => C::PageUp,
                KeyCode::PageDown => C::PageDown,
                KeyCode::Insert => C::Insert,
                KeyCode::F(n) => C::F(n),
            };
            let mut modifiers = M::empty();
            for (enabled, flag) in [
                (stroke.modifiers.ctrl, M::CONTROL),
                (stroke.modifiers.alt, M::ALT),
                (stroke.modifiers.shift, M::SHIFT),
                (stroke.modifiers.super_key, M::SUPER),
                (stroke.modifiers.hyper, M::HYPER),
                (stroke.modifiers.meta, M::META),
            ] {
                if enabled {
                    modifiers.insert(flag);
                }
            }
            TerminalEvent::Key(KeyEvent::new(code, modifiers))
        }
        crate::event::Event::Paste(text) => TerminalEvent::Paste(text),
        crate::event::Event::Resize(size) => TerminalEvent::Resize(size.width, size.height),
        crate::event::Event::Focus(crate::event::FocusEvent::Gained) => TerminalEvent::FocusGained,
        crate::event::Event::Focus(crate::event::FocusEvent::Lost) => TerminalEvent::FocusLost,
        crate::event::Event::Mouse(mouse) => {
            let button = |button| match button {
                crate::event::MouseButton::Left => B::Left,
                crate::event::MouseButton::Middle => B::Middle,
                _ => B::Right,
            };
            let kind = match mouse.kind {
                crate::event::MouseEventKind::Down(b) => K::Down(button(b)),
                crate::event::MouseEventKind::Up(b) => K::Up(button(b)),
                crate::event::MouseEventKind::Drag(b) => K::Drag(button(b)),
                crate::event::MouseEventKind::Move => K::Moved,
                crate::event::MouseEventKind::ScrollUp => K::ScrollUp,
                crate::event::MouseEventKind::ScrollDown => K::ScrollDown,
                crate::event::MouseEventKind::ScrollLeft => K::ScrollLeft,
                crate::event::MouseEventKind::ScrollRight => K::ScrollRight,
            };
            let mut modifiers = M::empty();
            if mouse.modifiers.ctrl {
                modifiers.insert(M::CONTROL);
            }
            if mouse.modifiers.alt {
                modifiers.insert(M::ALT);
            }
            if mouse.modifiers.shift {
                modifiers.insert(M::SHIFT);
            }
            TerminalEvent::Mouse(Mouse {
                kind,
                column: mouse.position.x,
                row: mouse.position.y,
                modifiers,
            })
        }
        crate::event::Event::Tick | crate::event::Event::User(_) => return None,
    })
}

/// Convert a terminal event into a BMUX TUI event.
#[must_use]
pub fn event_from_terminal(event: TerminalEvent) -> Option<Event> {
    match event {
        TerminalEvent::Key(key) => key_from_terminal(key).map(Event::Key),
        TerminalEvent::Mouse(mouse) => Some(Event::Mouse(mouse_from_terminal(mouse))),
        TerminalEvent::Resize(width, height) => Some(Event::Resize(Size::new(width, height))),
        TerminalEvent::FocusGained => Some(Event::Focus(FocusEvent::Gained)),
        TerminalEvent::FocusLost => Some(Event::Focus(FocusEvent::Lost)),
        TerminalEvent::Paste(text) => Some(Event::Paste(text)),
    }
}

/// Convert a terminal key event into a BMUX keyboard stroke, in typed
/// notation (Shift+J is `Char('J')` + Shift; see [`bmux_keyboard::KeyStroke::typed`]).
///
/// The space bar is `Char(' ')`, the text it types, whether Shift is held or not.
#[must_use]
pub const fn key_from_terminal(key: TerminalKeyEvent) -> Option<bmux_keyboard::KeyStroke> {
    if key_event_is_release(&key) {
        return None;
    }

    match key_event_to_stroke(&key) {
        Some(mut stroke) => {
            if matches!(stroke.key, bmux_keyboard::KeyCode::Space) {
                stroke.key = bmux_keyboard::KeyCode::Char(' ');
                stroke.modifiers.shift = false;
            }
            Some(stroke.typed())
        }
        None => None,
    }
}

/// Convert terminal mouse event data.
#[must_use]
pub const fn mouse_from_terminal(mouse: TerminalMouseEvent) -> MouseEvent {
    MouseEvent::new(
        mouse_kind_from_terminal(mouse.kind),
        Point::new(mouse.column, mouse.row),
    )
    .with_modifiers(mouse_modifiers_from_terminal(mouse.modifiers))
}

const fn mouse_button_from_terminal(button: TerminalMouseButton) -> MouseButton {
    match button {
        TerminalMouseButton::Left => MouseButton::Left,
        TerminalMouseButton::Right => MouseButton::Right,
        TerminalMouseButton::Middle => MouseButton::Middle,
    }
}

const fn mouse_kind_from_terminal(kind: TerminalMouseEventKind) -> MouseEventKind {
    match kind {
        TerminalMouseEventKind::Down(button) => {
            MouseEventKind::Down(mouse_button_from_terminal(button))
        }
        TerminalMouseEventKind::Up(button) => {
            MouseEventKind::Up(mouse_button_from_terminal(button))
        }
        TerminalMouseEventKind::Drag(button) => {
            MouseEventKind::Drag(mouse_button_from_terminal(button))
        }
        TerminalMouseEventKind::Moved => MouseEventKind::Move,
        TerminalMouseEventKind::ScrollUp => MouseEventKind::ScrollUp,
        TerminalMouseEventKind::ScrollDown => MouseEventKind::ScrollDown,
        TerminalMouseEventKind::ScrollLeft => MouseEventKind::ScrollLeft,
        TerminalMouseEventKind::ScrollRight => MouseEventKind::ScrollRight,
    }
}

const fn mouse_modifiers_from_terminal(modifiers: TerminalKeyModifiers) -> MouseModifiers {
    MouseModifiers {
        shift: modifiers.contains(TerminalKeyModifiers::SHIFT),
        alt: modifiers.contains(TerminalKeyModifiers::ALT),
        ctrl: modifiers.contains(TerminalKeyModifiers::CONTROL),
    }
}

#[cfg(test)]
mod tests {
    use bmux_terminal::event::{KeyEvent, KeyEventKind, KeyEventState};

    use super::{
        event_from_terminal, key_from_terminal, poll_event, read_event, size_from_dimensions,
        terminal_size,
    };
    use crate::event::{Event, FocusEvent, MouseButton, MouseEventKind};

    /// Programs match the text a key types.
    #[test]
    fn the_space_bar_is_the_character_it_types() {
        use bmux_terminal::event::{KeyCode, KeyModifiers};
        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            assert_eq!(
                key_from_terminal(KeyEvent::new(KeyCode::Char(' '), modifiers)),
                Some(bmux_keyboard::KeyStroke::simple(
                    bmux_keyboard::KeyCode::Char(' ')
                ))
            );
        }
    }

    #[test]
    fn terminal_guard_module_compiles() {
        let _ = core::mem::size_of::<Option<super::TerminalGuard<Vec<u8>>>>();
        let _ = poll_event as fn(std::time::Duration) -> std::io::Result<Option<Event>>;
        let _ = read_event as fn() -> std::io::Result<Option<Event>>;
        let _ = terminal_size as fn() -> std::io::Result<crate::geometry::Size>;
    }

    #[test]
    fn converts_terminal_dimensions_to_bmux_size() {
        assert_eq!(
            size_from_dimensions(144, 52),
            crate::geometry::Size::new(144, 52)
        );
    }

    #[test]
    fn converts_key_events() {
        let key = KeyEvent {
            code: bmux_terminal::event::KeyCode::Char('x'),
            modifiers: bmux_terminal::event::KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
            alternates: bmux_terminal::event::KeyAlternates::default(),
        };

        let stroke = key_from_terminal(key).expect("key should convert");

        assert_eq!(stroke.key, bmux_keyboard::KeyCode::Char('x'));
        assert!(stroke.modifiers.ctrl);
    }

    #[test]
    fn converts_shifted_letters_to_typed_notation() {
        for code in ['J', 'j'] {
            let key = KeyEvent {
                code: bmux_terminal::event::KeyCode::Char(code),
                modifiers: bmux_terminal::event::KeyModifiers::SHIFT,
                kind: KeyEventKind::Press,
                state: KeyEventState::NONE,
                alternates: bmux_terminal::event::KeyAlternates::default(),
            };
            let stroke = key_from_terminal(key).expect("key should convert");
            assert_eq!(stroke.key, bmux_keyboard::KeyCode::Char('J'));
            assert!(stroke.modifiers.shift);
        }
    }

    #[test]
    fn ignores_key_release_events() {
        let key = KeyEvent {
            code: bmux_terminal::event::KeyCode::Char('x'),
            modifiers: bmux_terminal::event::KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
            alternates: bmux_terminal::event::KeyAlternates::default(),
        };

        assert_eq!(key_from_terminal(key), None);
    }

    #[test]
    fn preserves_super_and_meta_char_modifiers() {
        let key = KeyEvent {
            code: bmux_terminal::event::KeyCode::Char('c'),
            modifiers: bmux_terminal::event::KeyModifiers::SUPER
                | bmux_terminal::event::KeyModifiers::META,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
            alternates: bmux_terminal::event::KeyAlternates::default(),
        };

        let stroke = key_from_terminal(key).expect("key should convert");

        assert_eq!(stroke.key, bmux_keyboard::KeyCode::Char('c'));
        assert!(stroke.modifiers.super_key);
        assert!(stroke.modifiers.meta);
    }

    #[test]
    fn converts_resize_focus_and_paste_events() {
        assert_eq!(
            event_from_terminal(bmux_terminal::event::Event::Resize(80, 24)),
            Some(Event::Resize(crate::geometry::Size::new(80, 24)))
        );
        assert_eq!(
            event_from_terminal(bmux_terminal::event::Event::FocusGained),
            Some(Event::Focus(FocusEvent::Gained))
        );
        assert_eq!(
            event_from_terminal(bmux_terminal::event::Event::Paste("hi".to_owned())),
            Some(Event::Paste("hi".to_owned()))
        );
    }

    #[test]
    fn converts_mouse_events() {
        let event = event_from_terminal(bmux_terminal::event::Event::Mouse(
            bmux_terminal::event::MouseEvent {
                kind: bmux_terminal::event::MouseEventKind::Down(
                    bmux_terminal::event::MouseButton::Left,
                ),
                column: 4,
                row: 7,
                modifiers: bmux_terminal::event::KeyModifiers::ALT,
            },
        ));

        let Some(Event::Mouse(mouse)) = event else {
            panic!("expected mouse event");
        };
        assert_eq!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
        assert_eq!(mouse.position, crate::geometry::Point::new(4, 7));
        assert!(mouse.modifiers.alt);
    }
}
