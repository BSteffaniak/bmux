//! Shared preprocessing: front matter, `%%{...}%%` directives, `%%` comments,
//! accessibility statements, and diagram-type detection.
//!
//! Removed regions are blanked with spaces (newlines kept), so byte offsets in the
//! preprocessed body equal offsets in the original source and spans stay exact.

use crate::config::{Config, ConfigValue, parse_json, parse_yaml};
use crate::error::{ParseError, ParseResult, Span};

/// The diagram types this crate recognises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagramKind {
    /// `flowchart` / `graph`.
    Flowchart,
    /// `sequenceDiagram`.
    Sequence,
    /// `classDiagram`.
    Class,
    /// `stateDiagram` / `stateDiagram-v2`.
    State,
    /// `erDiagram`.
    Er,
    /// `gantt`.
    Gantt,
    /// `pie`.
    Pie,
    /// `mindmap`.
    Mindmap,
    /// `timeline`.
    Timeline,
    /// `gitGraph`.
    GitGraph,
    /// `journey`.
    Journey,
    /// `quadrantChart`.
    Quadrant,
    /// `xychart-beta` / `xychart`.
    XyChart,
}

impl DiagramKind {
    /// The canonical keyword.
    #[must_use]
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::Flowchart => "flowchart",
            Self::Sequence => "sequenceDiagram",
            Self::Class => "classDiagram",
            Self::State => "stateDiagram-v2",
            Self::Er => "erDiagram",
            Self::Gantt => "gantt",
            Self::Pie => "pie",
            Self::Mindmap => "mindmap",
            Self::Timeline => "timeline",
            Self::GitGraph => "gitGraph",
            Self::Journey => "journey",
            Self::Quadrant => "quadrantChart",
            Self::XyChart => "xychart-beta",
        }
    }
}

/// Accessibility metadata (`accTitle`, `accDescr`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Accessibility {
    /// `accTitle: ...`.
    pub title: Option<String>,
    /// `accDescr: ...` or `accDescr { ... }`.
    pub description: Option<String>,
}

/// Source after shared preprocessing.
#[derive(Debug, Clone)]
pub struct Preprocessed {
    /// Body with front matter, directives, comments and accessibility statements blanked.
    pub body: String,
    /// Detected diagram type.
    pub kind: DiagramKind,
    /// Span of the diagram keyword.
    pub keyword_span: Span,
    /// Merged configuration.
    pub config: Config,
    /// Accessibility metadata.
    pub accessibility: Accessibility,
}

