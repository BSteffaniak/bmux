//! Statements shared by several diagram types: `classDef`, `class`, `style`, `click`.

use std::collections::BTreeMap;

use crate::style::Style;
use crate::text::{decode_entities, sanitize};

/// A `click` statement.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Click {
    /// Target node id.
    pub id: String,
    /// Link URL (`click A "url"` / `click A href "url"`), unvalidated.
    pub link: Option<String>,
    /// Tooltip.
    pub tooltip: Option<String>,
    /// Link target (`_blank`, ...).
    pub target: Option<String>,
    /// Callback name (`click A callback` / `click A call fn()`); never executed.
    pub callback: Option<String>,
}

/// Split into words and quoted strings.
#[must_use]
pub fn tokens(text: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut value = String::new();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                value.push(c);
            }
            out.push((value, true));
        } else {
            let mut value = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || c == '"' {
                    break;
                }
                value.push(c);
                chars.next();
            }
            out.push((value, false));
        }
    }
    out
}

/// Parse the part of a `click` statement after the keyword.
#[must_use]
pub fn parse_click(rest: &str) -> Option<Click> {
    let parts = tokens(rest.trim().trim_end_matches(';'));
    let mut iter = parts.into_iter();
    let (id, _) = iter.next()?;
    let mut click = Click {
        id,
        ..Click::default()
    };
    let remaining: Vec<(String, bool)> = iter.collect();
    let mut index = 0;
    if let Some((word, false)) = remaining.first() {
        if word == "href" {
            index = 1;
            if let Some((url, true)) = remaining.get(1) {
                click.link = Some(url.clone());
                index = 2;
            }
        } else if word == "call" {
            click.callback = remaining.get(1).map(|(w, _)| w.clone());
            index = 2;
        } else {
            click.callback = Some(word.clone());
            index = 1;
        }
    } else if let Some((url, true)) = remaining.first() {
        click.link = Some(url.clone());
        index = 1;
    }
    for (value, quoted) in remaining.into_iter().skip(index) {
        if quoted && click.tooltip.is_none() {
            click.tooltip = Some(sanitize(&decode_entities(&value)));
        } else if !quoted && value.starts_with('_') {
            click.target = Some(value);
        }
    }
    Some(click)
}

/// Parse `name[,name...] style` (after `classDef`).
#[must_use]
pub fn parse_class_def(rest: &str) -> Option<(Vec<String>, Style)> {
    let rest = rest.trim().trim_end_matches(';');
    let (names, style) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let names: Vec<String> = names
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect();
    if names.is_empty() {
        return None;
    }
    Some((names, Style::parse(style.trim())))
}

/// Parse `id[,id...] className` (after `class`).
#[must_use]
pub fn parse_class_assign(rest: &str) -> Option<(Vec<String>, Vec<String>)> {
    let rest = rest.trim().trim_end_matches(';');
    let (ids, class) = rest.split_once(char::is_whitespace)?;
    let ids: Vec<String> = ids
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect();
    let classes: Vec<String> = class
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect();
    (!ids.is_empty() && !classes.is_empty()).then_some((ids, classes))
}

/// Resolve a node style: `default` class (when no classes), classes in order, inline style.
#[must_use]
pub fn resolve_style(
    class_defs: &BTreeMap<String, Style>,
    classes: &[String],
    inline: &Style,
) -> Style {
    let mut style = Style::default();
    if classes.is_empty()
        && let Some(default) = class_defs.get("default")
    {
        style.extend(default);
    }
    for class in classes {
        if let Some(def) = class_defs.get(class) {
            style.extend(def);
        }
    }
    style.extend(inline);
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_forms() {
        let c = parse_click(r#"A href "https://x.io" "Tip" _blank"#).unwrap();
        assert_eq!(c.link.as_deref(), Some("https://x.io"));
        assert_eq!(c.tooltip.as_deref(), Some("Tip"));
        assert_eq!(c.target.as_deref(), Some("_blank"));
        let c = parse_click(r#"B callback "Tooltip""#).unwrap();
        assert_eq!(c.callback.as_deref(), Some("callback"));
        assert_eq!(c.tooltip.as_deref(), Some("Tooltip"));
        let c = parse_click(r"C call fn()").unwrap();
        assert_eq!(c.callback.as_deref(), Some("fn()"));
    }
}
