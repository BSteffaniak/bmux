//! Selector types and parsing (Selectors Level 4).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::syntax::{
    BlockKind, ComponentValue, Cursor, ParseError, ParseResult, Span, Token, parse_anb,
};

/// The HTML namespace.
pub const HTML_NAMESPACE: &str = "http://www.w3.org/1999/xhtml";
/// The SVG namespace.
pub const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";
/// The `MathML` namespace.
pub const MATHML_NAMESPACE: &str = "http://www.w3.org/1998/Math/MathML";

/// Namespace prefixes declared with `@namespace`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Namespaces {
    /// The default namespace for type selectors.
    pub default: Option<String>,
    /// Prefix to namespace URL.
    pub prefixes: BTreeMap<String, String>,
}

/// A selector specificity, packed as (ids, classes, types) with 10 bits each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Specificity(pub u32);

impl Specificity {
    const MAX_PART: u32 = 0x3ff;

    /// A specificity from its three parts (each saturating at 1023).
    #[must_use]
    pub const fn new(ids: u32, classes: u32, types: u32) -> Self {
        let ids = if ids > Self::MAX_PART {
            Self::MAX_PART
        } else {
            ids
        };
        let classes = if classes > Self::MAX_PART {
            Self::MAX_PART
        } else {
            classes
        };
        let types = if types > Self::MAX_PART {
            Self::MAX_PART
        } else {
            types
        };
        Self((ids << 20) | (classes << 10) | types)
    }

    /// The (ids, classes, types) parts.
    #[must_use]
    pub const fn parts(self) -> (u32, u32, u32) {
        (
            self.0 >> 20,
            (self.0 >> 10) & Self::MAX_PART,
            self.0 & Self::MAX_PART,
        )
    }

    /// The component-wise saturating sum.
    #[must_use]
    pub const fn add(self, other: Self) -> Self {
        let (a1, b1, c1) = self.parts();
        let (a2, b2, c2) = other.parts();
        Self::new(a1 + a2, b1 + b2, c1 + c2)
    }
}

/// A combinator between compound selectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Combinator {
    /// Whitespace.
    Descendant,
    /// `>`.
    Child,
    /// `+`.
    NextSibling,
    /// `~`.
    SubsequentSibling,
}

impl Combinator {
    /// Whether the combinator walks siblings.
    #[must_use]
    pub const fn is_sibling(self) -> bool {
        matches!(self, Self::NextSibling | Self::SubsequentSibling)
    }
}

/// A namespace constraint of a type or universal selector.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NamespaceConstraint {
    /// Any namespace (`*|` or no default namespace).
    Any,
    /// Exactly this namespace URL (empty string for "no namespace").
    Exact(Arc<str>),
}

/// The operator of an attribute selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AttributeOperator {
    /// `=`.
    Equals,
    /// `~=`.
    Includes,
    /// `|=`.
    DashMatch,
    /// `^=`.
    Prefix,
    /// `$=`.
    Suffix,
    /// `*=`.
    Substring,
}

/// Case sensitivity of an attribute value comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AttributeCase {
    /// The `s` flag, or a case-sensitive attribute.
    Sensitive,
    /// The `i` flag.
    AsciiInsensitive,
    /// No flag: case-insensitive for the HTML attributes the HTML specification lists, when
    /// matching HTML elements in HTML documents.
    HtmlDefault,
}

/// An attribute selector.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttributeSelector {
    /// The namespace: `None` matches any, `Some("")` no namespace.
    pub namespace: Option<Arc<str>>,
    /// The attribute name as written.
    pub name: Arc<str>,
    /// The ASCII-lowercase name (used for HTML elements in HTML documents).
    pub lower_name: Arc<str>,
    /// The operator and value, if any.
    pub operation: Option<(AttributeOperator, Arc<str>)>,
    /// Case sensitivity of the value comparison.
    pub case: AttributeCase,
}

/// Text direction for `:dir()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Direction {
    /// Left to right.
    #[default]
    Ltr,
    /// Right to left.
    Rtl,
}

/// Which `nth-*` pseudo-class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NthKind {
    /// `:nth-child()`.
    Child,
    /// `:nth-last-child()`.
    LastChild,
    /// `:nth-of-type()`.
    OfType,
    /// `:nth-last-of-type()`.
    LastOfType,
}

/// An `nth-*` pseudo-class.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Nth {
    /// Which one.
    pub kind: NthKind,
    /// `A`.
    pub a: i32,
    /// `B`.
    pub b: i32,
    /// The `of S` filter of `:nth-child()` / `:nth-last-child()`.
    pub of: Option<SelectorList>,
}

impl Nth {
    /// Whether a one-based `index` satisfies `An+B`.
    #[must_use]
    pub fn matches_index(&self, index: i32) -> bool {
        let (a, b) = (i64::from(self.a), i64::from(self.b));
        let index = i64::from(index);
        if a == 0 {
            return index == b;
        }
        let diff = index - b;
        diff % a == 0 && diff / a >= 0
    }
}

/// An element state flag set for user-action and form pseudo-classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ElementState(pub u32);

macro_rules! states {
    ($($name:ident = $bit:expr, $doc:literal;)*) => {
        impl ElementState {
            $(
                #[doc = $doc]
                pub const $name: Self = Self(1 << $bit);
            )*
        }
    };
}

