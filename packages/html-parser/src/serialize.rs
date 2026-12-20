//! The HTML fragment serialization algorithm (HTML §13.3), over any tree that implements
//! [`SerializeTree`].

use crate::types::{Attribute, Namespace, QualName};

/// A node as the serializer sees it.
#[derive(Debug, Clone, Copy)]
pub enum SerializeNode<'a> {
    /// A document or document fragment (only its children serialize).
    Container,
    /// A DOCTYPE with its name.
    Doctype(&'a str),
    /// An element.
    Element {
        /// The name.
        name: &'a QualName,
        /// The attributes.
        attrs: &'a [Attribute],
    },
    /// Text.
    Text(&'a str),
    /// A comment.
    Comment(&'a str),
    /// A processing instruction.
    ProcessingInstruction {
        /// The target.
        target: &'a str,
        /// The data.
        data: &'a str,
    },
}

/// A tree the serializer can walk.
pub trait SerializeTree {
    /// A node reference.
    type Node: Copy;

    /// What a node is.
    fn node(&self, node: Self::Node) -> SerializeNode<'_>;

    /// A node's children (for a `template`, its template contents' children).
    fn children(&self, node: Self::Node) -> Vec<Self::Node>;

    /// A node's parent.
    fn parent(&self, node: Self::Node) -> Option<Self::Node>;
}

/// Options for serialization.
#[derive(Debug, Clone, Copy, Default)]
pub struct SerializeOpts {
    /// Scripting is enabled, so `noscript` contents serialize literally.
    pub scripting_enabled: bool,
}

fn serializes_as_void(name: &QualName) -> bool {
    name.ns == Namespace::Html
        && matches!(
            name.local.as_str(),
            "area"
                | "base"
                | "br"
                | "col"
                | "embed"
                | "hr"
                | "img"
                | "input"
                | "link"
                | "meta"
                | "source"
                | "track"
                | "wbr"
                | "basefont"
                | "bgsound"
                | "frame"
                | "keygen"
                | "param"
        )
}

/// Serialize `node`'s children (the `innerHTML` getter).
#[must_use]
pub fn serialize_children<T: SerializeTree>(
    tree: &T,
    node: T::Node,
    opts: SerializeOpts,
) -> String {
    let mut out = String::new();
    if let SerializeNode::Element { name, .. } = tree.node(node)
        && serializes_as_void(name)
    {
        return out;
    }
    for child in tree.children(node) {
        serialize_node(tree, child, opts, &mut out);
    }
    out
}

/// Serialize `node` itself and its descendants (the `outerHTML` getter).
#[must_use]
pub fn serialize_node_outer<T: SerializeTree>(
    tree: &T,
    node: T::Node,
    opts: SerializeOpts,
) -> String {
    let mut out = String::new();
    serialize_node(tree, node, opts, &mut out);
    out
}

fn serialize_node<T: SerializeTree>(
    tree: &T,
    node: T::Node,
    opts: SerializeOpts,
    out: &mut String,
) {
    match tree.node(node) {
        SerializeNode::Container => {
            for child in tree.children(node) {
                serialize_node(tree, child, opts, out);
            }
        }
        SerializeNode::Element { name, attrs } => {
            out.push('<');
            out.push_str(&name.local);
            for attr in attrs {
                out.push(' ');
                match attr.name.ns {
                    Namespace::None => {}
                    Namespace::Xml => out.push_str("xml:"),
                    Namespace::Xmlns if attr.name.local == "xmlns" => {}
                    Namespace::Xmlns => out.push_str("xmlns:"),
                    Namespace::XLink => out.push_str("xlink:"),
                    _ => {
                        if let Some(prefix) = attr.name.prefix {
                            out.push_str(prefix);
                            out.push(':');
                        }
                    }
                }
                out.push_str(&attr.name.local);
                out.push_str("=\"");
                escape(&attr.value, true, out);
                out.push('"');
            }
            out.push('>');
            if serializes_as_void(name) {
                return;
            }
            for child in tree.children(node) {
                serialize_node(tree, child, opts, out);
            }
            out.push_str("</");
            out.push_str(&name.local);
            out.push('>');
        }
        SerializeNode::Text(text) => {
            let literal = tree
                .parent(node)
                .is_some_and(|parent| match tree.node(parent) {
                    SerializeNode::Element { name, .. } if name.ns == Namespace::Html => {
                        matches!(
                            name.local.as_str(),
                            "style"
                                | "script"
                                | "xmp"
                                | "iframe"
                                | "noembed"
                                | "noframes"
                                | "plaintext"
                        ) || (name.local == "noscript" && opts.scripting_enabled)
                    }
                    _ => false,
                });
            if literal {
                out.push_str(text);
            } else {
                escape(text, false, out);
            }
        }
        SerializeNode::Comment(text) => {
            out.push_str("<!--");
            out.push_str(text);
            out.push_str("-->");
        }
        SerializeNode::ProcessingInstruction { target, data } => {
            out.push_str("<?");
            out.push_str(target);
            out.push(' ');
            out.push_str(data);
            out.push_str("?>");
        }
        SerializeNode::Doctype(name) => {
            out.push_str("<!DOCTYPE ");
            out.push_str(name);
            out.push('>');
        }
    }
}

/// *Escaping a string*, in attribute mode or text mode.
fn escape(text: &str, attribute: bool, out: &mut String) {
    let mut rest = text;
    while let Some(index) =
        rest.find(|c: char| matches!(c, '&' | '\u{A0}' | '<' | '>') || (attribute && c == '"'))
    {
        out.push_str(&rest[..index]);
        let ch = rest[index..].chars().next().unwrap_or('&');
        out.push_str(match ch {
            '&' => "&amp;",
            '\u{A0}' => "&nbsp;",
            '"' => "&quot;",
            '<' => "&lt;",
            _ => "&gt;",
        });
        rest = &rest[index + ch.len_utf8()..];
    }
    out.push_str(rest);
}
