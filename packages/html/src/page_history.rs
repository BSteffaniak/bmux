//! The entries that a document has in the session history of its tab.

/// The entries of one document, in order.
///
/// They are the page itself, and one for each `history.pushState` and fragment it went to. Going
/// from one to another stays in the document ([`crate::Document::traverse`]); the entries before
/// and after them are the host's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageHistory {
    /// The URLs of the entries.
    pub urls: Vec<String>,
    /// Which one the document is at.
    pub index: usize,
    /// How often an entry was added, which ends what came after it, other documents included.
    pub pushes: u64,
    /// How often any of this changed, or what the document keeps with an entry ([`SavedState`]).
    pub changes: u64,
}

/// What a document keeps with one of its entries, which the host gives back when it loads the
/// entry again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedState {
    /// `history.state`, serialized; `None` for `null`, and for what cannot be.
    pub state: Option<String>,
    /// Whether the host shows the entry where it was scrolled to (`history.scrollRestoration`).
    pub restores_scroll: bool,
}

impl Default for SavedState {
    fn default() -> Self {
        Self {
            state: None,
            restores_scroll: true,
        }
    }
}

/// Where a document is in the history of its tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryPlace {
    /// How many entries there are before those of the document.
    pub before: usize,
    /// How many come after them.
    pub after: usize,
    /// What was kept with the entry that the document is loaded for.
    pub saved: SavedState,
}

impl PageHistory {
    /// The history of a document that has gone nowhere.
    #[must_use]
    pub fn new(url: String) -> Self {
        Self {
            urls: vec![url],
            index: 0,
            pushes: 0,
            changes: 0,
        }
    }

    /// An entry for `url` takes the place of those after the current one.
    pub fn push(&mut self, url: &str) {
        self.urls.truncate(self.index + 1);
        self.urls.push(url.to_string());
        self.index = self.urls.len() - 1;
        self.pushes += 1;
        self.changes += 1;
    }

    /// The current entry is for `url` now.
    pub fn replace(&mut self, url: &str) {
        self.urls[self.index] = url.to_string();
        self.changes += 1;
    }

    /// The document went to entry `index`, if there is one.
    pub const fn go_to(&mut self, index: usize) {
        if index < self.urls.len() {
            self.index = index;
            self.changes += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_entry_ends_those_after_the_current_one() {
        let mut history = PageHistory::new("a".to_string());
        history.push("b");
        history.push("c");
        history.go_to(0);
        assert_eq!((history.index, history.urls.len()), (0, 3));
        history.replace("d");
        history.go_to(7);
        assert_eq!(history.urls, ["d", "b", "c"]);
        history.push("e");
        assert_eq!(history.urls, ["d", "e"]);
        assert_eq!((history.index, history.pushes), (1, 3));
    }
}
