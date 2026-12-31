//! Selector matching against a host tree.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use super::bloom::BloomFilter;
use super::parser::{
    AttributeCase, AttributeOperator, AttributeSelector, Combinator, Compound, Direction,
    ElementState, HTML_NAMESPACE, NamespaceConstraint, Nth, NthKind, PseudoClass, RelativeSelector,
    Selector, SelectorList, SimpleSelector,
};

/// The document's quirks mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum QuirksMode {
    /// Standards mode.
    #[default]
    NoQuirks,
    /// Limited quirks mode.
    LimitedQuirks,
    /// Quirks mode: ids and classes match ASCII case-insensitively.
    Quirks,
}

/// The host's element tree, as selector matching sees it.
pub trait Element: Clone + PartialEq {
    /// The parent element, or `None` at the root (or when the parent is not an element).
    fn parent_element(&self) -> Option<Self>;

    /// The previous sibling element.
    fn prev_sibling_element(&self) -> Option<Self>;

    /// The next sibling element.
    fn next_sibling_element(&self) -> Option<Self>;

    /// The first child element.
    fn first_child_element(&self) -> Option<Self>;

    /// The local name, as stored (lowercase for HTML elements).
    fn local_name(&self) -> &str;

    /// The namespace URL (`HTML_NAMESPACE` for HTML elements).
    fn namespace(&self) -> &str;

    /// The id attribute.
    fn id(&self) -> Option<&str>;

    /// Whether the element has `class` (ASCII case-insensitively when `case_sensitive` is
    /// false).
    fn has_class(&self, class: &str, case_sensitive: bool) -> bool;

    /// Calls `f` for each class.
    fn for_each_class(&self, f: &mut dyn FnMut(&str));

    /// The value of an attribute. `namespace` is `None` for any namespace and `Some("")` for no
    /// namespace. For HTML elements in HTML documents, `local_name` is lowercase.
    fn attribute(&self, namespace: Option<&str>, local_name: &str) -> Option<&str>;

    /// Calls `f` for the local name of each attribute.
    fn for_each_attribute_name(&self, f: &mut dyn FnMut(&str));

    /// State flags for user-action, form and other dynamic pseudo-classes.
    fn state(&self) -> ElementState;

    /// Whether [`Self::state`] has all of `flags`, for those who would find some of the others
    /// with much work.
    fn is_in_state(&self, flags: ElementState) -> bool {
        self.state().contains(flags)
    }

    /// Whether this is an HTML element in an HTML document (type and attribute names then
    /// match ASCII case-insensitively).
    fn is_html_element_in_html_document(&self) -> bool {
        self.namespace() == HTML_NAMESPACE
    }

    /// Whether the element has no element children and no non-empty text (`:empty`).
    fn is_empty(&self) -> bool;

    /// Whether this is the document element (`:root`).
    fn is_root(&self) -> bool {
        self.parent_element().is_none()
    }

    /// Whether this is a link (`a` or `area` with `href`, for `:any-link`).
    fn is_link(&self) -> bool {
        self.is_html_element_in_html_document()
            && matches!(self.local_name(), "a" | "area")
            && self.attribute(Some(""), "href").is_some()
    }

    /// The element's language, inherited from ancestors' `lang` / `xml:lang`.
    fn lang(&self) -> Option<String> {
        let mut current = Some(self.clone());
        while let Some(element) = current {
            if let Some(lang) = element
                .attribute(Some("http://www.w3.org/XML/1998/namespace"), "lang")
                .or_else(|| element.attribute(Some(""), "lang"))
            {
                return Some(lang.to_string());
            }
            current = element.parent_element();
        }
        None
    }

    /// Whether this is a shadow host seen from inside its shadow tree, where it is
    /// featureless: only `:host`, `:host()` and `:host-context()` match it.
    fn is_featureless(&self) -> bool {
        false
    }

    /// This element, featureless (a shadow host seen from inside its shadow tree) or not.
    #[must_use]
    fn with_featureless(&self, featureless: bool) -> Self {
        let _ = featureless;
        self.clone()
    }