fn blank(body: &mut [u8], start: usize, end: usize) {
    let end = end.min(body.len());
    for byte in &mut body[start..end] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

/// Run shared preprocessing and detect the diagram type.
///
/// # Errors
/// Returns an error for malformed front matter or directives, empty input, and unknown or
/// unsupported diagram types.
#[allow(clippy::too_many_lines)] // Front matter, directives, comments, accessibility in order.
pub fn preprocess(source: &str) -> ParseResult<Preprocessed> {
    let mut body = source.as_bytes().to_vec();
    let mut config = Config::default();
    let mut accessibility = Accessibility::default();

    // Front matter.
    let leading = source.len() - source.trim_start_matches(['\n', '\r', ' ', '\t']).len();
    if source[leading..].starts_with("---") {
        let after_open = source[leading..].find('\n').map(|i| leading + i + 1);
        let close = after_open.and_then(|start| {
            let mut offset = start;
            for line in source[start..].split_inclusive('\n') {
                if line.trim_end() == "---" {
                    return Some((start, offset, offset + line.len()));
                }
                offset += line.len();
            }
            None
        });
        let Some((yaml_start, yaml_end, end)) = close else {
            return Err(ParseError::new(
                Span::new(leading, leading + 3),
                "front matter is not closed",
            )
            .with_help("end the front matter with a line containing only ---")
            .locate(source));
        };
        let yaml = parse_yaml(&source[yaml_start..yaml_end]);
        if let Some(title) = yaml.get("title").and_then(ConfigValue::as_string) {
            config.title = Some(crate::text::sanitize(&title));
        }
        if let Some(inner) = yaml.get("config") {
            config.apply(inner.clone());
        }
        for key in ["displayMode"] {
            if let Some(value) = yaml.get(key) {
                let mut map = std::collections::BTreeMap::new();
                map.insert(key.to_string(), value.clone());
                config.raw.merge(ConfigValue::Map(map));
            }
        }
        blank(&mut body, 0, end);
    }

    // Directives (possibly multi-line) and comments.
    let mut index = 0;
    while index < source.len() {
        let rest = &source[index..];
        if rest.starts_with("%%{") {
            let Some(close) = rest.find("}%%") else {
                return Err(ParseError::new(
                    Span::new(index, index + 3),
                    "directive is not closed",
                )
                .with_help("close the directive with }%%")
                .locate(source));
            };
            apply_directive(&rest[3..close], index + 3, &mut config, source)?;
            blank(&mut body, index, index + close + 3);
            index += close + 3;
            continue;
        }
        let line_end = rest.find('\n').map_or(source.len(), |i| index + i);
        let line = &source[index..line_end];
        let trimmed = line.trim_start();
        if trimmed.starts_with("%%") && !trimmed.starts_with("%%{") {
            blank(&mut body, index, line_end);
        }
        index = if trimmed.starts_with("%%{") {
            index + (line.len() - trimmed.len())
        } else {
            line_end + 1
        };
    }

    // Accessibility statements.
    let snapshot = String::from_utf8(body.clone()).unwrap_or_default();
    let mut offset = 0;
    let mut lines = snapshot.split_inclusive('\n');
    while let Some(line) = lines.next() {
        let start = offset;
        offset += line.len();
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("accTitle") {
            if let Some(text) = rest.trim_start().strip_prefix(':') {
                accessibility.title = Some(crate::text::sanitize(text.trim()));
                blank(&mut body, start, offset);
            }
        } else if let Some(rest) = trimmed.strip_prefix("accDescr") {
            let rest = rest.trim_start();
            if let Some(text) = rest.strip_prefix(':') {
                accessibility.description = Some(crate::text::sanitize(text.trim()));
                blank(&mut body, start, offset);
            } else if let Some(text) = rest.strip_prefix('{') {
                let mut parts = Vec::new();
                let mut end = offset;
                if let Some(close) = text.find('}') {
                    parts.push(text[..close].trim().to_string());
                } else {
                    parts.push(text.trim().to_string());
                    for next in lines.by_ref() {
                        end += next.len();
                        if let Some(close) = next.find('}') {
                            parts.push(next[..close].trim().to_string());
                            break;
                        }
                        parts.push(next.trim().to_string());
                    }
                }
                offset = end;
                parts.retain(|part| !part.is_empty());
                accessibility.description = Some(crate::text::sanitize(&parts.join("\n")));
                blank(&mut body, start, end);
            }
        }
    }

    let body = String::from_utf8(body).unwrap_or_else(|_| source.to_string());
    let (kind, keyword_span) = detect(&body).map_err(|error| error.locate(source))?;
    Ok(Preprocessed {
        body,
        kind,
        keyword_span,
        config,
        accessibility,
    })
}

fn apply_directive(
    inner: &str,
    offset: usize,
    config: &mut Config,
    source: &str,
) -> ParseResult<()> {
    let trimmed = inner.trim();
    let (name, args) = trimmed.find(':').map_or((trimmed, None), |colon| {
        (trimmed[..colon].trim(), Some(&trimmed[colon + 1..]))
    });
    match name {
        "init" | "initialize" => {
            let args = args.unwrap_or("{}");
            let value = parse_json(args.trim()).map_err(|(message, at)| {
                let lead = inner.find(args).unwrap_or(0) + (args.len() - args.trim_start().len());
                ParseError::new(
                    Span::new(offset + lead + at, offset + lead + at + 1),
                    format!("invalid init directive: {message}"),
                )
                .locate(source)
            })?;
            let value = match value {
                ConfigValue::Map(mut map) if map.contains_key("config") => {
                    map.remove("config").unwrap_or_default()
                }
                other => other,
            };
            config.apply(value);
        }
        "wrap" => config.wrap = true,
        _ => {}
    }
    Ok(())
}

/// Detect the diagram type from the first meaningful word.
///
/// # Errors
/// Returns an error when the input is empty or the type is unknown or unsupported.
pub fn detect(body: &str) -> ParseResult<(DiagramKind, Span)> {
    let start = body.len() - body.trim_start().len();
    if start == body.len() {
        return Err(ParseError::new(Span::new(0, 0), "diagram is empty")
            .with_help("start with a diagram type such as `flowchart TD`"));
    }
    let word_len = body[start..]
        .find(|c: char| c.is_whitespace() || c == ';' || c == '{')
        .unwrap_or(body.len() - start);
    let word = &body[start..start + word_len];
    let span = Span::new(start, start + word_len);
    let kind = match word {
        "flowchart" | "graph" | "flowchart-elk" | "flowchart-v2" => DiagramKind::Flowchart,
        "sequenceDiagram" => DiagramKind::Sequence,
        "classDiagram" | "classDiagram-v2" => DiagramKind::Class,
        "stateDiagram" | "stateDiagram-v2" => DiagramKind::State,
        "erDiagram" => DiagramKind::Er,
        "gantt" => DiagramKind::Gantt,
        "pie" => DiagramKind::Pie,
        "mindmap" => DiagramKind::Mindmap,
        "timeline" => DiagramKind::Timeline,
        "gitGraph" | "gitGraph:" => DiagramKind::GitGraph,
        "journey" => DiagramKind::Journey,
        "quadrantChart" => DiagramKind::Quadrant,
        "xychart-beta" | "xychart" => DiagramKind::XyChart,
        "requirementDiagram" | "C4Context" | "C4Container" | "C4Component" | "C4Dynamic"
        | "C4Deployment" | "sankey-beta" | "sankey" | "block-beta" | "block" | "packet-beta"
        | "packet" | "kanban" | "architecture-beta" | "architecture" | "radar-beta"
        | "treemap-beta" | "treemap" | "zenuml" => {
            return Err(ParseError::new(
                span,
                format!("the `{word}` diagram type is not supported yet"),
            ));
        }
        _ => {
            return Err(
                ParseError::new(span, format!("unknown diagram type `{word}`")).with_help(
                    "start with flowchart, graph, sequenceDiagram, classDiagram, \
                     stateDiagram-v2, erDiagram, gantt, pie, mindmap, timeline, gitGraph, \
                     journey, quadrantChart or xychart-beta",
                ),
            );
        }
    };
    Ok((kind, span))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_and_directives_are_blanked() {
        let source = "---\ntitle: T\nconfig:\n  theme: dark\n---\n%%{init: {'theme':'forest'}}%%\n%% comment\nflowchart LR\n  accTitle: Acc\n  A --> B\n";
        let pre = preprocess(source).unwrap();
        assert_eq!(pre.body.len(), source.len());
        assert_eq!(pre.kind, DiagramKind::Flowchart);
        assert_eq!(pre.config.title.as_deref(), Some("T"));
        assert_eq!(pre.config.theme, crate::config::ThemeName::Forest);
        assert_eq!(pre.accessibility.title.as_deref(), Some("Acc"));
        assert!(!pre.body.contains("comment"));
        assert!(pre.body.contains("A --> B"));
    }

    #[test]
    fn unknown_type_errors() {
        let error = preprocess("nonsense\nA").unwrap_err();
        assert!(error.message.contains("unknown diagram type"));
        assert_eq!(error.line, 1);
    }
}
