//! Names valid as one DNS label.
//!
//! A [`Label`] is what an app or host is called inside a host name: 1 to 63
//! lowercase ASCII letters, digits and hyphens, neither starting nor ending
//! with a hyphen. Browsers and resolvers accept it everywhere, and it is
//! never ambiguous with another label (case is folded on the way in).
use serde::{Deserialize, Serialize};

/// Longest label DNS allows.
pub const MAX_LABEL: usize = 63;

/// One DNS label: `[a-z0-9]([a-z0-9-]*[a-z0-9])?`, at most [`MAX_LABEL`]
/// bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Label(String);

/// Why text is not a [`Label`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LabelError {
    /// No characters.
    Empty,
    /// More than [`MAX_LABEL`] bytes.
    TooLong,
    /// A character other than a letter, digit or hyphen.
    InvalidCharacter(char),
    /// Starts or ends with a hyphen.
    EdgeHyphen,
}

impl std::fmt::Display for LabelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("a name can't be empty"),
            Self::TooLong => write!(f, "a name is at most {MAX_LABEL} characters"),
            Self::InvalidCharacter(c) => write!(
                f,
                "a name has only letters, digits and hyphens (found {c:?})"
            ),
            Self::EdgeHyphen => f.write_str("a name can't start or end with a hyphen"),
        }
    }
}

impl std::error::Error for LabelError {}

impl Label {
    /// `text` as a label, with ASCII letters folded to lowercase.
    ///
    /// # Errors
    ///
    /// Fails when `text` is empty, longer than [`MAX_LABEL`] bytes, holds a
    /// character other than an ASCII letter, digit or hyphen, or starts or
    /// ends with a hyphen.
    pub fn new(text: &str) -> Result<Self, LabelError> {
        if text.is_empty() {
            return Err(LabelError::Empty);
        }
        if text.len() > MAX_LABEL {
            return Err(LabelError::TooLong);
        }
        if let Some(c) = text
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || *c == '-'))
        {
            return Err(LabelError::InvalidCharacter(c));
        }
        if text.starts_with('-') || text.ends_with('-') {
            return Err(LabelError::EdgeHyphen);
        }
        Ok(Self(text.to_ascii_lowercase()))
    }

    /// The closest label to free-form `text` (a pane title, a command, a
    /// directory): lowercased, every run of other characters turned into one
    /// hyphen, edge hyphens dropped, cut to [`MAX_LABEL`] bytes. `None` when
    /// nothing usable is left.
    ///
    /// ```
    /// # use bmux_ports_model::Label;
    /// assert_eq!(Label::derive("My API (dev)").unwrap().as_str(), "my-api-dev");
    /// assert_eq!(Label::derive("npm run dev").unwrap().as_str(), "npm-run-dev");
    /// assert!(Label::derive("—").is_none());
    /// ```
    #[must_use]
    pub fn derive(text: &str) -> Option<Self> {
        let mut label = String::with_capacity(text.len().min(MAX_LABEL));
        let mut gap = false;
        for c in text.chars() {
            if c.is_ascii_alphanumeric() {
                if gap && !label.is_empty() {
                    label.push('-');
                }
                gap = false;
                label.push(c.to_ascii_lowercase());
            } else {
                gap = true;
            }
            if label.len() >= MAX_LABEL {
                break;
            }
        }
        label.truncate(MAX_LABEL);
        let label = label.trim_end_matches('-');
        Self::new(label).ok()
    }

    /// This label with `-<n>` appended, cut so the result still fits.
    #[must_use]
    pub fn with_suffix(&self, n: u32) -> Self {
        let suffix = format!("-{n}");
        let keep = MAX_LABEL - suffix.len();
        let stem = if self.0.len() > keep {
            self.0[..keep].trim_end_matches('-')
        } else {
            &self.0
        };
        Self(format!("{stem}{suffix}"))
    }

    /// The label's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for Label {
    type Err = LabelError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::new(text)
    }
}

impl TryFrom<String> for Label {
    type Error = LabelError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::new(&text)
    }
}

impl From<Label> for String {
    fn from(label: Label) -> Self {
        label.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_validated_and_folded() {
        assert_eq!(Label::new("Api-2").unwrap().as_str(), "api-2");
        assert_eq!(Label::new(""), Err(LabelError::Empty));
        assert_eq!(Label::new("-api"), Err(LabelError::EdgeHyphen));
        assert_eq!(Label::new("api-"), Err(LabelError::EdgeHyphen));
        assert_eq!(Label::new("a.b"), Err(LabelError::InvalidCharacter('.')));
        assert_eq!(Label::new("é"), Err(LabelError::InvalidCharacter('é')));
        assert_eq!(Label::new(&"a".repeat(64)), Err(LabelError::TooLong));
        assert!(Label::new(&"a".repeat(63)).is_ok());
    }

    #[test]
    fn derived_labels_collapse_gaps_and_fit() {
        assert_eq!(Label::derive("  web  ").unwrap().as_str(), "web");
        assert_eq!(Label::derive("a__b--c").unwrap().as_str(), "a-b-c");
        assert_eq!(
            Label::derive("~/src/my_app").unwrap().as_str(),
            "src-my-app"
        );
        let long = Label::derive(&"ab ".repeat(40)).unwrap();
        assert!(long.as_str().len() <= MAX_LABEL);
        assert!(!long.as_str().ends_with('-'));
        assert!(Label::derive("").is_none());
        assert!(Label::derive("!!!").is_none());
    }

    #[test]
    fn suffixes_keep_the_label_valid() {
        let api = Label::new("api").unwrap();
        assert_eq!(api.with_suffix(2).as_str(), "api-2");
        let long = Label::new(&"a".repeat(63)).unwrap();
        let suffixed = long.with_suffix(12);
        assert_eq!(suffixed.as_str().len(), MAX_LABEL);
        assert!(suffixed.as_str().ends_with("-12"));
        assert!(Label::new(suffixed.as_str()).is_ok());
    }

    #[test]
    fn labels_round_trip_through_serde_and_reject_invalid_text() {
        let label: Label = serde_json::from_str("\"Web\"").unwrap();
        assert_eq!(label.as_str(), "web");
        assert_eq!(serde_json::to_string(&label).unwrap(), "\"web\"");
        assert!(serde_json::from_str::<Label>("\"a b\"").is_err());
    }
}