states! {
    HOVER = 0, "`:hover`.";
    ACTIVE = 1, "`:active`.";
    FOCUS = 2, "`:focus`.";
    FOCUS_WITHIN = 3, "`:focus-within`.";
    FOCUS_VISIBLE = 4, "`:focus-visible`.";
    VISITED = 5, "`:visited` (for links).";
    CHECKED = 6, "`:checked`.";
    DISABLED = 7, "`:disabled`.";
    ENABLED = 8, "`:enabled`.";
    REQUIRED = 9, "`:required`.";
    OPTIONAL = 10, "`:optional`.";
    PLACEHOLDER_SHOWN = 11, "`:placeholder-shown`.";
    TARGET = 12, "`:target`.";
    DEFINED = 13, "`:defined`.";
    INDETERMINATE = 14, "`:indeterminate`.";
    READ_ONLY = 15, "`:read-only`.";
    READ_WRITE = 16, "`:read-write`.";
    DEFAULT = 17, "`:default`.";
    VALID = 18, "`:valid`.";
    INVALID = 19, "`:invalid`.";
    IN_RANGE = 20, "`:in-range`.";
    OUT_OF_RANGE = 21, "`:out-of-range`.";
    AUTOFILL = 22, "`:autofill`.";
    MODAL = 23, "`:modal`.";
    FULLSCREEN = 24, "`:fullscreen`.";
    POPOVER_OPEN = 25, "`:popover-open`.";
    OPEN = 26, "`:open`.";
    USER_VALID = 27, "`:user-valid`.";
    USER_INVALID = 28, "`:user-invalid`.";
    TARGET_WITHIN = 29, "`:target-within`.";
    PLAYING = 30, "`:playing` (media).";
    PAUSED = 31, "`:paused` (media).";
}

impl ElementState {
    /// The empty set.
    pub const EMPTY: Self = Self(0);

    /// Whether every flag of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any flag of `other` is set.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// The union.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// A pseudo-class.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PseudoClass {
    /// `:is()`.
    Is(SelectorList),
    /// `:where()`.
    Where(SelectorList),
    /// `:not()`.
    Not(SelectorList),
    /// `:has()`.
    Has(Arc<[RelativeSelector]>),
    /// An `nth-*` pseudo-class (including `:first-child` style shorthands).
    Nth(Box<Nth>),
    /// `:only-child`.
    OnlyChild,
    /// `:only-of-type`.
    OnlyOfType,
    /// `:empty`.
    Empty,
    /// `:root`.
    Root,
    /// `:scope`.
    Scope,
    /// `:link`.
    Link,
    /// `:any-link`.
    AnyLink,
    /// `:lang()`.
    Lang(Arc<[Arc<str>]>),
    /// `:dir()`.
    Dir(Direction),
    /// A state flag pseudo-class (`:hover`, `:checked`, ...).
    State(ElementState),
    /// `:host` or `:host(selector)`: the shadow host, from inside its shadow tree.
    Host(Option<SelectorList>),
    /// `:host-context(selector)`: the shadow host when it or a shadow-including ancestor
    /// matches.
    HostContext(SelectorList),
    /// A pseudo-class that never matches here (for example `:host` outside shadow trees or
    /// unsupported vendor pseudo-classes kept for forgiving lists).
    Never,
}

/// A pseudo-element.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PseudoElement {
    /// `::before`.
    Before,
    /// `::after`.
    After,
    /// `::marker`.
    Marker,
    /// `::placeholder`.
    Placeholder,
    /// `::selection`.
    Selection,
    /// `::first-line`.
    FirstLine,
    /// `::first-letter`.
    FirstLetter,
    /// `::backdrop`.
    Backdrop,
    /// `::file-selector-button`.
    FileSelectorButton,
    /// An unknown `::-webkit-` pseudo-element, valid but never generated.
    Webkit(Arc<str>),
}

impl PseudoClass {
    /// Whether it asks for `:has()`, itself or in a selector it takes.
    #[must_use]
    pub fn asks_has(&self) -> bool {
        match self {
            Self::Has(_) => true,
            Self::Is(list) | Self::Where(list) | Self::Not(list) | Self::HostContext(list) => {
                list.selectors().iter().any(Selector::asks_has)
            }
            Self::Host(list) => list
                .as_ref()
                .is_some_and(|list| list.selectors().iter().any(Selector::asks_has)),
            Self::Nth(nth) => nth
                .of
                .as_ref()
                .is_some_and(|list| list.selectors().iter().any(Selector::asks_has)),
            _ => false,
        }
    }
}

impl Selector {
    /// Whether `:has()` is anywhere in it.
    #[must_use]
    pub fn asks_has(&self) -> bool {
        self.compounds
            .iter()
            .flat_map(|compound| &compound.simple)
            .any(|simple| match simple {
                SimpleSelector::PseudoClass(pseudo) => pseudo.asks_has(),
                SimpleSelector::Slotted(list) => list.selectors().iter().any(Self::asks_has),
                _ => false,
            })
    }
}

impl PseudoElement {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "before" => Self::Before,
            "after" => Self::After,
            "marker" => Self::Marker,
            "placeholder" => Self::Placeholder,
            "selection" => Self::Selection,
            "first-line" => Self::FirstLine,
            "first-letter" => Self::FirstLetter,
            "backdrop" => Self::Backdrop,
            "file-selector-button" => Self::FileSelectorButton,
            lower if lower.starts_with("-webkit-") => Self::Webkit(Arc::from(lower)),
            _ => return None,
        })
    }
}

/// A simple selector.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SimpleSelector {
    /// `*` with a namespace constraint.
    Universal(NamespaceConstraint),
    /// A type selector.
    Type {
        /// The name as written.
        name: Arc<str>,
        /// The ASCII-lowercase name.
        lower_name: Arc<str>,
        /// The namespace constraint.
        namespace: NamespaceConstraint,
    },
    /// `#id`.
    Id(Arc<str>),
    /// `.class`.
    Class(Arc<str>),
    /// `[attr ...]`.
    Attribute(Box<AttributeSelector>),
    /// A pseudo-class.
    PseudoClass(PseudoClass),
    /// `&`, before nesting is resolved.
    Nesting,
    /// The anchor element of a relative selector (internal to `:has()`).
    RelativeAnchor,
    /// `::slotted(compound)`: the subject is an element slotted into the slot this compound
    /// describes, and matches the argument.
    Slotted(SelectorList),
    /// `::part(names)`: the subject is an element of the host's shadow tree exposing every
    /// part name; the compound describes the host.
    Part(Arc<[Arc<str>]>),
}

