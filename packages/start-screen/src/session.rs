//! What a session is: workspaces of tabs of panes, and what they look like.

/// A colour of a picture, sRGB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color(pub u8, pub u8, pub u8);

/// Some text of one colour in a pane's picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text {
    pub column: u16,
    pub row: u16,
    pub text: String,
    pub color: Color,
}

/// A pane within a session's picture, in cells.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pane {
    pub column: u16,
    pub row: u16,
    pub columns: u16,
    pub rows: u16,
    /// What runs in it.
    pub program: String,
    /// What it shows; empty when that is not known, as for a saved session.
    pub text: Vec<Text>,
    /// Where its cursor is.
    pub cursor: Option<(u16, u16)>,
}

/// What a session looks like.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Picture {
    pub columns: u16,
    pub rows: u16,
    pub panes: Vec<Pane>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    /// Its programs run.
    Running,
    /// Its layout is kept; its programs would start again.
    Saved,
}

/// A tab of a session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tab {
    /// The name of its workspace; empty where there is only one, which nobody named.
    pub workspace: String,
    pub name: String,
    /// How many tabs of the session were used after it: the one used last has none.
    pub later: usize,
    pub picture: Picture,
}

/// Everything somebody has open together, with all its workspaces, their tabs and panes: what
/// can be gone into as a whole.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    /// Whatever its owner finds it by.
    pub id: String,
    pub name: String,
    /// Its folder, as it is shown.
    pub place: String,
    pub state: SessionState,
    /// When it was last used, in words.
    pub used: String,
    /// How much goes on in it, from 0 to 1.
    pub activity: f32,
    /// In their order, those of a workspace together.
    pub tabs: Vec<Tab>,
    /// How many programs would end if everything on its server were moved to this version; `None`
    /// where that cannot be, or is so already.
    pub moves: Option<usize>,
}

impl Session {
    /// The tabs, the one used last first: that is where one goes on.
    #[must_use]
    pub fn recent(&self) -> Vec<&Tab> {
        let mut tabs: Vec<_> = self.tabs.iter().collect();
        tabs.sort_by_key(|tab| tab.later);
        tabs
    }

    /// The workspaces with their tabs.
    #[must_use]
    pub fn workspaces(&self) -> Vec<(&str, &[Tab])> {
        let together = self.tabs.chunk_by(|a, b| a.workspace == b.workspace);
        together
            .map(|tabs| (tabs[0].workspace.as_str(), tabs))
            .collect()
    }

    /// How much there is in it, in words; empty for a single tab.
    #[must_use]
    pub fn extent(&self) -> String {
        let counted = |count: usize, what| (count > 1).then(|| format!("{count} {what}"));
        let workspaces = counted(self.workspaces().len(), "workspaces");
        let tabs = counted(self.tabs.len(), "tabs");
        let parts: Vec<_> = workspaces.into_iter().chain(tabs).collect();
        parts.join(", ")
    }

    /// The programs in it, each once, those of the tab used last first.
    #[must_use]
    pub fn programs(&self) -> Vec<&str> {
        let mut programs: Vec<&str> = Vec::new();
        for pane in self.recent().into_iter().flat_map(|tab| &tab.picture.panes) {
            if !pane.program.is_empty() && !programs.contains(&pane.program.as_str()) {
                programs.push(&pane.program);
            }
        }
        programs
    }

    pub(crate) fn matches(&self, words: &str) -> bool {
        let tabs = self.tabs.iter().flat_map(|tab| [&tab.workspace, &tab.name]);
        let mut all: Vec<&str> = vec![&self.name, &self.place];
        all.extend(tabs.map(String::as_str));
        all.extend(self.programs());
        let all = all.join(" ").to_lowercase();
        words
            .split_whitespace()
            .all(|word| all.contains(&word.to_lowercase()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(workspace: &str, name: &str, later: usize, program: &str) -> Tab {
        let pane = Pane {
            program: program.into(),
            ..Pane::default()
        };
        Tab {
            workspace: workspace.into(),
            name: name.into(),
            later,
            picture: Picture {
                panes: vec![pane],
                ..Picture::default()
            },
        }
    }

    fn session(tabs: Vec<Tab>) -> Session {
        Session {
            id: "1".into(),
            name: "work".into(),
            place: "~/work".into(),
            state: SessionState::Running,
            used: String::new(),
            activity: 0.0,
            tabs,
            moves: None,
        }
    }

    #[test]
    fn a_session_is_all_its_workspaces_and_tabs() {
        let session = session(vec![
            tab("bmux", "editor", 1, "nvim"),
            tab("bmux", "tests", 0, "cargo"),
            tab("web", "site", 2, "nvim"),
        ]);
        assert_eq!(session.extent(), "2 workspaces, 3 tabs");
        assert_eq!(session.recent()[0].name, "tests");
        assert_eq!(session.programs(), ["cargo", "nvim"]);
        let workspaces = session.workspaces();
        let sizes: Vec<_> = workspaces
            .iter()
            .map(|(name, tabs)| (*name, tabs.len()))
            .collect();
        assert_eq!(sizes, [("bmux", 2), ("web", 1)]);
        assert!(session.matches("site WEB cargo"));
        assert!(!session.matches("site other"));
    }

    #[test]
    fn a_single_tab_needs_no_count() {
        assert_eq!(session(vec![tab("", "one", 0, "zsh")]).extent(), "");
    }
}
