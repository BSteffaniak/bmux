//! A small, tolerant HTML tokenizer and tree builder for the simulator.
//!
//! It handles elements, attributes (quoted, unquoted, and bare), text,
//! comments, doctypes, character references, void elements, raw-text
//! elements (`script`, `style`, `textarea`, `title`), and implied end tags for
//! `p` and `li`. It is not an HTML5 parser; it only needs to be deterministic
//! and never fail.

/// One parsed node before it is placed in the simulator's arena.
#[derive(Debug, Clone)]
pub enum Parsed {
    /// An element with attributes and children.
    Element {
        /// Lower-case tag name.
        tag: String,
        /// Attributes in source order, with lower-case names.
        attrs: Vec<(String, String)>,
        /// Child nodes.
        children: Vec<Self>,
    },
    /// Text with character references decoded.
    Text(String),
    /// A comment.
    Comment(String),
}

const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];
const RAW_TEXT: &[&str] = &["script", "style", "textarea", "title"];

struct Open {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<Parsed>,
}

/// Parse a document into its top-level nodes. A `head` or `body` outside of an `html` element
/// gets one, as in every document (a source with none of them stays as it is).
#[must_use]
pub fn parse_document(source: &str) -> Vec<Parsed> {
    let nodes = parse(source);
    let has = |name: &str| {
        nodes
            .iter()
            .any(|node| matches!(node, Parsed::Element { tag, .. } if tag == name))
    };
    if has("html") || !(has("head") || has("body")) {
        return nodes;
    }
    vec![Parsed::Element {
        tag: "html".to_string(),
        attrs: Vec::new(),
        children: nodes,
    }]
}

/// Parse a document that has an `html` element with a `head` and a `body` in any case.
#[must_use]
pub fn parse_whole_document(source: &str) -> Vec<Parsed> {
    let is = |node: &Parsed, name: &str| matches!(node, Parsed::Element { tag, .. } if tag == name);
    let element = |tag: &str, attrs, children| Parsed::Element {
        tag: tag.to_string(),
        attrs,
        children,
    };
    let mut outside = Vec::new();
    let mut root = (Vec::new(), Vec::new());
    for node in parse(source) {
        match node {
            Parsed::Element {
                tag,
                attrs,
                children,
            } if tag == "html" => {
                root.0 = attrs;
                root.1.extend(children);
            }
            Parsed::Comment(_) if root.1.is_empty() => outside.push(node),
            node => root.1.push(node),
        }
    }
    let mut head = None;
    let mut body = None;
    let mut rest = Vec::new();
    for node in root.1 {
        if head.is_none() && is(&node, "head") {
            head = Some(node);
        } else if body.is_none() && is(&node, "body") {
            body = Some(node);
        } else if body.is_none() && !matches!(&node, Parsed::Text(text) if text.trim().is_empty()) {
            rest.push(node);
        }
    }
    let head = head.unwrap_or_else(|| element("head", Vec::new(), Vec::new()));
    let body = body.unwrap_or_else(|| element("body", Vec::new(), rest));
    outside.push(element("html", root.0, vec![head, body]));
    outside
}

/// The comment or declaration at `index`, if there is one: its text if it is a comment, and where
/// it ends.
fn comment(source: &str, index: usize) -> Option<(Option<&str>, usize)> {
    let rest = &source[index..];
    let until = |start: usize, end: &str| {
        let at = rest[start..].find(end).map_or(rest.len(), |at| start + at);
        (&rest[start..at], index + (at + end.len()).min(rest.len()))
    };
    if rest.starts_with("<!--") {
        let (text, next) = until(4, "-->");
        return Some((Some(text), next));
    }
    // What looks like a processing instruction is a comment.
    let is_instruction = rest.starts_with("<?");
    (is_instruction || rest.starts_with("<!")).then(|| {
        let (text, next) = until(1, ">");
        (is_instruction.then_some(text), next)
    })
}