/// A compound selector and the combinator to its left.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Compound {
    /// The simple selectors.
    pub simple: Vec<SimpleSelector>,
    /// The combinator between this compound and the next compound to the left, if any.
    pub combinator: Option<Combinator>,
}

/// Facts about a selector used by indexing, sharing and invalidation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SelectorFlags(pub u16);

impl SelectorFlags {
    /// Uses a sibling combinator.
    pub const SIBLING_COMBINATOR: Self = Self(1);
    /// Uses an `nth-*`, `:only-*`, `:first-*` or `:last-*` pseudo-class.
    pub const NTH: Self = Self(1 << 1);
    /// Uses `:has()`.
    pub const HAS: Self = Self(1 << 2);
    /// Uses `:empty`.
    pub const EMPTY: Self = Self(1 << 3);
    /// Uses a state pseudo-class.
    pub const STATE: Self = Self(1 << 4);
    /// Uses `&` (unresolved nesting).
    pub const NESTING: Self = Self(1 << 5);
    /// Uses `:scope`.
    pub const SCOPE: Self = Self(1 << 6);
    /// Uses a shadow DOM selector (`:host`, `:host()`, `:host-context()`, `::slotted()`,
    /// `::part()`).
    pub const SHADOW: Self = Self(1 << 7);

    /// Whether every flag of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    const fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// A complex selector, stored right to left: `compounds[0]` is the subject.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Selector {
    /// The compounds, subject first.
    pub compounds: Vec<Compound>,
    /// The specificity.
    pub specificity: Specificity,
    /// The pseudo-element, if the selector targets one.
    pub pseudo_element: Option<PseudoElement>,
    /// Facts about the selector, including nested selectors.
    pub flags: SelectorFlags,
    /// Up to four hashes of ancestor compounds for the bloom filter fast path.
    pub ancestor_hashes: [u32; 4],
}

/// A relative selector (an argument of `:has()`): a selector whose leftmost compound is the
/// anchor.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RelativeSelector {
    /// The selector, ending with a [`SimpleSelector::RelativeAnchor`] compound.
    pub selector: Selector,
    /// The combinator after the anchor.
    pub leading: Combinator,
}

/// A selector list.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct SelectorList(pub Arc<[Selector]>);

impl SelectorList {
    /// The selectors.
    #[must_use]
    pub fn selectors(&self) -> &[Selector] {
        &self.0
    }

    /// The highest specificity in the list.
    #[must_use]
    pub fn max_specificity(&self) -> Specificity {
        self.0
            .iter()
            .map(|s| s.specificity)
            .max()
            .unwrap_or_default()
    }

    /// Whether the list is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Parser state for selectors.
#[derive(Debug, Clone, Copy)]
pub struct SelectorContext<'a> {
    /// Declared namespaces.
    pub namespaces: &'a Namespaces,
    /// Whether `&` is allowed (inside style rules, or at top level where it means `:scope`).
    pub allow_nesting: bool,
    /// Whether this is inside `:has()` (where `:has()` and pseudo-elements are invalid).
    in_has: bool,
    /// Whether pseudo-elements are allowed (not inside logical combinations).
    allow_pseudo_elements: bool,
    /// Nesting depth of functional pseudo-classes.
    depth: u8,
}

/// The deepest nesting of selector-taking pseudo-classes accepted.
const MAX_SELECTOR_DEPTH: u8 = 24;

impl<'a> SelectorContext<'a> {
    /// A context with the given namespaces.
    #[must_use]
    pub const fn new(namespaces: &'a Namespaces) -> Self {
        Self {
            namespaces,
            allow_nesting: true,
            in_has: false,
            allow_pseudo_elements: true,
            depth: 0,
        }
    }

    const fn nested(self) -> Self {
        Self {
            allow_pseudo_elements: false,
            depth: self.depth.saturating_add(1),
            ..self
        }
    }
}

const fn is_combinator_token(value: &ComponentValue) -> Option<Combinator> {
    match value {
        ComponentValue::Token(Token::Delim('>'), _) => Some(Combinator::Child),
        ComponentValue::Token(Token::Delim('+'), _) => Some(Combinator::NextSibling),
        ComponentValue::Token(Token::Delim('~'), _) => Some(Combinator::SubsequentSibling),
        _ => None,
    }
}

/// Parses a selector list (non-forgiving: any invalid selector invalidates the list).
///
/// # Errors
///
/// Fails when any selector is invalid.
pub fn parse_selector_list(
    cursor: &mut Cursor<'_>,
    context: SelectorContext<'_>,
) -> ParseResult<SelectorList> {
    let selectors = cursor.parse_comma_separated(|cursor| parse_complex(cursor, context, None))?;
    Ok(SelectorList(selectors.into()))
}

/// Parses a forgiving selector list: invalid selectors are dropped.
#[must_use]
pub fn parse_forgiving_selector_list(
    cursor: &mut Cursor<'_>,
    context: SelectorContext<'_>,
) -> SelectorList {
    let selectors: Vec<Selector> = cursor
        .split_commas()
        .into_iter()
        .filter_map(|items| {
            let mut inner = Cursor::new(items);
            let selector = parse_complex(&mut inner, context, None).ok()?;
            inner.expect_exhausted().ok()?;
            Some(selector)
        })
        .collect();
    cursor.skip_to_end();
    SelectorList(selectors.into())
}

/// Parses selector text.
///
/// # Errors
///
/// Fails when the text is not a valid selector list.
pub fn parse_selectors(text: &str, namespaces: &Namespaces) -> ParseResult<SelectorList> {
    let source = crate::syntax::preprocess(text);
    let values = crate::syntax::parse_component_values(&source);
    let mut cursor = Cursor::new(&values);
    let list = parse_selector_list(&mut cursor, SelectorContext::new(namespaces))?;
    cursor.expect_exhausted()?;
    Ok(list)
}

