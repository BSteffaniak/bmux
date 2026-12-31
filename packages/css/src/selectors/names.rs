//! What elements have to have at least one of to be matched by one of some selectors: much less
//! work to look at than the selectors.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::{Element, PseudoClass, QuirksMode, SelectorList, SimpleSelector};

/// Names of which an element has at least one: the id, a class, the type or an attribute.
#[derive(Debug, Default)]
pub struct Names {
    pub(crate) ids: BTreeSet<Arc<str>>,
    pub(crate) classes: BTreeSet<Arc<str>>,
    types: BTreeSet<Arc<str>>,
    pub(crate) attributes: BTreeSet<Arc<str>>,
}

impl Names {
    /// Names such that an element without any matches none of `list`. `None` when there are no
    /// such.
    #[must_use]
    pub fn of(list: &SelectorList, mode: QuirksMode) -> Option<Self> {
        let mut names = Self::default();
        let quirks = mode == QuirksMode::Quirks;
        (list.selectors().iter())
            .all(|selector| names.add(selector.subject(), quirks))
            .then_some(names)
    }

    /// Adds one that all elements have that match `compound`. Whether there is one.
    pub(crate) fn add(&mut self, compound: &[SimpleSelector], quirks: bool) -> bool {
        let key = |name: &Arc<str>| {
            if quirks {
                name.to_ascii_lowercase().into()
            } else {
                Arc::clone(name)
            }
        };
        let is_other = |simple: &SimpleSelector| {
            // The compound is for the slot or the host, not for the element.
            matches!(simple, SimpleSelector::Slotted(_) | SimpleSelector::Part(_))
        };
        if compound.iter().any(is_other) {
            return false;
        }
        for simple in compound {
            match simple {
                SimpleSelector::Id(id) => self.ids.insert(key(id)),
                SimpleSelector::Class(class) => self.classes.insert(key(class)),
                _ => continue,
            };
            return true;
        }
        for simple in compound {
            match simple {
                SimpleSelector::Type { lower_name, .. } => {
                    self.types.insert(lower_name.clone());
                }
                SimpleSelector::Attribute(attribute) => {
                    let name = attribute.name.to_ascii_lowercase();
                    self.attributes.insert(name.into());
                }
                _ => continue,
            }
            return true;
        }
        compound.iter().any(|simple| match simple {
            SimpleSelector::PseudoClass(PseudoClass::Is(list) | PseudoClass::Where(list)) => list
                .selectors()
                .iter()
                .all(|one| self.add(one.subject(), quirks)),
            _ => false,
        })
    }

    /// Whether `element` has one of them.
    pub(crate) fn are_of_quirks<E: Element>(&self, element: &E, quirks: bool) -> bool {
        let is_in = |names: &BTreeSet<Arc<str>>, name: &str, folds: bool| {
            if folds && name.bytes().any(|b| b.is_ascii_uppercase()) {
                names.contains(name.to_ascii_lowercase().as_str())
            } else {
                names.contains(name)
            }
        };
        let mut found = is_in(&self.types, element.local_name(), true)
            || element.id().is_some_and(|id| is_in(&self.ids, id, quirks));
        if !found && !self.classes.is_empty() {
            element.for_each_class(&mut |class| found |= is_in(&self.classes, class, quirks));
        }
        if !found && !self.attributes.is_empty() {
            element.for_each_attribute_name(&mut |name| {
                found |= is_in(&self.attributes, name, true);
            });
        }
        found
    }

    /// Whether `element` has one of them.
    pub fn are_of<E: Element>(&self, element: &E, mode: QuirksMode) -> bool {
        self.are_of_quirks(element, mode == QuirksMode::Quirks)
    }

    pub(crate) fn has_any_of(&self, other: &Self) -> bool {
        !self.ids.is_disjoint(&other.ids)
            || !self.classes.is_disjoint(&other.classes)
            || !self.attributes.is_disjoint(&other.attributes)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ids.is_empty()
            && self.classes.is_empty()
            && self.types.is_empty()
            && self.attributes.is_empty()
    }
}
