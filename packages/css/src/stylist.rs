//! The stylist: indexes rules from stylesheets, matches elements, runs the cascade for whole
//! trees, invalidates on DOM changes, and shares styles between elements with identical
//! inputs.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use self::carried::Differences;
use crate::cascade::{
    ApplicableDeclaration, CascadeInputs, FontMetricsProvider, LayerPosition, cascade, cascade_rank,
};
use crate::media::{ContainerCondition, Device, Kleene, QueryContainer, evaluate_container};
use crate::names::NameMap;
use crate::properties::values::{ContainerType, Content};
use crate::properties::{ComputedValues, LonghandId, PropertyDeclarationBlock};
use crate::selectors::bloom::{class_hash, id_hash, type_hash};
use crate::selectors::parser::{Combinator, NthKind};
use crate::selectors::{
    BloomFilter, Element, ElementState, MatchMemo, MatchingContext, Names, PseudoClass,
    PseudoElement, QuirksMode, Selector, SelectorList, SimpleSelector, matches_selector,
};
use crate::stylesheet::{
    CssRule, FontFaceRule, KeyframesRule, LayerName, Origin, PropertyRule, Stylesheet,
};
use crate::values::length::ContainerSize;

mod about;
mod carried;
mod changes;
mod parallel;

pub use about::Former;
pub use changes::{ChangedRules, SheetsChange};
pub use parallel::StylePool;
use parallel::{Below, Split};

/// An element the stylist can style: selector matching plus style inputs.
pub trait StyledElement: Element {
    /// A stable identity for the element, used as the key in a [`StyleMap`].
    fn opaque_id(&self) -> u64;

    /// The parsed `style` attribute, if any.
    fn style_attribute(&self) -> Option<Arc<PropertyDeclarationBlock>> {
        None
    }

    /// Presentational hints from HTML attributes (`bgcolor`, `width`, ...), if any.
    fn presentational_hints(&self) -> Option<Arc<PropertyDeclarationBlock>> {
        None
    }

    /// Whether the element or anything in its subtree may need restyling beyond what the
    /// [`StyleMap`]'s pending invalidations say (an element this returns `false` for, with
    /// no pending invalidation and a style, is skipped with its subtree). The default,
    /// `true`, visits every element.
    fn subtree_needs_restyle(&self) -> bool {
        true
    }

    /// The elements that inherit from this one, styled after it: its children in the flat
    /// tree (a host's shadow tree, a slot's assigned elements). The default is the element
    /// children.
    fn style_children(&self, out: &mut Vec<Self>) {
        let mut child = self.first_child_element();
        while let Some(current) = child {
            child = current.next_sibling_element();
            out.push(current);
        }
    }

    /// The children of [`Self::style_children`] that may need restyling (their subtrees
    /// hold an element whose [`Self::subtree_needs_restyle`] is set), in any order, for a
    /// restyle that does not force this element's children; `false` when not known (the
    /// restyle then visits every child). Hosts that track their dirty elements answer
    /// this without visiting every child of a wide parent.
    fn dirty_style_children(&self, out: &mut Vec<Self>) -> bool {
        let _ = out;
        false
    }

    /// Called for every element of a tree, in the order of the tree, before several threads
    /// style it ([`Stylist::restyle_on`]): what styling has to do in that order.
    fn before_parallel_restyle(&self) {}

    /// The opaque id of the shadow root the element is in (`None` in a document tree); its
    /// author rules come from that shadow root's stylesheets
    /// ([`Stylist::set_scoped_stylesheets`]).
    fn shadow_scope(&self) -> Option<u64> {
        None
    }

    /// The opaque id of the element's own shadow root, when it is a shadow host (its `:host`
    /// rules come from there).
    fn own_shadow_scope(&self) -> Option<u64> {
        None
    }
}

/// Tree contexts (CSS Cascade 4, 6.1 "Context"), ordered for normal declarations: rules
/// from an inner shadow tree lose to the element's own tree, which loses to an outer tree
/// (`::part()`); `!important` reverses the order.
const CONTEXT_INNER: u32 = 0;
const CONTEXT_OWN: u32 = 1;
const CONTEXT_OUTER: u32 = 2;

/// A cascade rank with the tree context between origin / importance and layers.
const fn with_context(rank: u32, important: bool, context: u32) -> u32 {
    let context = if important {
        CONTEXT_OUTER - context
    } else {
        context
    };
    ((rank >> 16) << 18) | (context << 16) | (rank & 0xFFFF)
}

/// Supplies query container sizes (from layout) for container queries and units.
pub trait ContainerSizes<E> {
    /// The content-box size of a container element, per axis when it has size containment.
    fn container_size(&self, element: &E) -> Option<ContainerSize>;

    /// Whether any container has a known size (`false` saves looking for each element's).
    fn any(&self) -> bool {
        true
    }
}

/// No container sizes: container queries are unknown (false).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoContainers;

impl<E> ContainerSizes<E> for NoContainers {
    fn container_size(&self, _: &E) -> Option<ContainerSize> {
        None
    }

    fn any(&self) -> bool {
        false
    }
}

/// The container conditions a rule is nested in.
type ContainerConditions = Arc<[(Option<Arc<str>>, Arc<ContainerCondition>)]>;

/// One of the selectors of a rule, in the list that the rule has: a page has thousands of them, and
/// they are noted again with each of its sheets.
#[derive(Debug, Clone)]
struct RuleSelector {
    list: SelectorList,
    index: usize,
}

impl std::ops::Deref for RuleSelector {
    type Target = Selector;

    fn deref(&self) -> &Selector {
        &self.list.0[self.index]
    }
}

#[derive(Debug, Clone)]
struct RuleEntry {
    selector: RuleSelector,
    declarations: Arc<PropertyDeclarationBlock>,
    specificity: u32,
    order: u32,
    origin: Origin,
    layer: LayerPosition,
    layer_node: Option<usize>,
    containers: Option<ContainerConditions>,
    /// What [`Stylist::keep_rules_about`] has to know of its selector, again and again.
    about: about::Traits,
    /// Whether it is of a user-agent sheet that the host added.
    is_host: bool,
}

impl RuleEntry {
    /// Whether the declarations set `content` (only such rules can make `::before` / `::after`
    /// generate boxes).
    fn sets_content(&self) -> bool {
        let mut declarations = self.declarations.iter();
        declarations.any(|(declaration, _)| declaration.id() == Some(LonghandId::Content))
    }
}