/// Parses one complex selector; `relative` gives the anchor combinator mode for `:has()`.
fn parse_complex(
    cursor: &mut Cursor<'_>,
    context: SelectorContext<'_>,
    relative: Option<()>,
) -> ParseResult<Selector> {
    cursor.skip_whitespace();
    // Left to right: compounds and the combinator after each.
    let mut compounds: Vec<(Vec<SimpleSelector>, Option<PseudoElement>)> = Vec::new();
    let mut combinators: Vec<Combinator> = Vec::new();
    if relative.is_some() {
        let leading = cursor
            .peek()
            .and_then(is_combinator_token)
            .inspect(|_| {
                cursor.next();
            })
            .unwrap_or(Combinator::Descendant);
        compounds.push((vec![SimpleSelector::RelativeAnchor], None));
        combinators.push(leading);
        cursor.skip_whitespace();
    }
    loop {
        let (simple, pseudo) = parse_compound(cursor, context)?;
        let has_pseudo = pseudo.is_some();
        compounds.push((simple, pseudo));
        // Whitespace and/or an explicit combinator.
        let had_whitespace = cursor
            .peek_including_whitespace()
            .is_some_and(ComponentValue::is_whitespace);
        cursor.skip_whitespace();
        let Some(next) = cursor.peek_including_whitespace() else {
            break;
        };
        let combinator = if let Some(combinator) = is_combinator_token(next) {
            cursor.next_including_whitespace();
            cursor.skip_whitespace();
            combinator
        } else if had_whitespace {
            Combinator::Descendant
        } else {
            break;
        };
        if has_pseudo {
            return Err(cursor.error("combinator after a pseudo-element"));
        }
        combinators.push(combinator);
    }
    let pseudo_element = compounds.last_mut().and_then(|c| c.1.take());
    if compounds.iter().any(|c| c.1.is_some()) {
        return Err(cursor.error("pseudo-element must be last"));
    }
    // Reverse into right-to-left storage.
    let count = compounds.len();
    let mut stored = Vec::with_capacity(count);
    for (index, (simple, _)) in compounds.into_iter().enumerate().rev() {
        let combinator = if index == 0 {
            None
        } else {
            Some(combinators[index - 1])
        };
        stored.push(Compound { simple, combinator });
    }
    Ok(Selector::from_compounds(stored, pseudo_element))
}

impl Selector {
    /// Builds a selector from right-to-left compounds, computing specificity, flags and hashes.
    #[must_use]
    pub fn from_compounds(compounds: Vec<Compound>, pseudo_element: Option<PseudoElement>) -> Self {
        let mut specificity = Specificity::default();
        let mut flags = SelectorFlags::default();
        for compound in &compounds {
            if compound.combinator.is_some_and(Combinator::is_sibling) {
                flags.insert(SelectorFlags::SIBLING_COMBINATOR);
            }
            for simple in &compound.simple {
                specificity = specificity.add(simple_specificity(simple));
                simple_flags(simple, &mut flags);
            }
        }
        if pseudo_element.is_some() {
            specificity = specificity.add(Specificity::new(0, 0, 1));
        }
        let ancestor_hashes = super::bloom::ancestor_hashes(&compounds);
        Self {
            compounds,
            specificity,
            pseudo_element,
            flags,
            ancestor_hashes,
        }
    }

    /// The subject compound.
    #[must_use]
    pub fn subject(&self) -> &[SimpleSelector] {
        self.compounds.first().map_or(&[], |c| &c.simple)
    }

    /// Replaces `&` with `:is(parent)` (or `:scope` without a parent) and returns the resolved
    /// selector.
    #[must_use]
    pub fn resolve_nesting(&self, parent: Option<&SelectorList>) -> Self {
        if !self.flags.contains(SelectorFlags::NESTING) {
            return self.clone();
        }
        let compounds = self
            .compounds
            .iter()
            .map(|compound| Compound {
                simple: compound
                    .simple
                    .iter()
                    .map(|simple| resolve_simple(simple, parent))
                    .collect(),
                combinator: compound.combinator,
            })
            .collect();
        Self::from_compounds(compounds, self.pseudo_element.clone())
    }
}

fn resolve_simple(simple: &SimpleSelector, parent: Option<&SelectorList>) -> SimpleSelector {
    let resolve_list = |list: &SelectorList| {
        SelectorList(
            list.0
                .iter()
                .map(|selector| selector.resolve_nesting(parent))
                .collect(),
        )
    };
    match simple {
        SimpleSelector::Nesting => SimpleSelector::PseudoClass(
            parent.map_or(PseudoClass::Scope, |parent| PseudoClass::Is(parent.clone())),
        ),
        SimpleSelector::PseudoClass(PseudoClass::Is(list)) => {
            SimpleSelector::PseudoClass(PseudoClass::Is(resolve_list(list)))
        }
        SimpleSelector::PseudoClass(PseudoClass::Where(list)) => {
            SimpleSelector::PseudoClass(PseudoClass::Where(resolve_list(list)))
        }
        SimpleSelector::PseudoClass(PseudoClass::Not(list)) => {
            SimpleSelector::PseudoClass(PseudoClass::Not(resolve_list(list)))
        }
        SimpleSelector::PseudoClass(PseudoClass::Has(list)) => {
            SimpleSelector::PseudoClass(PseudoClass::Has(
                list.iter()
                    .map(|relative| RelativeSelector {
                        selector: relative.selector.resolve_nesting(parent),
                        leading: relative.leading,
                    })
                    .collect(),
            ))
        }
        SimpleSelector::PseudoClass(PseudoClass::Nth(nth)) if nth.of.is_some() => {
            let mut nth = nth.clone();
            nth.of = nth.of.as_ref().map(resolve_list);
            SimpleSelector::PseudoClass(PseudoClass::Nth(nth))
        }
        other => other.clone(),
    }
}

