//! `From` conversions between the terminal input types and their generated
//! contract counterparts.

use super::bpdl::tui_input as wire;
use crate::event::{Event, EventOutcome, FocusEvent, MouseButton, MouseEvent, MouseEventKind};
use crate::geometry::{Point, Size};
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_text_edit::{TextDelete, TextEditCommand, TextMotion};

/// Both `From` conversions between a Rust type and its generated counterpart,
/// field by field (`$field`s) for a struct, or case by case for an enum whose
/// cases carry the same values (`$unit` cases carry none, `$value` cases one
/// that converts with `From`).
macro_rules! mirror {
    (struct $rust:ty, $wire:ty { $($field:ident),* $(,)? }) => {
        impl From<$rust> for $wire {
            fn from(value: $rust) -> Self {
                Self { $($field: value.$field.into()),* }
            }
        }
        impl From<$wire> for $rust {
            fn from(value: $wire) -> Self {
                Self { $($field: value.$field.into()),* }
            }
        }
    };
    (enum $rust:ident, $wire:ty { $($unit:ident),* $(,)? } { $($value:ident),* $(,)? }) => {
        impl From<$rust> for $wire {
            fn from(value: $rust) -> Self {
                match value {
                    $($rust::$unit => Self::$unit,)*
                    $($rust::$value(value) => Self::$value(value.into()),)*
                }
            }
        }
        impl From<$wire> for $rust {
            fn from(value: $wire) -> Self {
                type Wire = $wire;
                match value {
                    $(Wire::$unit => Self::$unit,)*
                    $(Wire::$value(value) => Self::$value(value.into()),)*
                }
            }
        }
    };
}

mirror!(enum KeyCode, wire::KeyCode {
    Enter, Tab, Backspace, Delete, Escape, Space, Up, Down, Left, Right, Home, End, PageUp,
    PageDown, Insert,
} { Char, F });
mirror!(struct Modifiers, wire::Modifiers { ctrl, alt, shift, super_key, hyper, meta });
mirror!(struct KeyStroke, wire::KeyStroke { key, modifiers });
mirror!(struct Point, wire::Point { x, y });
mirror!(struct Size, wire::Size { width, height });
mirror!(enum MouseButton, wire::MouseButton { Left, Right, Middle } { Other });
mirror!(enum MouseEventKind, wire::MouseEventKind {
    Move, ScrollUp, ScrollDown, ScrollLeft, ScrollRight,
} { Down, Up, Drag });
mirror!(struct crate::event::MouseModifiers, wire::MouseModifiers { shift, alt, ctrl });
mirror!(struct MouseEvent, wire::MouseEvent { kind, position, modifiers });
mirror!(enum FocusEvent, wire::FocusEvent { Gained, Lost } {});
mirror!(enum Event, wire::Event { Tick } { Key, Mouse, Resize, Paste, Focus, User });
mirror!(enum EventOutcome, wire::EventOutcome { Ignored, Handled, Redraw } {});
mirror!(enum TextDelete, wire::TextDelete {
    Backward, Forward, WordBackward, WordForward, ToLineStart, ToLineEnd, ToStart, ToEnd,
} {});
mirror!(enum TextEditCommand, wire::TextEditCommand { Clear } {
    Insert, InsertString, Paste, Move, Delete,
});

impl From<TextMotion> for wire::TextMotion {
    fn from(value: TextMotion) -> Self {
        match value {
            TextMotion::Left => Self::Left,
            TextMotion::Right => Self::Right,
            TextMotion::WordLeft => Self::WordLeft,
            TextMotion::WordRight => Self::WordRight,
            TextMotion::Start => Self::Start,
            TextMotion::End => Self::End,
            TextMotion::LineStart => Self::LineStart,
            TextMotion::Absolute(index) => Self::Absolute(u64::try_from(index).unwrap_or(u64::MAX)),
            TextMotion::VisualUp => Self::VisualUp,
            TextMotion::VisualDown => Self::VisualDown,
            TextMotion::LineEnd => Self::LineEnd,
        }
    }
}

