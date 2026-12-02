//! The values a command line gave each argument.

/// Where an argument's values came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValueSource {
    Default,
    CommandLine,
}

#[derive(Clone, Debug)]
pub struct Matched {
    pub(crate) id: String,
    pub(crate) source: ValueSource,
    pub(crate) values: Vec<String>,
}

/// The parsed arguments of one command and the subcommand it selected.
#[derive(Clone, Debug, Default)]
pub struct Matches {
    pub(crate) args: Vec<Matched>,
    pub(crate) subcommand: Option<Box<(String, Self)>>,
}

impl Matches {
    pub(crate) fn get(&self, id: &str) -> Option<&Matched> {
        self.args.iter().find(|matched| matched.id == id)
    }

    pub(crate) fn get_mut(&mut self, id: &str) -> Option<&mut Matched> {
        self.args.iter_mut().find(|matched| matched.id == id)
    }

    pub(crate) fn remove(&mut self, id: &str) -> bool {
        let before = self.args.len();
        self.args.retain(|matched| matched.id != id);
        before != self.args.len()
    }

    /// Whether the command line itself gave this argument.
    #[must_use]
    pub fn is_explicit(&self, id: &str) -> bool {
        self.get(id)
            .is_some_and(|matched| matched.source == ValueSource::CommandLine)
    }

    /// The values given or defaulted for an argument.
    #[must_use]
    pub fn values(&self, id: &str) -> Option<&[String]> {
        self.get(id).map(|matched| matched.values.as_slice())
    }

    /// The first value given or defaulted for an argument.
    #[must_use]
    pub fn value(&self, id: &str) -> Option<&str> {
        self.values(id)
            .and_then(|values| values.first())
            .map(String::as_str)
    }

    /// Whether a flag was given.
    #[must_use]
    pub fn flag(&self, id: &str) -> bool {
        self.value(id) == Some("true")
    }

    /// The selected subcommand and its matches.
    #[must_use]
    pub fn subcommand(&self) -> Option<(&str, &Self)> {
        self.subcommand
            .as_deref()
            .map(|(name, matches)| (name.as_str(), matches))
    }

    /// The matches of the selected subcommand when it is `name`.
    #[must_use]
    pub fn subcommand_matches(&self, name: &str) -> Option<&Self> {
        self.subcommand()
            .filter(|(selected, _)| *selected == name)
            .map(|(_, matches)| matches)
    }

    /// The path of selected subcommands and the innermost matches.
    #[must_use]
    pub fn selected_path(&self) -> (Vec<String>, &Self) {
        let mut path = Vec::new();
        let mut current = self;
        while let Some((name, next)) = current.subcommand() {
            path.push(name.to_owned());
            current = next;
        }
        (path, current)
    }
}
