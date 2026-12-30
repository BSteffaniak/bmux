//! The sessions, which one is chosen, and what a key does.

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

/// A session that can be gone into.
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
    pub picture: Picture,
    /// How many programs would end if everything on its server were moved to this version; `None`
    /// where that cannot be, or is so already.
    pub moves: Option<usize>,
}

impl Session {
    /// The programs in it, each once.
    #[must_use]
    pub fn programs(&self) -> Vec<&str> {
        let mut programs: Vec<&str> = Vec::new();
        for pane in &self.picture.panes {
            if !pane.program.is_empty() && !programs.contains(&pane.program.as_str()) {
                programs.push(&pane.program);
            }
        }
        programs
    }

    fn matches(&self, words: &str) -> bool {
        let programs = self.programs().join(" ");
        let all = format!("{} {} {programs}", self.name, self.place).to_lowercase();
        words
            .split_whitespace()
            .all(|word| all.contains(&word.to_lowercase()))
    }
}

/// Something to choose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Card<'a> {
    Session(&'a Session),
    /// A session with nothing in it yet.
    Fresh,
}

/// What to do at every start from now on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Always {
    /// Go on in the session used last.
    Continue,
    /// Bring back the layout saved last.
    BringBack,
    Fresh,
}

/// What somebody did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Previous,
    Next,
    /// The card at this place in [`StartScreen::cards`].
    Choose(usize),
    Accept,
    /// Text for the filter.
    Type(String),
    Erase,
    /// Back: out of the peek, then out of the filter.
    Cancel,
    /// Look into the chosen session, or stop.
    Peek(bool),
    ToggleAlways,
    /// End the running session and open it again in this version, once asked twice.
    Move,
    NextScene,
}

/// The words for a card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Told {
    pub title: String,
    /// Where it is and what runs in it, as far as that is known.
    pub details: Vec<String>,
    /// When it was used last; empty where that is not known.
    pub used: String,
    /// What accepting it does.
    pub accept: &'static str,
}

impl Told {
    /// Everything but the title, in one line.
    #[must_use]
    pub fn line(&self, between: &str) -> String {
        let used = (!self.used.is_empty()).then_some(&self.used);
        let parts: Vec<_> = self
            .details
            .iter()
            .chain(used)
            .map(String::as_str)
            .collect();
        parts.join(between)
    }
}

/// What was decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Go into the running session with this id.
    Open {
        id: String,
        always: Option<Always>,
    },
    /// Start the saved session with this id again.
    BringBack {
        id: String,
        always: Option<Always>,
    },
    Fresh {
        always: Option<Always>,
    },
    /// End the running session with this id and open it again in this version.
    Move {
        id: String,
    },
}

/// The start screen, whatever it looks like.
#[derive(Clone, Debug)]
pub struct StartScreen {
    /// Running ones first, those used last before others.
    sessions: Vec<Session>,
    /// Which of `sessions` match the filter.
    shown: Vec<usize>,
    selected: usize,
    filter: String,
    peek: bool,
    always: bool,
    /// Whether settings decide what happens at a start, so that `always` has no say.
    fixed: bool,
    notice: Option<String>,
    /// Whether the next thing may be a move.
    asked: bool,
    scene: usize,
}

impl StartScreen {
    /// Offer `sessions`, in this order but running ones first. The first is chosen: Enter alone
    /// goes on where somebody left off.
    #[must_use]
    pub fn new(mut sessions: Vec<Session>) -> Self {
        sessions.sort_by_key(|session| session.state == SessionState::Saved);
        let shown = (0..sessions.len()).collect();
        Self {
            sessions,
            shown,
            selected: 0,
            filter: String::new(),
            peek: false,
            always: false,
            fixed: false,
            notice: None,
            asked: false,
            scene: 0,
        }
    }

    /// Begin in this scene.
    #[must_use]
    pub const fn in_scene(mut self, scene: usize) -> Self {
        self.scene = scene;
        self
    }

    /// Whether the same was done at every start until now.
    #[must_use]
    pub const fn with_always(mut self, always: bool) -> Self {
        self.always = always;
        self
    }

    /// Settings decide what happens at a start: nothing here changes that.
    #[must_use]
    pub const fn with_fixed_start(mut self) -> Self {
        self.fixed = true;
        self
    }

    /// Say `notice`, such as why the last choice did not work.
    #[must_use]
    pub fn with_notice(mut self, notice: Option<String>) -> Self {
        self.notice = notice;
        self
    }