impl From<wire::TextMotion> for TextMotion {
    fn from(value: wire::TextMotion) -> Self {
        match value {
            wire::TextMotion::Left => Self::Left,
            wire::TextMotion::Right => Self::Right,
            wire::TextMotion::WordLeft => Self::WordLeft,
            wire::TextMotion::WordRight => Self::WordRight,
            wire::TextMotion::Start => Self::Start,
            wire::TextMotion::End => Self::End,
            wire::TextMotion::LineStart => Self::LineStart,
            wire::TextMotion::Absolute(index) => {
                Self::Absolute(usize::try_from(index).unwrap_or(usize::MAX))
            }
            wire::TextMotion::VisualUp => Self::VisualUp,
            wire::TextMotion::VisualDown => Self::VisualDown,
            wire::TextMotion::LineEnd => Self::LineEnd,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trips<T, W>(value: &T)
    where
        T: Clone + PartialEq + std::fmt::Debug + From<W>,
        W: From<T> + serde::Serialize + serde::de::DeserializeOwned,
    {
        let wire = W::from(value.clone());
        let json = serde_json::to_vec(&wire).expect("serialize");
        let decoded: W = serde_json::from_slice(&json).expect("deserialize");
        assert_eq!(&T::from(decoded), value);
    }

    #[test]
    fn events_round_trip_through_the_contract() {
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Char('J'),
            Modifiers {
                shift: true,
                super_key: true,
                ..Modifiers::NONE
            },
        );
        for event in [
            Event::Key(stroke),
            Event::Key(KeyStroke::simple(KeyCode::F(12))),
            Event::Key(KeyStroke::simple(KeyCode::PageDown)),
            Event::Mouse(
                MouseEvent::new(
                    MouseEventKind::Drag(MouseButton::Other(4)),
                    Point::new(2, 1),
                )
                .with_modifiers(crate::event::MouseModifiers {
                    shift: true,
                    alt: false,
                    ctrl: true,
                }),
            ),
            Event::Mouse(MouseEvent::new(
                MouseEventKind::ScrollLeft,
                Point::new(0, 0),
            )),
            Event::Resize(Size::new(3, 2)),
            Event::Paste("界e\u{301}".to_owned()),
            Event::Focus(FocusEvent::Lost),
            Event::Tick,
            Event::User("local".to_owned()),
        ] {
            round_trips::<Event, wire::Event>(&event);
        }
        for outcome in [
            EventOutcome::Ignored,
            EventOutcome::Handled,
            EventOutcome::Redraw,
        ] {
            round_trips::<EventOutcome, wire::EventOutcome>(&outcome);
        }
    }

    #[test]
    fn text_edit_commands_round_trip_through_the_contract() {
        for command in [
            TextEditCommand::Insert('界'),
            TextEditCommand::InsertString("e\u{301}".to_owned()),
            TextEditCommand::Paste("text".to_owned()),
            TextEditCommand::Move(TextMotion::Absolute(13)),
            TextEditCommand::Move(TextMotion::VisualDown),
            TextEditCommand::Delete(TextDelete::ToLineStart),
            TextEditCommand::Clear,
        ] {
            round_trips::<TextEditCommand, wire::TextEditCommand>(&command);
        }
        round_trips::<TextMotion, wire::TextMotion>(&TextMotion::Absolute(usize::MAX));
    }

    #[test]
    fn the_wire_names_the_bpdl_cases() {
        let json = serde_json::to_value(wire::Event::from(Event::Key(KeyStroke::simple(
            KeyCode::Char('a'),
        ))))
        .expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({ "key": {
                "key": { "char": "a" },
                "modifiers": {
                    "ctrl": false, "alt": false, "shift": false,
                    "super_key": false, "hyper": false, "meta": false,
                },
            } })
        );
        assert_eq!(
            serde_json::to_value(wire::TextEditCommand::from(TextEditCommand::Delete(
                TextDelete::WordBackward
            )))
            .expect("serialize"),
            serde_json::json!({ "delete": "word_backward" })
        );
    }
}
