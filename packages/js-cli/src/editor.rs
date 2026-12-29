//! The input being typed: its text, its place in the history, and how it looks.

use std::cell::RefCell;

use bmux_js_host::Completion;
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_text_edit::keyboard::{TextInputProfile, TextKeymap};
use bmux_text_edit::{TextBoundaryPolicy, TextEditBuffer};
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Component as _, Constraints, LayoutCx};
use bmux_tui::event::Event;
use bmux_tui::frame::{Cursor, Frame};
use bmux_tui::geometry::{Point, Rect, Size};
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
/// In front of what is searched for in the history, and when it is not there.
const SEARCH: &str = "search: ";
const LOST: &str = "not found: ";
/// Between names that a word can go on as.
const GAP: usize = 2;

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
    /// Look up how the word before the cursor can go on, for [`Editor::offer`].
    Complete,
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
    /// Names shown below the input, until the next key.
    offers: Vec<String>,
    search: Option<Search>,
}

/// A search in the history.
struct Search {
    query: String,
    /// The input that is shown because it has the text.
    found: Option<usize>,
    /// No other has it.
    is_lost: bool,
    /// What was typed before.
    text: String,
}

/// `text` as an input can hold it: rows show neither tabs nor other control characters.
fn clean(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.replace('\t', "    ");
    text.replace(|c: char| c.is_control() && c != '\n', "")
}

impl Editor {
    pub fn new(history: &[String]) -> Self {
        Self {
            state: RefCell::default(),
            policy: policy(),
            history: history.iter().map(|input| clean(input)).collect(),
            at: history.len(),
            draft: String::new(),
            offers: Vec::new(),
            search: None,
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

    /// The text up to the cursor.
    pub fn before_cursor(&self) -> String {
        let state = self.state.borrow();
        let buffer = state.buffer();
        buffer.text()[..buffer.cursor_byte_index()].to_string()
    }

    /// Completes the word before the cursor as far as all of the names go, or shows them.
    pub fn offer(&mut self, found: &Completion) -> Action {
        let Some(first) = found.names.first() else {
            return Action::None;
        };
        let mut common = first.as_str();
        for name in &found.names {
            let same = common.char_indices().zip(name.chars());
            let end = same.take_while(|((_, a), b)| a == b).last();
            common = &common[..end.map_or(0, |((at, c), _)| at + c.len_utf8())];
        }
        let before = self.before_cursor();
        let word = before.get(found.start..).unwrap_or_default();
        match common.strip_prefix(word) {
            Some("") | None if found.names.len() > 1 => self.offers.clone_from(&found.names),
            Some("") | None => return Action::None,
            Some(rest) => self.state.borrow_mut().buffer_mut().insert_str(rest),
        }
        Action::Redraw
    }

    pub fn handle(&mut self, event: &Event) -> Action {
        let had_offers = match event {
            Event::Key(_) | Event::Paste(_) => !std::mem::take(&mut self.offers).is_empty(),
            _ => false,
        };
        let action = match event {
            Event::Key(key) if self.search.is_some() => self.search_key(*key),
            Event::Key(key) => self.key(*key),
            Event::Paste(text) => {
                let text = clean(text);
                if let Some(search) = &mut self.search {
                    search.query.push_str(&text);
                    self.look(false)
                } else {
                    self.edit(&Event::Paste(text))
                }
            }
            Event::Resize(_) => Action::Redraw,
            _ => Action::None,
        };
        if had_offers && action == Action::None {
            return Action::Redraw;
        }
        action
    }

    /// Shows the latest input that has the text searched for: the one shown, or with `is_next` one
    /// before it.
    fn look(&mut self, is_next: bool) -> Action {
        let Some(search) = &mut self.search else {
            return Action::None;
        };
        let shown = search.found.map(|at| &self.history[at]);
        let end = search
            .found
            .map_or(self.history.len(), |at| at + usize::from(!is_next));
        let fits =
            |input: &String| input.contains(&search.query) && !(is_next && Some(input) == shown);
        let found = self.history[..end].iter().rposition(fits);
        search.is_lost = found.is_none() && !search.query.is_empty();
        if let Some(at) = found.filter(|_| !search.query.is_empty()) {
            search.found = Some(at);
            let text = self.history[at].clone();
            self.set(&text);
        }
        Action::Redraw
    }

    /// A key while the history is searched.
    fn search_key(&mut self, key: KeyStroke) -> Action {
        let ctrl = key.modifiers.ctrl && !key.modifiers.alt;
        let is_text = !key.modifiers.ctrl && !key.modifiers.alt;
        let Some(search) = &mut self.search else {
            return Action::None;
        };
        match key.key {
            KeyCode::Char('r') if ctrl => self.look(true),
            KeyCode::Char('c' | 'g') if ctrl => {
                let text = std::mem::take(&mut search.text);
                self.search = None;
                self.set(&text);
                Action::Redraw
            }
            KeyCode::Char(c) if is_text => {
                search.query.push(c);
                self.look(false)
            }
            KeyCode::Space if is_text => {
                search.query.push(' ');
                self.look(false)
            }
            KeyCode::Backspace => self.shorten_search(),
            KeyCode::Char('h') if ctrl => self.shorten_search(),
            // Any other key is for the input that was found.
            _ => self.leave_search(key),
        }
    }

    /// Goes on with the input that was found, and `key`.
    fn leave_search(&mut self, key: KeyStroke) -> Action {
        let search = self.search.take();
        let Some((at, search)) = search.and_then(|search| Some((search.found?, search))) else {
            // Enter does not run what nobody looked for.
            return Action::Redraw;
        };
        if self.at == self.history.len() {
            self.draft = search.text;
        }
        self.at = at;
        match self.key(key) {
            Action::None => Action::Redraw,
            action => action,
        }
    }

    /// Looks for one character less, from the latest input on.
    fn shorten_search(&mut self) -> Action {
        let Some(search) = &mut self.search else {
            return Action::None;
        };
        search.query.pop();
        search.found = None;
        let text = search.text.clone();
        self.set(&text);
        self.look(false)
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
            KeyCode::Char('r') if ctrl => {
                self.search = Some(Search {
                    query: String::new(),
                    found: None,
                    is_lost: false,
                    text: self.text(),
                });
                Action::Redraw
            }
            KeyCode::Tab if key.modifiers == Modifiers::NONE => Action::Complete,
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
        let room = size.height.saturating_sub(1).max(1);
        let has_more = self.search.is_some() || !self.offers.is_empty();
        let height = rows.min(room - u16::from(has_more && room > 1)).max(1);
        let (more, more_cursor) = self.below(usize::from(width), usize::from(room - height));
        let more_height = u16::try_from(more.len()).unwrap_or(0);
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height + more_height));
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
        for (row, text) in (height..).zip(&more) {
            buffer.write_line(Rect::new(0, row, width, 1), &Line::from(text.as_str()));
        }
        let cursor = more_cursor.map_or(cursor, |column| {
            Some(Cursor::visible(Point::new(column, height)))
        });
        (buffer, cursor)
    }