    /// What tells this element from every other one of its tree, for [`MatchMemo`] (`None`:
    /// nothing is remembered about it). An element that is featureless must not give the
    /// key it has when it is not.
    fn memo_key(&self) -> Option<u64> {
        None
    }

    /// The slot this element is assigned to (for `::slotted()`).
    fn assigned_slot(&self) -> Option<Self> {
        None
    }

    /// The host of the shadow tree this element is in (for `::part()` and
    /// `:host-context()`).
    fn containing_shadow_host(&self) -> Option<Self> {
        None
    }

    /// Whether the element's `part` attribute lists `name`.
    fn has_part(&self, name: &str) -> bool {
        let _ = name;
        false
    }

    /// The element's directionality (`:dir()`), inherited from ancestors' `dir`.
    fn direction(&self) -> Direction {
        let mut current = Some(self.clone());
        while let Some(element) = current {
            if let Some(dir) = element.attribute(Some(""), "dir") {
                if dir.eq_ignore_ascii_case("rtl") {
                    return Direction::Rtl;
                }
                if dir.eq_ignore_ascii_case("ltr") {
                    return Direction::Ltr;
                }
            }
            current = element.parent_element();
        }
        Direction::Ltr
    }
}

/// How far a combinator looks up (or back) before [`MatchMemo`] is asked: ordinary trees are
/// not deeper, and pay nothing for it.
const MEMO_AFTER: usize = 32;

/// How many answers a [`MatchMemo`] holds before it starts over.
const MEMO_LIMIT: usize = 1 << 16;

/// What descendant combinators found from far ancestors on, for matching many elements.
///
/// In a deep tree every element would climb to the root for `.a b` otherwise. (The same
/// goes for `~` and far siblings.)
///
/// It holds for one state of the tree, one scope, and selectors that stay where they are in
/// memory: make one per restyle or query.
#[derive(Debug, Default)]
pub struct MatchMemo {
    /// By the address of the compound looked for and the element the search went on from.
    found: RefCell<BTreeMap<(usize, u64), MatchResult>>,
    /// Where elements are among their siblings.
    places: SiblingPlaces,
}

impl MatchMemo {
    fn get(&self, key: (usize, u64)) -> Option<MatchResult> {
        self.found.borrow().get(&key).copied()
    }

    fn insert(&self, key: (usize, u64), result: MatchResult) {
        let mut found = self.found.borrow_mut();
        if found.len() >= MEMO_LIMIT {
            found.clear();
        }
        found.insert(key, result);
    }
}

/// How many counts of siblings matching `of S` a [`SiblingPlaces`] holds.
const COUNTS_LIMIT: usize = 1 << 22;

/// Where elements are among their siblings, for `:nth-child()` and the like.
///
/// Every element of a long list would count its way to an end of it otherwise. The first
/// element to count far does so; from the second on, the places of all the siblings are
/// noted at once.
#[derive(Debug, Default)]
struct SiblingPlaces {
    /// Whether an element counted far before.
    counted: Cell<bool>,
    known: RefCell<KnownPlaces>,
}

#[derive(Debug, Default)]
struct KnownPlaces {
    /// By element ([`Element::memo_key`]): its list, and its place there from zero.
    at: BTreeMap<u64, (usize, usize)>,
    lists: Vec<SiblingList>,
    /// How many counts the lists' `matching` hold.
    counts: usize,
}

/// What is known of the element children of one parent.
#[derive(Debug, Default)]
struct SiblingList {
    len: usize,
    /// Per place, the one-based indices among the siblings of its type, from the start and
    /// from the end (empty until asked for).
    of_type: Vec<(usize, usize)>,
    /// By the address of the `S` of an `of S`: per place, how many siblings up to it match.
    matching: BTreeMap<usize, Vec<u32>>,
}