fn simple_specificity(simple: &SimpleSelector) -> Specificity {
    match simple {
        SimpleSelector::Universal(_) | SimpleSelector::RelativeAnchor | SimpleSelector::Nesting => {
            Specificity::default()
        }
        SimpleSelector::Type { .. } | SimpleSelector::Part(_) => Specificity::new(0, 0, 1),
        SimpleSelector::Id(_) => Specificity::new(1, 0, 0),
        SimpleSelector::Class(_) | SimpleSelector::Attribute(_) => Specificity::new(0, 1, 0),
        SimpleSelector::PseudoClass(pseudo) => match pseudo {
            PseudoClass::Is(list) | PseudoClass::Not(list) => list.max_specificity(),
            PseudoClass::Where(_) => Specificity::default(),
            PseudoClass::Has(list) => list
                .iter()
                .map(|r| r.selector.specificity)
                .max()
                .unwrap_or_default(),
            PseudoClass::Nth(nth) => Specificity::new(0, 1, 0).add(
                nth.of
                    .as_ref()
                    .map_or_default(SelectorList::max_specificity),
            ),
            PseudoClass::Host(list) => Specificity::new(0, 1, 0)
                .add(list.as_ref().map_or_default(SelectorList::max_specificity)),
            PseudoClass::HostContext(list) => Specificity::new(0, 1, 0).add(list.max_specificity()),
            _ => Specificity::new(0, 1, 0),
        },
        SimpleSelector::Slotted(list) => Specificity::new(0, 0, 1).add(list.max_specificity()),
    }
}

fn simple_flags(simple: &SimpleSelector, flags: &mut SelectorFlags) {
    let merge = |list: &SelectorList, flags: &mut SelectorFlags| {
        for selector in list.selectors() {
            flags.insert(selector.flags);
        }
    };
    match simple {
        SimpleSelector::Nesting => flags.insert(SelectorFlags::NESTING),
        SimpleSelector::PseudoClass(pseudo) => match pseudo {
            PseudoClass::Is(list) | PseudoClass::Where(list) | PseudoClass::Not(list) => {
                merge(list, flags);
            }
            PseudoClass::Has(list) => {
                flags.insert(SelectorFlags::HAS);
                for relative in list.iter() {
                    flags.insert(relative.selector.flags);
                }
            }
            PseudoClass::Nth(nth) => {
                flags.insert(SelectorFlags::NTH);
                if let Some(of) = &nth.of {
                    merge(of, flags);
                }
            }
            PseudoClass::OnlyChild | PseudoClass::OnlyOfType => {
                flags.insert(SelectorFlags::NTH);
            }
            PseudoClass::Empty => flags.insert(SelectorFlags::EMPTY),
            PseudoClass::State(_) | PseudoClass::Link => flags.insert(SelectorFlags::STATE),
            PseudoClass::Scope => flags.insert(SelectorFlags::SCOPE),
            PseudoClass::Host(_) | PseudoClass::HostContext(_) => {
                flags.insert(SelectorFlags::SHADOW);
            }
            _ => {}
        },
        SimpleSelector::Slotted(_) | SimpleSelector::Part(_) => {
            flags.insert(SelectorFlags::SHADOW);
        }
        _ => {}
    }
}

/// Reads an optional namespace prefix (`ns|`, `*|`, `|`), returning the namespace constraint
/// and leaving the cursor at the local part. `None` means no prefix was present.
fn parse_namespace_prefix(
    cursor: &mut Cursor<'_>,
    namespaces: &Namespaces,
) -> ParseResult<Option<NamespaceConstraint>> {
    let state = cursor.state();
    let first = cursor.next_including_whitespace();
    let prefix: Option<Option<&str>> = match first {
        Some(ComponentValue::Token(Token::Ident(name), _)) => Some(Some(name.as_str())),
        Some(ComponentValue::Token(Token::Delim('*'), _)) => Some(None),
        Some(ComponentValue::Token(Token::Delim('|'), _)) => {
            // `|name`: no namespace.
            return Ok(Some(NamespaceConstraint::Exact(Arc::from(""))));
        }
        _ => None,
    };
    if let Some(prefix) = prefix
        && cursor
            .peek_including_whitespace()
            .is_some_and(|v| v.is_token(&Token::Delim('|')))
    {
        // Only a prefix when followed by an identifier or `*`.
        let after_bar = cursor.items().get(cursor_index(cursor) + 1);
        if matches!(
            after_bar,
            Some(ComponentValue::Token(
                Token::Ident(_) | Token::Delim('*'),
                _
            ))
        ) {
            cursor.next_including_whitespace();
            return prefix.map_or(Ok(Some(NamespaceConstraint::Any)), |prefix| {
                namespaces
                    .prefixes
                    .get(prefix)
                    .map(|url| Some(NamespaceConstraint::Exact(Arc::from(url.as_str()))))
                    .ok_or_else(|| cursor.error("undeclared namespace prefix"))
            });
        }
    }
    cursor.reset(state);
    Ok(None)
}

fn cursor_index(cursor: &Cursor<'_>) -> usize {
    cursor.items().len() - cursor.remaining().len()
}

fn default_namespace(namespaces: &Namespaces) -> NamespaceConstraint {
    namespaces
        .default
        .as_ref()
        .map_or(NamespaceConstraint::Any, |url| {
            NamespaceConstraint::Exact(Arc::from(url.as_str()))
        })
}

