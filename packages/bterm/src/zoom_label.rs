//! The zoom as a number: shown for a moment after it changes, and typed into when asked for.
//! It belongs to the window alone: nothing in it reaches a pane, and it keeps no zoom of its own.
use std::time::{Duration, Instant};

use bterm_native_platform::input::{
    ImeEvent, InputEvent, KeyEvent, KeyPhase, LogicalKey, NamedKey, PhysicalKey, PointerButton,
};

use crate::zoom::{ZoomAction, ZoomLimit};

/// How long the number stays once nothing changes it.
const STAYS: Duration = Duration::from_secs(1);
const FADES: Duration = Duration::from_millis(250);
/// The most characters typed.
const MOST: usize = 12;

/// What a number is the zoom of.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Of {
    Window,
    /// The pane around this point, in cells of the window.
    Pane([f64; 2]),
}

/// A zoom as it is now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Zoomed {
    pub of: Of,
    /// Against the font size configured, or for a pane, that of the window.
    pub scale: f64,
    /// The font size at a scale of one, in logical pixels.
    pub base: f64,
    pub limit: Option<ZoomLimit>,
}

/// What a key or click does to the number.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Turn {
    /// Not the number's: the window goes on with it.
    Pass,
    /// Taken, and nothing to zoom.
    Taken,
    Zoom(Of, ZoomAction),
    /// Every open window is to have text of this size, in logical pixels.
    Everywhere(f64),
}

struct Field {
    text: String,
    /// Typing replaces what is there.
    selected: bool,
    /// What is there is no zoom.
    wrong: bool,
}

#[derive(Default)]
pub(crate) struct ZoomLabel {
    zoomed: Option<Zoomed>,
    since: Option<Instant>,
    field: Option<Field>,
    pointer: Option<[f64; 2]>,
    /// Whether that is on the number.
    pointed: bool,
    /// Keys pressed in the field: their releases are its own, too.
    held: Vec<PhysicalKey>,
}

impl ZoomLabel {
    /// The zoom changed, or was asked to.
    pub(crate) fn show(&mut self, zoomed: Zoomed, now: Instant) {
        if let Some(field) = &mut self.field {
            field.text = percent(zoomed.scale);
            field.selected = true;
            field.wrong = false;
        }
        self.zoomed = Some(zoomed);
        self.since = Some(now);
    }

    /// Let the number be typed.
    pub(crate) fn edit(&mut self, zoomed: Zoomed, now: Instant) {
        self.field = Some(Field {
            text: percent(zoomed.scale),
            selected: true,
            wrong: false,
        });
        self.show(zoomed, now);
    }

    /// The window lost its focus or its surface.
    pub(crate) fn close(&mut self) {
        self.held.clear();
        self.hide();
    }

    fn hide(&mut self) {
        self.field = None;
        self.zoomed = None;
        self.since = None;
        self.pointed = false;
    }

    pub(crate) const fn typing(&self) -> bool {
        self.field.is_some()
    }

    /// The text, a note below it, and whether it has a text cursor at its end.
    pub(crate) fn lines(&self) -> Option<(String, Option<&'static str>, bool)> {
        let zoomed = self.zoomed?;
        let limit = zoomed.limit.map(|limit| match limit {
            ZoomLimit::Smallest => "smallest that can be drawn",
            ZoomLimit::Largest => "largest that can be drawn",
            ZoomLimit::Own => "your limit",
        });
        Some(match &self.field {
            Some(field) => {
                let help = if field.wrong {
                    "a number, such as 125 or 20px"
                } else {
                    "Enter sets it, Shift+Enter in every window"
                };
                (field.text.clone(), limit.or(Some(help)), true)
            }
            None => {
                let size = number(zoomed.scale * zoomed.base);
                let text = format!("{} · {size} px", percent(zoomed.scale));
                (text, limit, false)
            }
        })
    }

    pub(crate) const fn of(&self) -> Option<Of> {
        match &self.zoomed {
            Some(zoomed) => Some(zoomed.of),
            None => None,
        }
    }

    /// How much of it shows at `now`, and when that changes by itself. `still` is for those who
    /// want nothing to move.
    pub(crate) fn opacity(&mut self, still: bool, now: Instant) -> Option<(f32, Option<Instant>)> {
        let since = self.since?;
        if self.field.is_some() || self.pointed {
            return Some((1.0, None));
        }
        let fades = if still { Duration::ZERO } else { FADES };
        let ends = since + STAYS;
        if now < ends {
            return Some((1.0, Some(ends)));
        }
        let faded = now.saturating_duration_since(ends);
        if faded >= fades {
            self.hide();
            return None;
        }
        Some((1.0 - faded.as_secs_f32() / fades.as_secs_f32(), Some(now)))
    }