/// `element` and its siblings in order.
fn siblings<E: Element>(element: &E) -> Vec<E> {
    let mut first = element.clone();
    while let Some(previous) = first.prev_sibling_element() {
        first = previous;
    }
    let mut all = vec![first];
    while let Some(next) = all.last().and_then(Element::next_sibling_element) {
        all.push(next);
    }
    all
}

impl SiblingPlaces {
    /// Whether the place of `element` was noted.
    fn knows<E: Element>(&self, element: &E) -> bool {
        let known = self.known.borrow();
        !known.at.is_empty()
            && element
                .memo_key()
                .is_some_and(|key| known.at.contains_key(&key))
    }

    /// The list of `element` and its place there, noted now when it is not the first to ask.
    fn place<E: Element>(&self, element: &E) -> Option<(usize, usize)> {
        let key = element.memo_key()?;
        if let Some(&place) = self.known.borrow().at.get(&key) {
            return Some(place);
        }
        if !self.counted.replace(true) {
            return None;
        }
        let keys: Option<Vec<u64>> = siblings(element).iter().map(Element::memo_key).collect();
        let keys = keys?;
        let mut known = self.known.borrow_mut();
        let list = known.lists.len();
        known.lists.push(SiblingList {
            len: keys.len(),
            ..SiblingList::default()
        });
        for (place, key) in keys.into_iter().enumerate() {
            known.at.insert(key, (list, place));
        }
        known.at.get(&key).copied()
    }

    /// The one-based index of `element`, from the start and from the end.
    fn index<E: Element>(&self, element: &E) -> Option<(usize, usize)> {
        let (list, place) = self.place(element)?;
        let len = self.known.borrow().lists[list].len;
        Some((place + 1, len - place))
    }

    /// The one-based index of `element` among the siblings of its type, from the start and
    /// from the end.
    fn index_of_type<E: Element>(&self, element: &E) -> Option<(usize, usize)> {
        let (list, place) = self.place(element)?;
        if let Some(&index) = self.known.borrow().lists[list].of_type.get(place) {
            return Some(index);
        }
        let all = siblings(element);
        let mut counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        let mut indices: Vec<(usize, usize)> = all
            .iter()
            .map(|sibling| {
                let count = counts
                    .entry((sibling.local_name(), sibling.namespace()))
                    .or_default();
                *count += 1;
                (*count, 0)
            })
            .collect();
        for (index, sibling) in indices.iter_mut().zip(&all) {
            let count = counts[&(sibling.local_name(), sibling.namespace())];
            index.1 = count + 1 - index.0;
        }
        let index = indices.get(place).copied();
        self.known.borrow_mut().lists[list].of_type = indices;
        index
    }

    /// The one-based index of `element`, which matches `of`, among the siblings that do, from
    /// the start and from the end.
    fn index_of<E: Element>(
        &self,
        of: &SelectorList,
        element: &E,
        context: &MatchingContext<'_, E>,
    ) -> Option<(usize, usize)> {
        let (list, place) = self.place(element)?;
        let address = std::ptr::from_ref(of) as usize;
        let indices = |matching: &[u32]| {
            let (index, all) = (*matching.get(place)? as usize, *matching.last()? as usize);
            Some((index, all + 1 - index))
        };
        {
            let known = self.known.borrow();
            let siblings = &known.lists[list];
            if let Some(matching) = siblings.matching.get(&address) {
                return indices(matching);
            }
            if known.counts + siblings.len > COUNTS_LIMIT {
                return None;
            }
        }
        // (Matching may ask for places itself.)
        let nested = context.nested();
        let mut count = 0;
        let matching: Vec<u32> = siblings(element)
            .iter()
            .map(|sibling| {
                count += u32::from(matches_selector_list(of, sibling, &nested));
                count
            })
            .collect();
        let index = indices(&matching);
        let mut known = self.known.borrow_mut();
        known.counts += matching.len();
        known.lists[list].matching.insert(address, matching);
        index
    }
}