/// Parse a document fragment into top-level nodes.
#[must_use]
pub fn parse(source: &str) -> Vec<Parsed> {
    let mut stack: Vec<Open> = vec![Open {
        tag: String::new(),
        attrs: Vec::new(),
        children: Vec::new(),
    }];
    let bytes = source.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'<' {
            if let Some((comment, next)) = comment(source, index) {
                if let Some(text) = comment {
                    push(&mut stack, Parsed::Comment(text.to_string()));
                }
                index = next;
                continue;
            }
            if source[index..].starts_with("</") {
                let end = source[index..]
                    .find('>')
                    .map_or(source.len(), |at| index + at);
                let tag = source[index + 2..end].trim().to_ascii_lowercase();
                close(&mut stack, &tag);
                index = (end + 1).min(source.len());
                continue;
            }
            if let Some((tag, attrs, self_closing, next)) = start_tag(source, index) {
                index = next;
                implied_end(&mut stack, &tag);
                if VOID.contains(&tag.as_str()) || self_closing {
                    push(
                        &mut stack,
                        Parsed::Element {
                            tag,
                            attrs,
                            children: Vec::new(),
                        },
                    );
                    continue;
                }
                if RAW_TEXT.contains(&tag.as_str()) {
                    let close_tag = format!("</{tag}");
                    let lower = source[index..].to_ascii_lowercase();
                    let end = lower.find(&close_tag).map_or(source.len(), |at| index + at);
                    let text = &source[index..end];
                    let children = if text.is_empty() {
                        Vec::new()
                    } else if tag == "title" || tag == "textarea" {
                        vec![Parsed::Text(decode_entities(text))]
                    } else {
                        vec![Parsed::Text(text.to_string())]
                    };
                    push(
                        &mut stack,
                        Parsed::Element {
                            tag,
                            attrs,
                            children,
                        },
                    );
                    index = source[end..]
                        .find('>')
                        .map_or(source.len(), |at| end + at + 1);
                    continue;
                }
                stack.push(Open {
                    tag,
                    attrs,
                    children: Vec::new(),
                });
                continue;
            }
        }
        let end = bytes[index + 1..]
            .iter()
            .position(|&byte| byte == b'<')
            .map_or(source.len(), |at| index + 1 + at);
        push(
            &mut stack,
            Parsed::Text(decode_entities(&source[index..end])),
        );
        index = end;
    }
    while stack.len() > 1 {
        pop(&mut stack);
    }
    stack.pop().map_or_default(|root| root.children)
}

fn push(stack: &mut [Open], node: Parsed) {
    if let Some(top) = stack.last_mut() {
        top.children.push(node);
    }
}

fn pop(stack: &mut Vec<Open>) {
    if stack.len() <= 1 {
        return;
    }
    if let Some(open) = stack.pop() {
        push(
            stack,
            Parsed::Element {
                tag: open.tag,
                attrs: open.attrs,
                children: open.children,
            },
        );
    }
}

fn close(stack: &mut Vec<Open>, tag: &str) {
    if let Some(position) = stack.iter().rposition(|open| open.tag == tag)
        && position > 0
    {
        while stack.len() > position {
            pop(stack);
        }
    }
}

fn implied_end(stack: &mut Vec<Open>, tag: &str) {
    let closes_paragraph = matches!(
        tag,
        "p" | "div"
            | "ul"
            | "ol"
            | "table"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "pre"
            | "blockquote"
            | "section"
            | "figure"
            | "details"
            | "hr"
    );
    if closes_paragraph && stack.last().is_some_and(|open| open.tag == "p") {
        pop(stack);
    }
    if tag == "li"
        && let Some(position) = stack
            .iter()
            .rposition(|open| matches!(open.tag.as_str(), "li" | "ul" | "ol"))
        && stack[position].tag == "li"
    {
        while stack.len() > position {
            pop(stack);
        }
    }
    if matches!(tag, "td" | "th" | "tr")
        && let Some(position) = stack
            .iter()
            .rposition(|open| matches!(open.tag.as_str(), "td" | "th" | "tr" | "table"))
        && stack[position].tag != "table"
        && (tag != "td" && tag != "th" || stack[position].tag != "tr")
    {
        while stack.len() > position {
            pop(stack);
        }
    }
}