/// Parses a compound selector and an optional trailing pseudo-element.
#[allow(clippy::too_many_lines)]
// One arm per simple selector kind.
fn parse_compound(
    cursor: &mut Cursor<'_>,
    context: SelectorContext<'_>,
) -> ParseResult<(Vec<SimpleSelector>, Option<PseudoElement>)> {
    let mut simple = Vec::new();
    let start_span = cursor.current_span();
    // Type or universal selector.
    let namespace = parse_namespace_prefix(cursor, context.namespaces)?;
    match cursor.peek_including_whitespace() {
        Some(ComponentValue::Token(Token::Ident(name), _)) => {
            cursor.next_including_whitespace();
            simple.push(SimpleSelector::Type {
                name: Arc::from(name.as_str()),
                lower_name: Arc::from(name.to_ascii_lowercase().as_str()),
                namespace: namespace.unwrap_or_else(|| default_namespace(context.namespaces)),
            });
        }
        Some(ComponentValue::Token(Token::Delim('*'), _)) => {
            cursor.next_including_whitespace();
            simple.push(SimpleSelector::Universal(
                namespace.unwrap_or_else(|| default_namespace(context.namespaces)),
            ));
        }
        _ if namespace.is_some() => return Err(cursor.error("expected a type after |")),
        _ => {}
    }
    let mut pseudo_element = None;
    while let Some(item) = cursor.peek_including_whitespace() {
        match item {
            ComponentValue::Token(Token::Hash { value, is_id }, span) => {
                if !is_id {
                    return Err(ParseError::new(*span, "invalid id selector"));
                }
                if pseudo_element.is_some() {
                    return Err(ParseError::new(*span, "id after a pseudo-element"));
                }
                cursor.next_including_whitespace();
                simple.push(SimpleSelector::Id(Arc::from(value.as_str())));
            }
            ComponentValue::Token(Token::Delim('.'), span) => {
                if pseudo_element.is_some() {
                    return Err(ParseError::new(*span, "class after a pseudo-element"));
                }
                cursor.next_including_whitespace();
                match cursor.next_including_whitespace() {
                    Some(ComponentValue::Token(Token::Ident(name), _)) => {
                        simple.push(SimpleSelector::Class(Arc::from(name.as_str())));
                    }
                    _ => return Err(ParseError::new(*span, "expected a class name")),
                }
            }
            ComponentValue::Token(Token::Delim('&'), span) => {
                if !context.allow_nesting {
                    return Err(ParseError::new(*span, "& not allowed here"));
                }
                cursor.next_including_whitespace();
                simple.push(SimpleSelector::Nesting);
            }
            ComponentValue::Block(block) if block.kind == BlockKind::Square => {
                if pseudo_element.is_some() {
                    return Err(ParseError::new(
                        block.span,
                        "attribute after a pseudo-element",
                    ));
                }
                cursor.next_including_whitespace();
                let mut inner = Cursor::of_block(block);
                simple.push(SimpleSelector::Attribute(Box::new(parse_attribute(
                    &mut inner,
                    context.namespaces,
                )?)));
            }
            ComponentValue::Token(Token::Colon, span) => {
                let span = *span;
                cursor.next_including_whitespace();
                let double = cursor
                    .peek_including_whitespace()
                    .is_some_and(|v| v.is_token(&Token::Colon));
                if double {
                    cursor.next_including_whitespace();
                    if pseudo_element.is_some() || !context.allow_pseudo_elements || context.in_has
                    {
                        return Err(ParseError::new(span, "pseudo-element not allowed here"));
                    }
                    if let Some(shadow) = parse_shadow_pseudo_element(cursor, context)? {
                        if simple.iter().any(|s| {
                            matches!(s, SimpleSelector::Slotted(_) | SimpleSelector::Part(_))
                        }) {
                            return Err(ParseError::new(span, "one ::slotted() or ::part() only"));
                        }
                        simple.push(shadow);
                        continue;
                    }
                    pseudo_element = Some(parse_pseudo_element(cursor, span)?);
                    continue;
                }
                // Legacy single-colon pseudo-elements.
                if let Some(ComponentValue::Token(Token::Ident(name), _)) =
                    cursor.peek_including_whitespace()
                {
                    let lower = name.to_ascii_lowercase();
                    if matches!(
                        lower.as_str(),
                        "before" | "after" | "first-line" | "first-letter"
                    ) {
                        if pseudo_element.is_some()
                            || !context.allow_pseudo_elements
                            || context.in_has
                        {
                            return Err(ParseError::new(span, "pseudo-element not allowed here"));
                        }
                        cursor.next_including_whitespace();
                        pseudo_element = PseudoElement::from_name(&lower);
                        continue;
                    }
                }
                let pseudo = parse_pseudo_class(cursor, context, span)?;
                if pseudo_element.is_some() && !matches!(pseudo, PseudoClass::State(_)) {
                    return Err(ParseError::new(
                        span,
                        "only user-action pseudo-classes may follow a pseudo-element",
                    ));
                }
                simple.push(SimpleSelector::PseudoClass(pseudo));
            }
            _ => break,
        }
    }
    if simple.is_empty() && pseudo_element.is_none() {
        return Err(ParseError::new(start_span, "expected a selector"));
    }
    Ok((simple, pseudo_element))
}

/// `::slotted(compound)` or `::part(ident+)`, when the cursor is at one (after `::`).
fn parse_shadow_pseudo_element(
    cursor: &mut Cursor<'_>,
    context: SelectorContext<'_>,
) -> ParseResult<Option<SimpleSelector>> {
    let Some(ComponentValue::Function(function)) = cursor.peek_including_whitespace() else {
        return Ok(None);
    };
    let lower = function.name.to_ascii_lowercase();
    if !matches!(lower.as_str(), "slotted" | "part") {
        return Ok(None);
    }
    let function = function.clone();
    cursor.next_including_whitespace();
    let mut args = Cursor::of_function(&function);
    if lower == "slotted" {
        return Ok(Some(SimpleSelector::Slotted(parse_compound_argument(
            &mut args,
            context.nested(),
        )?)));
    }
    let mut names = Vec::new();
    loop {
        args.skip_whitespace();
        match args.next() {
            Some(ComponentValue::Token(Token::Ident(name), _)) => {
                names.push(Arc::from(name.as_str()));
            }
            None if !names.is_empty() => break,
            _ => return Err(ParseError::new(function.span, "expected part names")),
        }
    }
    Ok(Some(SimpleSelector::Part(names.into())))
}

/// A single compound selector argument (`:host()`, `:host-context()`, `::slotted()`).
fn parse_compound_argument(
    args: &mut Cursor<'_>,
    context: SelectorContext<'_>,
) -> ParseResult<SelectorList> {
    args.skip_whitespace();
    let (simple, pseudo) = parse_compound(args, context)?;
    if pseudo.is_some() {
        return Err(args.error("a pseudo-element is not allowed here"));
    }
    args.skip_whitespace();
    args.expect_exhausted()?;
    Ok(SelectorList(
        vec![Selector::from_compounds(
            vec![Compound {
                simple,
                combinator: None,
            }],
            None,
        )]
        .into(),
    ))
}