    /// Take `input` if it is the number's. `area` is where it shows, in pixels.
    pub(crate) fn input(
        &mut self,
        input: &InputEvent,
        area: Option<[f32; 4]>,
        now: Instant,
    ) -> Turn {
        let over = |at: Option<[f64; 2]>| {
            at.zip(area)
                .is_some_and(|([x, y], [left, top, width, height])| {
                    (f64::from(left)..f64::from(left + width)).contains(&x)
                        && (f64::from(top)..f64::from(top + height)).contains(&y)
                })
        };
        match input {
            InputEvent::Key(key) => self.key(key),
            InputEvent::Ime(ImeEvent::Commit(text)) if self.field.is_some() => {
                self.typed(text);
                Turn::Taken
            }
            InputEvent::Ime(_) if self.field.is_some() => Turn::Taken,
            InputEvent::PointerMoved { position } => {
                self.pointer = Some([position.x, position.y]);
                let pointed = self.zoomed.is_some() && over(self.pointer);
                if self.pointed && !pointed {
                    self.since = Some(now);
                }
                self.pointed = pointed;
                Turn::Pass
            }
            InputEvent::PointerLeft => {
                self.pointer = None;
                self.pointed = false;
                Turn::Pass
            }
            InputEvent::PointerButton {
                button: PointerButton::Left,
                phase,
                ..
            } if self.zoomed.is_some() && over(self.pointer) => {
                if *phase == KeyPhase::Press
                    && self.field.is_none()
                    && let Some(zoomed) = self.zoomed
                {
                    self.edit(zoomed, now);
                }
                Turn::Taken
            }
            InputEvent::PointerButton {
                phase: KeyPhase::Press,
                ..
            } if self.field.is_some() => {
                self.hide();
                Turn::Pass
            }
            _ => Turn::Pass,
        }
    }

    fn key(&mut self, key: &KeyEvent) -> Turn {
        if let Some(index) = self.held.iter().position(|held| *held == key.physical) {
            if key.phase == KeyPhase::Release {
                self.held.swap_remove(index);
                return Turn::Taken;
            }
        } else if key.phase != KeyPhase::Press {
            // Pressed before the field was there.
            return Turn::Pass;
        }
        let (Some(field), Some(zoomed)) = (&mut self.field, self.zoomed) else {
            // Held since the field closed.
            return if self.held.contains(&key.physical) {
                Turn::Taken
            } else {
                Turn::Pass
            };
        };
        if !self.held.contains(&key.physical) && self.held.len() < 64 {
            self.held.push(key.physical);
        }
        let step = if key.modifiers.shift { 10.0 } else { 1.0 };
        let nudged = |by: f64| {
            let percent = (zoomed.scale * 100.0 + by).round().max(1.0);
            Turn::Zoom(zoomed.of, ZoomAction::SetScale(percent / 100.0))
        };
        match &key.logical {
            LogicalKey::Named(NamedKey::Escape) => self.hide(),
            LogicalKey::Named(NamedKey::Up) => return nudged(step),
            LogicalKey::Named(NamedKey::Down) => return nudged(-step),
            LogicalKey::Named(NamedKey::Enter) => {
                if let Some(action) = parse(&field.text) {
                    self.field = None;
                    if key.modifiers.shift {
                        match action {
                            ZoomAction::SetSize(size) => return Turn::Everywhere(size),
                            ZoomAction::SetScale(scale) => {
                                return Turn::Everywhere(scale * zoomed.base);
                            }
                            _ => {}
                        }
                    }
                    return Turn::Zoom(zoomed.of, action);
                }
                field.wrong = true;
            }
            LogicalKey::Named(NamedKey::Backspace) => {
                if field.selected {
                    field.text.clear();
                } else {
                    field.text.pop();
                }
                field.selected = false;
                field.wrong = false;
            }
            _ => {
                let command = key.modifiers.control || key.modifiers.alt || key.modifiers.super_key;
                if let Some(text) = key.text.as_ref().filter(|_| !command) {
                    self.typed(text);
                }
            }
        }
        Turn::Taken
    }

    fn typed(&mut self, text: &str) {
        let Some(field) = &mut self.field else {
            return;
        };
        for letter in text.chars() {
            let letter = letter.to_ascii_lowercase();
            if !(letter.is_ascii_digit() || matches!(letter, '.' | ',' | '%' | 'p' | 'x' | ' ')) {
                continue;
            }
            if std::mem::take(&mut field.selected) {
                field.text.clear();
            }
            if field.text.len() < MOST {
                field.text.push(letter);
            }
            field.wrong = false;
        }
    }
}