/// Something that an element which a compound matches has.
enum RuleKey<'a> {
    Id(&'a Arc<str>),
    Class(&'a Arc<str>),
    /// (In lowercase, as attributes are.)
    Type(&'a Arc<str>),
    Attribute(&'a Arc<str>),
}

/// Adds the keys to find the elements by that `compound` matches: each of them has one. `false`
/// (and none) when there are no such keys.
fn add_keys<'a>(compound: &'a [SimpleSelector], keys: &mut Vec<RuleKey<'a>>) -> bool {
    let own = |of: fn(&'a SimpleSelector) -> Option<RuleKey<'a>>| compound.iter().find_map(of);
    let key = own(|simple| match simple {
        SimpleSelector::Id(id) => Some(RuleKey::Id(id)),
        _ => None,
    })
    .or_else(|| {
        own(|simple| match simple {
            SimpleSelector::Class(class) => Some(RuleKey::Class(class)),
            _ => None,
        })
    })
    .or_else(|| {
        own(|simple| match simple {
            SimpleSelector::Type { lower_name, .. } => Some(RuleKey::Type(lower_name)),
            _ => None,
        })
    });
    if let Some(key) = key {
        keys.push(key);
        return true;
    }
    let is_kept_apart = |simple: &SimpleSelector| {
        // The first two are for the slot or the host, not for the element.
        matches!(
            simple,
            SimpleSelector::Slotted(_)
                | SimpleSelector::Part(_)
                | SimpleSelector::PseudoClass(PseudoClass::Root)
        )
    };
    if compound.iter().any(is_kept_apart) {
        return false;
    }
    // One of a list matches: design systems have most of their rules in a `:where()`.
    let before = keys.len();
    for simple in compound {
        if let SimpleSelector::PseudoClass(PseudoClass::Is(list) | PseudoClass::Where(list)) =
            simple
        {
            let mut all = list.selectors().iter();
            if all.len() > 0 && all.all(|selector| add_keys(selector.subject(), keys)) {
                return true;
            }
            keys.truncate(before);
        }
    }
    let attribute = own(|simple| match simple {
        SimpleSelector::Attribute(attribute) => Some(RuleKey::Attribute(&attribute.lower_name)),
        _ => None,
    });
    let is_found = attribute.is_some();
    keys.extend(attribute);
    is_found
}

/// Rules bucketed by the most selective key of their subject compound.
#[derive(Debug, Clone, Default)]
struct RuleMap {
    by_id: NameMap<Vec<u32>>,
    by_class: NameMap<Vec<u32>>,
    by_name: NameMap<Vec<u32>>,
    /// By an attribute the element must have (names in lowercase, also those of elements that
    /// tell cases apart: the selector itself does then).
    by_attribute: NameMap<Vec<u32>>,
    /// Those for the root element.
    root: Vec<u32>,
    universal: Vec<u32>,
}

impl RuleMap {
    fn is_empty(&self) -> bool {
        self.by_id.is_empty()
            && self.by_class.is_empty()
            && self.by_name.is_empty()
            && self.by_attribute.is_empty()
            && self.root.is_empty()
            && self.universal.is_empty()
    }

    fn insert(&mut self, selector: &Selector, index: u32, quirks: bool) {
        let add = |map: &mut NameMap<Vec<u32>>, name: &Arc<str>| {
            if quirks {
                map.of_str(&name.to_ascii_lowercase()).push(index);
            } else {
                map.of(name).push(index);
            }
        };
        let subject = selector.subject();
        let is_root =
            |s: &SimpleSelector| matches!(s, SimpleSelector::PseudoClass(PseudoClass::Root));
        let mut keys = Vec::new();
        if add_keys(subject, &mut keys) {
            for key in keys {
                match key {
                    RuleKey::Id(id) => add(&mut self.by_id, id),
                    RuleKey::Class(class) => add(&mut self.by_class, class),
                    RuleKey::Type(name) => self.by_name.of(name).push(index),
                    RuleKey::Attribute(name) => self.by_attribute.of(name).push(index),
                }
            }
        } else if subject.iter().any(is_root) {
            self.root.push(index);
        } else {
            self.universal.push(index);
        }
    }

    /// The rules that `element` may match; one with several keys can be there more than once.
    fn candidates<E: Element>(&self, element: &E, quirks: bool, out: &mut Vec<u32>) {
        // Keys are stored lowercase in quirks mode; elsewhere they match exactly, so look
        // them up without allocating.
        let lookup = |map: &NameMap<Vec<u32>>, key: &str, out: &mut Vec<u32>| {
            let list = if quirks && key.bytes().any(|b| b.is_ascii_uppercase()) {
                map.get(key.to_ascii_lowercase().as_str())
            } else {
                map.get(key)
            };
            if let Some(list) = list {
                out.extend_from_slice(list);
            }
        };
        if !self.by_id.is_empty()
            && let Some(id) = element.id()
        {
            lookup(&self.by_id, id, out);
        }
        if !self.by_class.is_empty() {
            element.for_each_class(&mut |class| lookup(&self.by_class, class, out));
        }
        if !self.by_name.is_empty() {
            let name = element.local_name();
            if name.bytes().any(|b| b.is_ascii_uppercase()) {
                if let Some(list) = self.by_name.get(name.to_ascii_lowercase().as_str()) {
                    out.extend_from_slice(list);
                }
            } else if let Some(list) = self.by_name.get(name) {
                out.extend_from_slice(list);
            }
        }
        if !self.by_attribute.is_empty() {
            element.for_each_attribute_name(&mut |name| {
                let list = if name.bytes().any(|b| b.is_ascii_uppercase()) {
                    self.by_attribute.get(name.to_ascii_lowercase().as_str())
                } else {
                    self.by_attribute.get(name)
                };
                if let Some(list) = list {
                    out.extend_from_slice(list);
                }
            });
        }
        if !self.root.is_empty() && element.is_root() {
            out.extend_from_slice(&self.root);
        }
        out.extend_from_slice(&self.universal);
    }
}

/// What a selector dependency invalidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct RestyleHint(pub u8);

impl RestyleHint {
    /// Nothing.
    pub const NONE: Self = Self(0);
    /// Other elements than itself, below it or after it.
    const BEYOND: Self = Self(Self::DESCENDANTS.0 | Self::LATER_SIBLINGS.0);
    /// The element itself.
    pub const SELF: Self = Self(1);
    /// The element's descendants.
    pub const DESCENDANTS: Self = Self(2);
    /// The element's later siblings and their descendants.
    pub const LATER_SIBLINGS: Self = Self(4);
    /// Everything.
    pub const DOCUMENT: Self = Self(8);
    /// The element's children (each child itself; their descendants only where what they
    /// inherit changes).
    pub const CHILDREN: Self = Self(16);
    /// The elements that rules with `:has()` may be for ([`Stylist::elements_of_has`]), wherever
    /// they are. For a [`StyleMap`] it is everything.
    pub const HAS: Self = Self(32);
    /// The element itself, whose rules are the ones that are known of it.
    const STYLE: Self = Self(64);

    /// The union.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether any flag of `other` is set.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// Whether no flag is set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Which siblings of an inserted or removed child selectors may now match differently
/// ([`Stylist::children_changed_reach`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
// Independent kinds of sibling dependence.
pub struct SiblingReach {
    /// The first element child (`:first-child`, `:only-child`).
    pub first: bool,
    /// The last element child (`:last-child`, `:only-child`).
    pub last: bool,
    /// The first element child of each type (`:first-of-type`, `:only-of-type`).
    pub first_of_type: bool,
    /// The last element child of each type (`:last-of-type`, `:only-of-type`).
    pub last_of_type: bool,
    /// Every later sibling (`:nth-child()`, `:nth-of-type()`, `~`).
    pub forward: bool,
    /// Every earlier sibling (`:nth-last-child()`, `:nth-last-of-type()`).
    pub backward: bool,
    /// The next this many siblings (`+`, once per combinator in a chain).
    pub adjacent: u8,
}

impl SiblingReach {
    fn merge(&mut self, other: Self) {
        self.first |= other.first;
        self.last |= other.last;
        self.forward |= other.forward;
        self.backward |= other.backward;
        self.first_of_type |= other.first_of_type;
        self.last_of_type |= other.last_of_type;
        self.adjacent = self.adjacent.max(other.adjacent);
    }
}

/// What depends on an id, a class, an attribute or a state.
#[derive(Debug, Clone, Default)]
struct Dependents {
    hint: RestyleHint,
    /// The rules (by index) whose subject is another element than the one that has it: below
    /// it, or after it.
    beyond: Vec<u32>,
}

impl Dependents {
    fn add(&mut self, hint: RestyleHint, rule: u32) {
        self.hint = self.hint.union(hint);
        if hint.intersects(RestyleHint::BEYOND) && self.beyond.last() != Some(&rule) {
            self.beyond.push(rule);
        }
    }
}

/// What changed of an element, for [`Stylist::rules_beyond`].
#[derive(Debug, Clone, Copy)]
pub enum Change<'a> {
    /// Its classes, from these to those.
    Class(&'a [&'a str], &'a [&'a str]),
    /// It got or lost this id.
    Id(&'a str),
    /// The attribute with this local name.
    Attribute(&'a str),
    /// These states.
    State(ElementState),
    /// What is beside it.
    Siblings,
    /// It got its first child or lost its last.
    Emptied,
}

/// What elements have to be like for some rules to be about them ([`Stylist::subjects`]).
#[derive(Debug, Default)]
pub struct Subjects {
    itself: Names,
    /// What the parent, the element before or one that it is in has to be like, for rules that
    /// do not say it of the element (`.list > *`).
    parent: Names,
    before: Names,
    around: Names,
    /// Names that the element that changed had until then.
    lost: Names,
}

/// Adds to `names` what an element had before `change`.
fn add_lost(names: &mut Names, change: Change<'_>, quirks: bool) {
    let key = |name: &str| -> Arc<str> {
        if quirks {
            name.to_ascii_lowercase().into()
        } else {
            name.into()
        }
    };
    match change {
        Change::Class(old, new) => {
            let gone = old.iter().filter(|class| !new.contains(class));
            names.classes.extend(gone.map(|class| key(class)));
            // (It may have had none, and not have the attribute now.)
            names.attributes.insert("class".into());
        }
        Change::Id(id) => {
            names.ids.insert(key(id));
        }
        Change::Attribute(name) => {
            names.attributes.insert(name.to_ascii_lowercase().into());
        }
        Change::State(_) | Change::Siblings | Change::Emptied => {}
    }
}

/// How far up it is looked for what an element is in. (Beyond, it counts as found.)
const LEVELS_LOOKED_AT: usize = 64;

/// Dependencies of selectors on ids, classes, attributes and states.
#[derive(Debug, Clone, Default)]
struct InvalidationMap {
    /// The siblings child list changes reach, for [`Self::structural`]'s `CHILDREN`.
    reach: SiblingReach,
    ids: NameMap<Dependents>,
    classes: NameMap<Dependents>,
    attributes: NameMap<Dependents>,
    states: Vec<(ElementState, RestyleHint, u32)>,
    /// The rules that `deep_structural` is for.
    structural_beyond: Vec<u32>,
    /// The rules that `emptied` is for and whose subject is another element.
    emptied_beyond: Vec<u32>,
    /// Hint for child list changes (structural pseudo-classes, sibling combinators, `:empty`)
    /// that stop at the parent's children.
    structural: RestyleHint,
    /// Hint for an element that got its first child or lost its last (`:empty`).
    emptied: RestyleHint,
    /// Child list changes reach the descendants of the parent's children named here (the
    /// ASCII-lowercase type of the compound a sibling combinator or structural pseudo-class
    /// applies to, when the subject lies below it).
    deep_structural: BTreeSet<Arc<str>>,
    /// Like `deep_structural`, for any children (a compound without a type selector).
    deep_structural_any: bool,
}

impl InvalidationMap {
    fn merge(&mut self, other: &Self) {
        for (target, source) in [
            (&mut self.ids, &other.ids),
            (&mut self.classes, &other.classes),
            (&mut self.attributes, &other.attributes),
        ] {
            for (key, hint) in source.iter() {
                // (The rules are those of another tree: which they are is not known here.)
                let entry = target.of(key);
                entry.hint = entry.hint.union(hint.hint);
            }
        }
        self.states.extend(other.states.iter().copied());
        self.structural = self.structural.union(other.structural);
        self.emptied = self.emptied.union(other.emptied);
        self.reach.merge(other.reach);
        self.deep_structural
            .extend(other.deep_structural.iter().cloned());
        self.deep_structural_any |= other.deep_structural_any;
    }

    /// What it says of child list changes, with what `other` does.
    fn structure_with(&self, other: &Self) -> Self {
        let mut structure = Self::default();
        for map in [self, other] {
            structure.structural = structure.structural.union(map.structural);
            structure.emptied = structure.emptied.union(map.emptied);
            structure.reach.merge(map.reach);
            structure
                .deep_structural
                .extend(map.deep_structural.iter().cloned());
            structure.deep_structural_any |= map.deep_structural_any;
        }
        structure
    }

    /// Records a child list dependency of `compound` (whose dependency hint is `hint`): the
    /// changed parent's children restyle, and when the subject lies below the compound (or
    /// inside a nested selector), the descendants of children the compound may match.
    fn add_structural(
        &mut self,
        hint: RestyleHint,
        compound: &[SimpleSelector],
        nested: bool,
        rule: u32,
    ) {
        if !hint.intersects(RestyleHint::DESCENDANTS) && !nested {
            self.structural = self.structural.union(RestyleHint::CHILDREN);
            return;
        }
        if self.structural_beyond.last() != Some(&rule) {
            self.structural_beyond.push(rule);
        }
        let name = compound.iter().find_map(|simple| match simple {
            SimpleSelector::Type { lower_name, .. } => Some(lower_name.clone()),
            _ => None,
        });
        match name {
            Some(name) if !nested => {
                self.structural = self.structural.union(RestyleHint::CHILDREN);
                self.deep_structural.insert(name);
            }
            _ => self.deep_structural_any = true,
        }
    }

    /// The precise form of [`Self::children_changed`]: the hint for the parent itself, and
    /// for the siblings of the changed children the reach says (with the hint each such
    /// sibling restyles with), instead of restyling every child. `None` when selectors
    /// reach further than siblings (or, with [`RestyleHint::HAS`], what `:has()` is for).
    fn children_changed_reach(
        &self,
        children: &[&str],
    ) -> Option<(RestyleHint, SiblingReach, RestyleHint)> {
        let parent = RestyleHint(self.structural.0 & !RestyleHint::CHILDREN.0);
        if parent.intersects(RestyleHint::DOCUMENT) {
            return None;
        }
        let deep = self.deep_structural_any
            || children
                .iter()
                .any(|name| self.deep_structural.contains(*name));
        let sibling = if deep {
            RestyleHint::SELF.union(RestyleHint::DESCENDANTS)
        } else {
            RestyleHint::SELF
        };
        let reach = if self.structural.intersects(RestyleHint::CHILDREN) || deep {
            self.reach
        } else {
            SiblingReach::default()
        };
        Some((parent, reach, sibling))
    }

    /// Whether a child list change can need the names of the parent's children: some
    /// structural selector's compound with a type name lies above its subject.
    fn needs_child_names(&self) -> bool {
        !self.deep_structural.is_empty() && !self.deep_structural_any
    }

    /// The hint for a child list change of a parent whose element children have these
    /// ASCII-lowercase local names (`None`: unknown).
    fn children_changed(&self, children: Option<&[&str]>) -> RestyleHint {
        let deep = self.deep_structural_any
            || children.map_or(!self.deep_structural.is_empty(), |names| {
                names
                    .iter()
                    .any(|name| self.deep_structural.contains(*name))
            });
        let hint = self.structural.union(self.emptied);
        if deep {
            hint.union(RestyleHint::DESCENDANTS)
        } else {
            hint
        }
    }

    fn add_selector(&mut self, selector: &Selector, outer: RestyleHint, rule: u32) {
        if outer.intersects(RestyleHint::HAS) {
            // Whatever it depends on, the same elements are looked at.
            for compound in &selector.compounds {
                for simple in &compound.simple {
                    self.add_simple(simple, RestyleHint::HAS, &compound.simple, true, rule);
                }
            }
            return;
        }
        self.add_reach_of_ends(selector, outer);
        let mut position = RestyleHint::SELF;
        let mut chain: u8 = 0;
        for compound in &selector.compounds {
            match compound.combinator {
                Some(Combinator::NextSibling) => {
                    chain = chain.saturating_add(1);
                    self.reach.adjacent = self.reach.adjacent.max(chain);
                }
                Some(Combinator::SubsequentSibling) => {
                    self.reach.forward = true;
                    chain = 0;
                }
                _ => chain = 0,
            }
        }
        for (index, compound) in selector.compounds.iter().enumerate() {
            let hint = if outer.is_empty() {
                position
            } else {
                outer.union(position)
            };
            for simple in &compound.simple {
                self.add_simple(simple, hint, &compound.simple, !outer.is_empty(), rule);
            }
            if let Some(combinator) = compound.combinator {
                let next = if combinator.is_sibling() {
                    RestyleHint::LATER_SIBLINGS
                } else {
                    RestyleHint::DESCENDANTS
                };
                position = if index == 0 {
                    next
                } else {
                    position.union(next)
                };
                if combinator.is_sibling() {
                    // A child list change moves the parent's children past each other: they
                    // restyle, and their descendants when the subject is below them.
                    self.add_structural(position, &compound.simple, !outer.is_empty(), rule);
                }
            }
        }
    }

    /// Notes how far a child list change reaches where a sibling is told by another that is the
    /// first of the children (`:first-child + p`), or by one that has a sibling itself
    /// (`:is(a + b) + p`).
    fn add_reach_of_ends(&mut self, selector: &Selector, outer: RestyleHint) {
        let siblings = (selector.compounds.iter())
            .filter(|compound| compound.combinator.is_some_and(Combinator::is_sibling))
            .count();
        if siblings == 0 {
            return;
        }
        if outer.intersects(RestyleHint::LATER_SIBLINGS) {
            self.reach.forward = true;
        }
        let is_pseudo = |simple: &SimpleSelector| matches!(simple, SimpleSelector::PseudoClass(_));
        let mut others = selector.compounds.iter().skip(1);
        if others.any(|compound| compound.simple.iter().any(is_pseudo)) {
            let far = u8::try_from(siblings + 1).unwrap_or(u8::MAX);
            self.reach.adjacent = self.reach.adjacent.max(far);
        }
    }

    /// Notes how far a child list change reaches where `hint` says that siblings are told by the
    /// first or last of a type: those of other types are anywhere between.
    const fn add_reach_of_types(&mut self, hint: RestyleHint) {
        if hint.intersects(RestyleHint::LATER_SIBLINGS) {
            self.reach.forward = true;
            self.reach.backward = true;
        }
    }

    fn add_simple(
        &mut self,
        simple: &SimpleSelector,
        hint: RestyleHint,
        compound: &[SimpleSelector],
        nested: bool,
        rule: u32,
    ) {
        let merge = |map: &mut NameMap<Dependents>, key: &Arc<str>| {
            map.of(key).add(hint, rule);
        };
        match simple {
            SimpleSelector::Id(id) => merge(&mut self.ids, id),
            SimpleSelector::Class(class) => merge(&mut self.classes, class),
            SimpleSelector::Attribute(attribute) => {
                merge(&mut self.attributes, &attribute.lower_name);
            }
            SimpleSelector::PseudoClass(pseudo) => match pseudo {
                PseudoClass::Is(list) | PseudoClass::Where(list) | PseudoClass::Not(list) => {
                    for selector in list.selectors() {
                        self.add_selector(selector, hint, rule);
                    }
                }
                PseudoClass::Has(relatives) => {
                    for relative in relatives.iter() {
                        self.add_selector(&relative.selector, RestyleHint::HAS, rule);
                    }
                    self.structural = self.structural.union(RestyleHint::HAS);
                }
                PseudoClass::Nth(nth) if hint.intersects(RestyleHint::HAS) => {
                    for selector in nth.of.iter().flat_map(SelectorList::selectors) {
                        self.add_selector(selector, hint, rule);
                    }
                }
                // (In `:has()`, any change of children counts.)
                PseudoClass::OnlyChild | PseudoClass::OnlyOfType | PseudoClass::Empty
                    if hint.intersects(RestyleHint::HAS) => {}
                PseudoClass::Nth(nth) => {
                    if matches!(nth.kind, NthKind::OfType | NthKind::LastOfType) {
                        self.add_reach_of_types(hint);
                    }
                    let edge = nth.a == 0 && nth.b == 1 && nth.of.is_none();
                    match nth.kind {
                        NthKind::Child if edge => self.reach.first = true,
                        NthKind::OfType if edge => self.reach.first_of_type = true,
                        NthKind::Child | NthKind::OfType => self.reach.forward = true,
                        NthKind::LastChild if edge => self.reach.last = true,
                        NthKind::LastOfType if edge => self.reach.last_of_type = true,
                        NthKind::LastChild | NthKind::LastOfType => self.reach.backward = true,
                    }
                    self.add_structural(hint, compound, nested, rule);
                    if let Some(of) = &nth.of {
                        let counted = match nth.kind {
                            NthKind::Child | NthKind::OfType => RestyleHint::LATER_SIBLINGS,
                            // (Those before it: no hint is for them alone.)
                            NthKind::LastChild | NthKind::LastOfType => RestyleHint::DOCUMENT,
                        };
                        for selector in of.selectors() {
                            self.add_selector(selector, hint.union(counted), rule);
                        }
                    }
                }
                PseudoClass::OnlyChild => {
                    self.reach.first = true;
                    self.reach.last = true;
                    self.add_structural(hint, compound, nested, rule);
                }
                PseudoClass::OnlyOfType => {
                    self.add_reach_of_types(hint);
                    self.reach.first_of_type = true;
                    self.reach.last_of_type = true;
                    self.add_structural(hint, compound, nested, rule);
                }
                PseudoClass::Empty => {
                    // The parent itself, or what the subject is to it.
                    let reach = if nested {
                        hint.union(RestyleHint::DESCENDANTS)
                    } else {
                        hint
                    };
                    self.emptied = self.emptied.union(reach);
                    if reach.intersects(RestyleHint::BEYOND) {
                        self.emptied_beyond.push(rule);
                    }
                }
                PseudoClass::State(state) => self.states.push((*state, hint, rule)),
                PseudoClass::Link | PseudoClass::AnyLink => {
                    self.states.push((ElementState::VISITED, hint, rule));
                    self.attributes.of_str("href").add(hint, rule);
                }
                PseudoClass::Lang(_) => self.attributes.of_str("lang").add(hint, rule),
                PseudoClass::Dir(_) => self.attributes.of_str("dir").add(hint, rule),
                _ => {}
            },
            _ => {}
        }
    }
}

/// A node of the cascade layer tree.
#[derive(Debug, Clone)]
struct LayerNode {
    origin: Origin,
    name: Option<Arc<str>>,
    children: Vec<usize>,
    order: u16,
    /// Where it was named first, among the rules (once more for sheets that were collected
    /// later, until these are in their places).
    named: Vec<u32>,
}

/// Everything derived from the stylesheets for one device.
#[derive(Debug, Clone, Default)]
struct CascadeData {
    entries: Vec<RuleEntry>,
    rules: RuleMap,
    pseudo_rules: BTreeMap<PseudoElement, RuleMap>,
    /// Those of all pseudo-elements that there can be: most elements have none of them.
    any_pseudo_rules: RuleMap,
    /// Those of both with `:has()`.
    has_rules: RuleMap,
    /// Whether there are others with `:has()`, that reach elements by way of a shadow tree.
    has_rules_beyond: bool,
    /// Rules whose subject is the shadow host (`:host`, `:host()`, `:host-context()`).
    host_rules: Vec<u32>,
    /// `::slotted()` rules.
    slotted_rules: Vec<u32>,
    /// `::part()` rules.
    part_rules: Vec<u32>,
    invalidation: InvalidationMap,
    layers: Vec<LayerNode>,
    font_faces: Vec<FontFaceRule>,
    /// `@page` rules in order (those whose media matched).
    pages: Vec<Arc<crate::page::PageRule>>,
    keyframes: BTreeMap<Arc<str>, Arc<KeyframesRule>>,
    registered: BTreeMap<Arc<str>, Arc<PropertyRule>>,
    has_container_rules: bool,
}

impl CascadeData {
    /// Puts the layers in the order that they are named in, and assigns layer orders by post-order traversal (sub-layers before their parent's own
    /// rules) and resolves each entry's layer position.
    fn finish_layers(&mut self) {
        let mut names: Vec<u32> = Vec::with_capacity(self.layers.len());
        for node in &mut self.layers {
            let first = node.named.iter().min().copied();
            node.named = first.into_iter().collect();
            names.push(first.unwrap_or(0));
        }
        for node in &mut self.layers {
            node.children.sort_by_key(|&child| names[child]);
        }
        let roots: Vec<usize> = self
            .layers
            .iter()
            .enumerate()
            .filter(|(_, node)| node.name.is_none())
            .map(|(index, _)| index)
            .collect();
        for root in roots {
            let mut counter = 0u16;
            let mut stack: Vec<(usize, bool)> = vec![(root, false)];
            while let Some((node, visited)) = stack.pop() {
                if visited {
                    self.layers[node].order = counter;
                    counter = counter.saturating_add(1);
                    continue;
                }
                stack.push((node, true));
                for &child in self.layers[node].children.iter().rev() {
                    stack.push((child, false));
                }
            }
        }
        let layers = &self.layers;
        for entry in &mut self.entries {
            entry.layer = entry.layer_node.map_or(LayerPosition::Unlayered, |node| {
                LayerPosition::Layer(layers[node].order)
            });
        }
    }
}

struct Collector<'a> {
    data: &'a mut CascadeData,
    /// Whether nothing asks what a change in the document does with these rules.
    is_brief: bool,
    is_host: bool,
    device: &'a Device,
    quirks: bool,
    order: u32,
    /// The order it began with.
    began: u32,
    anonymous_layers: u32,
}

impl Collector<'_> {
    fn layer_root(&mut self, origin: Origin) -> usize {
        if let Some(index) = self
            .data
            .layers
            .iter()
            .position(|node| node.origin == origin && node.name.is_none())
        {
            return index;
        }
        self.data.layers.push(LayerNode {
            origin,
            name: None,
            children: Vec::new(),
            order: 0,
            named: Vec::new(),
        });
        self.data.layers.len() - 1
    }

    fn layer_child(&mut self, parent: usize, name: &Arc<str>) -> usize {
        let order = self.order;
        self.order += 1;
        let origin = self.data.layers[parent].origin;
        if let Some(index) = self.data.layers[parent]
            .children
            .iter()
            .copied()
            .find(|&child| self.data.layers[child].name.as_ref() == Some(name))
        {
            let named = &mut self.data.layers[index].named;
            if named.last().is_none_or(|&last| last < self.began) {
                named.push(order);
            }
            return index;
        }
        self.data.layers.push(LayerNode {
            origin,
            name: Some(name.clone()),
            children: Vec::new(),
            order: 0,
            named: vec![order],
        });
        let index = self.data.layers.len() - 1;
        self.data.layers[parent].children.push(index);
        index
    }

    fn layer_path(&mut self, parent: usize, name: &LayerName) -> usize {
        let mut node = parent;
        for part in name {
            node = self.layer_child(node, part);
        }
        node
    }

    fn anonymous_layer(&mut self, parent: usize) -> usize {
        self.anonymous_layers += 1;
        let name: Arc<str> = Arc::from(format!("\u{0}anonymous{}", self.anonymous_layers).as_str());
        self.layer_child(parent, &name)
    }

    /// `layer` is the current layer node; `None` means unlayered at the origin root.
    fn rules(
        &mut self,
        rules: &[CssRule],
        origin: Origin,
        layer: Option<usize>,
        containers: Option<&ContainerConditions>,
    ) {
        for rule in rules {
            match rule {
                CssRule::Style(style) => {
                    self.style_rule(
                        &style.selectors,
                        &style.declarations,
                        origin,
                        layer,
                        containers,
                    );
                    self.rules(&style.rules, origin, layer, containers);
                }
                CssRule::Media(queries, rules) => {
                    if queries.matches(self.device) {
                        self.rules(rules, origin, layer, containers);
                    }
                }
                CssRule::Supports(enabled, rules) => {
                    if *enabled {
                        self.rules(rules, origin, layer, containers);
                    }
                }
                CssRule::Import(import) => {
                    if import.supports == Some(false) || !import.media.matches(self.device) {
                        continue;
                    }
                    let Some(sheet) = &import.stylesheet else {
                        continue;
                    };
                    let parent = layer.unwrap_or_else(|| self.layer_root(origin));
                    let target = match &import.layer {
                        None => layer,
                        Some(None) => Some(self.anonymous_layer(parent)),
                        Some(Some(name)) => Some(self.layer_path(parent, name)),
                    };
                    self.rules(&sheet.rules, origin, target, containers);
                }
                CssRule::LayerBlock(name, rules) => {
                    let parent = layer.unwrap_or_else(|| self.layer_root(origin));
                    let node = match name {
                        Some(name) => self.layer_path(parent, name),
                        None => self.anonymous_layer(parent),
                    };
                    self.rules(rules, origin, Some(node), containers);
                }
                CssRule::LayerStatement(names) => {
                    let parent = layer.unwrap_or_else(|| self.layer_root(origin));
                    for name in names {
                        self.layer_path(parent, name);
                    }
                }
                CssRule::Container(name, condition, rules) => {
                    self.data.has_container_rules = true;
                    let mut list: Vec<(Option<Arc<str>>, Arc<ContainerCondition>)> =
                        containers.map_or_default(|c| c.to_vec());
                    list.push((name.clone(), condition.clone()));
                    let list: ContainerConditions = list.into();
                    self.rules(rules, origin, layer, Some(&list));
                }
                CssRule::FontFace(face) => self.data.font_faces.push((**face).clone()),
                CssRule::Keyframes(keyframes) => {
                    self.data
                        .keyframes
                        .insert(keyframes.name.clone(), keyframes.clone());
                }
                CssRule::Property(property) => {
                    self.data
                        .registered
                        .insert(property.name.clone(), property.clone());
                }
                CssRule::Page(page) => self.data.pages.push(page.clone()),
                CssRule::StartingStyle(_) => {}
            }
        }
    }

    fn style_rule(
        &mut self,
        selectors: &SelectorList,
        declarations: &Arc<PropertyDeclarationBlock>,
        origin: Origin,
        layer: Option<usize>,
        containers: Option<&ContainerConditions>,
    ) {
        if declarations.is_empty() {
            return;
        }
        let root = self.layer_root(origin);
        let layer_node = layer.filter(|&node| node != root);
        for (place, selector) in selectors.selectors().iter().enumerate() {
            let index = u32::try_from(self.data.entries.len()).unwrap_or(u32::MAX);
            if !self.is_brief {
                self.data
                    .invalidation
                    .add_selector(selector, RestyleHint::NONE, index);
            }
            let asks_has = selector.asks_has();
            let shadow = selector.subject().iter().find_map(|simple| match simple {
                SimpleSelector::Slotted(_) => Some(0),
                SimpleSelector::Part(_) => Some(1),
                SimpleSelector::PseudoClass(PseudoClass::Host(_) | PseudoClass::HostContext(_)) => {
                    Some(2)
                }
                _ => None,
            });
            if asks_has && shadow.is_some() {
                self.data.has_rules_beyond = true;
            } else if asks_has {
                self.data.has_rules.insert(selector, index, self.quirks);
            }
            match (shadow, &selector.pseudo_element) {
                // Pseudo-elements of shadow subjects are not generated.
                (Some(_), Some(_)) => {}
                (Some(0), None) => self.data.slotted_rules.push(index),
                (Some(1), None) => self.data.part_rules.push(index),
                (Some(_), None) => self.data.host_rules.push(index),
                (None, Some(pseudo)) => {
                    let data = &mut *self.data;
                    let rules = data.pseudo_rules.entry(pseudo.clone()).or_default();
                    rules.insert(selector, index, self.quirks);
                    if !matches!(pseudo, PseudoElement::Webkit(_)) {
                        data.any_pseudo_rules.insert(selector, index, self.quirks);
                    }
                }
                (None, None) => self.data.rules.insert(selector, index, self.quirks),
            }
            self.data.entries.push(RuleEntry {
                selector: RuleSelector {
                    list: selectors.clone(),
                    index: place,
                },
                declarations: declarations.clone(),
                specificity: selector.specificity.0,
                order: self.order,
                origin,
                layer: LayerPosition::Unlayered,
                layer_node,
                containers: containers.cloned(),
                about: if self.is_brief {
                    about::Traits::default()
                } else {
                    about::Traits::of(selector)
                },
                is_host: self.is_host,
            });
            self.order += 1;
        }
    }
}

/// The shadow trees an element's rules come from (see `Stylist::shadow_inputs`).
struct ShadowInputs<'a> {
    /// Whether the element is in a shadow tree (document author rules do not reach it).
    in_shadow: bool,
    /// Its shadow tree's own author rules.
    tree: Option<&'a CascadeData>,
    /// Its own shadow root's rules, with `:host` rules.
    host: Option<&'a CascadeData>,
    /// Its slot's tree's rules, with `::slotted()` rules.
    slotted: Option<&'a CascadeData>,
    /// Its host's tree's rules, with `::part()` rules.
    parts: Option<&'a CascadeData>,
}

