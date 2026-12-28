//! The input being typed: its text, its place in the history, and how it looks.

use std::cell::RefCell;

use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_text_edit::keyboard::{TextInputProfile, TextKeymap};
use bmux_text_edit::{TextBoundaryPolicy, TextEditBuffer};
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Component as _, Constraints, LayoutCx};
use bmux_tui::event::Event;
use bmux_tui::frame::{Cursor, Frame};
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::text::Line;
use bmux_tui_components::text_input::{
    EdgePolicy, EnterBehavior, KeyboardPolicy, TextInputComponent, TextInputControl,
    TextInputOutcome, TextInputPolicy, TextInputState, ViewportPolicy,
};

/// In front of an input and of its further lines.
pub const PROMPT: &str = "> ";
pub const CONTINUED: &str = "| ";
/// In front of the rest of a line that does not fit.
const WRAPPED: &str = "  ";
const PROMPT_WIDTH: u16 = 2;

/// What a key asked of the prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Draw again.
    Redraw,
    /// Nothing changed.
    None,
    /// Run the input, if it is whole.
    Enter,
    /// Leave the prompt.
    Leave,
    /// Clear the screen.
    ClearScreen,
    /// Ctrl-C with nothing to drop.
    Interrupt,
}

/// An input being typed.
pub struct Editor {
    state: RefCell<TextInputState>,
    policy: TextInputPolicy,
    /// Earlier inputs, oldest first, and which one is shown (their number for a new one).
    history: Vec<String>,
    at: usize,
    /// The new input while an earlier one is shown.
    draft: String,
}

impl Editor {
    pub fn new(history: &[String]) -> Self {
        Self {
            state: RefCell::default(),
            policy: policy(),
            history: history.to_vec(),
            at: history.len(),
            draft: String::new(),
        }
    }

    pub fn text(&self) -> String {
        self.state.borrow().buffer().text().to_string()
    }

    fn set(&self, text: &str) {
        self.state
            .replace(TextInputState::new(TextEditBuffer::from_text(text)));
    }

    pub fn insert_line_break(&self) {
        self.state.borrow_mut().buffer_mut().insert_newline();
    }

    /// Shows the input `by` places later in the history; `None` past its ends.
    fn go(&mut self, by: isize) -> Action {
        let Some(to) = self
            .at
            .checked_add_signed(by)
            .filter(|to| *to <= self.history.len())
        else {
            return Action::None;
        };
        if self.at == self.history.len() {
            self.draft = self.text();
        }
        self.at = to;
        let text = self.history.get(to).unwrap_or(&self.draft).clone();
        self.set(&text);
        Action::Redraw
    }

    pub fn handle(&mut self, event: &Event) -> Action {
        match event {
            Event::Key(key) => self.key(*key),
            Event::Paste(text) => {
                // Rows show neither tabs nor other control characters.
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                let text = text.replace('\t', "    ");
                let text = text.replace(|c: char| c.is_control() && c != '\n', "");
                self.edit(&Event::Paste(text))
            }
            Event::Resize(_) => Action::Redraw,
            _ => Action::None,
        }
    }

    fn key(&mut self, key: KeyStroke) -> Action {
        let ctrl = key.modifiers.ctrl && !key.modifiers.alt;
        match key.key {
            KeyCode::Enter if !key.modifiers.shift && !key.modifiers.alt => Action::Enter,
            KeyCode::Enter => {
                self.insert_line_break();
                Action::Redraw
            }
            KeyCode::Char('c') if ctrl => {
                if self.text().is_empty() {
                    return Action::Interrupt;
                }
                self.at = self.history.len();
                self.set("");
                Action::Redraw
            }
            KeyCode::Char('d') if ctrl && self.text().is_empty() => Action::Leave,
            // What Enter is that was pressed while something ran: the terminal was in its usual
            // mode, which makes a line feed of it.
            KeyCode::Char('j') if ctrl => Action::Enter,
            KeyCode::Char('l') if ctrl => Action::ClearScreen,
            KeyCode::Char('p') if ctrl => self.go(-1),
            KeyCode::Char('n') if ctrl => self.go(1),
            KeyCode::Char('b') if ctrl => self.edit_as(KeyCode::Left),
            KeyCode::Char('d') if ctrl => self.edit_as(KeyCode::Delete),
            KeyCode::Char('f') if ctrl => self.edit_as(KeyCode::Right),
            KeyCode::Char('h') if ctrl => self.edit_as(KeyCode::Backspace),
            _ => self.edit(&Event::Key(key)),
        }
    }