type StartTag = (String, Vec<(String, String)>, bool, usize);

fn start_tag(source: &str, at: usize) -> Option<StartTag> {
    let bytes = source.as_bytes();
    let mut index = at + 1;
    let name_start = index;
    while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'-') {
        index += 1;
    }
    if index == name_start {
        return None;
    }
    let tag = source[name_start..index].to_ascii_lowercase();
    let mut attrs = Vec::new();
    let mut self_closing = false;
    loop {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            return Some((tag, attrs, self_closing, index));
        }
        match bytes[index] {
            b'>' => return Some((tag, attrs, self_closing, index + 1)),
            b'/' => {
                self_closing = true;
                index += 1;
                continue;
            }
            _ => {}
        }
        let name_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && !matches!(bytes[index], b'=' | b'>' | b'/')
        {
            index += 1;
        }
        let name = source[name_start..index].to_ascii_lowercase();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let mut value = String::new();
        if index < bytes.len() && bytes[index] == b'=' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index < bytes.len() && matches!(bytes[index], b'"' | b'\'') {
                let quote = bytes[index];
                let value_start = index + 1;
                let end = bytes[value_start..]
                    .iter()
                    .position(|&byte| byte == quote)
                    .map_or(bytes.len(), |at| value_start + at);
                value = decode_entities(&source[value_start..end]);
                index = (end + 1).min(bytes.len());
            } else {
                let value_start = index;
                while index < bytes.len()
                    && !bytes[index].is_ascii_whitespace()
                    && bytes[index] != b'>'
                {
                    index += 1;
                }
                value = decode_entities(&source[value_start..index]);
            }
        }
        if !name.is_empty() && !attrs.iter().any(|(existing, _)| *existing == name) {
            attrs.push((name, value));
        }
        self_closing = false;
    }
}

/// Decode the character references the simulator understands.
#[must_use]
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest[1..]
            .find(';')
            .map(|end| end + 1)
            .filter(|&end| end <= 12);
        let decoded = end.and_then(|end| {
            let name = &rest[1..end];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                    .and_then(char::from_u32),
            }?;
            Some((ch, end))
        });
        if let Some((ch, end)) = decoded {
            out.push(ch);
            rest = &rest[end + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(nodes: &[Parsed]) -> Vec<String> {
        nodes
            .iter()
            .filter_map(|node| match node {
                Parsed::Element { tag, .. } => Some(tag.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn implied_ends_and_entities() {
        let nodes = parse("<p>a &amp; b<p>c<ul><li>x<li>y</ul><img src=a.png alt='q'>");
        assert_eq!(tags(&nodes), ["p", "p", "ul", "img"]);
        let Parsed::Element { children, .. } = &nodes[0] else {
            panic!("element")
        };
        assert!(matches!(&children[0], Parsed::Text(text) if text == "a & b"));
        let Parsed::Element { children, .. } = &nodes[2] else {
            panic!("element")
        };
        assert_eq!(tags(children), ["li", "li"]);
    }

    #[test]
    fn head_and_body_are_in_an_html_element() {
        for source in [
            "<head></head><body>a</body>",
            "<!doctype html><body>a",
            "<html><body>a",
        ] {
            assert_eq!(tags(&parse_document(source)), ["html"], "{source}");
        }
        assert_eq!(tags(&parse_document("<p>a<div>b")), ["p", "div"]);
        assert_eq!(tags(&parse("<body>a")), ["body"]);
    }

    #[test]
    fn malformed_input_never_panics() {
        for source in [
            "<",
            "<a",
            "<a href=\"x",
            "</>",
            "<!--",
            "&#xZZ;",
            "<p></q></p>",
            "&",
        ] {
            let _ = parse(source);
        }
    }
}
