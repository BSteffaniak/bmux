//! The default HTML user-agent stylesheet.

use std::sync::{Arc, OnceLock};

use crate::stylesheet::{Origin, ParseOptions, Stylesheet};

/// The source of the default HTML user-agent stylesheet.
pub const HTML_USER_AGENT_CSS: &str = include_str!("ua/html.css");

/// The parsed default HTML user-agent stylesheet (parsed once).
#[must_use]
pub fn user_agent_stylesheet() -> Arc<Stylesheet> {
    static SHEET: OnceLock<Arc<Stylesheet>> = OnceLock::new();
    SHEET
        .get_or_init(|| {
            Arc::new(Stylesheet::parse(
                HTML_USER_AGENT_CSS,
                Origin::UserAgent,
                &mut ParseOptions::default(),
            ))
        })
        .clone()
}
