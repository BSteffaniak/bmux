//! Type-to-find for lists, menus, selects and trees.
//!
//! [`TypeToFind`] collects typed characters into a query and finds the next label that starts
//! with it. It is caller-owned and kept beside a control's state; the caller also passes the
//! time, so tests decide when a query expires. Applications that do not call it see no change:
//! controls still leave typed characters unhandled.
//!
//! Offer the event to the control's `type_to_find` method first, and handle it as usual when
//! that returns the control's `Ignored` outcome:
//!
//! ```rust,ignore
//! let outcome = match list.type_to_find(area, &mut state, &mut finder, &event, now) {
//!     SelectableListOutcome::Ignored => list.handle_event(area, &mut state, &event),
//!     found => found,
//! };
//! ```

use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::{Event, MouseEventKind};
use bmux_unicode_segmentation::graphemes;

/// Pause after which the next typed character starts a new query.
pub const DEFAULT_TYPE_TO_FIND_TIMEOUT: Duration = Duration::from_secs(1);

/// What one event did to a [`TypeToFind`] query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeToFindOutcome {
    /// The event types nothing. Handle it as usual.
    Ignored,
    /// The event extended the query, but no enabled label starts with it.
    Unmatched,
    /// The label at the contained index starts with the query.
    Matched(usize),
}

/// The query of a type-to-find search and when it was last extended.
///
/// Labels match from their start, ignoring leading spaces and letter case, one grapheme at a
/// time: `e` does not match a label starting with `é`, and a letter typed as several characters
/// (a base and its combining marks) matches as one. Text is compared as written, so a composed
/// and a decomposed spelling of a letter differ.
///
/// The first grapheme finds the next match after the current item, and typing it again goes on
/// to the one after that. A longer query keeps the current item while it still matches. Every
/// search wraps around.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeToFind {
    query: String,
    typed_at: Option<Instant>,
    timeout: Duration,
}

impl TypeToFind {
    /// An empty query that expires after [`DEFAULT_TYPE_TO_FIND_TIMEOUT`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            query: String::new(),
            typed_at: None,
            timeout: DEFAULT_TYPE_TO_FIND_TIMEOUT,
        }
    }

    /// Set the pause after which the next character starts a new query.
    #[must_use]
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The query at `now`: empty once it has expired.
    #[must_use]
    pub fn query(&self, now: Instant) -> &str {
        let active = self
            .typed_at
            .is_some_and(|typed_at| now.saturating_duration_since(typed_at) < self.timeout);
        if active { &self.query } else { "" }
    }

    /// Forget the query, for example when the control closes.
    pub fn clear(&mut self) {
        self.query.clear();
        self.typed_at = None;
    }

    /// Feed one event to the query and search `count` labels.
    ///
    /// `label` returns the text of an item, or `None` for one that cannot be chosen. `current`
    /// is the item the search starts from. Space belongs to a query that has already begun and
    /// is otherwise left to the control. Any other key, a click or a change of focus ends the
    /// query.
    pub fn handle_event<L: AsRef<str>>(
        &mut self,
        event: &Event,
        now: Instant,
        current: Option<usize>,
        count: usize,
        label: impl Fn(usize) -> Option<L>,
    ) -> TypeToFindOutcome {
        let typed = match event {
            Event::Key(stroke) => typed_char(*stroke),
            Event::Mouse(mouse) if !matches!(mouse.kind, MouseEventKind::Down(_)) => {
                return TypeToFindOutcome::Ignored;
            }
            Event::Mouse(_) | Event::Paste(_) | Event::Focus(_) => None,
            Event::Resize(_) | Event::Tick | Event::User(_) => {
                return TypeToFindOutcome::Ignored;
            }
        };
        let Some(typed) = typed else {
            self.clear();
            return TypeToFindOutcome::Ignored;
        };
        if self.query(now).is_empty() {
            self.clear();
            if typed.is_whitespace() {
                return TypeToFindOutcome::Ignored;
            }
        }
        self.query.push(typed);
        self.typed_at = Some(now);
        find(&self.query, current, count, label)
            .map_or(TypeToFindOutcome::Unmatched, TypeToFindOutcome::Matched)
    }
}

impl Default for TypeToFind {
    fn default() -> Self {
        Self::new()
    }
}

/// The character a key types, if it types one.
const fn typed_char(stroke: KeyStroke) -> Option<char> {
    let modifiers = stroke.modifiers;
    if modifiers.ctrl || modifiers.alt || modifiers.super_key || modifiers.hyper || modifiers.meta {
        return None;
    }
    match stroke.key {
        KeyCode::Char(ch) if !ch.is_control() => Some(ch),
        KeyCode::Space => Some(' '),
        _ => None,
    }
}

fn find<L: AsRef<str>>(
    query: &str,
    current: Option<usize>,
    count: usize,
    label: impl Fn(usize) -> Option<L>,
) -> Option<usize> {
    let mut query = graphemes(query).collect::<Vec<_>>();
    let first = *query.first()?;
    if query.iter().all(|grapheme| same_grapheme(grapheme, first)) {
        query.truncate(1);
    }
    let start = match current.filter(|&index| index < count) {
        None => 0,
        Some(index) if query.len() == 1 => index + 1,
        Some(index) => index,
    };
    (start..count)
        .chain(0..start)
        .find(|&index| label(index).is_some_and(|label| starts_with(label.as_ref(), &query)))
}

fn starts_with(label: &str, query: &[&str]) -> bool {
    let mut label = graphemes(label.trim_start());
    query.iter().all(|wanted| {
        label
            .next()
            .is_some_and(|grapheme| same_grapheme(grapheme, wanted))
    })
}

