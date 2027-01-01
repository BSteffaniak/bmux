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
    /// How often any of this changed.
    pub changes: u64,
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
