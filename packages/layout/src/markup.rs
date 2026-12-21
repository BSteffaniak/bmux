//! A tiny HTML-like markup reader for tests and examples.
//!
//! It understands elements with attributes, text, self-closing tags and a few entities, maps
//! common tag names to their user-agent `display` (div → block, li → list-item, td →
//! table-cell...), reads the `style` attribute through [`style_from_css`], `img` natural
//! sizes from `width` / `height`, and `colspan` / `rowspan` / `span`. A `pseudo` attribute
//! (`before`, `after`, `marker`) marks generated content. It is not an HTML parser.

use crate::input::{ElementKind, NodeKey, PseudoKind, ReplacedContent, TableSpans};
use crate::simple::{SimpleTree, style_from_css};

/// User-agent declarations for a tag.
fn ua_css(tag: &str) -> &'static str {
    match tag {
        "div" | "p" | "section" | "article" | "header" | "footer" | "nav" | "main" | "ul"
        | "ol" | "h1" | "h2" | "h3" | "body" | "html" | "blockquote" | "pre" | "figure" => {
            "display:block;"
        }
        "li" => "display:list-item;",
        "table" => "display:table;",
        "tr" => "display:table-row;",
        "td" | "th" => "display:table-cell;",
        "thead" => "display:table-header-group;",
        "tbody" => "display:table-row-group;",
        "tfoot" => "display:table-footer-group;",
        "caption" => "display:table-caption;",
        "col" => "display:table-column;",
        "colgroup" => "display:table-column-group;",
        _ => "display:inline;",
    }
}

struct Reader<'a> {
    input: &'a str,
    pos: usize,
}

impl Reader<'_> {
    fn rest(&self) -> &str {
        &self.input[self.pos..]
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.rest().chars().next() {
            if c.is_whitespace() {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
    }

    fn name(&mut self) -> String {
        let start = self.pos;
        while let Some(c) = self.rest().chars().next() {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
        self.input[start..self.pos].to_ascii_lowercase()
    }
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        let Some(end) = rest.find(';') else {
            break;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "nbsp" => Some('\u{a0}'),
            "ZeroWidthSpace" => Some('\u{200b}'),
            _ if entity.starts_with("#x") => u32::from_str_radix(&entity[2..], 16)
                .ok()
                .and_then(char::from_u32),
            _ if entity.starts_with('#') => entity[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        if let Some(c) = decoded {
            out.push(c);
            rest = &rest[end + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Parses markup into a [`SimpleTree`]. Returns the tree and the element keys in document
/// order (for test lookups).
#[must_use]
#[allow(clippy::too_many_lines)]
// One loop over tags, attributes and text.
pub fn parse(markup: &str) -> (SimpleTree, Vec<NodeKey>) {
    let mut tree = SimpleTree::new();
    let mut elements = Vec::new();
    let mut reader = Reader {
        input: markup,
        pos: 0,
    };
    let mut stack: Vec<NodeKey> = Vec::new();
    let mut html_root = false;
    while reader.pos < markup.len() {
        if reader.rest().starts_with("</") {
            reader.pos += 2;
            let _ = reader.name();
            if let Some(end) = reader.rest().find('>') {
                reader.pos += end + 1;
            }
            stack.pop();
            continue;
        }
        if reader.rest().starts_with('<') {
            reader.pos += 1;
            let tag = reader.name();
            let mut attributes: Vec<(String, String)> = Vec::new();
            let mut self_closing = false;
            loop {
                reader.skip_ws();
                if reader.rest().starts_with("/>") {
                    reader.pos += 2;
                    self_closing = true;
                    break;
                }
                if reader.rest().starts_with('>') {
                    reader.pos += 1;
                    break;
                }
                if reader.rest().is_empty() {
                    break;
                }
                let name = reader.name();
                if name.is_empty() {
                    reader.pos += reader.rest().chars().next().map_or(1, char::len_utf8);
                    continue;
                }
                reader.skip_ws();
                let mut value = String::new();
                if reader.rest().starts_with('=') {
                    reader.pos += 1;
                    reader.skip_ws();
                    let quote = reader.rest().chars().next().unwrap_or('"');
                    if quote == '"' || quote == '\'' {
                        reader.pos += 1;
                        let end = reader
                            .rest()
                            .find(quote)
                            .unwrap_or_else(|| reader.rest().len());
                        value = decode_entities(&reader.rest()[..end]);
                        reader.pos += end + 1;
                    }
                }
                attributes.push((name, value));
            }
            let attr = |n: &str| {
                attributes
                    .iter()
                    .find(|(k, _)| k == n)
                    .map(|(_, v)| v.as_str())
            };
            let parent = stack.last().copied();
            let parent_style = parent.and_then(|p| tree.style(p)).cloned();
            let css = format!("{}{}", ua_css(&tag), attr("style").unwrap_or(""));
            let style = style_from_css(parent_style.as_ref(), &css);
            let kind = match tag.as_str() {
                "img" | "canvas" | "video" | "iframe" => {
                    let w = attr("width").and_then(|v| v.parse().ok());
                    let h = attr("height").and_then(|v| v.parse().ok());
                    ElementKind::Replaced(ReplacedContent {
                        natural_width: w,
                        natural_height: h,
                        natural_ratio: None,
                        text_baseline: false,
                    })
                }
                "br" => ElementKind::LineBreak,
                _ => ElementKind::Normal,
            };
            let pseudo = match attr("pseudo") {
                Some("before") => Some(PseudoKind::Before),
                Some("after") => Some(PseudoKind::After),
                Some("marker") => Some(PseudoKind::Marker),
                _ => None,
            };
            let spans = TableSpans {
                colspan: attr("colspan")
                    .or_else(|| attr("span"))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1),
                rowspan: attr("rowspan").and_then(|v| v.parse().ok()).unwrap_or(1),
            };
            let key = tree.element_with(parent, style, kind, pseudo, spans);
            if parent.is_none() && elements.is_empty() && tag == "html" {
                // An `html` root is a document root element.
                tree.set_document(true, None);
                html_root = true;
            } else if html_root && tag == "body" && parent == elements.first().copied() {
                tree.set_document(true, Some(key));
                html_root = false;
            }
            elements.push(key);
            let void = matches!(tag.as_str(), "img" | "br" | "col" | "canvas" | "hr");
            if !self_closing && !void {
                stack.push(key);
            }
            continue;
        }
        let end = reader
            .rest()
            .find('<')
            .unwrap_or_else(|| reader.rest().len());
        let text = decode_entities(&reader.rest()[..end]);
        reader.pos += end;
        if let Some(&parent) = stack.last()
            && !text.is_empty()
        {
            tree.text(parent, &text);
        }
    }
    (tree, elements)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{LayoutSource, NodeData};

    #[test]
    fn parses_nested_elements_and_text() {
        let (tree, elements) = parse(
            r#"<div style="width:10px"><span>a &amp; b</span><img width="4" height="2"/></div>"#,
        );
        assert_eq!(elements.len(), 3);
        let mut children = Vec::new();
        tree.children(elements[1], &mut children);
        assert!(matches!(tree.node(children[0]), NodeData::Text("a & b")));
    }
}
