//! Terminal styling of help and errors, and when to use it.

use std::ffi::OsString;

/// Select Graphic Rendition sequences for each role.
const BOLD: &str = "\x1b[1m";
const UNDERLINE: &str = "\x1b[4m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RESET: &str = "\x1b[0m";

/// Paints text by its role, or leaves it plain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Paint {
    on: bool,
}

impl Paint {
    pub const PLAIN: Self = Self { on: false };
    pub const STYLED: Self = Self { on: true };

    fn wrap(self, starts: &[&str], text: &str) -> String {
        if self.on {
            let mut out = starts.concat();
            out.push_str(text);
            out.push_str(RESET);
            out
        } else {
            text.to_owned()
        }
    }

    /// Section headings (`Commands:`).
    #[must_use]
    pub fn header(self, text: &str) -> String {
        self.wrap(&[BOLD, UNDERLINE], text)
    }

    /// The `Usage:` title.
    #[must_use]
    pub fn usage(self, text: &str) -> String {
        self.wrap(&[BOLD, UNDERLINE], text)
    }

    /// What users type: flags, command names.
    #[must_use]
    pub fn literal(self, text: &str) -> String {
        self.wrap(&[BOLD], text)
    }

    /// The `error:` label.
    #[must_use]
    pub fn error(self, text: &str) -> String {
        self.wrap(&[BOLD, RED], text)
    }

    /// Accepted or suggested input.
    #[must_use]
    pub fn valid(self, text: &str) -> String {
        self.wrap(&[GREEN], text)
    }

    /// Refused input.
    #[must_use]
    pub fn invalid(self, text: &str) -> String {
        self.wrap(&[YELLOW], text)
    }
}

/// Whether to style output for a stream, from the conventional variables.
///
/// `NO_COLOR` turns colour off, `CLICOLOR_FORCE` on, `CLICOLOR=0` off; else
/// a terminal is styled when `TERM` supports colour, `CLICOLOR` is set, or
/// it runs under CI.
#[must_use]
pub fn colour_wanted(is_terminal: bool, var: impl Fn(&str) -> Option<OsString>) -> bool {
    let non_empty = |name: &str| var(name).is_some_and(|value| !value.is_empty());
    let clicolor = var("CLICOLOR").map(|value| value != "0");
    if non_empty("NO_COLOR") {
        false
    } else if non_empty("CLICOLOR_FORCE") {
        true
    } else if clicolor == Some(false) {
        false
    } else {
        let term_supports_colour = term_supports_colour(&var);
        is_terminal && (term_supports_colour || clicolor == Some(true) || var("CI").is_some())
    }
}

#[cfg(not(windows))]
fn term_supports_colour(var: &impl Fn(&str) -> Option<OsString>) -> bool {
    var("TERM").is_some_and(|term| term != "dumb")
}

#[cfg(windows)]
fn term_supports_colour(var: &impl Fn(&str) -> Option<OsString>) -> bool {
    var("TERM").is_none_or(|term| term != "dumb")
}

/// Whether the stream can show styling once colour is wanted: always, except
/// a Windows console that cannot process escape sequences.
#[cfg(not(windows))]
pub const fn terminal_accepts_styling(_is_terminal: bool) -> bool {
    true
}

/// Whether the stream can show styling once colour is wanted: always, except
/// a Windows console that cannot process escape sequences.
#[cfg(windows)]
pub fn terminal_accepts_styling(is_terminal: bool) -> bool {
    !is_terminal || bmux_terminal::supports_ansi()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::{Paint, colour_wanted};

    fn wanted(is_terminal: bool, vars: &[(&str, &str)]) -> bool {
        colour_wanted(is_terminal, |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn colour_follows_the_conventional_variables() {
        let term = ("TERM", "xterm-256color");
        assert!(wanted(true, &[term]));
        assert!(!wanted(false, &[term]));
        assert!(!wanted(true, &[term, ("NO_COLOR", "1")]));
        assert!(wanted(true, &[term, ("NO_COLOR", "")]));
        assert!(wanted(false, &[("CLICOLOR_FORCE", "1")]));
        assert!(!wanted(
            false,
            &[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")]
        ));
        assert!(wanted(false, &[("CLICOLOR_FORCE", "1"), ("CLICOLOR", "0")]));
        assert!(!wanted(true, &[term, ("CLICOLOR", "0")]));
        assert!(wanted(true, &[("CLICOLOR", "1")]));
        assert!(wanted(true, &[("CI", "")]));
        assert!(!wanted(true, &[("TERM", "dumb")]));
    }

    #[test]
    fn styles_wrap_text_in_select_graphic_rendition() {
        assert_eq!(
            Paint::STYLED.header("Options:"),
            "\x1b[1m\x1b[4mOptions:\x1b[0m"
        );
        assert_eq!(
            Paint::STYLED.error("error:"),
            "\x1b[1m\x1b[31merror:\x1b[0m"
        );
        assert_eq!(Paint::PLAIN.literal("--help"), "--help");
    }
}