fn parse_pseudo_element(cursor: &mut Cursor<'_>, span: Span) -> ParseResult<PseudoElement> {
    match cursor.next_including_whitespace() {
        Some(ComponentValue::Token(Token::Ident(name), _)) => PseudoElement::from_name(name)
            .ok_or_else(|| ParseError::new(span, "unknown pseudo-element")),
        _ => Err(ParseError::new(span, "unsupported pseudo-element")),
    }
}

/// HTML attributes whose values match case-insensitively by default (HTML, section 4.16.2).
const CASE_INSENSITIVE_ATTRIBUTES: &[&str] = &[
    "accept",
    "accept-charset",
    "align",
    "alink",
    "axis",
    "bgcolor",
    "charset",
    "checked",
    "clear",
    "codetype",
    "color",
    "compact",
    "declare",
    "defer",
    "dir",
    "direction",
    "disabled",
    "enctype",
    "face",
    "frame",
    "hreflang",
    "http-equiv",
    "lang",
    "language",
    "link",
    "media",
    "method",
    "multiple",
    "nohref",
    "noresize",
    "noshade",
    "nowrap",
    "readonly",
    "rel",
    "rev",
    "rules",
    "scope",
    "scrolling",
    "selected",
    "shape",
    "target",
    "text",
    "type",
    "valign",
    "valuetype",
    "vlink",
];

/// Whether an HTML attribute matches case-insensitively by default.
#[must_use]
pub fn is_case_insensitive_html_attribute(lower_name: &str) -> bool {
    CASE_INSENSITIVE_ATTRIBUTES
        .binary_search(&lower_name)
        .is_ok()
}

fn parse_attribute(
    cursor: &mut Cursor<'_>,
    namespaces: &Namespaces,
) -> ParseResult<AttributeSelector> {
    cursor.skip_whitespace();
    let namespace = match parse_namespace_prefix(cursor, namespaces)? {
        None => Some(Arc::from("")),
        Some(NamespaceConstraint::Any) => None,
        Some(NamespaceConstraint::Exact(url)) => Some(url),
    };
    let name = match cursor.next_including_whitespace() {
        Some(ComponentValue::Token(Token::Ident(name), _)) => name.clone(),
        _ => return Err(cursor.error("expected an attribute name")),
    };
    cursor.skip_whitespace();
    let operator = match cursor.next_including_whitespace() {
        None => {
            let lower = name.to_ascii_lowercase();
            return Ok(AttributeSelector {
                namespace,
                name: Arc::from(name.as_str()),
                lower_name: Arc::from(lower.as_str()),
                operation: None,
                case: AttributeCase::Sensitive,
            });
        }
        Some(ComponentValue::Token(Token::Delim('='), _)) => AttributeOperator::Equals,
        Some(ComponentValue::Token(Token::IncludeMatch, _)) => AttributeOperator::Includes,
        Some(ComponentValue::Token(Token::DashMatch, _)) => AttributeOperator::DashMatch,
        Some(ComponentValue::Token(Token::PrefixMatch, _)) => AttributeOperator::Prefix,
        Some(ComponentValue::Token(Token::SuffixMatch, _)) => AttributeOperator::Suffix,
        Some(ComponentValue::Token(Token::SubstringMatch, _)) => AttributeOperator::Substring,
        _ => return Err(cursor.error("expected an attribute operator")),
    };
    cursor.skip_whitespace();
    let value = match cursor.next_including_whitespace() {
        Some(ComponentValue::Token(Token::Ident(value) | Token::QuotedString(value), _)) => {
            value.clone()
        }
        _ => return Err(cursor.error("expected an attribute value")),
    };
    cursor.skip_whitespace();
    let lower = name.to_ascii_lowercase();
    let mut case = if namespace.as_deref() == Some("") && is_case_insensitive_html_attribute(&lower)
    {
        AttributeCase::HtmlDefault
    } else {
        AttributeCase::Sensitive
    };
    if let Some(ComponentValue::Token(Token::Ident(flag), _)) = cursor.peek_including_whitespace() {
        case = match flag.to_ascii_lowercase().as_str() {
            "i" => AttributeCase::AsciiInsensitive,
            "s" => AttributeCase::Sensitive,
            _ => return Err(cursor.error("unknown attribute flag")),
        };
        cursor.next_including_whitespace();
    }
    cursor.expect_exhausted()?;
    Ok(AttributeSelector {
        namespace,
        name: Arc::from(name.as_str()),
        lower_name: Arc::from(lower.as_str()),
        operation: Some((operator, Arc::from(value.as_str()))),
        case,
    })
}

fn nth(kind: NthKind, a: i32, b: i32) -> PseudoClass {
    PseudoClass::Nth(Box::new(Nth {
        kind,
        a,
        b,
        of: None,
    }))
}

fn state_pseudo_class(name: &str) -> Option<ElementState> {
    Some(match name {
        "hover" => ElementState::HOVER,
        "active" => ElementState::ACTIVE,
        "focus" => ElementState::FOCUS,
        "focus-within" => ElementState::FOCUS_WITHIN,
        "focus-visible" => ElementState::FOCUS_VISIBLE,
        "visited" => ElementState::VISITED,
        "checked" => ElementState::CHECKED,
        "disabled" => ElementState::DISABLED,
        "enabled" => ElementState::ENABLED,
        "required" => ElementState::REQUIRED,
        "optional" => ElementState::OPTIONAL,
        "placeholder-shown" => ElementState::PLACEHOLDER_SHOWN,
        "target" => ElementState::TARGET,
        "target-within" => ElementState::TARGET_WITHIN,
        "defined" => ElementState::DEFINED,
        "indeterminate" => ElementState::INDETERMINATE,
        "read-only" => ElementState::READ_ONLY,
        "read-write" => ElementState::READ_WRITE,
        "default" => ElementState::DEFAULT,
        "valid" => ElementState::VALID,
        "invalid" => ElementState::INVALID,
        "user-valid" => ElementState::USER_VALID,
        "user-invalid" => ElementState::USER_INVALID,
        "in-range" => ElementState::IN_RANGE,
        "out-of-range" => ElementState::OUT_OF_RANGE,
        "autofill" | "-webkit-autofill" => ElementState::AUTOFILL,
        "modal" => ElementState::MODAL,
        "fullscreen" => ElementState::FULLSCREEN,
        "popover-open" => ElementState::POPOVER_OPEN,
        "open" => ElementState::OPEN,
        "playing" => ElementState::PLAYING,
        "paused" => ElementState::PAUSED,
        _ => return None,
    })
}