    /// What is below the input, in at most `room` rows of `width`, and where the cursor is in the
    /// first of them if it is there.
    fn below(&self, width: usize, room: usize) -> (Vec<String>, Option<u16>) {
        if room == 0 {
            return (Vec::new(), None);
        }
        let Some(search) = &self.search else {
            return (columns(&self.offers, width, room), None);
        };
        let label = if search.is_lost { LOST } else { SEARCH };
        let query = search.query.replace('\n', " ");
        // Its end, if it does not fit.
        let mut shown = query.as_str();
        while !shown.is_empty() && label.len() + width_of(shown) >= width {
            let mut chars = shown.chars();
            chars.next();
            shown = chars.as_str();
        }
        let column = (label.len() + width_of(shown)).min(width.saturating_sub(1));
        let column = u16::try_from(column).unwrap_or(0);
        (vec![format!("{label}{shown}")], Some(column))
    }
}

fn width_of(text: &str) -> usize {
    Line::from(text).width()
}

/// `names` in columns, one below the other, in at most `room` rows of `width`. The last says how
/// many are left out.
fn columns(names: &[String], width: usize, room: usize) -> Vec<String> {
    let widest = names.iter().map(|name| width_of(name)).max().unwrap_or(0);
    let count = ((width + GAP) / (widest + GAP)).max(1);
    let is_whole = names.len().div_ceil(count) <= room;
    let shown = if is_whole {
        names.len()
    } else {
        (room - 1) * count
    };
    let rows = shown.div_ceil(count);
    let mut lines = vec![String::new(); rows];
    for (i, name) in names[..shown].iter().enumerate() {
        let line = &mut lines[i % rows];
        let at = i / rows * (widest + GAP);
        line.extend(std::iter::repeat_n(' ', at - width_of(line)));
        line.push_str(name);
    }
    if !is_whole {
        lines.push(format!("… {} more", names.len() - shown));
    }
    lines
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
    use bmux_js_host::Completion;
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
        // Nor does the file of the history, which others can write.
        let mut editor = Editor::new(&["\u{1b}]0;x\u{7}".to_string()]);
        press(&mut editor, KeyCode::Up, false);
        assert_eq!(editor.text(), "]0;x");
    }

    fn found(start: usize, names: &[&str]) -> Completion {
        Completion {
            start,
            names: names.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn names_complete_as_far_as_they_agree() {
        let mut editor = Editor::new(&[]);
        type_text(&mut editor, "a.to)");
        press(&mut editor, KeyCode::Left, false);
        assert_eq!(press(&mut editor, KeyCode::Tab, false), Action::Complete);
        assert_eq!(editor.before_cursor(), "a.to");
        let names = found(2, &["toFixed", "toF\u{e9}", "toFoo"]);
        assert_eq!(editor.offer(&names), Action::Redraw);
        assert_eq!(editor.text(), "a.toF)");
        assert_eq!(rows(&editor, 20, 9).0.len(), 1);
        assert_eq!(editor.offer(&names), Action::Redraw);
        let shown = ["> a.toF)", "toFixed  toFoo", "toF\u{e9}"].map(String::from);
        assert_eq!(rows(&editor, 20, 9), (shown.to_vec(), (7, 0)));
        // The next key takes them away, whatever it does.
        assert_eq!(press(&mut editor, KeyCode::F(5), false), Action::Redraw);
        assert_eq!(rows(&editor, 20, 9).0.len(), 1);
        assert_eq!(editor.offer(&found(2, &["toFixed"])), Action::Redraw);
        assert_eq!(editor.text(), "a.toFixed)");
        assert_eq!(editor.offer(&found(2, &["toFixed"])), Action::None);
        assert_eq!(editor.offer(&found(2, &[])), Action::None);
    }

    #[test]
    fn names_that_do_not_fit_are_counted() {
        let names: Vec<String> = (10..30).map(|n| format!("n{n}")).collect();
        let all = |width, room| super::columns(&names, width, room);
        assert_eq!(all(13, 3), ["n10  n12  n14", "n11  n13  n15", "… 14 more"]);
        assert_eq!(all(13, 7).len(), 7);
        assert_eq!(all(13, 7)[6], "n16  n23");
        assert_eq!(all(2, 2), ["n10", "… 19 more"]);
        assert_eq!(all(80, 1), ["… 20 more"]);
        let mut editor = Editor::new(&[]);
        editor.offer(&found(0, &["a", "b"]));
        assert_eq!(rows(&editor, 9, 3).0, [">", "a  b"]);
        assert_eq!(rows(&editor, 9, 2).0, [">"]);
    }

    #[test]
    fn the_history_is_searched_from_its_end() {
        let history = ["let one = 1", "two()", "one + 1", "one + 1", "three"].map(String::from);
        let mut editor = Editor::new(&history);
        type_text(&mut editor, "new");
        let search = |editor: &mut Editor| press(editor, KeyCode::Char('r'), true);
        assert_eq!(search(&mut editor), Action::Redraw);
        let shown = ["> new", "search:"].map(String::from);
        assert_eq!(rows(&editor, 30, 5), (shown.to_vec(), (8, 1)));
        type_text(&mut editor, "one");
        let shown = ["> one + 1", "search: one"].map(String::from);
        assert_eq!(rows(&editor, 30, 5), (shown.to_vec(), (11, 1)));
        // The next is another text.
        search(&mut editor);
        assert_eq!(editor.text(), "let one = 1");
        search(&mut editor);
        let shown = ["> let one = 1", "not found: one"].map(String::from);
        assert_eq!(rows(&editor, 30, 5).0, shown);
        // Only the end of what is searched for, without room.
        assert_eq!(rows(&editor, 14, 9).0.last().unwrap(), "not found: e");
        press(&mut editor, KeyCode::Backspace, false);
        assert_eq!(editor.text(), "one + 1");
        type_text(&mut editor, "x");
        assert_eq!(editor.text(), "one + 1");
        // And back.
        press(&mut editor, KeyCode::Char('g'), true);
        assert_eq!(editor.text(), "new");
        assert_eq!(rows(&editor, 30, 5).0.len(), 1);

        search(&mut editor);
        type_text(&mut editor, "tw");
        press(&mut editor, KeyCode::Left, false);
        type_text(&mut editor, "2");
        assert_eq!(editor.text(), "two(2)");
        // From there on, as if the arrows had led there.
        press(&mut editor, KeyCode::Char('p'), true);
        assert_eq!(editor.text(), "let one = 1");
        search(&mut editor);
        type_text(&mut editor, "th");
        assert_eq!(press(&mut editor, KeyCode::Enter, false), Action::Enter);
        assert_eq!(editor.text(), "three");
        // What was not found does not run something else.
        search(&mut editor);
        type_text(&mut editor, "?");
        assert_eq!(press(&mut editor, KeyCode::Enter, false), Action::Redraw);
        assert_eq!(editor.text(), "three");
    }
}