    fn edit_as(&mut self, key: KeyCode) -> Action {
        self.edit(&Event::Key(KeyStroke::with_modifiers(key, Modifiers::NONE)))
    }

    fn edit(&mut self, event: &Event) -> Action {
        let outcome =
            TextInputControl::new(&self.policy).handle_event(&mut self.state.borrow_mut(), event);
        match outcome {
            TextInputOutcome::EdgeUp => self.go(-1),
            TextInputOutcome::EdgeDown => self.go(1),
            TextInputOutcome::Ignored => Action::None,
            TextInputOutcome::Edited | TextInputOutcome::Redraw | TextInputOutcome::Submitted => {
                Action::Redraw
            }
        }
    }

    /// The rows of the input, for a terminal of `size`, and where the cursor is in them.
    pub fn draw(&self, size: Size) -> (Buffer, Option<Cursor>) {
        let width = size.width.saturating_sub(1).max(1);
        let text_width = width.saturating_sub(PROMPT_WIDTH).max(1);
        let layout = {
            let state = self.state.borrow();
            state.buffer().wrapped_layout(usize::from(text_width))
        };
        let rows = u16::try_from(layout.lines.len()).unwrap_or(u16::MAX);
        let height = rows.min(size.height.saturating_sub(1)).max(1);
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        let mut frame = Frame::new(&mut buffer);
        let input = TextInputComponent::new("input", &self.state, &self.policy).focused(true);
        let area = Size::new(text_width, height);
        let node = input.layout(Constraints::tight(area), &mut LayoutCx::default());
        PaintCx::new(&mut frame).with_child(
            i32::from(PROMPT_WIDTH),
            0,
            LocalRect::new(0, 0, text_width, height),
            |cx| input.paint(&node, cx),
        );
        let cursor = frame.cursor();
        let state = self.state.borrow();
        let first = usize::try_from(state.vertical_scroll()).unwrap_or(0);
        for (row, range) in (0..height).zip(layout.line_ranges.iter().skip(first)) {
            let before = &state.buffer().text()[..range.start];
            let prompt = match before {
                "" => PROMPT,
                before if before.ends_with('\n') => CONTINUED,
                _ => WRAPPED,
            };
            buffer.write_line(Rect::new(0, row, PROMPT_WIDTH, 1), &Line::from(prompt));
        }
        (buffer, cursor)
    }
}