/// A shared pseudo-element style's inputs: the pseudo-element, the originating style's
/// address and the matched rules.
type PseudoKey = (PseudoElement, usize, Vec<u32>);

/// A shared pseudo-element style (none when it generates nothing) and the originating style
/// its key points at, kept alive.
type PseudoEntry = (Option<Arc<ComputedValues>>, Arc<ComputedValues>);

/// The most styles one restyle keeps for sharing.
const SHARING_CACHE_LIMIT: usize = 4096;

/// The style that an element `had` when `primary` and `pseudos` are equal to what it had, and
/// one that is not the same when they are not: for who uses the styles, an element that has the
/// same style is one that nothing changed of.
fn same_or_other(
    had: Option<&ElementStyles>,
    primary: Arc<ComputedValues>,
    pseudos: &BTreeMap<PseudoElement, Arc<ComputedValues>>,
) -> Arc<ComputedValues> {
    let Some(had) = had else {
        return primary;
    };
    let is_same = Arc::ptr_eq(&had.primary, &primary);
    match (
        is_same || are_equal(&had.primary, &primary),
        had.pseudos == *pseudos,
    ) {
        (true, true) => Arc::clone(&had.primary),
        (true, false) if is_same => Arc::new((*primary).clone()),
        _ => primary,
    }
}