#[allow(clippy::too_many_lines)]
// One arm per pseudo-class.
fn parse_pseudo_class(
    cursor: &mut Cursor<'_>,
    context: SelectorContext<'_>,
    span: Span,
) -> ParseResult<PseudoClass> {
    match cursor.next_including_whitespace() {
        Some(ComponentValue::Token(Token::Ident(name), _)) => {
            let lower = name.to_ascii_lowercase();
            if let Some(state) = state_pseudo_class(&lower) {
                // `:visited` is handled by the link matcher.
                if state == ElementState::VISITED {
                    return Ok(PseudoClass::State(ElementState::VISITED));
                }
                return Ok(PseudoClass::State(state));
            }
            Ok(match lower.as_str() {
                "first-child" => nth(NthKind::Child, 0, 1),
                "last-child" => nth(NthKind::LastChild, 0, 1),
                "first-of-type" => nth(NthKind::OfType, 0, 1),
                "last-of-type" => nth(NthKind::LastOfType, 0, 1),
                "only-child" => PseudoClass::OnlyChild,
                "only-of-type" => PseudoClass::OnlyOfType,
                "empty" => PseudoClass::Empty,
                "root" => PseudoClass::Root,
                "scope" => PseudoClass::Scope,
                "link" => PseudoClass::Link,
                "any-link" | "-webkit-any-link" => PseudoClass::AnyLink,
                "host" => PseudoClass::Host(None),
                "local-link" | "current" | "past" | "future" | "blank" => PseudoClass::Never,
                _ => return Err(ParseError::new(span, "unknown pseudo-class")),
            })
        }
        Some(ComponentValue::Function(function)) => {
            if context.depth >= MAX_SELECTOR_DEPTH {
                return Err(ParseError::new(function.span, "selector nested too deeply"));
            }
            let lower = function.name.to_ascii_lowercase();
            let mut args = Cursor::of_function(function);
            let pseudo = match lower.as_str() {
                "is" | "matches" | "-webkit-any" => {
                    PseudoClass::Is(parse_forgiving_selector_list(&mut args, context.nested()))
                }
                "where" => {
                    PseudoClass::Where(parse_forgiving_selector_list(&mut args, context.nested()))
                }
                "not" => PseudoClass::Not(parse_selector_list(&mut args, context.nested())?),
                "has" => {
                    if context.in_has {
                        return Err(ParseError::new(function.span, ":has() cannot nest"));
                    }
                    let inner = SelectorContext {
                        in_has: true,
                        ..context.nested()
                    };
                    let list = args.parse_comma_separated(|cursor| {
                        let selector = parse_complex(cursor, inner, Some(()))?;
                        let leading = selector
                            .compounds
                            .iter()
                            .rev()
                            .nth(1)
                            .and_then(|c| c.combinator)
                            .unwrap_or(Combinator::Descendant);
                        Ok(RelativeSelector { selector, leading })
                    })?;
                    PseudoClass::Has(list.into())
                }
                "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
                    let kind = match lower.as_str() {
                        "nth-child" => NthKind::Child,
                        "nth-last-child" => NthKind::LastChild,
                        "nth-of-type" => NthKind::OfType,
                        _ => NthKind::LastOfType,
                    };
                    let (a, b) = parse_anb(&mut args)?;
                    let of = if matches!(kind, NthKind::Child | NthKind::LastChild)
                        && args.expect_ident_matching("of").is_ok()
                    {
                        Some(parse_selector_list(&mut args, context.nested())?)
                    } else {
                        None
                    };
                    PseudoClass::Nth(Box::new(Nth { kind, a, b, of }))
                }
                "lang" => {
                    let ranges = args.parse_comma_separated(|cursor| {
                        let span = cursor.current_span();
                        match cursor.next() {
                            Some(ComponentValue::Token(
                                Token::Ident(value) | Token::QuotedString(value),
                                _,
                            )) => Ok(Arc::from(value.as_str())),
                            _ => Err(ParseError::new(span, "expected a language range")),
                        }
                    })?;
                    PseudoClass::Lang(ranges.into())
                }
                "dir" => {
                    let value = args.expect_ident()?;
                    match value.to_ascii_lowercase().as_str() {
                        "ltr" => PseudoClass::Dir(Direction::Ltr),
                        "rtl" => PseudoClass::Dir(Direction::Rtl),
                        _ => return Err(args.error("expected ltr or rtl")),
                    }
                }
                "host" => {
                    PseudoClass::Host(Some(parse_compound_argument(&mut args, context.nested())?))
                }
                "host-context" => {
                    PseudoClass::HostContext(parse_compound_argument(&mut args, context.nested())?)
                }
                "state" => {
                    // Custom states are not modelled; parse but never match.
                    PseudoClass::Never
                }
                _ => {
                    return Err(ParseError::new(
                        function.span,
                        "unknown functional pseudo-class",
                    ));
                }
            };
            if !matches!(pseudo, PseudoClass::Never) {
                args.expect_exhausted()?;
            }
            Ok(pseudo)
        }
        _ => Err(ParseError::new(span, "expected a pseudo-class")),
    }
}