/// Options and caches for matching.
#[derive(Debug)]
pub struct MatchingContext<'a, E: Element> {
    /// Ancestor identifiers of the element being matched, when the caller maintains them.
    pub bloom: Option<&'a BloomFilter>,
    /// What far ancestors answered before, when the caller matches many elements.
    pub memo: Option<&'a MatchMemo>,
    /// The places among siblings `memo` knows (kept where the rest of it does not hold).
    places: Option<&'a SiblingPlaces>,
    /// The `:scope` element; the root when `None`.
    pub scope: Option<E>,
    /// The quirks mode.
    pub quirks_mode: QuirksMode,
    /// The anchor of the relative selector being matched (internal).
    relative_anchor: Option<E>,
    /// Whether what depends on `:has()` matches, whatever is there.
    supposes_has: bool,
}

impl<'a, E: Element> MatchingContext<'a, E> {
    /// A context with no bloom filter and no scope.
    #[must_use]
    pub const fn new(quirks_mode: QuirksMode) -> Self {
        Self {
            bloom: None,
            memo: None,
            places: None,
            scope: None,
            quirks_mode,
            relative_anchor: None,
            supposes_has: false,
        }
    }

    /// This context, for elements that a selector could match if `:has()` in it held or did not:
    /// those whose match a change somewhere in the tree can turn.
    #[must_use]
    pub const fn supposing_has(mut self) -> Self {
        self.supposes_has = true;
        self
    }

    /// A context using `bloom` for ancestor rejection.
    #[must_use]
    pub const fn with_bloom(quirks_mode: QuirksMode, bloom: &'a BloomFilter) -> Self {
        Self {
            bloom: Some(bloom),
            memo: None,
            places: None,
            scope: None,
            quirks_mode,
            relative_anchor: None,
            supposes_has: false,
        }
    }

    /// This context, remembering what far ancestors answer in `memo`.
    #[must_use]
    pub const fn remembering(mut self, memo: &'a MatchMemo) -> Self {
        self.memo = Some(memo);
        self.places = Some(&memo.places);
        self
    }