/// Makes what is equal in `style` and `had` the same, so that it is cheap to see below.
fn share_parts(style: &mut ComputedValues, had: &ComputedValues) {
    if !Arc::ptr_eq(&style.inherited, &had.inherited) && style.inherited == had.inherited {
        style.inherited = Arc::clone(&had.inherited);
    }
    if !Arc::ptr_eq(&style.reset, &had.reset) && style.reset == had.reset {
        style.reset = Arc::clone(&had.reset);
    }
}

/// Whether the styles are equal. (What they share is not compared.)
fn are_equal(a: &ComputedValues, b: &ComputedValues) -> bool {
    a.inherits_reset == b.inherits_reset
        && (Arc::ptr_eq(&a.reset, &b.reset) || a.reset == b.reset)
        && (Arc::ptr_eq(&a.inherited, &b.inherited) || a.inherited == b.inherited)
        && (Arc::ptr_eq(&a.custom, &b.custom) || a.custom == b.custom)
}

/// Whether both are the same style, not only an equal one, or none.
fn is_one(a: Option<&Arc<ComputedValues>>, b: Option<&Arc<ComputedValues>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// Whether units that are relative to the root's font (`rem`, `rlh`) are the same with both
/// styles of the root. Nothing else of it is asked for by what is in it.
fn has_font_of(a: Option<&Arc<ComputedValues>>, b: Option<&Arc<ComputedValues>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            Arc::ptr_eq(a, b) || Arc::ptr_eq(&a.inherited, &b.inherited) || {
                let mut same = (*a.inherited).clone();
                same.color = b.inherited.color;
                same == *b.inherited
            }
        }
        (None, None) => true,
        _ => false,
    }
}

/// Whether children of an element with style `new` get something else from it than with `old`.
/// Some of them `inherit` more than what is inherited by itself when it `is_asked`.
fn hands_down_differently(old: &ComputedValues, new: &ComputedValues, is_asked: bool) -> bool {
    !Arc::ptr_eq(&old.inherited, &new.inherited) && old.inherited != new.inherited
        || !Arc::ptr_eq(&old.custom, &new.custom) && old.custom != new.custom
        || old.reset.display != new.reset.display
        || is_asked && !Arc::ptr_eq(&old.reset, &new.reset) && old.reset != new.reset
}

/// A style cached for sharing between elements with identical cascade inputs.
type SharingKey = (usize, usize, usize, usize, bool);

/// Such a style, and what the addresses of its key are of, kept alive.
type SharingEntry = (Arc<ComputedValues>, Inputs, Arc<[u32]>);

/// Why an element is styled again though nothing of itself changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Forced {
    No,
    /// What it inherits from changed.
    Parent,
    /// Something that all elements below another one may refer to changed.
    Above,
    /// Other rules may match it.
    Rules,
}

/// A step of a walk over a tree.
#[derive(Clone)]
enum Frame<E> {
    /// An element, why it is forced to restyle, the element it inherits from (its flat tree
    /// parent), and which one of the tree it is when that is split ([`Split`]).
    Enter(E, Forced, Option<u64>, usize),
    Exit(E),
}

/// What all steps of a restyle have in common.
struct Walk<'a, E> {
    containers: &'a dyn ContainerSizes<E>,
    /// The styles with the rules of the host, for a restyle without them.
    with_host: Option<&'a StyleMap>,
    /// Everything is styled again.
    full: bool,
    /// The element at the top of the tree, which `rem` is of.
    root_id: u64,
}

/// What a thread keeps during a restyle, for elements that are alike.
#[derive(Default)]
struct Kept {
    memo: MatchMemo,
    /// Styles by their cascade inputs, shared by every element of this restyle with the
    /// same inputs (parent style, matched rules, style attribute, hints, rootness).
    /// Each entry keeps what its key points at alive, so the
    /// addresses cannot be reused by others during the restyle.
    cache: BTreeMap<SharingKey, SharingEntry>,
    differences: Differences,
    /// The lists of rules that matched, each once.
    lists: BTreeSet<Arc<[u32]>>,
    /// Pseudo-element styles by pseudo-element, originating style and matched rules.
    pseudo_cache: BTreeMap<PseudoKey, PseudoEntry>,
}

fn top_of<E: StyledElement>(element: &E) -> u64 {
    let mut top = element.clone();
    while let Some(parent) = top.parent_element() {
        top = parent;
    }
    top.opaque_id()
}

/// The style of the parent or of the root element, for elements that have one.
type AboveStyle = Option<Arc<ComputedValues>>;

/// What the style of an element is made of besides rules.
#[derive(Debug, Clone)]
struct Inputs {
    /// The style of the parent.
    parent: AboveStyle,
    /// That of the root element.
    root: AboveStyle,
    style_attribute: Option<Arc<PropertyDeclarationBlock>>,
    hints: Option<Arc<PropertyDeclarationBlock>>,
}

impl Inputs {
    /// Whether both have the same declarations of the element itself.
    fn has_blocks_of(&self, other: &Self) -> bool {
        let is_one = |a: &Option<Arc<_>>, b: &Option<Arc<_>>| match (a, b) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        is_one(&self.style_attribute, &other.style_attribute) && is_one(&self.hints, &other.hints)
    }

    /// Whether both are the same, not only equal.
    fn is(&self, other: &Self) -> bool {
        is_one(self.parent.as_ref(), other.parent.as_ref())
            && is_one(self.root.as_ref(), other.root.as_ref())
            && self.has_blocks_of(other)
    }
}

/// The rules that matched an element, of the stylist's that have the ID.
#[derive(Debug, Clone)]
struct Matched {
    rules_id: u64,
    rules: Arc<[u32]>,
    /// What the style was made of, if it is nothing else than this and the rules.
    of: Option<Inputs>,
}

/// The computed styles of an element.
#[derive(Debug, Clone)]
pub struct ElementStyles {
    /// The element's own style.
    pub primary: Arc<ComputedValues>,
    /// Styles of pseudo-elements that rules target.
    pub pseudos: BTreeMap<PseudoElement, Arc<ComputedValues>>,
    /// What need not be matched again (elements with the same rules share them). `None` when it
    /// depends on more than the element's place in the tree.
    matched: Option<Matched>,
}

impl PartialEq for ElementStyles {
    fn eq(&self, other: &Self) -> bool {
        self.primary == other.primary && self.pseudos == other.pseudos
    }
}

/// Computed styles of a tree, keyed by [`StyledElement::opaque_id`], with pending
/// invalidations.
#[derive(Debug, Clone, Default)]
pub struct StyleMap {
    styles: BTreeMap<u64, ElementStyles>,
    pending: BTreeMap<u64, RestyleHint>,
    full: bool,
    /// Elements restyled since [`StyleMap::take_restyled`], in restyle order, and whether
    /// the list is complete (it is not after a full restyle starting from nothing).
    restyled: Vec<u64>,
    /// Elements with children that `inherit` what is not inherited by itself.
    asked: BTreeSet<u64>,
}

impl StyleMap {
    /// An empty map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The styles of an element.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&ElementStyles> {
        self.styles.get(&id)
    }

    /// The primary style of an element.
    #[must_use]
    pub fn primary(&self, id: u64) -> Option<&Arc<ComputedValues>> {
        self.styles.get(&id).map(|s| &s.primary)
    }

    /// Whether the next restyle restyles every element (everything was invalidated).
    #[must_use]
    pub const fn restyles_everything(&self) -> bool {
        self.full
    }

    /// The elements restyled since the last call, in the order they were restyled.
    pub fn take_restyled(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.restyled)
    }

    /// Notes that each of `children` is to be styled again.
    fn note_children<E: StyledElement>(&mut self, children: &[E]) {
        for child in children {
            let entry = self.pending.entry(child.opaque_id()).or_default();
            *entry = entry.union(RestyleHint::SELF);
        }
    }

    /// The rules that match an element, if they are known and those of `rules_id`, and its style.
    fn matched_mut(
        &mut self,
        id: u64,
        rules_id: u64,
    ) -> Option<(&mut Matched, &Arc<ComputedValues>)> {
        let styles = self.styles.get_mut(&id)?;
        let matched = styles.matched.as_mut()?;
        (matched.rules_id == rules_id).then_some((matched, &styles.primary))
    }

    /// Records an invalidation for an element.
    pub fn invalidate(&mut self, id: u64, hint: RestyleHint) {
        if hint.intersects(RestyleHint::DOCUMENT.union(RestyleHint::HAS)) {
            self.full = true;
            return;
        }
        if hint.is_empty() {
            return;
        }
        let entry = self.pending.entry(id).or_default();
        *entry = entry.union(hint);
    }

    /// Forgets an element (after it is removed from the tree).
    pub fn remove(&mut self, id: u64) {
        self.styles.remove(&id);
        self.pending.remove(&id);
        self.asked.remove(&id);
    }

    /// How many styles and pending invalidations it holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.styles.len() + self.pending.len()
    }

    /// Whether it holds no style and no pending invalidation of an element.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.styles.is_empty() && self.pending.is_empty()
    }

    /// Forgets the elements `keep` says no to (those freed since they were styled).
    pub fn retain(&mut self, mut keep: impl FnMut(u64) -> bool) {
        self.styles.retain(|&id, _| keep(id));
        self.pending.retain(|&id, _| keep(id));
        self.asked.retain(|&id| keep(id));
    }

    /// Requests a full restyle.
    pub const fn invalidate_all(&mut self) {
        self.full = true;
    }

    /// Whether any invalidation is pending.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.full || !self.pending.is_empty()
    }
}

/// Counters from a restyle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RestyleStats {
    /// Elements whose rules were cascaded.
    pub cascaded: usize,
    /// Elements that reused a cached style with identical inputs.
    pub shared: usize,
    /// Elements that kept their style, with the custom properties that changed above them.
    pub carried: usize,
    /// Elements left untouched.
    pub skipped: usize,
}

/// Indexes stylesheets and computes styles.
pub struct Stylist {
    device: Device,
    quirks_mode: QuirksMode,
    sheets: Vec<Arc<Stylesheet>>,
    include_user_agent: bool,
    data: CascadeData,
    /// Author stylesheets of shadow trees, by shadow root opaque id.
    scoped_sheets: BTreeMap<u64, Vec<Arc<Stylesheet>>>,
    /// Cascade data of each shadow tree's stylesheets.
    scoped: BTreeMap<u64, Arc<CascadeData>>,
    /// What changes of the document can reach by the rules of shadow trees.
    shadows: Shadows,
    font_metrics: Option<Arc<dyn FontMetricsProvider + Send + Sync>>,
    /// What tells these rules from those of before, and of other stylists.
    rules_id: u64,
    /// What `data` is made of, unless other than the sheets changed since.
    collected: Option<Collected>,
}

/// The sheets that [`CascadeData`] was collected from, and how to go on with others.
#[derive(Default)]
struct Collected {
    /// In the order of the cascade.
    sheets: Vec<Arc<Stylesheet>>,
    /// The order that the first rule of each sheet has, or would have.
    starts: Vec<u32>,
    order: u32,
    anonymous_layers: u32,
}

impl Collected {
    /// The places in `sheets` of those that are not among these, when the rest is the same and
    /// what was collected of it, which is `data`, holds.
    fn places_of_others(
        &self,
        sheets: &[Arc<Stylesheet>],
        data: &CascadeData,
    ) -> Option<Vec<usize>> {
        let mut had = self.sheets.iter().peekable();
        let mut places = Vec::new();
        for (index, sheet) in sheets.iter().enumerate() {
            if had.next_if(|had| Arc::ptr_eq(had, sheet)).is_some() {
                continue;
            }
            if self.sheets.iter().any(|had| Arc::ptr_eq(had, sheet)) {
                return None;
            }
            places.push(index);
        }
        let is_last = |index: usize| places.len() - 1 - index == sheets.len() - 1 - places[index];
        (had.next().is_none()
            && (0..places.len())
                .all(|at| is_last(at) || can_come_before(&sheets[places[at]].rules, data)))
        .then_some(places)
    }

