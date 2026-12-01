//! Help text, including text taken from documentation comments.

use std::borrow::Cow;

use crate::command::Str;

/// Help for a command, argument or value.
///
/// Documentation lines are kept as written and only turned into help text
/// when help is shown, so declaring a command costs no text processing.
#[derive(Clone, Debug, Default)]
pub enum Help {
    #[default]
    None,
    Text {
        short: Option<Str>,
        long: Option<Str>,
    },
    /// Documentation lines: paragraphs are separated by blank lines. The
    /// summary is the first paragraph without a final period; the full text
    /// exists only when there is more than one paragraph.
    Doc(&'static [&'static str]),
}

impl Help {
    /// The summary.
    pub(crate) fn short(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::None => None,
            Self::Text { short, .. } => short.as_deref().map(Cow::Borrowed),
            Self::Doc(lines) => paragraphs(lines).into_iter().next().map(|first| {
                let mut first = first;
                if first.ends_with('.') && !first.ends_with("..") {
                    first.pop();
                }
                Cow::Owned(first)
            }),
        }
    }

    /// The full text, when it says more than the summary.
    pub(crate) fn long(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::None => None,
            Self::Text { long, .. } => long.as_deref().map(Cow::Borrowed),
            Self::Doc(lines) => {
                let paragraphs = paragraphs(lines);
                (paragraphs.len() > 1).then(|| Cow::Owned(paragraphs.join("\n\n")))
            }
        }
    }

    /// The text shown by `--help`: the full text, else the summary.
    pub(crate) fn long_or_short(&self) -> Option<Cow<'_, str>> {
        self.long().or_else(|| self.short())
    }

    /// The text shown by `-h`: the summary, else the full text.
    pub(crate) fn short_or_long(&self) -> Option<Cow<'_, str>> {
        self.short().or_else(|| self.long())
    }
}

/// Splits documentation lines into paragraphs, joining each paragraph's
/// lines with single spaces.
fn paragraphs(lines: &[&str]) -> Vec<String> {
    let lines = lines
        .iter()
        .flat_map(|line| line.split('\n'))
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .skip_while(|line| line.trim().is_empty())
        .collect::<Vec<_>>();
    let mut paragraphs = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join(" "));
                current.clear();
            }
        } else {
            current.push(line.trim());
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join(" "));
    }
    paragraphs
}

#[cfg(test)]
mod tests {
    use super::Help;

    #[test]
    fn single_paragraph_drops_final_period_and_has_no_long_text() {
        let help = Help::Doc(&[" Print the thing.", " across lines."]);
        assert_eq!(
            help.short().as_deref(),
            Some("Print the thing. across lines")
        );
        assert_eq!(help.long(), None);
    }

    #[test]
    fn paragraphs_keep_periods_in_long_text() {
        let help = Help::Doc(&[" First.", "", " Second", " part."]);
        assert_eq!(help.short().as_deref(), Some("First"));
        assert_eq!(help.long().as_deref(), Some("First.\n\nSecond part."));
    }

    #[test]
    fn ellipsis_is_kept() {
        let help = Help::Doc(&[" Wait..."]);
        assert_eq!(help.short().as_deref(), Some("Wait..."));
    }
}
