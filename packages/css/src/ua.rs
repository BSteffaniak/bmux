//! The default HTML user-agent stylesheet.

use std::cell::Cell;
use std::sync::{Arc, OnceLock};

use crate::stylesheet::{Origin, ParseOptions, Stylesheet};

/// The source of the default HTML user-agent stylesheet.
pub const HTML_USER_AGENT_CSS: &str = include_str!("ua/html.css");

thread_local! {
    /// Set while this thread parses the user-agent stylesheet, which alone may use
    /// internal keywords such as `-internal-center`.
    static PARSING_USER_AGENT_SHEET: Cell<bool> = const { Cell::new(false) };
}

/// Whether the declarations being parsed belong to the user-agent stylesheet.
pub(crate) fn parsing_user_agent_sheet() -> bool {
    PARSING_USER_AGENT_SHEET.with(Cell::get)
}

/// Parse `text` as a user-agent stylesheet, where internal keywords are allowed.
#[must_use]
pub fn parse_user_agent_stylesheet(text: &str) -> Stylesheet {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            PARSING_USER_AGENT_SHEET.with(|flag| flag.set(self.0));
        }
    }
    let _reset = Reset(PARSING_USER_AGENT_SHEET.with(|flag| flag.replace(true)));
    Stylesheet::parse(text, Origin::UserAgent, &mut ParseOptions::default())
}

/// The parsed default HTML user-agent stylesheet (parsed once).
#[must_use]
pub fn user_agent_stylesheet() -> Arc<Stylesheet> {
    static SHEET: OnceLock<Arc<Stylesheet>> = OnceLock::new();
    SHEET
        .get_or_init(|| Arc::new(parse_user_agent_stylesheet(HTML_USER_AGENT_CSS)))
        .clone()
}