    /// The order that the first rule of each of `sheets` has when those at `places`, which were
    /// collected last with `starts`, up to `order`, are in their places; with the orders that the
    /// rules had for it: pairs of the order at which a sheet's began and now begins.
    fn placed(&self, places: &[usize], starts: &[u32], order: u32, len: usize) -> Placed {
        let ends = |starts: &[u32], order: u32| -> Vec<u32> {
            starts.iter().skip(1).copied().chain([order]).collect()
        };
        let first_new = starts.first().copied().unwrap_or(order);
        let mut had = self.starts.iter().zip(ends(&self.starts, first_new));
        let mut new = starts.iter().zip(ends(starts, order));
        let mut at = self.starts.first().copied().unwrap_or(first_new);
        let mut out = Placed::default();
        for index in 0..len {
            let is_new = places.binary_search(&index).is_ok();
            let Some((&start, end)) = (if is_new { new.next() } else { had.next() }) else {
                break;
            };
            out.starts.push(at);
            if end > start {
                out.moves.push((start, at));
            }
            at += end - start;
        }
        out.moves.sort_unstable();
        out
    }
}

/// See [`Collected::placed`].
#[derive(Default)]
struct Placed {
    starts: Vec<u32>,
    moves: Vec<(u32, u32)>,
}

/// What the rules of all shadow trees have in common, which is asked for beside the document's.
#[derive(Default)]
struct Shadows {
    invalidation: InvalidationMap,
    has_container_rules: bool,
    /// Whether there are rules with `:has()`.
    has_rules_beyond: bool,
}

fn next_rules_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl std::fmt::Debug for Stylist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stylist")
            .field("device", &self.device)
            .field("sheets", &self.sheets.len())
            .field("rules", &self.data.entries.len())
            .finish_non_exhaustive()
    }
}

impl Stylist {
    /// A stylist with the default HTML user-agent stylesheet.
    #[must_use]
    pub fn new(device: Device) -> Self {
        let mut stylist = Self {
            device,
            quirks_mode: QuirksMode::NoQuirks,
            sheets: Vec::new(),
            include_user_agent: true,
            data: CascadeData::default(),
            scoped_sheets: BTreeMap::new(),
            scoped: BTreeMap::new(),
            shadows: Shadows::default(),
            font_metrics: None,
            rules_id: 0,
            collected: None,
        };
        stylist.rebuild();
        stylist
    }

    /// A stylist without the user-agent stylesheet.
    #[must_use]
    pub fn without_user_agent_sheet(device: Device) -> Self {
        let mut stylist = Self::new(device);
        stylist.include_user_agent = false;
        stylist.collected = None;
        stylist.rebuild();
        stylist
    }

    /// The device.
    #[must_use]
    pub const fn device(&self) -> &Device {
        &self.device
    }

    /// Changes the device, re-evaluating media queries. Returns whether matched rules may
    /// have changed (the caller should then restyle everything).
    pub fn set_device(&mut self, device: Device) -> bool {
        if device == self.device {
            return false;
        }
        self.device = device;
        self.collected = None;
        self.rebuild();
        self.rebuild_scoped(|_| true);
        true
    }

    /// Sets the quirks mode.
    pub fn set_quirks_mode(&mut self, mode: QuirksMode) {
        if mode != self.quirks_mode {
            self.quirks_mode = mode;
            self.collected = None;
            self.rebuild();
            self.rebuild_scoped(|_| true);
        }
    }

    /// Sets the font metrics provider for font-relative units.
    pub fn set_font_metrics(
        &mut self,
        provider: Option<Arc<dyn FontMetricsProvider + Send + Sync>>,
    ) {
        self.font_metrics = provider;
        // (Styles made with the others are not to be kept.)
        self.rules_id = next_rules_id();
    }

    /// Adds a stylesheet (user or author, in document order).
    pub fn add_stylesheet(&mut self, sheet: Arc<Stylesheet>) {
        self.sheets.push(sheet);
        self.rebuild();
    }

    /// Replaces all non-user-agent stylesheets.
    pub fn set_stylesheets(&mut self, sheets: Vec<Arc<Stylesheet>>) {
        self.sheets = sheets;
        self.rebuild();
    }

    /// Replaces the author stylesheets of shadow trees: for each shadow root (by the opaque
    /// id its elements report as [`StyledElement::shadow_scope`]), its `<style>` and adopted
    /// sheets in order. They style only that tree, its host (`:host`) and elements slotted
    /// into it (`::slotted()`); its `::part()` rules reach into nested shadow trees.
    /// Returns whether they changed (the caller should then restyle everything).
    pub fn set_scoped_stylesheets(&mut self, sheets: BTreeMap<u64, Vec<Arc<Stylesheet>>>) -> bool {
        !self.replace_scoped_stylesheets(sheets).is_empty()
    }

    /// The shadow tree stylesheets ([`Stylist::set_scoped_stylesheets`]).
    #[must_use]
    pub const fn scoped_stylesheets(&self) -> &BTreeMap<u64, Vec<Arc<Stylesheet>>> {
        &self.scoped_sheets
    }

    /// The `@font-face` rules in effect.
    #[must_use]
    pub fn font_faces(&self) -> &[FontFaceRule] {
        &self.data.font_faces
    }

    /// The box of `page` from the `@page` rules of the sheets whose media match the device
    /// (see [`crate::page::resolve_page`] for the defaults).
    #[must_use]
    pub fn page_box(
        &self,
        page: &crate::page::PageContext<'_>,
        default_size: (f32, f32),
        default_margins: [f32; 4],
    ) -> crate::page::PageBox {
        crate::page::resolve_page(
            self.data.pages.iter().map(|rule| &**rule),
            page,
            default_size,
            default_margins,
        )
    }

    /// A `@keyframes` rule by name.
    #[must_use]
    pub fn keyframes(&self, name: &str) -> Option<&Arc<KeyframesRule>> {
        self.data.keyframes.get(name)
    }

    /// The number of indexed selectors.
    #[must_use]
    pub const fn rule_count(&self) -> usize {
        self.data.entries.len()
    }

    /// Collects the rules of all sheets. Those of before are kept where others only come.
    fn rebuild(&mut self) {
        let quirks = self.quirks_mode == QuirksMode::Quirks;
        let mut sheets = self.sheets.clone();
        sheets.sort_by_key(|sheet| sheet.origin);
        let is_among = |sheet: &Arc<Stylesheet>, among: &[Arc<Stylesheet>]| {
            among.iter().any(|other| Arc::ptr_eq(other, sheet))
        };
        let kept = self.collected.take().and_then(|before| {
            let places = before.places_of_others(&sheets, &self.data)?;
            Some((before, places))
        });
        let is_kept = kept.is_some();
        let mut data = if is_kept {
            std::mem::take(&mut self.data)
        } else {
            CascadeData::default()
        };
        let (before, places) =
            kept.unwrap_or_else(|| (Collected::default(), (0..sheets.len()).collect()));
        let mut collector = Collector {
            data: &mut data,
            is_brief: false,
            is_host: false,
            device: &self.device,
            quirks,
            order: before.order,
            began: before.order,
            anonymous_layers: before.anonymous_layers,
        };
        if self.include_user_agent && !is_kept {
            let ua = crate::ua::user_agent_stylesheet();
            collector.rules(&ua.rules, Origin::UserAgent, None, None);
        }
        let mut starts = Vec::with_capacity(sheets.len());
        for &index in &places {
            let sheet = &sheets[index];
            starts.push(collector.order);
            // A sheet that appears again later (the same parsed sheet, as hosts share them for
            // identical `<style>` text) contributes nothing at its earlier position: every rule
            // it has is repeated later with the same selector and declarations, so it always
            // loses to the later copy. Sheets that order cascade layers keep every position
            // (layer order follows first appearance).
            if is_among(sheet, &sheets[index + 1..]) && !declares_layers(&sheet.rules) {
                continue;
            }
            collector.is_host = sheet.origin == Origin::UserAgent;
            collector.rules(&sheet.rules, sheet.origin, None, None);
        }
        let (order, anonymous_layers) = (collector.order, collector.anonymous_layers);
        if !before.sheets.is_empty() {
            // Rules come where their sheets do, though they were collected later.
            let now = before.placed(&places, &starts, order, sheets.len());
            starts = now.starts;
            let moves = now.moves;
            if moves.iter().any(|(had, has)| had != has) {
                let rules = data.entries.iter_mut().map(|entry| &mut entry.order);
                let layers = data.layers.iter_mut().flat_map(|layer| &mut layer.named);
                for order in rules.chain(layers) {
                    let after = moves.partition_point(|&(start, _)| start <= *order);
                    if let Some(&(had, has)) = after.checked_sub(1).map(|index| &moves[index]) {
                        *order = *order - had + has;
                    }
                }
            }
        }
        data.finish_layers();
        self.collected = Some(Collected {
            sheets,
            starts,
            order,
            anonymous_layers,
        });
        self.data = data;
        // (Rules that are kept have their places still: what is known of them holds.)
        if !is_kept {
            self.rules_id = next_rules_id();
        }
    }

    /// Collects the rules of the shadow trees that `is_changed` says, and of those that have none
    /// yet. Trees with the same sheets share theirs.
    fn rebuild_scoped(&mut self, is_changed: impl Fn(u64) -> bool) {
        let mut before = std::mem::take(&mut self.scoped);
        let mut shared: BTreeMap<Vec<*const Stylesheet>, Arc<CascadeData>> = BTreeMap::new();
        self.shadows = Shadows::default();
        for (&scope, sheets) in &self.scoped_sheets {
            let key: Vec<_> = sheets.iter().map(Arc::as_ptr).collect();
            let known = shared.get(&key).cloned();
            let is_known = known.is_some();
            let tree = known
                .or_else(|| before.remove(&scope).filter(|_| !is_changed(scope)))
                .unwrap_or_else(|| Arc::new(self.scoped_data(sheets)));
            if !is_known {
                let shadows = &mut self.shadows;
                shadows.invalidation.merge(&tree.invalidation);
                shadows.has_container_rules |= tree.has_container_rules;
                shadows.has_rules_beyond |= tree.has_rules_beyond || !tree.has_rules.is_empty();
                shared.insert(key, Arc::clone(&tree));
            }
            self.scoped.insert(scope, tree);
        }
        self.rules_id = next_rules_id();
    }

    fn scoped_data(&self, sheets: &[Arc<Stylesheet>]) -> CascadeData {
        let mut data = CascadeData::default();
        let mut collector = Collector {
            data: &mut data,
            is_brief: false,
            is_host: false,
            device: &self.device,
            quirks: self.quirks_mode == QuirksMode::Quirks,
            order: 0,
            began: 0,
            anonymous_layers: 0,
        };
        for sheet in sheets {
            collector.rules(&sheet.rules, Origin::Author, None, None);
        }
        data.finish_layers();
        data
    }

    const fn has_container_rules(&self) -> bool {
        self.data.has_container_rules || self.shadows.has_container_rules
    }

    /// The hint that `get` finds in what is known of the document's rules and of shadow trees'.
    fn hint_of(&self, get: impl Fn(&InvalidationMap) -> Option<RestyleHint>) -> RestyleHint {
        [&self.data.invalidation, &self.shadows.invalidation]
            .into_iter()
            .filter_map(get)
            .fold(RestyleHint::NONE, RestyleHint::union)
    }

    /// The rules that a change of an element can make match others differently, below it or
    /// after it, which are added to `rules`. Whether these are all.
    pub fn rules_beyond(&self, change: Change<'_>, rules: &mut Vec<u32>) -> bool {
        let (document, shadows) = (&self.data.invalidation, &self.shadows.invalidation);
        let add = |rules: &mut Vec<u32>, get: &dyn Fn(&InvalidationMap) -> Option<&Dependents>| {
            if let Some(found) = get(document) {
                rules.extend_from_slice(&found.beyond);
            }
            !get(shadows).is_some_and(|found| found.hint.intersects(RestyleHint::BEYOND))
        };
        match change {
            Change::Class(old, new) => {
                let gone = old.iter().filter(|class| !new.contains(class));
                let came = new.iter().filter(|class| !old.contains(class));
                let mut is_all = add(rules, &|map| map.attributes.get("class"));
                for &class in gone.chain(came) {
                    is_all &= add(rules, &|map| map.classes.get(class));
                }
                is_all
            }
            Change::Id(id) => {
                add(rules, &|map| map.attributes.get("id")) & add(rules, &|map| map.ids.get(id))
            }
            Change::Attribute(name) => {
                let lower = name.to_ascii_lowercase();
                add(rules, &|map| map.attributes.get(lower.as_str()))
            }
            Change::State(changed) => {
                let is_it = |(state, hint, _): &&(ElementState, RestyleHint, u32)| {
                    state.intersects(changed) && hint.intersects(RestyleHint::BEYOND)
                };
                rules.extend(document.states.iter().filter(is_it).map(|found| found.2));
                !shadows.states.iter().any(|found| is_it(&found))
            }
            Change::Siblings => {
                rules.extend_from_slice(&document.structural_beyond);
                !shadows.deep_structural_any && shadows.deep_structural.is_empty()
            }
            Change::Emptied => {
                rules.extend_from_slice(&document.emptied_beyond);
                !shadows.emptied.intersects(RestyleHint::BEYOND)
            }
        }
    }

    /// What elements have to be like for these rules (of [`Self::rules_beyond`]) to be about
    /// them. `None` when any element can be.
    #[must_use]
    pub fn subjects(&self, rules: &[u32]) -> Option<Subjects> {
        let quirks = self.quirks_mode == QuirksMode::Quirks;
        let mut subjects = Subjects::default();
        for &rule in rules {
            let compounds = &self.data.entries[rule as usize].selector.compounds;
            let (subject, left) = compounds.split_first()?;
            if subjects.itself.add(&subject.simple, quirks) {
                continue;
            }
            let mut combinator = subject.combinator;
            let is_known = left.iter().enumerate().any(|(index, compound)| {
                let crossed = std::mem::replace(&mut combinator, compound.combinator);
                let names = match crossed {
                    Some(Combinator::Child) if index == 0 => &mut subjects.parent,
                    Some(Combinator::NextSibling) if index == 0 => &mut subjects.before,
                    // (Also when siblings are between: they are in the same.)
                    Some(Combinator::Child | Combinator::Descendant) => &mut subjects.around,
                    _ => return false,
                };
                names.add(&compound.simple, quirks)
            });
            if !is_known {
                return None;
            }
        }
        Some(subjects)
    }

