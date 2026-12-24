//! What each platform's window system reports for the keys and wheels that differ between
//! them, and what the attachment is told. The native events are given as winit reports them.
use super::*;
use winit::keyboard::{KeyCode as Code, NamedKey as Named};

/// A key as winit reports it, translated with the modifiers known so far.
fn key(
    adapter: &InputAdapter,
    code: Code,
    logical: &Key,
    text: Option<&str>,
    state: ElementState,
) -> KeyEvent {
    use winit::keyboard::KeyLocation;
    let physical = winit::keyboard::PhysicalKey::Code(code);
    let location = match code {
        Code::Numpad1 | Code::NumpadEnter => KeyLocation::Numpad,
        Code::ShiftLeft => KeyLocation::Left,
        Code::ShiftRight => KeyLocation::Right,
        _ => KeyLocation::Standard,
    };
    match adapter.key_event(physical, logical, None, location, text, state, false) {
        Some(InputEvent::Key(key)) => key,
        other => panic!("{code:?} became {other:?}"),
    }
}

fn press(adapter: &InputAdapter, code: Code, logical: &Key, text: Option<&str>) -> KeyEvent {
    key(adapter, code, logical, text, ElementState::Pressed)
}

fn character(text: &str) -> Key {
    Key::Character(text.into())
}

fn hold(adapter: &mut InputAdapter, state: ModifiersState) {
    let event = WindowEvent::ModifiersChanged(state.into());
    assert_eq!(adapter.window_event(&event), None);
}

/// The keypad's meaning follows Num Lock, while its physical key says it was the keypad.
#[test]
fn the_keypad_types_digits_or_moves_and_stays_recognizable() {
    let adapter = InputAdapter::default();
    let digit = press(&adapter, Code::Numpad1, &character("1"), Some("1"));
    assert_eq!(digit.logical, LogicalKey::Character("1".into()));
    assert_eq!(digit.text.as_deref(), Some("1"));

    let end = press(&adapter, Code::Numpad1, &Key::Named(Named::End), None);
    assert_eq!(end.logical, LogicalKey::Named(NamedKey::End));
    assert_eq!(end.text, None);

    let row = press(&adapter, Code::Digit1, &character("1"), Some("1"));
    assert_eq!(digit.physical, end.physical);
    assert_ne!(digit.physical, row.physical);

    let enter = Key::Named(Named::Enter);
    let keypad = press(&adapter, Code::NumpadEnter, &enter, Some("\r"));
    let main = press(&adapter, Code::Enter, &enter, Some("\r"));
    assert_eq!(keypad.logical, main.logical);
    assert_ne!(keypad.physical, main.physical);
}

/// macOS types characters with Option: the character and the held key are both reported, so
/// the attachment decides which one counts.
#[test]
fn option_characters_and_dead_keys_keep_the_modifier() {
    let mut adapter = InputAdapter::default();
    hold(&mut adapter, ModifiersState::ALT);
    let composed = press(&adapter, Code::KeyO, &character("ø"), Some("ø"));
    assert_eq!(composed.logical, LogicalKey::Character("ø".into()));
    assert_eq!(composed.text.as_deref(), Some("ø"));
    assert!(composed.modifiers.alt);

    let dead = press(&adapter, Code::KeyE, &Key::Dead(Some('´')), None);
    assert_eq!(dead.logical, LogicalKey::Dead(Some('´')));
    assert_eq!(dead.text, None);
    assert!(dead.modifiers.alt);
}

/// Wayland reports a modifier's key before its new state, X11 sometimes after. Either way the
/// key itself is an event without text, and the keys after both carry the modifier.
#[test]
fn modifier_keys_are_events_whichever_order_their_state_arrives_in() {
    let shift = Key::Named(Named::Shift);
    for state_first in [false, true] {
        let mut adapter = InputAdapter::default();
        if state_first {
            hold(&mut adapter, ModifiersState::SHIFT);
        }
        let pressed = press(&adapter, Code::ShiftLeft, &shift, None);
        assert_eq!(pressed.logical, LogicalKey::Named(NamedKey::Shift));
        assert_eq!(pressed.phase, KeyPhase::Press);
        assert_eq!(pressed.text, None);
        assert_eq!(pressed.modifiers.shift, state_first);
        if !state_first {
            hold(&mut adapter, ModifiersState::SHIFT);
        }
        let right = press(&adapter, Code::ShiftRight, &shift, None);
        assert_ne!(pressed.physical, right.physical);
        let typed = press(&adapter, Code::KeyA, &character("A"), Some("A"));
        assert!(typed.modifiers.shift);

        hold(&mut adapter, ModifiersState::empty());
        let released = key(
            &adapter,
            Code::ShiftLeft,
            &shift,
            None,
            ElementState::Released,
        );
        assert_eq!(released.phase, KeyPhase::Release);
        assert_eq!(released.modifiers, Modifiers::default());
    }
}

/// Leaving the window ends every held modifier (its release goes to another window). Entering
/// again with one held reports its state, without a key press on Wayland.
#[test]
fn modifiers_end_with_focus_and_return_with_their_state() {
    let mut adapter = InputAdapter::default();
    hold(&mut adapter, ModifiersState::CONTROL | ModifiersState::ALT);
    adapter.window_event(&WindowEvent::Focused(false));
    adapter.window_event(&WindowEvent::Focused(true));
    let plain = press(&adapter, Code::KeyC, &character("c"), Some("c"));
    assert_eq!(plain.modifiers, Modifiers::default());

    hold(&mut adapter, ModifiersState::CONTROL);
    let chord = press(&adapter, Code::KeyC, &character("c"), Some("\u{3}"));
    assert!(chord.modifiers.control && !chord.modifiers.alt);
}

/// X11 wheels count lines and Wayland touchpads pixels: the same distance over a cell scrolls
/// the same, on both axes, and an axis without a finite distance not at all.
#[test]
fn wheel_lines_and_touchpad_pixels_scroll_alike() {
    let cell = [9.0, 18.0];
    let lines = ScrollDelta::Lines { x: 2.0, y: -1.5 };
    let pixels = ScrollDelta::Pixels { x: 18.0, y: -27.0 };
    assert_eq!(scroll_lines(lines, cell), scroll_lines(pixels, cell));
    let broken = ScrollDelta::Pixels {
        x: f64::INFINITY,
        y: 18.0,
    };
    assert_eq!(scroll_lines(broken, cell), [0.0, 1.0]);
}
