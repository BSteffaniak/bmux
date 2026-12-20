//! Names, attributes, document modes and parse errors shared by the tokenizer, the tree
//! builder and tree sinks.

use std::borrow::Cow;
use std::fmt;

/// A namespace an element or attribute can be in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Namespace {
    /// No namespace (ordinary attributes).
    None,
    /// `http://www.w3.org/1999/xhtml`
    Html,
    /// `http://www.w3.org/2000/svg`
    Svg,
    /// `http://www.w3.org/1998/Math/MathML`
    MathMl,
    /// `http://www.w3.org/1999/xlink`
    XLink,
    /// `http://www.w3.org/XML/1998/namespace`
    Xml,
    /// `http://www.w3.org/2000/xmlns/`
    Xmlns,
}

impl Namespace {
    /// The namespace URL (empty for [`Namespace::None`]).
    #[must_use]
    pub const fn url(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Html => "http://www.w3.org/1999/xhtml",
            Self::Svg => "http://www.w3.org/2000/svg",
            Self::MathMl => "http://www.w3.org/1998/Math/MathML",
            Self::XLink => "http://www.w3.org/1999/xlink",
            Self::Xml => "http://www.w3.org/XML/1998/namespace",
            Self::Xmlns => "http://www.w3.org/2000/xmlns/",
        }
    }
}

/// An element's local name. Names the parser knows (the HTML, SVG and `MathML` elements the
/// standard mentions, and other common ones) are static strings, so creating those elements
/// allocates no name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalName(Cow<'static, str>);

impl LocalName {
    /// The name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for LocalName {
    fn from(name: &str) -> Self {
        static_name(name).map_or_else(
            || Self(Cow::Owned(name.to_string())),
            |known| Self(Cow::Borrowed(known)),
        )
    }
}

impl From<String> for LocalName {
    fn from(name: String) -> Self {
        static_name(&name).map_or(Self(Cow::Owned(name)), |known| Self(Cow::Borrowed(known)))
    }
}

impl std::ops::Deref for LocalName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for LocalName {
    fn eq(&self, other: &str) -> bool {
        *self.0 == *other
    }
}

impl PartialEq<&str> for LocalName {
    fn eq(&self, other: &&str) -> bool {
        *self.0 == **other
    }
}

impl fmt::Display for LocalName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Well-known element names, sorted bytewise.
const NAMES: &[&str] = &[
    "a",
    "abbr",
    "address",
    "altGlyph",
    "altGlyphDef",
    "altGlyphItem",
    "animate",
    "animateColor",
    "animateMotion",
    "animateTransform",
    "annotation-xml",
    "applet",
    "area",
    "article",
    "aside",
    "audio",
    "b",
    "base",
    "basefont",
    "bdi",
    "bdo",
    "bgsound",
    "big",
    "blockquote",
    "body",
    "br",
    "button",
    "canvas",
    "caption",
    "center",
    "circle",
    "cite",
    "clipPath",
    "code",
    "col",
    "colgroup",
    "data",
    "datalist",
    "dd",
    "defs",
    "del",
    "desc",
    "details",
    "dfn",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "ellipse",
    "em",
    "embed",
    "feBlend",
    "feColorMatrix",
    "feComponentTransfer",
    "feComposite",
    "feConvolveMatrix",
    "feDiffuseLighting",
    "feDisplacementMap",
    "feDistantLight",
    "feDropShadow",
    "feFlood",
    "feFuncA",
    "feFuncB",
    "feFuncG",
    "feFuncR",
    "feGaussianBlur",
    "feImage",
    "feMerge",
    "feMergeNode",
    "feMorphology",
    "feOffset",
    "fePointLight",
    "feSpecularLighting",
    "feSpotLight",
    "feTile",
    "feTurbulence",
    "fieldset",
    "figcaption",
    "figure",
    "filter",
    "font",
    "footer",
    "foreignObject",
    "form",
    "frame",
    "frameset",
    "g",
    "glyphRef",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hgroup",
    "hr",
    "html",
    "i",
    "iframe",
    "image",
    "img",
    "input",
    "ins",
    "kbd",
    "keygen",
    "label",
    "legend",
    "li",
    "line",
    "linearGradient",
    "link",
    "listing",
    "main",
    "malignmark",
    "map",
    "mark",
    "marker",
    "marquee",
    "mask",
    "math",
    "menu",
    "meta",
    "meter",
    "mfenced",
    "mglyph",
    "mi",
    "mn",
    "mo",
    "ms",
    "mtext",
    "nav",
    "nobr",
    "noembed",
    "noframes",
    "noscript",
    "object",
    "ol",
    "optgroup",
    "option",
    "output",
    "p",
    "param",
    "path",
    "pattern",
    "picture",
    "plaintext",
    "polygon",
    "polyline",
    "pre",
    "progress",
    "q",
    "radialGradient",
    "rb",
    "rect",
    "rp",
    "rt",
    "rtc",
    "ruby",
    "s",
    "samp",
    "script",
    "search",
    "section",
    "select",
    "selectedcontent",
    "slot",
    "small",
    "source",
    "span",
    "stop",
    "strike",
    "strong",
    "style",
    "sub",
    "summary",
    "sup",
    "svg",
    "symbol",
    "table",
    "tbody",
    "td",
    "template",
    "text",
    "textPath",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "time",
    "title",
    "tr",
    "track",
    "tspan",
    "tt",
    "u",
    "ul",
    "use",
    "var",
    "video",
    "wbr",
    "xmp",
];