    /// Notes for `subjects` what the element that changed had before `change`.
    pub fn note_lost(&self, subjects: &mut Subjects, change: Change<'_>) {
        add_lost(
            &mut subjects.lost,
            change,
            self.quirks_mode == QuirksMode::Quirks,
        );
    }

    /// Whether `element` is like that. The element that changed is the one that `is_changed`.
    pub fn is_subject<E: Element>(
        &self,
        element: &E,
        subjects: &Subjects,
        is_changed: &dyn Fn(&E) -> bool,
    ) -> bool {
        let quirks = self.quirks_mode == QuirksMode::Quirks;
        let is_like = |names: &Names, element: Option<E>| {
            element.is_some_and(|element| {
                names.are_of_quirks(&element, quirks)
                    || names.has_any_of(&subjects.lost) && is_changed(&element)
            })
        };
        subjects.itself.are_of_quirks(element, quirks)
            || !subjects.parent.is_empty() && is_like(&subjects.parent, element.parent_element())
            || !subjects.before.is_empty()
                && is_like(&subjects.before, element.prev_sibling_element())
            || !subjects.around.is_empty()
                && std::iter::successors(element.parent_element(), Element::parent_element)
                    .enumerate()
                    .any(|(level, around)| {
                        level == LEVELS_LOOKED_AT || is_like(&subjects.around, Some(around))
                    })
    }

