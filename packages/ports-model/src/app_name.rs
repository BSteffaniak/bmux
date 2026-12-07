//! An app's full name on its machine: `api`, or `api.work` for the app
//! `api` in the workspace labelled `work`.
//!
//! Apps found in panes are named within their pane's workspace, so two
//! workspaces may each run an `api` without either becoming `api-2`. An app
//! is also reached by its short name (the app label alone) while that names
//! exactly one app on the machine; see [`AppName::short`]. Apps named by hand
//! (`expose`) and apps in panes outside any workspace have no workspace.
use crate::label::{Label, LabelError};

/// An app label, and the workspace it is named in; written (and
/// serialized) `api` or `api.work`.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct AppName {
    pub app: Label,
    pub workspace: Option<Label>,
}

impl AppName {
    /// The name `app` outside any workspace.
    #[must_use]
    pub const fn bare(app: Label) -> Self {
        Self {
            app,
            workspace: None,
        }
    }

    /// The name `app` in `workspace`.
    #[must_use]
    pub const fn new(app: Label, workspace: Option<Label>) -> Self {
        Self { app, workspace }
    }

    /// The short name: the app label alone.
    #[must_use]
    pub const fn short(&self) -> &Label {
        &self.app
    }
}

impl std::fmt::Display for AppName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.workspace {
            Some(workspace) => write!(f, "{}.{workspace}", self.app),
            None => write!(f, "{}", self.app),
        }
    }
}

impl std::str::FromStr for AppName {
    type Err = LabelError;

    /// `api` or `api.work`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.split_once('.') {
            Some((app, workspace)) => Ok(Self::new(app.parse()?, Some(workspace.parse()?))),
            None => Ok(Self::bare(text.parse()?)),
        }
    }
}

/// Which of several named things a name reaches ([`pick`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick<T> {
    One(T),
    None,
    /// A short name several workspaces have: their full names, sorted.
    Several(Vec<AppName>),
}

/// What `name` reaches among `candidates`: the one whose full name it is;
/// for a short name, else the only one with that app label.
pub fn pick<T>(candidates: impl IntoIterator<Item = (AppName, T)>, name: &AppName) -> Pick<T> {
    let mut matching: Vec<(AppName, T)> = Vec::new();
    for (full, value) in candidates {
        if &full == name {
            return Pick::One(value);
        }
        if name.workspace.is_none() && full.app == name.app {
            matching.push((full, value));
        }
    }
    let mut names: Vec<AppName> = matching.iter().map(|(full, _)| full.clone()).collect();
    names.sort();
    names.dedup();
    if names.len() > 1 {
        return Pick::Several(names);
    }
    // One app (perhaps more than once).
    matching
        .into_iter()
        .next()
        .map_or(Pick::None, |(_, value)| Pick::One(value))
}

impl TryFrom<String> for AppName {
    type Error = LabelError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<AppName> for String {
    fn from(name: AppName) -> Self {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_written_app_then_workspace() {
        let api: AppName = "api".parse().unwrap();
        assert_eq!(api, AppName::bare(Label::new("api").unwrap()));
        assert_eq!(api.to_string(), "api");
        let work: AppName = "api.work".parse().unwrap();
        assert_eq!(work.short().as_str(), "api");
        assert_eq!(work.workspace.as_ref().map(Label::as_str), Some("work"));
        assert_eq!(work.to_string(), "api.work");
        for bad in ["", "api.", ".work", "api.work.more", "Not A Label"] {
            assert!(bad.parse::<AppName>().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_short_name_picks_the_bare_app_else_the_only_one() {
        let name = |text: &str| -> AppName { text.parse().unwrap() };
        let apps = || {
            [
                (name("api.work"), 1),
                (name("api.home"), 2),
                (name("docs.work"), 3),
                (name("web"), 4),
                (name("web.home"), 5),
            ]
        };
        assert_eq!(pick(apps(), &name("api.home")), Pick::One(2));
        assert_eq!(pick(apps(), &name("docs")), Pick::One(3));
        // The app outside every workspace holds its short name.
        assert_eq!(pick(apps(), &name("web")), Pick::One(4));
        assert_eq!(
            pick(apps(), &name("api")),
            Pick::Several(vec![name("api.home"), name("api.work")])
        );
        assert_eq!(pick(apps(), &name("docs.home")), Pick::None);
        assert_eq!(pick(apps(), &name("nothing")), Pick::None);
    }
}