/// `125`, `125 %`, `12,5%` or `20px` as what it asks for.
fn parse(text: &str) -> Option<ZoomAction> {
    let text: String = text
        .chars()
        .filter(|letter| *letter != ' ')
        .map(|letter| if letter == ',' { '.' } else { letter })
        .collect();
    let (number, pixels) = match text.strip_suffix("px") {
        Some(number) => (number, true),
        None => (text.strip_suffix('%').unwrap_or(&text), false),
    };
    let number: f64 = number.parse().ok()?;
    if !number.is_finite() || number <= 0.0 {
        return None;
    }
    Some(if pixels {
        ZoomAction::SetSize(number)
    } else {
        ZoomAction::SetScale(number / 100.0)
    })
}

/// With one decimal place where there is something in it.
fn number(value: f64) -> String {
    let text = format!("{value:.1}");
    text.strip_suffix(".0").map_or(text.clone(), Into::into)
}

fn percent(scale: f64) -> String {
    format!("{} %", number(scale * 100.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bterm_native_platform::input::{KeyCode, KeyLocation, Modifiers, PhysicalPoint};

    fn zoomed(scale: f64) -> Zoomed {
        Zoomed {
            of: Of::Window,
            scale,
            base: 16.0,
            limit: None,
        }
    }

    fn event(logical: LogicalKey, code: KeyCode, phase: KeyPhase, shift: bool) -> InputEvent {
        let text = match &logical {
            LogicalKey::Character(text) if phase != KeyPhase::Release => Some(text.clone()),
            _ => None,
        };
        InputEvent::Key(KeyEvent {
            physical: PhysicalKey::Code(code),
            logical,
            location: KeyLocation::Standard,
            unmodified: None,
            phase,
            modifiers: Modifiers {
                shift,
                ..Modifiers::default()
            },
            text,
        })
    }

    fn press(label: &mut ZoomLabel, logical: LogicalKey, code: KeyCode) -> Turn {
        let now = Instant::now();
        let turn = label.input(
            &event(logical.clone(), code, KeyPhase::Press, false),
            None,
            now,
        );
        assert_eq!(
            label.input(&event(logical, code, KeyPhase::Release, false), None, now),
            if turn == Turn::Pass {
                Turn::Pass
            } else {
                Turn::Taken
            }
        );
        turn
    }

    fn write(label: &mut ZoomLabel, text: &str) {
        for letter in text.chars() {
            press(label, LogicalKey::Character(letter.into()), KeyCode::Digit1);
        }
    }

    #[test]
    fn numbers_read_and_write() {
        assert_eq!(percent(1.25), "125 %");
        assert_eq!(percent(17.0 / 16.0), "106.2 %");
        assert_eq!(number(20.0), "20");
        for (text, action) in [
            ("125", Some(ZoomAction::SetScale(1.25))),
            ("125 %", Some(ZoomAction::SetScale(1.25))),
            ("12,5%", Some(ZoomAction::SetScale(0.125))),
            ("20px", Some(ZoomAction::SetSize(20.0))),
            ("17.5 px", Some(ZoomAction::SetSize(17.5))),
            ("", None),
            ("0", None),
            ("px", None),
            ("1.2.3", None),
        ] {
            assert_eq!(parse(text), action, "{text}");
        }
    }

    #[test]
    fn it_shows_for_a_moment_and_fades() {
        let now = Instant::now();
        let mut label = ZoomLabel::default();
        assert_eq!(label.opacity(false, now), None);
        label.show(zoomed(1.25), now);
        assert_eq!(label.lines(), Some(("125 % · 20 px".into(), None, false)));
        assert_eq!(label.opacity(false, now), Some((1.0, Some(now + STAYS))));
        let half = now + STAYS + FADES / 2;
        assert_eq!(label.opacity(false, half), Some((0.5, Some(half))));
        // Another step starts over.
        label.show(zoomed(1.5), half);
        assert_eq!(label.opacity(false, half), Some((1.0, Some(half + STAYS))));
        assert_eq!(label.opacity(true, half + STAYS), None, "nothing moves");
        assert_eq!(label.lines(), None);
        // Programs get every key.
        let letter = LogicalKey::Character("1".into());
        assert_eq!(press(&mut label, letter, KeyCode::Digit1), Turn::Pass);
    }

    #[test]
    fn a_limit_says_which() {
        let mut label = ZoomLabel::default();
        for (limit, note) in [
            (ZoomLimit::Smallest, "smallest that can be drawn"),
            (ZoomLimit::Largest, "largest that can be drawn"),
            (ZoomLimit::Own, "your limit"),
        ] {
            let limit = Some(limit);
            label.show(
                Zoomed {
                    limit,
                    ..zoomed(1.0)
                },
                Instant::now(),
            );
            assert_eq!(label.lines().unwrap().1, Some(note));
        }
    }

    #[test]
    fn a_number_is_typed_and_programs_see_none_of_it() {
        let now = Instant::now();
        let mut label = ZoomLabel::default();
        label.edit(zoomed(1.25), now);
        assert_eq!(label.lines().unwrap().0, "125 %");
        assert_eq!(label.opacity(false, now + STAYS * 9), Some((1.0, None)));
        // The first digit replaces what was there; letters of no number are left out.
        write(&mut label, "2a0p");
        assert_eq!(label.lines().unwrap().0, "20p");
        let enter = |label: &mut ZoomLabel| {
            press(label, LogicalKey::Named(NamedKey::Enter), KeyCode::Enter)
        };
        assert_eq!(enter(&mut label), Turn::Taken);
        assert_eq!(
            label.lines().unwrap().1,
            Some("a number, such as 125 or 20px")
        );
        write(&mut label, "x");
        assert_eq!(
            enter(&mut label),
            Turn::Zoom(Of::Window, ZoomAction::SetSize(20.0))
        );
        assert!(label.field.is_none());
        // For every window, a percentage is that of the size it was typed at.
        for (text, size) in [("150", 24.0), ("20px", 20.0)] {
            label.edit(zoomed(1.25), now);
            write(&mut label, text);
            let named = LogicalKey::Named(NamedKey::Enter);
            for (phase, turn) in [
                (KeyPhase::Press, Turn::Everywhere(size)),
                (KeyPhase::Release, Turn::Taken),
            ] {
                let enter = event(named.clone(), KeyCode::Enter, phase, true);
                assert_eq!(label.input(&enter, None, now), turn);
            }
        }
        // Up and down count in whole percent.
        label.edit(zoomed(17.0 / 16.0), now);
        let named = LogicalKey::Named;
        assert_eq!(
            press(&mut label, named(NamedKey::Up), KeyCode::ArrowUp),
            Turn::Zoom(Of::Window, ZoomAction::SetScale(1.07))
        );
        press(&mut label, named(NamedKey::Escape), KeyCode::Escape);
        assert_eq!(label.lines(), None);
    }

    #[test]
    fn keys_belong_to_whoever_saw_them_pressed() {
        let now = Instant::now();
        let mut label = ZoomLabel::default();
        label.edit(zoomed(1.0), now);
        let shift = |phase| {
            event(
                LogicalKey::Named(NamedKey::Shift),
                KeyCode::ShiftLeft,
                phase,
                true,
            )
        };
        // Held since before the field opened: the program gets the release.
        assert_eq!(
            label.input(&shift(KeyPhase::Release), None, now),
            Turn::Pass
        );
        let enter = |phase| {
            event(
                LogicalKey::Named(NamedKey::Enter),
                KeyCode::Enter,
                phase,
                false,
            )
        };
        assert_ne!(label.input(&enter(KeyPhase::Press), None, now), Turn::Pass);
        assert_eq!(
            label.input(&enter(KeyPhase::Repeat), None, now),
            Turn::Taken
        );
        assert_eq!(
            label.input(&enter(KeyPhase::Release), None, now),
            Turn::Taken
        );
        assert_eq!(label.input(&enter(KeyPhase::Press), None, now), Turn::Pass);
    }

    #[test]
    fn a_click_on_it_types_and_one_beside_it_closes() {
        let now = Instant::now();
        let mut label = ZoomLabel::default();
        label.show(zoomed(1.0), now);
        let area = Some([100.0, 100.0, 50.0, 20.0]);
        let moved = |x| InputEvent::PointerMoved {
            position: PhysicalPoint { x, y: 110.0 },
        };
        let click = |phase| InputEvent::PointerButton {
            button: PointerButton::Left,
            phase,
            modifiers: Modifiers::default(),
        };
        assert_eq!(label.input(&moved(120.0), area, now), Turn::Pass);
        assert_eq!(label.opacity(false, now + STAYS * 9), Some((1.0, None)));
        for phase in [KeyPhase::Press, KeyPhase::Release] {
            assert_eq!(label.input(&click(phase), area, now), Turn::Taken);
        }
        assert!(label.field.is_some());
        label.input(&moved(10.0), area, now);
        assert_eq!(label.input(&click(KeyPhase::Press), area, now), Turn::Pass);
        assert_eq!(label.lines(), None);
    }
}