    /// What is known of child list changes.
    fn structure(&self) -> Cow<'_, InvalidationMap> {
        if self.scoped.is_empty() {
            Cow::Borrowed(&self.data.invalidation)
        } else {
            Cow::Owned((self.data.invalidation).structure_with(&self.shadows.invalidation))
        }
    }

    /// The restyle hint for a class added to or removed from an element.
    #[must_use]
    pub fn hint_for_class(&self, class: &str) -> RestyleHint {
        self.hint_of(|map| map.classes.get(class).map(|found| found.hint))
    }

    /// The restyle hint for an id change.
    #[must_use]
    pub fn hint_for_id(&self, id: &str) -> RestyleHint {
        self.hint_of(|map| map.ids.get(id).map(|found| found.hint))
    }

    /// The restyle hint for an attribute change (`class` and `id` changes should also use the
    /// class and id hints).
    #[must_use]
    pub fn hint_for_attribute(&self, local_name: &str) -> RestyleHint {
        let lower = local_name.to_ascii_lowercase();
        let mut hint =
            self.hint_of(|map| map.attributes.get(lower.as_str()).map(|found| found.hint));
        if lower == "style" {
            hint = hint.union(RestyleHint::SELF);
        }
        hint
    }

    /// The restyle hint for a class list change from `old` to `new`.
    #[must_use]
    pub fn hint_for_class_change(&self, old: &[&str], new: &[&str]) -> RestyleHint {
        old.iter()
            .filter(|c| !new.contains(c))
            .chain(new.iter().filter(|c| !old.contains(c)))
            .fold(self.hint_for_attribute("class"), |hint, class| {
                hint.union(self.hint_for_class(class))
            })
    }

    /// The restyle hint for a state change (`changed` holds the flags that flipped).
    #[must_use]
    pub fn hint_for_state(&self, changed: ElementState) -> RestyleHint {
        let (document, shadows) = (&self.data.invalidation, &self.shadows.invalidation);
        (document.states.iter())
            .chain(&shadows.states)
            .filter(|(state, ..)| state.intersects(changed))
            .fold(RestyleHint::NONE, |hint, (_, h, _)| hint.union(*h))
    }

    /// The restyle hint for the parent of a child list change (insertion or removal).
    #[must_use]
    pub fn hint_for_children_changed(&self) -> RestyleHint {
        self.structure().children_changed(None)
    }

    /// The hint for the parent of a child list change whose element children (after the
    /// change) have these ASCII-lowercase local names: narrower than
    /// [`Stylist::hint_for_children_changed`] when sibling-dependent rules reach the
    /// descendants of children of other types only.
    #[must_use]
    pub fn hint_for_children_changed_among(&self, children: &[&str]) -> RestyleHint {
        self.structure().children_changed(Some(children))
    }

    /// The precise invalidation for a child list change of a parent whose element children
    /// (after the change) have these ASCII-lowercase local names: the hint for the parent
    /// itself, which siblings of each inserted or removed child selectors may now match
    /// differently, and the hint those siblings restyle with. `None` when selectors reach
    /// beyond siblings (`:has()`): use [`Stylist::hint_for_children_changed_among`].
    #[must_use]
    pub fn children_changed_reach(
        &self,
        children: &[&str],
    ) -> Option<(RestyleHint, SiblingReach, RestyleHint)> {
        self.structure().children_changed_reach(children)
    }

    /// The restyle hint for an element that got its first child or lost its last, which
    /// [`Self::children_changed_reach`] leaves out.
    #[must_use]
    pub const fn hint_for_emptied(&self) -> RestyleHint {
        (self.data.invalidation.emptied).union(self.shadows.invalidation.emptied)
    }

    /// Whether [`Self::children_changed_reach`] reads the children's names (when not, any
    /// names, none included, give the same answer).
    #[must_use]
    pub fn children_changed_reads_names(&self) -> bool {
        self.structure().needs_child_names()
    }

    fn matched_entries<E: StyledElement>(
        &self,
        element: &E,
        map: &RuleMap,
        context: &MatchingContext<'_, E>,
        containers: &dyn Fn(&RuleEntry) -> bool,
    ) -> Vec<u32> {
        self.matched_in(&self.data, element, map, context, containers)
    }

    fn matched_in<E: StyledElement>(
        &self,
        data: &CascadeData,
        element: &E,
        map: &RuleMap,
        context: &MatchingContext<'_, E>,
        containers: &dyn Fn(&RuleEntry) -> bool,
    ) -> Vec<u32> {
        let quirks = self.quirks_mode == QuirksMode::Quirks;
        let mut candidates = Vec::new();
        map.candidates(element, quirks, &mut candidates);
        Self::matching(data, element, candidates, context, containers)
    }

    /// Those of the `candidates` that match, in their order.
    fn matching<E: StyledElement>(
        data: &CascadeData,
        element: &E,
        mut candidates: Vec<u32>,
        context: &MatchingContext<'_, E>,
        containers: &dyn Fn(&RuleEntry) -> bool,
    ) -> Vec<u32> {
        candidates.retain(|&index| {
            let entry = &data.entries[index as usize];
            matches_selector(&entry.selector, element, context)
                && (entry.containers.is_none() || containers(entry))
        });
        candidates.sort_unstable_by_key(|&index| data.entries[index as usize].order);
        candidates.dedup();
        candidates
    }

    fn applicable(
        &self,
        matched: &[u32],
        with_host: bool,
        style_attribute: Option<&Arc<PropertyDeclarationBlock>>,
        hints: Option<&Arc<PropertyDeclarationBlock>>,
    ) -> Vec<ApplicableDeclaration> {
        let entries: Vec<(&RuleEntry, u32)> = matched
            .iter()
            .map(|&index| (&self.data.entries[index as usize], CONTEXT_OWN))
            .filter(|(entry, _)| with_host || !entry.is_host)
            .collect();
        Self::applicable_entries(&entries, style_attribute, hints)
    }

    fn applicable_entries(
        matched: &[(&RuleEntry, u32)],
        style_attribute: Option<&Arc<PropertyDeclarationBlock>>,
        hints: Option<&Arc<PropertyDeclarationBlock>>,
    ) -> Vec<ApplicableDeclaration> {
        let mut out = Vec::with_capacity(matched.len() * 2 + 4);
        let mut push = |block: &Arc<PropertyDeclarationBlock>,
                        origin,
                        position,
                        specificity,
                        order,
                        context| {
            for important in [false, true] {
                let present = if important {
                    block.has_important()
                } else {
                    block.has_normal()
                };
                if present {
                    out.push(ApplicableDeclaration {
                        block: block.clone(),
                        important,
                        origin,
                        rank: with_context(
                            cascade_rank(origin, important, position),
                            important,
                            context,
                        ),
                        specificity,
                        order,
                    });
                }
            }
        };
        if let Some(hints) = hints {
            push(
                hints,
                Origin::Author,
                LayerPosition::PresentationalHint,
                0,
                0,
                CONTEXT_OWN,
            );
        }
        for &(entry, context) in matched {
            push(
                &entry.declarations,
                entry.origin,
                entry.layer,
                entry.specificity,
                entry.order,
                context,
            );
        }
        if let Some(style) = style_attribute {
            push(
                style,
                Origin::Author,
                LayerPosition::StyleAttribute,
                0,
                u32::MAX,
                CONTEXT_OWN,
            );
        }
        out.sort_by_key(ApplicableDeclaration::sort_key);
        out
    }

    /// The value of a custom property, as CSS text, of an element with `style`: that of its
    /// registration where the element has none.
    #[must_use]
    pub fn custom_property(&self, style: &ComputedValues, name: &str) -> Option<String> {
        style.custom_property(name).or_else(|| {
            let rule = self.data.registered.get(name)?;
            Some(rule.initial_value.as_ref()?.to_css())
        })
    }

    fn inputs<'a>(
        &'a self,
        parent: Option<&'a ComputedValues>,
        root: Option<&'a ComputedValues>,
        is_root: bool,
        is_pseudo: bool,
        container: Option<ContainerSize>,
    ) -> CascadeInputs<'a> {
        CascadeInputs {
            device: &self.device,
            parent,
            root,
            is_root,
            is_pseudo,
            font_metrics: self
                .font_metrics
                .as_deref()
                .map(|p| p as &dyn FontMetricsProvider),
            container,
            registered: &self.data.registered,
        }
    }

    /// Computes one element's style without a tree traversal (no bloom filter, no container
    /// queries). `parent` is the parent's style and `root` the root element's.
    #[must_use]
    pub fn compute_style<E: StyledElement>(
        &self,
        element: &E,
        parent: Option<&ComputedValues>,
        root: Option<&ComputedValues>,
    ) -> ComputedValues {
        let context = MatchingContext::new(self.quirks_mode);
        let matched = self.matched_entries(element, &self.data.rules, &context, &|_| false);
        let style = element.style_attribute();
        let hints = element.presentational_hints();
        let declarations = self.applicable(&matched, true, style.as_ref(), hints.as_ref());
        let is_root = element.is_root();
        cascade(
            &declarations,
            &self.inputs(parent, root, is_root, false, None),
        )
    }

    /// Computes the style of a pseudo-element given its originating element's style, or
    /// `None` when no rule targets it (or `::before` / `::after` generate no content).
    #[must_use]
    pub fn compute_pseudo_style<E: StyledElement>(
        &self,
        element: &E,
        pseudo: &PseudoElement,
        element_style: &ComputedValues,
        root: Option<&ComputedValues>,
    ) -> Option<ComputedValues> {
        let map = self.data.pseudo_rules.get(pseudo)?;
        let context = MatchingContext::new(self.quirks_mode);
        let matched = self.matched_entries(element, map, &context, &|_| false);
        self.pseudo_from_matched(pseudo, &matched, element_style, root)
    }

    fn pseudo_from_matched(
        &self,
        pseudo: &PseudoElement,
        matched: &[u32],
        element_style: &ComputedValues,
        root: Option<&ComputedValues>,
    ) -> Option<ComputedValues> {
        if matched.is_empty() {
            return None;
        }
        let entries: Vec<(&RuleEntry, u32)> = matched
            .iter()
            .map(|&index| (&self.data.entries[index as usize], CONTEXT_OWN))
            .collect();
        self.pseudo_from_entries(pseudo, &entries, element_style, root)
    }

    fn pseudo_from_entries(
        &self,
        pseudo: &PseudoElement,
        matched: &[(&RuleEntry, u32)],
        element_style: &ComputedValues,
        root: Option<&ComputedValues>,
    ) -> Option<ComputedValues> {
        if matched.is_empty() {
            return None;
        }
        let declarations = Self::applicable_entries(matched, None, None);
        let style = cascade(
            &declarations,
            &self.inputs(Some(element_style), root, false, true, None),
        );
        if matches!(
            pseudo,
            PseudoElement::Before | PseudoElement::After | PseudoElement::Marker
        ) && matches!(style.reset.content, Content::None)
        {
            return None;
        }
        if matches!(pseudo, PseudoElement::Before | PseudoElement::After)
            && matches!(style.reset.content, Content::Normal)
        {
            return None;
        }
        Some(style)
    }

    /// Styles (or restyles) the tree under `root`, honouring pending invalidations in `map`
    /// and sharing styles between elements with identical inputs.
    pub fn restyle<E: StyledElement>(
        &self,
        root: &E,
        map: &mut StyleMap,
        containers: &dyn ContainerSizes<E>,
    ) -> RestyleStats {
        self.restyle_tree(root, map, containers, None, None).0
    }

    /// Styles as [`Self::restyle`] does, but without the user-agent sheets that the host added
    /// and without pseudo-elements: what pages are told of their styles.
    ///
    /// `styled` has the styles with these sheets, up to date. The rules that matched its
    /// elements are not matched again.
    pub fn restyle_without_host<E: StyledElement>(
        &self,
        root: &E,
        map: &mut StyleMap,
        styled: &StyleMap,
        containers: &dyn ContainerSizes<E>,
    ) -> RestyleStats {
        self.restyle_tree(root, map, containers, Some(styled), None)
            .0
    }

    /// The rules in `styles` that matched, when they are still those there are.
    fn known_rules(&self, styles: Option<&ElementStyles>) -> Option<Arc<[u32]>> {
        let matched = styles?.matched.as_ref()?;
        (matched.rules_id == self.rules_id).then(|| Arc::clone(&matched.rules))
    }

    /// Styles the tree of `root`, and returns the parts of it that `split` left for others.
    fn restyle_tree<E: StyledElement>(
        &self,
        root: &E,
        map: &mut StyleMap,
        containers: &dyn ContainerSizes<E>,
        with_host: Option<&StyleMap>,
        mut split: Option<Split<E>>,
    ) -> (RestyleStats, Option<Split<E>>) {
        map.restyled.clear();
        let full = std::mem::take(&mut map.full);
        let mut bloom = BloomFilter::new();
        // Seed the bloom filter with the root's ancestors.
        let mut ancestors = Vec::new();
        let mut current = root.parent_element();
        while let Some(element) = current {
            current = element.parent_element();
            ancestors.push(element);
        }
        for ancestor in ancestors.iter().rev() {
            push_hashes(&mut bloom, ancestor, true);
        }
        let root_parent = root.parent_element().map(|parent| parent.opaque_id());
        let forced = if full { Forced::Rules } else { Forced::No };
        let stack = vec![Frame::Enter(root.clone(), forced, root_parent, 0)];
        let walk = Walk {
            containers,
            with_host,
            full,
            root_id: top_of(root),
        };
        let stats = self.walk(
            &walk,
            stack,
            &mut bloom,
            map,
            &mut Kept::default(),
            split.as_mut(),
        );
        (stats, split)
    }

    #[allow(clippy::too_many_lines)]
    // One traversal loop: matching, sharing, pseudo-elements and propagation share state.
    fn walk<E: StyledElement>(
        &self,
        walk: &Walk<'_, E>,
        mut stack: Vec<Frame<E>>,
        bloom: &mut BloomFilter,
        map: &mut StyleMap,
        kept: &mut Kept,
        mut split: Option<&mut Split<E>>,
    ) -> RestyleStats {
        let Walk {
            containers,
            with_host,
            full,
            root_id,
        } = *walk;
        let Kept {
            memo,
            cache,
            differences,
            lists,
            pseudo_cache,
        } = kept;
        let memo = &*memo;
        let mut stats = RestyleStats::default();
        // (The root is styled first: asked when it is.)
        let roots_alike = std::cell::OnceCell::new();
        while let Some(frame) = stack.pop() {
            let (element, forced, parent, at) = match frame {
                Frame::Exit(element) => {
                    push_hashes(bloom, &element, false);
                    continue;
                }
                Frame::Enter(element, forced, parent, at) => (element, forced, parent, at),
            };
            let id = element.opaque_id();
            let hint = map.pending.remove(&id).unwrap_or_default();
            if forced == Forced::No
                && hint.is_empty()
                && map.styles.contains_key(&id)
                && !element.subtree_needs_restyle()
            {
                // Nothing changed here or below.
                stats.skipped += 1;
                continue;
            }
            if hint.intersects(RestyleHint::LATER_SIBLINGS) {
                let mut sibling = element.next_sibling_element();
                while let Some(next) = sibling {
                    let entry = map.pending.entry(next.opaque_id()).or_default();
                    *entry = entry.union(RestyleHint::SELF.union(RestyleHint::DESCENDANTS));
                    sibling = next.next_sibling_element();
                }
            }
            let parent_style = parent
                .and_then(|p| map.styles.get(&p))
                .map(|s| s.primary.clone());
            let root_style = if id == root_id {
                None
            } else {
                map.styles.get(&root_id).map(|s| s.primary.clone())
            };
            let needs = forced != Forced::No
                || hint.intersects(RestyleHint::SELF.union(RestyleHint::STYLE))
                || !map.styles.contains_key(&id);
            let mut children_forced = if hint.intersects(RestyleHint::DESCENDANTS) {
                Forced::Rules
            } else if forced == Forced::Parent {
                // (Decided below.)
                Forced::No
            } else {
                forced
            };
            if needs {
                let old = map.styles.get(&id).map(|s| s.primary.clone());
                let asked_containers = Cell::new(false);
                let container_check = |entry: &RuleEntry| {
                    asked_containers.set(true);
                    self.container_rules_match(entry, &element, map, containers)
                };
                let style_attribute = element.style_attribute();
                let hints = element.presentational_hints();
                let is_root = parent.is_none();
                let context =
                    MatchingContext::with_bloom(self.quirks_mode, bloom).remembering(memo);
                if let Some(shadow) = self.shadow_inputs(&element) {
                    // Shadow trees, hosts with `:host` rules, slotted elements and parts:
                    // rules come from several trees, so these styles are not shared.
                    stats.cascaded += 1;
                    let mut entries =
                        self.shadow_entries(&element, &shadow, &context, &container_check);
                    if with_host.is_some() {
                        entries.retain(|(entry, _)| !entry.is_host);
                    }
                    let declarations = Self::applicable_entries(
                        &entries,
                        style_attribute.as_ref(),
                        hints.as_ref(),
                    );
                    let container = Self::nearest_container_size(&element, map, containers);
                    let primary = Arc::new(cascade(
                        &declarations,
                        &self.inputs(
                            parent_style.as_deref(),
                            root_style.as_deref(),
                            is_root,
                            false,
                            container,
                        ),
                    ));
                    let pseudos = if with_host.is_some() {
                        BTreeMap::new()
                    } else {
                        self.shadow_pseudos(
                            &element,
                            &shadow,
                            &context,
                            &primary,
                            root_style.as_deref(),
                        )
                    };
                    let primary = if full {
                        primary
                    } else {
                        same_or_other(map.styles.get(&id), primary, &pseudos)
                    };
                    let is_same = |old: &Arc<ComputedValues>| {
                        !hands_down_differently(old, &primary, map.asked.contains(&id))
                    };
                    if !old.as_ref().is_some_and(is_same) {
                        children_forced = children_forced.max(Forced::Parent);
                    }
                    if primary.inherits_reset {
                        map.asked.extend(parent);
                    }
                    let styles = ElementStyles {
                        primary,
                        pseudos,
                        matched: None,
                    };
                    map.styles.insert(id, styles);
                    map.restyled.push(id);
                    stack.push(Frame::Exit(element.clone()));
                    push_hashes(bloom, &element, true);
                    let mut children = Vec::new();
                    element.style_children(&mut children);
                    if hint.intersects(RestyleHint::CHILDREN) {
                        map.note_children(&children);
                    }
                    let below = Below {
                        children,
                        forced: children_forced,
                        parent: id,
                        at,
                    };
                    below.enter(&mut stack, split.as_deref_mut(), bloom, map);
                    continue;
                }
                let known = with_host.map_or_else(
                    || {
                        let is_same =
                            forced != Forced::Rules && !hint.intersects(RestyleHint::SELF);
                        let styles = map.styles.get(&id).filter(|_| is_same);
                        self.known_rules(styles)
                    },
                    |with_host| self.known_rules(with_host.styles.get(&id)),
                );
                let is_known = known.is_some();
                let matched = known.unwrap_or_else(|| {
                    let rules = &self.data.rules;
                    let found = self.matched_entries(&element, rules, &context, &container_check);
                    lists.get(found.as_slice()).cloned().unwrap_or_else(|| {
                        let list: Arc<[u32]> = found.into();
                        lists.insert(Arc::clone(&list));
                        list
                    })
                });
                let key: SharingKey = (
                    parent_style.as_ref().map_or(0, |p| Arc::as_ptr(p) as usize),
                    matched.as_ptr() as usize,
                    style_attribute
                        .as_ref()
                        .map_or(0, |s| Arc::as_ptr(s) as usize),
                    hints.as_ref().map_or(0, |s| Arc::as_ptr(s) as usize),
                    is_root,
                );
                let has_sized_containers = containers.any() && self.has_container_rules();
                // (Which container rules hold is in the key, but not the size of the container
                // that lengths may be relative to.)
                let of = (!has_sized_containers).then(|| Inputs {
                    parent: parent_style.clone(),
                    root: root_style.clone(),
                    style_attribute: style_attribute.clone(),
                    hints: hints.clone(),
                });
                let cached = of.as_ref().and_then(|of| {
                    let cached = cache.get(&key).map(|(style, ..)| style.clone());
                    // The same rules and the same styles above give the same style. (What is
                    // below sees that it is the same one.) Not when all is styled again: then what
                    // rules say can mean something else.
                    cached.or_else(|| {
                        if full {
                            return None;
                        }
                        let styles = map.styles.get(&id)?;
                        let before = styles.matched.as_ref()?;
                        let is_same = before.rules_id == self.rules_id
                            && before.rules == matched
                            && before.of.as_ref()?.is(of);
                        is_same.then(|| Arc::clone(&styles.primary))
                    })
                });
                // Where the host's rules say nothing, neither here nor above, the style with
                // them is the one without them.
                let with_the_host = with_host.filter(|_| cached.is_none()).and_then(|styled| {
                    let above = |id: Option<u64>| {
                        id.and_then(|id| styled.styles.get(&id)).map(|s| &s.primary)
                    };
                    let is_same = is_known
                        && !has_sized_containers
                        && is_one(parent_style.as_ref(), above(parent))
                        && (is_root
                            || *roots_alike.get_or_init(|| {
                                has_font_of(root_style.as_ref(), above(Some(root_id)))
                            }))
                        && !matched
                            .iter()
                            .any(|&index| self.data.entries[index as usize].is_host);
                    is_same.then(|| above(Some(id)).cloned()).flatten()
                });
                let carried = (!full && cached.is_none() && with_the_host.is_none())
                    .then(|| {
                        let inputs = of.as_ref()?;
                        let with_host = with_host.is_none();
                        let had = map.styles.get(&id)?;
                        self.carried(had, &matched, with_host, inputs, differences)
                    })
                    .flatten();
                let mut primary = if let Some(style) = cached.or(with_the_host) {
                    stats.shared += 1;
                    style
                } else if let Some(style) = carried {
                    stats.carried += 1;
                    let style = Arc::new(style);
                    if let Some(of) = of.clone().filter(|_| cache.len() < SHARING_CACHE_LIMIT) {
                        cache.insert(key, (style.clone(), of, Arc::clone(&matched)));
                    }
                    style
                } else {
                    stats.cascaded += 1;
                    let declarations = self.applicable(
                        &matched,
                        with_host.is_none(),
                        style_attribute.as_ref(),
                        hints.as_ref(),
                    );
                    let container = Self::nearest_container_size(&element, map, containers);
                    let mut style = cascade(
                        &declarations,
                        &self.inputs(
                            parent_style.as_deref(),
                            root_style.as_deref(),
                            is_root,
                            false,
                            container,
                        ),
                    );
                    if let Some(had) = old.as_ref().filter(|_| !full) {
                        share_parts(&mut style, had);
                    }
                    let style = Arc::new(style);
                    if let Some(of) = of.clone().filter(|_| cache.len() < SHARING_CACHE_LIMIT) {
                        cache.insert(key, (style.clone(), of, Arc::clone(&matched)));
                    }
                    style
                };
                let mut pseudos = BTreeMap::new();
                let mut candidates = Vec::new();
                if with_host.is_none() {
                    let quirks = self.quirks_mode == QuirksMode::Quirks;
                    let rules = &self.data.any_pseudo_rules;
                    rules.candidates(&element, quirks, &mut candidates);
                }
                let pseudo_kinds = (!candidates.is_empty()).then(|| self.data.pseudo_rules.keys());
                for pseudo in pseudo_kinds.into_iter().flatten() {
                    let entry = |index: &u32| &self.data.entries[*index as usize];
                    let its = |index: &&u32| {
                        entry(index).selector.pseudo_element.as_ref() == Some(pseudo)
                    };
                    // `::before` / `::after` without a `content` declaration compute to
                    // `content: normal` and generate nothing: skip their cascade.
                    let has_content = |rules: &[u32]| {
                        !matches!(pseudo, PseudoElement::Before | PseudoElement::After)
                            || rules.iter().any(|index| entry(index).sets_content())
                    };
                    let among: Vec<u32> = candidates.iter().filter(its).copied().collect();
                    if among.is_empty()
                        || !has_content(&among)
                        || !pseudo_applies(pseudo, &element, &primary)
                    {
                        continue;
                    }
                    let matched = Self::matching(&self.data, &element, among, &context, &|_| true);
                    if !has_content(&matched) {
                        continue;
                    }
                    let pseudo_key = (pseudo.clone(), Arc::as_ptr(&primary) as usize, matched);
                    let style = if let Some((cached, _)) = pseudo_cache.get(&pseudo_key) {
                        cached.clone()
                    } else {
                        let style = self
                            .pseudo_from_matched(
                                pseudo,
                                &pseudo_key.2,
                                &primary,
                                root_style.as_deref(),
                            )
                            .map(Arc::new);
                        if pseudo_cache.len() < SHARING_CACHE_LIMIT {
                            pseudo_cache.insert(pseudo_key, (style.clone(), primary.clone()));
                        }
                        style
                    };
                    if let Some(style) = style {
                        pseudos.insert(pseudo.clone(), style);
                    }
                }
                if !full {
                    primary = same_or_other(map.styles.get(&id), primary, &pseudos);
                }
                if let Some(styled) = with_host.and_then(|styled| styled.primary(id))
                    && are_equal(styled, &primary)
                {
                    // (What is in it can have the same styles, then.)
                    primary = Arc::clone(styled);
                }
                // Children must recompute when anything they inherit changed.
                // (Not asked when they do already: large maps may have to be compared.)
                let is_same = |old: &Arc<ComputedValues>| {
                    !hands_down_differently(old, &primary, map.asked.contains(&id))
                };
                if children_forced == Forced::No && !old.as_ref().is_some_and(is_same) {
                    children_forced = Forced::Parent;
                }
                if children_forced < Forced::Above
                    && old.as_ref().is_none_or(|old| {
                        let (old_text, text) = (&old.inherited, &primary.inherited);
                        old.reset.container_type != primary.reset.container_type
                            || self.has_container_rules()
                                && (old.reset.container_name != primary.reset.container_name
                                    || old.custom != primary.custom)
                            // Units everywhere depend on the root's font (`rem`, `rlh`).
                            || id == root_id
                                && !Arc::ptr_eq(old_text, text)
                                && (old_text.font_size.to_bits() != text.font_size.to_bits()
                                    || old_text.line_height != text.line_height
                                    || old_text.font_family != text.font_family)
                    })
                {
                    children_forced = Forced::Above;
                }
                if primary.inherits_reset {
                    map.asked.extend(parent);
                }
                let matched = (!asked_containers.get()).then_some(Matched {
                    rules_id: self.rules_id,
                    rules: matched,
                    of,
                });
                let styles = ElementStyles {
                    primary,
                    pseudos,
                    matched,
                };
                map.styles.insert(id, styles);
                map.restyled.push(id);
            } else {
                stats.skipped += 1;
            }
            stack.push(Frame::Exit(element.clone()));
            push_hashes(bloom, &element, true);
            let mut children = Vec::new();
            // Children nothing forces: only those that may need it.
            let dirty_only = children_forced == Forced::No
                && !hint.intersects(RestyleHint::CHILDREN)
                && element.dirty_style_children(&mut children);
            if !dirty_only {
                children.clear();
                element.style_children(&mut children);
            }
            if hint.intersects(RestyleHint::CHILDREN) {
                map.note_children(&children);
            }
            let below = Below {
                children,
                forced: children_forced,
                parent: id,
                at,
            };
            below.enter(&mut stack, split.as_deref_mut(), bloom, map);
        }
        stats
    }

    /// Where an element's rules come from when shadow trees are involved: its own shadow
    /// tree, its own shadow root's `:host` rules, its slot's tree's `::slotted()` rules, its
    /// host's tree's `::part()` rules. `None` for the common case of a document element none
    /// of these reach.
    fn shadow_inputs<E: StyledElement>(&self, element: &E) -> Option<ShadowInputs<'_>> {
        let scope = element.shadow_scope();
        let tree = scope.and_then(|scope| self.scoped.get(&scope).map(Arc::as_ref));
        let host = element
            .own_shadow_scope()
            .and_then(|scope| self.scoped.get(&scope).map(Arc::as_ref))
            .filter(|data| !data.host_rules.is_empty());
        let slotted = element
            .assigned_slot()
            .and_then(|slot| slot.shadow_scope())
            .and_then(|scope| self.scoped.get(&scope).map(Arc::as_ref))
            .filter(|data| !data.slotted_rules.is_empty());
        let parts = scope
            .and_then(|_| element.containing_shadow_host())
            .and_then(|host| {
                host.shadow_scope().map_or(Some(&self.data), |outer| {
                    self.scoped.get(&outer).map(Arc::as_ref)
                })
            })
            .filter(|data| !data.part_rules.is_empty());
        (scope.is_some() || host.is_some() || slotted.is_some() || parts.is_some()).then_some(
            ShadowInputs {
                in_shadow: scope.is_some(),
                tree,
                host,
                slotted,
                parts,
            },
        )
    }

    /// The rules matching an element with shadow inputs, each with its tree context.
    fn shadow_entries<'a, E: StyledElement>(
        &'a self,
        element: &E,
        shadow: &ShadowInputs<'a>,
        context: &MatchingContext<'_, E>,
        containers: &dyn Fn(&RuleEntry) -> bool,
    ) -> Vec<(&'a RuleEntry, u32)> {
        let mut out = Vec::new();
        // User-agent and user rules reach every tree; document author rules only the
        // document tree.
        for index in self.matched_in(&self.data, element, &self.data.rules, context, containers) {
            let entry = &self.data.entries[index as usize];
            if !shadow.in_shadow || entry.origin != Origin::Author {
                out.push((entry, CONTEXT_OWN));
            }
        }
        if let Some(tree) = shadow.tree {
            for index in self.matched_in(tree, element, &tree.rules, context, containers) {
                out.push((&tree.entries[index as usize], CONTEXT_OWN));
            }
        }
        let mut add = |data: &'a CascadeData, rules: &[u32], target: &E, tree_context: u32| {
            for &index in rules {
                let entry = &data.entries[index as usize];
                if matches_selector(&entry.selector, target, context) {
                    out.push((entry, tree_context));
                }
            }
        };
        if let Some(host) = shadow.host {
            add(
                host,
                &host.host_rules,
                &element.with_featureless(true),
                CONTEXT_INNER,
            );
        }
        if let Some(slotted) = shadow.slotted {
            add(slotted, &slotted.slotted_rules, element, CONTEXT_INNER);
        }
        if let Some(parts) = shadow.parts {
            add(parts, &parts.part_rules, element, CONTEXT_OUTER);
        }
        out
    }

    /// Pseudo-element styles of an element with shadow inputs: user-agent and user rules,
    /// and author rules from its own tree.
    fn shadow_pseudos<E: StyledElement>(
        &self,
        element: &E,
        shadow: &ShadowInputs<'_>,
        context: &MatchingContext<'_, E>,
        primary: &Arc<ComputedValues>,
        root: Option<&ComputedValues>,
    ) -> BTreeMap<PseudoElement, Arc<ComputedValues>> {
        let mut pseudos = BTreeMap::new();
        let author: Option<&CascadeData> = if shadow.in_shadow {
            shadow.tree
        } else {
            Some(&self.data)
        };
        let mut kinds: Vec<&PseudoElement> = self.data.pseudo_rules.keys().collect();
        if let Some(tree) = shadow.tree {
            kinds.extend(tree.pseudo_rules.keys());
        }
        kinds.sort();
        kinds.dedup();
        for pseudo in kinds {
            if !pseudo_applies(pseudo, element, primary) {
                continue;
            }
            let mut entries: Vec<(&RuleEntry, u32)> = Vec::new();
            if let Some(map) = self.data.pseudo_rules.get(pseudo) {
                for index in self.matched_in(&self.data, element, map, context, &|_| true) {
                    let entry = &self.data.entries[index as usize];
                    if entry.origin != Origin::Author || !shadow.in_shadow {
                        entries.push((entry, CONTEXT_OWN));
                    }
                }
            }
            if shadow.in_shadow
                && let Some(tree) = author
                && let Some(map) = tree.pseudo_rules.get(pseudo)
            {
                for index in self.matched_in(tree, element, map, context, &|_| true) {
                    entries.push((&tree.entries[index as usize], CONTEXT_OWN));
                }
            }
            if matches!(pseudo, PseudoElement::Before | PseudoElement::After)
                && !entries.iter().any(|(entry, _)| entry.sets_content())
            {
                continue;
            }
            entries.sort_by_key(|(entry, _)| entry.order);
            if let Some(style) = self.pseudo_from_entries(pseudo, &entries, primary, root) {
                pseudos.insert(pseudo.clone(), Arc::new(style));
            }
        }
        pseudos
    }

    fn nearest_container_size<E: StyledElement>(
        element: &E,
        map: &StyleMap,
        containers: &dyn ContainerSizes<E>,
    ) -> Option<ContainerSize> {
        let mut current = containers.any().then(|| element.parent_element()).flatten();
        while let Some(ancestor) = current {
            if let Some(styles) = map.styles.get(&ancestor.opaque_id())
                && styles.primary.reset.container_type != ContainerType::Normal
            {
                return containers.container_size(&ancestor);
            }
            current = ancestor.parent_element();
        }
        None
    }

    fn container_rules_match<E: StyledElement>(
        &self,
        entry: &RuleEntry,
        element: &E,
        map: &StyleMap,
        containers: &dyn ContainerSizes<E>,
    ) -> bool {
        let Some(conditions) = &entry.containers else {
            return true;
        };
        conditions.iter().all(|(name, condition)| {
            let mut current = element.parent_element();
            while let Some(ancestor) = current {
                if let Some(styles) = map.styles.get(&ancestor.opaque_id()) {
                    let style = &styles.primary;
                    let kind = style.reset.container_type;
                    let named = name
                        .as_ref()
                        .is_none_or(|name| style.reset.container_name.0.iter().any(|n| n == name));
                    if kind != ContainerType::Normal && named {
                        let size = containers.container_size(&ancestor);
                        let container = QueryContainer {
                            width: size.and_then(|s| s.width),
                            height: if kind == ContainerType::Size {
                                size.and_then(|s| s.height)
                            } else {
                                None
                            },
                            vertical: style.inherited.writing_mode.is_vertical(),
                        };
                        let context = self.device.media_length_context();
                        let custom = |n: &str| style.custom_property(n);
                        return evaluate_container(condition, &container, &context, &custom)
                            == Kleene::True;
                    }
                }
                current = ancestor.parent_element();
            }
            false
        })
    }
}