/// The static copy of a well-known element name.
fn static_name(name: &str) -> Option<&'static str> {
    NAMES
        .binary_search_by(|candidate| candidate.cmp(&name))
        .ok()
        .map(|index| NAMES[index])
}

/// An element name: namespace and local name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QualName {
    /// The namespace.
    pub ns: Namespace,
    /// The local name (lowercase for HTML elements; SVG names are case-adjusted).
    pub local: LocalName,
}

impl QualName {
    /// A name in `ns`.
    #[must_use]
    pub fn new(ns: Namespace, local: impl Into<LocalName>) -> Self {
        Self {
            ns,
            local: local.into(),
        }
    }

    /// An HTML element name.
    #[must_use]
    pub fn html(local: impl Into<LocalName>) -> Self {
        Self::new(Namespace::Html, local)
    }

    /// Whether this is the HTML element `local`.
    #[must_use]
    pub fn is_html(&self, local: &str) -> bool {
        self.ns == Namespace::Html && self.local == local
    }
}

/// An attribute name. Attributes the parser adjusts for foreign content (`xlink:href`,
/// `xml:lang`, `xmlns`, ...) carry a prefix and namespace; all others are in no namespace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttrName {
    /// The prefix (`xlink`, `xml`, `xmlns`), if any.
    pub prefix: Option<&'static str>,
    /// The namespace.
    pub ns: Namespace,
    /// The local name.
    pub local: String,
}

impl AttrName {
    /// An attribute in no namespace.
    #[must_use]
    pub fn plain(local: impl Into<String>) -> Self {
        Self {
            prefix: None,
            ns: Namespace::None,
            local: local.into(),
        }
    }

    /// The qualified name (`prefix:local`, or `local`).
    #[must_use]
    pub fn qualified(&self) -> String {
        self.prefix.map_or_else(
            || self.local.clone(),
            |prefix| format!("{prefix}:{}", self.local),
        )
    }
}

/// An attribute: name and value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Attribute {
    /// The name.
    pub name: AttrName,
    /// The value.
    pub value: String,
}

impl Attribute {
    /// An attribute in no namespace.
    #[must_use]
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: AttrName::plain(name),
            value: value.into(),
        }
    }
}

/// A document's mode, set from its DOCTYPE (HTML §13.2.6.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuirksMode {
    /// Standards mode ("no-quirks").
    #[default]
    NoQuirks,
    /// Limited-quirks mode.
    LimitedQuirks,
    /// Quirks mode.
    Quirks,
}

/// A 1-based line and column in the (newline-normalized) input stream. Columns count code
/// points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Position {
    /// The line, from 1.
    pub line: u32,
    /// The column, from 1.
    pub column: u32,
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

/// A parse error.
///
/// Tokenizer errors use the codes the HTML standard defines (for example `eof-in-tag`);
/// tree construction errors use descriptive codes such as
/// `unexpected-start-tag`. Positions are reported when position tracking is enabled
/// ([`crate::TokenizerOpts::exact_errors`]); otherwise they are the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// The error code.
    pub code: &'static str,
    /// Where the error occurred.
    pub position: Position,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.position, self.code)
    }
}

impl std::error::Error for ParseError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_names_are_sorted_and_found() {
        assert!(NAMES.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(static_name("div"), Some("div"));
        assert_eq!(static_name("foreignObject"), Some("foreignObject"));
        assert_eq!(static_name("my-element"), None);
        let name = LocalName::from("td");
        assert!(matches!(name.0, Cow::Borrowed(_)));
        assert_eq!(name, "td");
    }
}