    fn nested(&self) -> MatchingContext<'_, E> {
        MatchingContext {
            bloom: None,
            memo: self.memo,
            places: self.places,
            scope: self.scope.clone(),
            quirks_mode: self.quirks_mode,
            relative_anchor: self.relative_anchor.clone(),
            supposes_has: self.supposes_has,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchResult {
    Matched,
    NotMatchedAndRestartFromClosestLaterSibling,
    NotMatchedAndRestartFromClosestDescendant,
    NotMatchedGlobally,
}

/// Whether `selector` matches `element` (ignoring its pseudo-element, which the caller handles).
pub fn matches_selector<E: Element>(
    selector: &Selector,
    element: &E,
    context: &MatchingContext<'_, E>,
) -> bool {
    if context.quirks_mode != QuirksMode::Quirks
        && let Some(bloom) = context.bloom
        && !bloom.might_contain_all(&selector.ancestor_hashes)
    {
        return false;
    }
    // `::slotted()` and `::part()` move the rest of the selector to the slot or the host.
    for simple in selector.subject() {
        match simple {
            SimpleSelector::Slotted(list) => {
                if element.is_featureless() {
                    return false;
                }
                let nested = context.nested();
                if !matches_selector_list(list, element, &nested) {
                    return false;
                }
                let Some(slot) = element.assigned_slot() else {
                    return false;
                };
                return match_complex(&selector.compounds, 0, &slot, context)
                    == MatchResult::Matched;
            }
            SimpleSelector::Part(names) => {
                if element.is_featureless() || !names.iter().all(|name| element.has_part(name)) {
                    return false;
                }
                let Some(host) = element.containing_shadow_host() else {
                    return false;
                };
                return match_complex(&selector.compounds, 0, &host, context)
                    == MatchResult::Matched;
            }
            _ => {}
        }
    }
    match_complex(&selector.compounds, 0, element, context) == MatchResult::Matched
}

/// Whether any selector of `list` matches `element`.
pub fn matches_selector_list<E: Element>(
    list: &SelectorList,
    element: &E,
    context: &MatchingContext<'_, E>,
) -> bool {
    list.selectors()
        .iter()
        .any(|selector| matches_selector(selector, element, context))
}

fn match_complex<E: Element>(
    compounds: &[Compound],
    index: usize,
    element: &E,
    context: &MatchingContext<'_, E>,
) -> MatchResult {
    let compound = &compounds[index];
    // A featureless host matches only compounds made of `:host` pseudo-classes (and the
    // `::slotted()` / `::part()` markers, handled by the caller).
    let featureless_ok = !element.is_featureless()
        || compound.simple.iter().all(|simple| {
            matches!(
                simple,
                SimpleSelector::PseudoClass(PseudoClass::Host(_) | PseudoClass::HostContext(_))
                    | SimpleSelector::Slotted(_)
                    | SimpleSelector::Part(_)
            )
        });
    if !featureless_ok
        || !compound
            .simple
            .iter()
            .all(|simple| match_simple(simple, element, context))
    {
        return MatchResult::NotMatchedAndRestartFromClosestLaterSibling;
    }
    let Some(combinator) = compound.combinator else {
        return MatchResult::Matched;
    };
    let candidate_not_found = if combinator.is_sibling() {
        MatchResult::NotMatchedAndRestartFromClosestDescendant
    } else {
        MatchResult::NotMatchedGlobally
    };
    let mut next = element.clone();
    let mut steps = 0_usize;
    // Where to remember the answer: the first far candidate nothing was known about.
    let mut remember = None;
    let answer = loop {
        let candidate = match combinator {
            Combinator::Child | Combinator::Descendant => next.parent_element(),
            Combinator::NextSibling | Combinator::SubsequentSibling => next.prev_sibling_element(),
        };
        let Some(candidate) = candidate else {
            break candidate_not_found;
        };
        steps += 1;
        if steps > MEMO_AFTER
            && matches!(
                combinator,
                Combinator::Descendant | Combinator::SubsequentSibling
            )
            && let Some(memo) = context.memo
            && let Some(element) = candidate.memo_key()
        {
            let key = (std::ptr::from_ref(&compounds[index + 1]) as usize, element);
            if let Some(known) = memo.get(key) {
                break known;
            }
            remember.get_or_insert((memo, key));
        }
        let result = match_complex(compounds, index + 1, &candidate, context);
        match (result, combinator) {
            (MatchResult::Matched | MatchResult::NotMatchedGlobally, _)
            | (_, Combinator::NextSibling)
            | (
                MatchResult::NotMatchedAndRestartFromClosestDescendant,
                Combinator::SubsequentSibling,
            ) => break result,
            (_, Combinator::Child) => {
                break MatchResult::NotMatchedAndRestartFromClosestDescendant;
            }
            _ => {}
        }
        next = candidate;
    };
    if let Some((memo, key)) = remember {
        memo.insert(key, answer);
    }
    answer
}

fn namespace_matches<E: Element>(constraint: &NamespaceConstraint, element: &E) -> bool {
    match constraint {
        NamespaceConstraint::Any => true,
        NamespaceConstraint::Exact(url) => element.namespace() == &**url,
    }
}

fn match_simple<E: Element>(
    simple: &SimpleSelector,
    element: &E,
    context: &MatchingContext<'_, E>,
) -> bool {
    match simple {
        SimpleSelector::Universal(namespace) => namespace_matches(namespace, element),
        SimpleSelector::Type { .. } => matches_type(simple, element),
        SimpleSelector::Id(id) => element.id().is_some_and(|own| {
            if context.quirks_mode == QuirksMode::Quirks {
                own.eq_ignore_ascii_case(id)
            } else {
                own == &**id
            }
        }),
        SimpleSelector::Class(class) => {
            element.has_class(class, context.quirks_mode != QuirksMode::Quirks)
        }
        SimpleSelector::Attribute(attribute) => match_attribute(attribute, element),
        SimpleSelector::PseudoClass(pseudo) => match_pseudo_class(pseudo, element, context),
        SimpleSelector::Nesting => is_scope(element, context),
        SimpleSelector::RelativeAnchor => context.relative_anchor.as_ref() == Some(element),
        // Checked by `matches_selector` before the subject moves to the slot or host.
        SimpleSelector::Slotted(_) | SimpleSelector::Part(_) => true,
    }
}

/// Whether `simple` is a type selector for `element`.
pub fn matches_type<E: Element>(simple: &SimpleSelector, element: &E) -> bool {
    let SimpleSelector::Type {
        name,
        lower_name,
        namespace,
    } = simple
    else {
        return false;
    };
    let name = if element.is_html_element_in_html_document() {
        lower_name
    } else {
        name
    };
    element.local_name() == &**name && namespace_matches(namespace, element)
}

fn is_scope<E: Element>(element: &E, context: &MatchingContext<'_, E>) -> bool {
    context
        .scope
        .as_ref()
        .map_or_else(|| element.is_root(), |scope| scope == element)
}

fn match_attribute<E: Element>(selector: &AttributeSelector, element: &E) -> bool {
    let html = element.is_html_element_in_html_document();
    let name = if html {
        &selector.lower_name
    } else {
        &selector.name
    };
    element
        .attribute(selector.namespace.as_deref(), name)
        .is_some_and(|value| attribute_value_matches(selector, value, html))
}

/// Whether `selector` matches an attribute with `value`, of an HTML element in an HTML document
/// or of another.
#[must_use]
pub fn attribute_value_matches(selector: &AttributeSelector, value: &str, html: bool) -> bool {
    let Some((operator, expected)) = &selector.operation else {
        return true;
    };
    let insensitive = match selector.case {
        AttributeCase::Sensitive => false,
        AttributeCase::AsciiInsensitive => true,
        AttributeCase::HtmlDefault => html,
    };
    let eq = |a: &str, b: &str| {
        if insensitive {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    let expected = &**expected;
    match operator {
        AttributeOperator::Equals => eq(value, expected),
        AttributeOperator::Includes => {
            !expected.is_empty()
                && !expected.contains([' ', '\t', '\n', '\r', '\u{c}'])
                && value
                    .split([' ', '\t', '\n', '\r', '\u{c}'])
                    .any(|word| eq(word, expected))
        }
        AttributeOperator::DashMatch => {
            eq(value, expected)
                || (value.len() > expected.len()
                    && value.as_bytes()[expected.len()] == b'-'
                    && value.is_char_boundary(expected.len())
                    && eq(&value[..expected.len()], expected))
        }
        AttributeOperator::Prefix => {
            !expected.is_empty()
                && value.len() >= expected.len()
                && value.is_char_boundary(expected.len())
                && eq(&value[..expected.len()], expected)
        }
        AttributeOperator::Suffix => {
            !expected.is_empty()
                && value.len() >= expected.len()
                && value.is_char_boundary(value.len() - expected.len())
                && eq(&value[value.len() - expected.len()..], expected)
        }
        AttributeOperator::Substring => {
            !expected.is_empty()
                && if insensitive {
                    value
                        .to_ascii_lowercase()
                        .contains(&expected.to_ascii_lowercase())
                } else {
                    value.contains(expected)
                }
        }
    }
}

fn same_type<E: Element>(a: &E, b: &E) -> bool {
    a.local_name() == b.local_name() && a.namespace() == b.namespace()
}

fn nth_index<E: Element>(nth: &Nth, element: &E, context: &MatchingContext<'_, E>) -> Option<i32> {
    if let Some(of) = &nth.of {
        let nested = context.nested();
        if !matches_selector_list(of, element, &nested) {
            return None;
        }
    }
    let from_end = matches!(nth.kind, NthKind::LastChild | NthKind::LastOfType);
    let of_type = matches!(nth.kind, NthKind::OfType | NthKind::LastOfType);
    let mut index = 1i32;
    let mut looked = 0;
    let mut sibling = if from_end {
        element.next_sibling_element()
    } else {
        element.prev_sibling_element()
    };
    while let Some(current) = sibling {
        if let Some(places) = context.places
            && (looked == MEMO_AFTER || looked == 0 && places.knows(element))
        {
            let known = match &nth.of {
                // (What matches may depend on the anchor of `:has()`: nothing is remembered
                // there.)
                Some(of) if context.memo.is_some() => places.index_of(of, element, context),
                Some(_) => None,
                None if of_type => places.index_of_type(element),
                None => places.index(element),
            };
            if let Some((start, end)) = known {
                return Some(i32::try_from(if from_end { end } else { start }).unwrap_or(i32::MAX));
            }
        }
        looked += 1;
        let counts = if of_type {
            same_type(&current, element)
        } else if let Some(of) = &nth.of {
            let nested = context.nested();
            matches_selector_list(of, &current, &nested)
        } else {
            true
        };
        if counts {
            index = index.saturating_add(1);
            // `:first-child` and the like (`A` not positive) match no later index: what is
            // left need not be counted.
            if nth.a <= 0 && index > nth.b {
                break;
            }
        }
        sibling = if from_end {
            current.next_sibling_element()
        } else {
            current.prev_sibling_element()
        };
    }
    Some(index)
}

/// Whether no sibling of `element` has its type.
fn is_only_of_type<E: Element>(element: &E, context: &MatchingContext<'_, E>) -> bool {
    let mut looked = 0;
    for next in [E::prev_sibling_element, E::next_sibling_element] {
        let mut sibling = next(element);
        while let Some(current) = sibling {
            if same_type(&current, element) {
                return false;
            }
            looked += 1;
            if looked == MEMO_AFTER
                && let Some(index) = context
                    .places
                    .and_then(|places| places.index_of_type(element))
            {
                return index == (1, 1);
            }
            sibling = next(&current);
        }
    }
    true
}

/// Whether a language matches a `:lang()` range (RFC 4647 extended filtering, simplified to
/// prefix matching on subtag boundaries, with `*` wildcards).
fn lang_matches(lang: &str, range: &str) -> bool {
    if range == "*" {
        return !lang.is_empty();
    }
    let range = range.strip_prefix("*-").unwrap_or(range);
    if range.is_empty() {
        return lang.is_empty();
    }
    let lang_lower = lang.to_ascii_lowercase();
    let range_lower = range.to_ascii_lowercase();
    lang_lower == range_lower
        || (lang_lower.starts_with(&range_lower)
            && lang_lower.as_bytes().get(range_lower.len()) == Some(&b'-'))
}

fn match_has<E: Element>(
    relatives: &[RelativeSelector],
    element: &E,
    context: &MatchingContext<'_, E>,
) -> bool {
    relatives.iter().any(|relative| {
        let nested = MatchingContext {
            bloom: None,
            // (What is found depends on the anchor.)
            memo: None,
            places: context.places,
            scope: context.scope.clone(),
            quirks_mode: context.quirks_mode,
            relative_anchor: Some(element.clone()),
            supposes_has: false,
        };
        // Sibling-led relative selectors may still descend afterwards (for example
        // `:has(+ a b)`), so the search domain follows the leading combinator and the rest of
        // the selector.
        let reaches_descendants =
            relative.selector.compounds.iter().rev().skip(1).any(|c| {
                matches!(
                    c.combinator,
                    Some(Combinator::Child | Combinator::Descendant)
                )
            }) || matches!(relative.leading, Combinator::Child | Combinator::Descendant);
        match relative.leading {
            Combinator::Child | Combinator::Descendant => {
                let only_children =
                    relative.leading == Combinator::Child && relative.selector.compounds.len() == 2;
                any_descendant(element, only_children, &mut |candidate| {
                    matches_selector(&relative.selector, candidate, &nested)
                })
            }
            Combinator::NextSibling | Combinator::SubsequentSibling => {
                let mut sibling = element.next_sibling_element();
                while let Some(current) = sibling {
                    if matches_selector(&relative.selector, &current, &nested) {
                        return true;
                    }
                    if reaches_descendants
                        && any_descendant(&current, false, &mut |candidate| {
                            matches_selector(&relative.selector, candidate, &nested)
                        })
                    {
                        return true;
                    }
                    if relative.leading == Combinator::NextSibling && !reaches_descendants {
                        break;
                    }
                    sibling = current.next_sibling_element();
                }
                false
            }
        }
    })
}

/// Walks the descendants of `root` in tree order (iteratively).
fn any_descendant<E: Element>(
    root: &E,
    only_children: bool,
    f: &mut dyn FnMut(&E) -> bool,
) -> bool {
    let mut current = root.first_child_element();
    while let Some(element) = current {
        if f(&element) {
            return true;
        }
        if !only_children && let Some(child) = element.first_child_element() {
            current = Some(child);
            continue;
        }
        // Next sibling, or climb.
        let mut climb = Some(element);
        current = None;
        while let Some(node) = climb {
            if let Some(next) = node.next_sibling_element() {
                current = Some(next);
                break;
            }
            let parent = node.parent_element();
            climb = match parent {
                Some(parent) if &parent != root => Some(parent),
                _ => None,
            };
        }
    }
    false
}

fn match_pseudo_class<E: Element>(
    pseudo: &PseudoClass,
    element: &E,
    context: &MatchingContext<'_, E>,
) -> bool {
    if context.supposes_has
        && matches!(
            pseudo,
            PseudoClass::Has(_) | PseudoClass::Not(_) | PseudoClass::Nth(_)
        )
        && pseudo.asks_has()
    {
        return true;
    }
    match pseudo {
        PseudoClass::Is(list) | PseudoClass::Where(list) => {
            let nested = context.nested();
            matches_selector_list(list, element, &nested)
        }
        PseudoClass::Not(list) => {
            let nested = context.nested();
            !matches_selector_list(list, element, &nested)
        }
        PseudoClass::Has(relatives) => match_has(relatives, element, context),
        PseudoClass::Host(list) => {
            element.is_featureless()
                && list.as_ref().is_none_or(|list| {
                    let nested = context.nested();
                    matches_selector_list(list, &element.with_featureless(false), &nested)
                })
        }
        PseudoClass::HostContext(list) => {
            if !element.is_featureless() {
                return false;
            }
            let nested = context.nested();
            let mut current = Some(element.with_featureless(false));
            while let Some(candidate) = current {
                if matches_selector_list(list, &candidate, &nested) {
                    return true;
                }
                current = candidate
                    .parent_element()
                    .or_else(|| candidate.containing_shadow_host());
            }
            false
        }
        PseudoClass::Nth(nth) => {
            nth_index(nth, element, context).is_some_and(|i| nth.matches_index(i))
        }
        PseudoClass::OnlyChild => {
            element.prev_sibling_element().is_none() && element.next_sibling_element().is_none()
        }
        PseudoClass::OnlyOfType => is_only_of_type(element, context),
        PseudoClass::Empty => element.is_empty(),
        PseudoClass::Root => element.is_root(),
        PseudoClass::Scope => is_scope(element, context),
        PseudoClass::Link => element.is_link() && !element.is_in_state(ElementState::VISITED),
        PseudoClass::AnyLink => element.is_link(),
        PseudoClass::Lang(ranges) => {
            let lang = element.lang().unwrap_or_default();
            ranges.iter().any(|range| lang_matches(&lang, range))
        }
        PseudoClass::Dir(direction) => element.direction() == *direction,
        PseudoClass::State(state) => {
            if *state == ElementState::VISITED {
                element.is_link() && element.is_in_state(ElementState::VISITED)
            } else {
                element.is_in_state(*state)
            }
        }
        PseudoClass::Never => false,
    }
}