/// Whether `rules`, collected after those that are in `data`, can come before some of them: of
/// what has a name and is not a layer, the last one counts.
fn can_come_before(rules: &[CssRule], data: &CascadeData) -> bool {
    rules.iter().all(|rule| match rule {
        CssRule::Style(style) => can_come_before(&style.rules, data),
        CssRule::Media(_, rules)
        | CssRule::Supports(_, rules)
        | CssRule::Container(_, _, rules)
        | CssRule::LayerBlock(_, rules) => can_come_before(rules, data),
        CssRule::LayerStatement(_) | CssRule::StartingStyle(_) => true,
        CssRule::Property(property) => {
            (data.registered.get(&property.name)).is_none_or(|other| other == property)
        }
        CssRule::Keyframes(keyframes) => {
            (data.keyframes.get(&keyframes.name)).is_none_or(|other| other == keyframes)
        }
        CssRule::FontFace(face) => {
            !(data.font_faces.iter()).any(|other| other.family == face.family)
        }
        _ => false,
    })
}

/// Whether rules (or rules they nest or import) name cascade layers.
fn declares_layers(rules: &[CssRule]) -> bool {
    rules.iter().any(|rule| match rule {
        CssRule::LayerBlock(..) | CssRule::LayerStatement(_) => true,
        CssRule::Import(import) => {
            import.layer.is_some()
                || import
                    .stylesheet
                    .as_ref()
                    .is_some_and(|sheet| declares_layers(&sheet.rules))
        }
        CssRule::Media(_, rules)
        | CssRule::Supports(_, rules)
        | CssRule::Container(_, _, rules) => declares_layers(rules),
        CssRule::Style(style) => declares_layers(&style.rules),
        _ => false,
    })
}

/// Whether `pseudo` can exist on `element` whose style is `primary` (CSS Pseudo-Elements 4
/// and the HTML rendering rules): `::marker` on list items, `::placeholder` on text
/// controls, `::file-selector-button` on inputs, `::backdrop` on dialogs and popovers, `::first-line` /
/// `::first-letter` on block containers; unknown `::-webkit-` pseudo-elements never.
fn pseudo_applies<E: Element>(
    pseudo: &PseudoElement,
    element: &E,
    primary: &ComputedValues,
) -> bool {
    let html = element.is_html_element_in_html_document();
    let named = |name: &str| html && element.local_name().eq_ignore_ascii_case(name);
    let display = primary.reset.display;
    match pseudo {
        PseudoElement::Before | PseudoElement::After | PseudoElement::Selection => true,
        PseudoElement::Marker => display.is_list_item(),
        PseudoElement::Placeholder => named("input") || named("textarea"),
        PseudoElement::FileSelectorButton => named("input"),
        PseudoElement::Backdrop => {
            named("dialog") || (html && element.attribute(None, "popover").is_some())
        }
        PseudoElement::FirstLine | PseudoElement::FirstLetter => {
            !display.is_none()
                && display != crate::properties::values::Display::Contents
                && !display.is_inline_level()
        }
        PseudoElement::Webkit(_) => false,
    }
}

fn push_hashes<E: Element>(bloom: &mut BloomFilter, element: &E, insert: bool) {
    let mut apply = |hash: u32| {
        if insert {
            bloom.insert_hash(hash);
        } else {
            bloom.remove_hash(hash);
        }
    };
    let name = element.local_name();
    if name.bytes().any(|b| b.is_ascii_uppercase()) {
        apply(type_hash(&name.to_ascii_lowercase()));
    } else {
        apply(type_hash(name));
    }
    if let Some(id) = element.id() {
        apply(id_hash(id));
    }
    element.for_each_class(&mut |class| apply(class_hash(class)));
}

#[cfg(test)]
mod tests;