fn same_grapheme(left: &str, right: &str) -> bool {
    left == right
        || left
            .chars()
            .flat_map(char::to_lowercase)
            .eq(right.chars().flat_map(char::to_lowercase))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
    use bmux_tui::event::{Event, FocusEvent, MouseButton, MouseEvent, MouseEventKind};
    use bmux_tui::geometry::Point;

    use super::{TypeToFind, TypeToFindOutcome};

    /// A finder over fixed labels that moves its current item to every match.
    struct Search {
        labels: Vec<Option<&'static str>>,
        finder: TypeToFind,
        current: Option<usize>,
        now: Instant,
    }

    impl Search {
        fn new(labels: &[&'static str]) -> Self {
            Self {
                labels: labels.iter().copied().map(Some).collect(),
                finder: TypeToFind::new(),
                current: None,
                now: Instant::now(),
            }
        }

        fn send(&mut self, event: &Event) -> TypeToFindOutcome {
            let outcome = self.finder.handle_event(
                event,
                self.now,
                self.current,
                self.labels.len(),
                |index| self.labels[index],
            );
            if let TypeToFindOutcome::Matched(index) = outcome {
                self.current = Some(index);
            }
            outcome
        }

        fn key(&mut self, key: KeyCode) -> TypeToFindOutcome {
            self.send(&Event::Key(KeyStroke::simple(key)))
        }

        /// Type `text` and return the current item.
        fn type_text(&mut self, text: &str) -> Option<usize> {
            for ch in text.chars() {
                self.key(KeyCode::Char(ch));
            }
            self.current
        }
    }

    #[test]
    fn a_longer_query_narrows_and_the_clock_starts_a_new_one() {
        let mut search = Search::new(&["Alpha", "Beta", "Bravo", "Brim"]);
        assert_eq!(search.type_text("b"), Some(1));
        assert_eq!(search.type_text("r"), Some(2));
        assert_eq!(search.type_text("i"), Some(3));
        assert_eq!(search.finder.query(search.now), "bri");
        search.now += Duration::from_millis(999);
        assert_eq!(search.finder.query(search.now), "bri");
        search.now += Duration::from_millis(1);
        assert_eq!(search.finder.query(search.now), "");
        assert_eq!(search.type_text("a"), Some(0));
        assert_eq!(search.finder.query(search.now), "a");
    }

    #[test]
    fn repeating_a_letter_cycles_and_skips_disabled_items() {
        let mut search = Search::new(&["Apple", "Avocado", "Apricot", "Banana"]);
        search.labels[1] = None;
        assert_eq!(search.type_text("a"), Some(0));
        assert_eq!(search.type_text("A"), Some(2));
        assert_eq!(search.type_text("a"), Some(0));
        assert_eq!(search.key(KeyCode::Char('p')), TypeToFindOutcome::Unmatched);
    }

    #[test]
    fn doubled_first_letters_are_reachable() {
        let mut search = Search::new(&["Aaron", "Alice"]);
        assert_eq!(search.type_text("aar"), Some(0));
    }

    #[test]
    fn matches_whole_graphemes() {
        let mut search = Search::new(&[
            "e\u{301}clair",
            "eclair",
            "東京",
            "東北",
            "👩\u{200d}🚀 crew",
        ]);
        assert_eq!(search.type_text("e"), Some(1), "e is not a part of é");
        assert_eq!(search.type_text("\u{301}"), Some(0), "the mark joins the e");
        search.finder.clear();
        assert_eq!(search.type_text("東"), Some(2));
        assert_eq!(search.type_text("北"), Some(3));
        search.finder.clear();
        assert_eq!(
            search.key(KeyCode::Char('👩')),
            TypeToFindOutcome::Unmatched
        );
        assert_eq!(search.type_text("\u{200d}🚀"), Some(4));
    }

    #[test]
    fn space_extends_a_query_but_never_starts_one() {
        let mut search = Search::new(&["New Delhi", "New York"]);
        assert_eq!(search.key(KeyCode::Space), TypeToFindOutcome::Ignored);
        search.type_text("new");
        assert_eq!(search.key(KeyCode::Space), TypeToFindOutcome::Matched(0));
        assert_eq!(search.type_text("y"), Some(1));
    }

    #[test]
    fn other_input_ends_the_query() {
        let click = Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(MouseButton::Left),
            Point::new(0, 0),
        ));
        let ctrl_b = Event::Key(KeyStroke::with_modifiers(
            KeyCode::Char('b'),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        ));
        for event in [
            Event::Key(KeyStroke::simple(KeyCode::Down)),
            ctrl_b,
            click,
            Event::Focus(FocusEvent::Lost),
        ] {
            let mut search = Search::new(&["Alpha"]);
            search.type_text("a");
            assert_eq!(search.send(&event), TypeToFindOutcome::Ignored);
            assert_eq!(search.finder.query(search.now), "");
        }
        let mut search = Search::new(&["Alpha"]);
        search.type_text("a");
        assert_eq!(search.send(&Event::Tick), TypeToFindOutcome::Ignored);
        assert_eq!(search.finder.query(search.now), "a");
    }

    #[test]
    fn no_labels_and_stale_positions_are_safe() {
        let mut search = Search::new(&[]);
        search.current = Some(4);
        assert_eq!(search.key(KeyCode::Char('a')), TypeToFindOutcome::Unmatched);
        let mut search = Search::new(&["", "Alpha"]);
        search.current = Some(usize::MAX);
        assert_eq!(search.type_text("a"), Some(1));
    }
}