const fn policy() -> TextInputPolicy {
    TextInputPolicy {
        keyboard: KeyboardPolicy {
            keymap: TextKeymap {
                profile: TextInputProfile::Readline,
                boundary_policy: TextBoundaryPolicy::Line,
            },
            enter: EnterBehavior::Ignore,
            ..KeyboardPolicy::chat_composer()
        },
        viewport: ViewportPolicy {
            auto_scroll_to_cursor: true,
            min_rows: 1,
            max_rows: None,
        },
        edge: EdgePolicy {
            up_at_first_row: true,
            down_at_last_row: true,
        },
        ..TextInputPolicy::raw()
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, Editor};
    use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
    use bmux_tui::event::Event;
    use bmux_tui::geometry::Size;

    fn press(editor: &mut Editor, key: KeyCode, ctrl: bool) -> Action {
        let modifiers = Modifiers {
            ctrl,
            ..Modifiers::NONE
        };
        editor.handle(&Event::Key(KeyStroke::with_modifiers(key, modifiers)))
    }

    fn type_text(editor: &mut Editor, text: &str) {
        for c in text.chars() {
            press(editor, KeyCode::Char(c), false);
        }
    }

    fn rows(editor: &Editor, width: u16, height: u16) -> (Vec<String>, (u16, u16)) {
        let (buffer, cursor) = editor.draw(Size::new(width, height));
        let area = buffer.area();
        let rows = (0..area.height)
            .map(|y| {
                let row = buffer.row_symbols(y).unwrap_or_default();
                row.trim_end().to_string()
            })
            .collect();
        let cursor = cursor.expect("a cursor").position;
        (rows, (cursor.x, cursor.y))
    }

    #[test]
    fn lines_show_whether_they_go_on() {
        let mut editor = Editor::new(&[]);
        assert_eq!(rows(&editor, 20, 5), (vec![">".to_string()], (2, 0)));
        type_text(&mut editor, "f(");
        editor.insert_line_break();
        type_text(&mut editor, "abcdefghij");
        assert_eq!(
            rows(&editor, 10, 5),
            (
                vec!["> f(".into(), "| abcdefg".into(), "  hij".into()],
                (5, 2)
            )
        );
        // The rows around the cursor, on a terminal without room for all.
        assert_eq!(
            rows(&editor, 10, 3).0,
            ["| abcdefg".to_string(), "  hij".to_string()]
        );
    }

    #[test]
    fn earlier_inputs_come_back() {
        let history = ["one".to_string(), "two\nlines".to_string()];
        let mut editor = Editor::new(&history);
        type_text(&mut editor, "new");
        rows(&editor, 20, 5);
        assert_eq!(press(&mut editor, KeyCode::Up, false), Action::Redraw);
        assert_eq!(editor.text(), "two\nlines");
        // Within the lines first, then further back.
        rows(&editor, 20, 5);
        press(&mut editor, KeyCode::Up, false);
        assert_eq!(editor.text(), "two\nlines");
        press(&mut editor, KeyCode::Up, false);
        assert_eq!(editor.text(), "one");
        rows(&editor, 20, 5);
        assert_eq!(press(&mut editor, KeyCode::Up, false), Action::None);
        press(&mut editor, KeyCode::Char('n'), true);
        rows(&editor, 20, 5);
        press(&mut editor, KeyCode::Down, false);
        assert_eq!(editor.text(), "new");
        rows(&editor, 20, 5);
        assert_eq!(press(&mut editor, KeyCode::Down, false), Action::None);
    }

    #[test]
    fn enter_counts_that_was_pressed_before_the_prompt() {
        let mut editor = Editor::new(&[]);
        type_text(&mut editor, "ab");
        assert_eq!(press(&mut editor, KeyCode::Enter, false), Action::Enter);
        assert_eq!(press(&mut editor, KeyCode::Char('j'), true), Action::Enter);
        assert_eq!(editor.text(), "ab");
    }

    #[test]
    fn control_keys_leave_only_an_empty_prompt() {
        let mut editor = Editor::new(&[]);
        type_text(&mut editor, "ab");
        press(&mut editor, KeyCode::Char('a'), true);
        assert_eq!(press(&mut editor, KeyCode::Char('d'), true), Action::Redraw);
        assert_eq!(editor.text(), "b");
        assert_eq!(press(&mut editor, KeyCode::Char('c'), true), Action::Redraw);
        assert_eq!(editor.text(), "");
        assert_eq!(
            press(&mut editor, KeyCode::Char('c'), true),
            Action::Interrupt
        );
        assert_eq!(press(&mut editor, KeyCode::Char('d'), true), Action::Leave);
    }

    #[test]
    fn pasted_text_brings_no_control_characters() {
        let mut editor = Editor::new(&[]);
        editor.handle(&Event::Paste("a\r\n\tb\u{1b}[31m\u{9b}2J\r".to_string()));
        assert_eq!(editor.text(), "a\n    b[31m2J\n");
    }
}