    /// Something to be told, until the next choice.
    #[must_use]
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Everything there is to choose, in order. A fresh session is always the last.
    pub fn cards(&self) -> impl Iterator<Item = Card<'_>> {
        self.shown
            .iter()
            .map(|at| Card::Session(&self.sessions[*at]))
            .chain([Card::Fresh])
    }

    /// The chosen card's place among [`Self::cards`].
    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    #[must_use]
    pub fn chosen(&self) -> Card<'_> {
        self.shown
            .get(self.selected)
            .map_or(Card::Fresh, |at| Card::Session(&self.sessions[*at]))
    }

    /// What there is to say about the chosen card.
    #[must_use]
    pub fn told(&self) -> Told {
        let (title, details, used, accept) = match self.chosen() {
            Card::Session(session) => {
                let programs = session.programs().join(", ");
                let details = vec![session.place.clone(), programs];
                let accept = match session.state {
                    SessionState::Running => "Continue",
                    SessionState::Saved => "Bring back",
                };
                (session.name.clone(), details, session.used.clone(), accept)
            }
            // The first launch of all.
            Card::Fresh if self.sessions.is_empty() => (
                "Welcome".into(),
                vec!["Everything you open here waits for you, also after you leave".into()],
                String::new(),
                "Start",
            ),
            Card::Fresh => (
                "Something new".into(),
                vec!["An empty session, ready when you are".into()],
                String::new(),
                "Start fresh",
            ),
        };
        Told {
            title,
            details: details
                .into_iter()
                .filter(|part| !part.trim().is_empty())
                .collect(),
            used,
            accept,
        }
    }

    /// The keys that do something now and what they do; `along` are those of the scene, for going
    /// from card to card.
    #[must_use]
    pub fn hints(&self, along: (&'static str, &'static str)) -> Vec<(&'static str, &'static str)> {
        if self.sessions.is_empty() {
            return vec![("enter", "start"), ("tab", "another scene")];
        }
        if !self.filter.is_empty() {
            return vec![("esc", "show all"), ("enter", "open")];
        }
        let movable = matches!(self.chosen(), Card::Session(session) if session.moves.is_some());
        let mut hints = vec![along, ("type", "to find"), ("space", "look closer")];
        if movable {
            hints.push(("ctrl r", "move to this version"));
        }
        hints.extend([("ctrl a", "always"), ("tab", "another scene")]);
        hints
    }

    #[must_use]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Whether the chosen session is being looked into.
    #[must_use]
    pub const fn peeks(&self) -> bool {
        self.peek
    }

    /// Whether to do the same at every start from now on.
    #[must_use]
    pub const fn always(&self) -> bool {
        self.always
    }

    /// Which scene draws it, counted up without end.
    #[must_use]
    pub const fn scene(&self) -> usize {
        self.scene
    }

    pub fn handle(&mut self, input: Input) -> Option<Outcome> {
        self.notice = None;
        let asked = std::mem::take(&mut self.asked) && input == Input::Move;
        match input {
            Input::Previous => self.select(self.selected.saturating_sub(1)),
            Input::Next => self.select(self.selected + 1),
            Input::Choose(at) => self.select(at),
            Input::Accept => return Some(self.decide()),
            Input::Type(text) => {
                self.filter
                    .extend(text.chars().filter(|character| !character.is_control()));
                self.filter_changed();
            }
            Input::Erase => {
                self.filter.pop();
                self.filter_changed();
            }
            Input::Cancel if self.peek => self.peek = false,
            Input::Cancel => {
                self.filter.clear();
                self.filter_changed();
            }
            Input::Peek(peek) => {
                self.peek = peek && matches!(self.chosen(), Card::Session(_));
            }
            Input::ToggleAlways if self.fixed => {
                self.notice = Some("Your settings decide what happens at a start".into());
            }
            Input::ToggleAlways => self.always = !self.always,
            Input::Move => {
                let Card::Session(session) = self.chosen() else {
                    return None;
                };
                let (id, moves) = (session.id.clone(), session.moves);
                match moves {
                    Some(_) if asked => return Some(Outcome::Move { id }),
                    Some(ends) => {
                        let ends = match ends {
                            1 => "1 program ends".to_owned(),
                            ends => format!("{ends} programs end"),
                        };
                        self.notice = Some(format!(
                            "{ends}, and all on that server opens again here: ctrl r again to do it"
                        ));
                        self.asked = true;
                    }
                    None => {}
                }
            }
            Input::NextScene => self.scene += 1,
        }
        None
    }

    fn select(&mut self, at: usize) {
        self.selected = at.min(self.shown.len());
        self.peek &= matches!(self.chosen(), Card::Session(_));
    }

    /// Keep the chosen session if it still matches, else choose the best one that does.
    fn filter_changed(&mut self) {
        let chosen = self.shown.get(self.selected).copied();
        self.shown = (0..self.sessions.len())
            .filter(|at| self.sessions[*at].matches(&self.filter))
            .collect();
        let at = chosen.and_then(|chosen| self.shown.iter().position(|at| *at == chosen));
        self.select(at.unwrap_or(0));
    }

    fn decide(&self) -> Outcome {
        let kind = |always| self.always.then_some(always);
        match self.chosen() {
            Card::Session(session) if session.state == SessionState::Running => Outcome::Open {
                id: session.id.clone(),
                always: kind(Always::Continue),
            },
            Card::Session(session) => Outcome::BringBack {
                id: session.id.clone(),
                always: kind(Always::BringBack),
            },
            Card::Fresh => Outcome::Fresh {
                always: kind(Always::Fresh),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(name: &str, state: SessionState) -> Session {
        Session {
            id: format!("id-{name}"),
            name: name.into(),
            place: format!("~/{name}"),
            state,
            used: "now".into(),
            activity: 0.0,
            picture: Picture::default(),
            moves: None,
        }
    }

    fn screen() -> StartScreen {
        StartScreen::new(vec![
            session("old", SessionState::Saved),
            session("work", SessionState::Running),
            session("web", SessionState::Running),
        ])
    }

    #[test]
    fn enter_alone_goes_on_in_the_running_session_used_last() {
        assert_eq!(
            screen().handle(Input::Accept),
            Some(Outcome::Open {
                id: "id-work".into(),
                always: None
            })
        );
    }

    #[test]
    fn the_first_launch_of_all_is_welcomed() {
        assert_eq!(StartScreen::new(Vec::new()).told().title, "Welcome");
        assert_eq!(StartScreen::new(Vec::new()).hints(("←", "go")).len(), 2);
        let mut screen = screen();
        assert_eq!(screen.told().line(", "), "~/work, now");
        screen.handle(Input::Choose(3));
        assert_eq!(screen.told().accept, "Start fresh");
    }

    #[test]
    fn a_session_is_only_moved_by_asking_twice_in_a_row() {
        let mut session = session("work", SessionState::Running);
        session.moves = Some(2);
        let mut screen = StartScreen::new(vec![session]);
        assert_eq!(screen.handle(Input::Move), None);
        assert!(screen.notice().unwrap().starts_with("2 programs end"));
        // Anything else is a no.
        screen.handle(Input::Peek(true));
        assert_eq!(screen.handle(Input::Move), None);
        let id = "id-work".to_owned();
        assert_eq!(screen.handle(Input::Move), Some(Outcome::Move { id }));
    }

    #[test]
    fn a_notice_stays_until_somebody_does_something() {
        let mut screen = screen().with_notice(Some("it is gone".into()));
        assert_eq!(screen.notice(), Some("it is gone"));
        screen.handle(Input::Next);
        assert_eq!(screen.notice(), None);
    }

    #[test]
    fn where_settings_decide_always_changes_nothing_and_says_so() {
        let mut screen = screen().with_fixed_start();
        screen.handle(Input::ToggleAlways);
        assert!(!screen.always());
        assert!(screen.notice().is_some());
    }

    #[test]
    fn with_nothing_to_go_on_with_enter_starts_afresh() {
        let mut screen = StartScreen::new(Vec::new());
        assert_eq!(
            screen.handle(Input::Accept),
            Some(Outcome::Fresh { always: None })
        );
    }

    #[test]
    fn always_remembers_the_kind_of_choice_not_the_session() {
        let mut screen = screen();
        screen.handle(Input::ToggleAlways);
        screen.handle(Input::Choose(2));
        assert_eq!(
            screen.handle(Input::Accept),
            Some(Outcome::BringBack {
                id: "id-old".into(),
                always: Some(Always::BringBack)
            })
        );
    }

    #[test]
    fn typing_finds_and_keeps_what_was_chosen_if_it_still_matches() {
        let mut screen = screen();
        screen.handle(Input::Next);
        screen.handle(Input::Type("w".into()));
        assert_eq!(screen.cards().count(), 3, "work, web and a fresh one");
        assert!(matches!(screen.chosen(), Card::Session(chosen) if chosen.name == "web"));
        screen.handle(Input::Type("o".into()));
        assert!(matches!(screen.chosen(), Card::Session(chosen) if chosen.name == "work"));
        screen.handle(Input::Type("zzz".into()));
        assert_eq!(screen.chosen(), Card::Fresh);
        screen.handle(Input::Cancel);
        assert_eq!(screen.cards().count(), 4);
    }

    #[test]
    fn the_choice_stays_within_the_cards_and_only_sessions_are_peeked_into() {
        let mut screen = screen();
        screen.handle(Input::Previous);
        assert_eq!(screen.selected(), 0);
        screen.handle(Input::Peek(true));
        assert!(screen.peeks());
        screen.handle(Input::Choose(99));
        assert_eq!(screen.chosen(), Card::Fresh);
        assert!(!screen.peeks());
        screen.handle(Input::Peek(true));
        assert!(!screen.peeks());
    }
}
