//! Which rules a change of an element can be about: those with a part, other than the subject,
//! that the element matches or matched before.

use super::{Change, LEVELS_LOOKED_AT, Stylist};
use crate::selectors::{
    Combinator, Compound, Element, PseudoClass, QuirksMode, Selector, SelectorList, SimpleSelector,
    attribute_value_matches, matches_type,
};

/// What of a selector does not depend on the element that changed.
#[derive(Debug, Clone, Copy, Default)]
pub struct Traits {
    /// [`has_inner_combinators`].
    is_of_others: bool,
    /// Whether [`asks_what_is_beside`] holds for a part other than the subject.
    asks_beside: bool,
}

impl Traits {
    /// Those of `selector`.
    pub fn of(selector: &Selector) -> Self {
        Self {
            is_of_others: has_inner_combinators(selector),
            asks_beside: (selector.compounds.iter().skip(1)).any(asks_what_is_beside),
        }
    }
}

/// What an element had before it changed, for [`Stylist::keep_rules_about`].
#[derive(Debug, Clone, Default)]
pub struct Former {
    /// Its classes.
    pub classes: Vec<String>,
    /// Its lists of classes, with one space between two.
    pub class_lists: Vec<String>,
    /// Its ids.
    pub ids: Vec<String>,
    /// The attributes that had another value, which is not known.
    pub attributes: Vec<String>,
}

impl Former {
    /// Notes what an element had before `change`.
    pub fn add(&mut self, change: Change<'_>) {
        match change {
            Change::Class(old, _) => {
                self.classes.extend(old.iter().map(ToString::to_string));
                self.class_lists.push(old.join(" "));
            }
            Change::Id(id) => self.ids.push(id.to_owned()),
            Change::Attribute(name) => self.attributes.push(name.to_owned()),
            Change::State(_) | Change::Siblings | Change::Emptied => {}
        }
    }
}

impl Stylist {
    /// Keeps those of `rules` (of [`Self::rules_beyond`]) that `element`, which changed, can make
    /// match others differently, as far as what it is like and was before tells: `former` gives
    /// that of the elements that changed. With `is_beside` it is what is beside it that changed.
    pub fn keep_rules_about<'a, E: Element>(
        &self,
        rules: &mut Vec<u32>,
        element: &E,
        former: &dyn Fn(&E) -> Option<&'a Former>,
        is_beside: bool,
    ) {
        let quirks = self.quirks_mode == QuirksMode::Quirks;
        rules.sort_unstable();
        rules.dedup();
        rules.retain(|&rule| {
            let entry = &self.data.entries[rule as usize];
            if entry.about.is_of_others || is_beside && !entry.about.asks_beside {
                return entry.about.is_of_others;
            }
            let compounds = &entry.selector.compounds;
            let is_it = |at: usize| {
                (!is_beside || asks_what_is_beside(&compounds[at]))
                    && is_or_was(&compounds[at], element, former(element), quirks)
                    && is_in(&compounds[at..], element, former, quirks)
            };
            (1..compounds.len()).any(is_it)
        });
    }
}

/// Whether `compound` can match differently when what is beside an element changes.
fn asks_what_is_beside(compound: &Compound) -> bool {
    compound.combinator.is_some_and(Combinator::is_sibling)
        || (compound.simple.iter()).any(|simple| matches!(simple, SimpleSelector::PseudoClass(_)))
}

/// Whether what `element` is in is, or was, what the first of `compounds` has to be in.
fn is_in<'a, E: Element>(
    compounds: &[Compound],
    element: &E,
    former: &dyn Fn(&E) -> Option<&'a Former>,
    quirks: bool,
) -> bool {
    let mut at = element.clone();
    for pair in compounds.windows(2) {
        let is_it = |around: &E| is_or_was(&pair[1], around, former(around), quirks);
        match pair[0].combinator {
            Some(Combinator::Child) => match at.parent_element() {
                Some(parent) if is_it(&parent) => at = parent,
                _ => return false,
            },
            Some(Combinator::Descendant) => {
                let mut around =
                    std::iter::successors(at.parent_element(), Element::parent_element);
                match (around.by_ref().take(LEVELS_LOOKED_AT)).find(is_it) {
                    // (What is around this one is around those further up only if it is not
                    // right around it.)
                    Some(found) if pair[1].combinator == Some(Combinator::Descendant) => at = found,
                    Some(_) => return true,
                    None => return around.next().is_some(),
                }
            }
            // (What was beside it may be gone.)
            _ => return true,
        }
    }
    true
}

/// Whether `compound` matches `element`, matched it before, or is not known to do neither.
fn is_or_was<E: Element>(
    compound: &Compound,
    element: &E,
    was: Option<&Former>,
    quirks: bool,
) -> bool {
    (compound.simple.iter()).all(|simple| simple_is_or_was(simple, element, was, quirks))
}

/// [`is_or_was`] for a part of a compound.
fn simple_is_or_was<E: Element>(
    simple: &SimpleSelector,
    element: &E,
    was: Option<&Former>,
    quirks: bool,
) -> bool {
    let is_among = |names: &[String], name: &str| {
        (names.iter()).any(|known| known == name || quirks && known.eq_ignore_ascii_case(name))
    };
    match simple {
        SimpleSelector::Type { .. } => matches_type(simple, element),
        SimpleSelector::Class(class) => {
            element.has_class(class, !quirks)
                || was.is_some_and(|was| is_among(&was.classes, class))
        }
        SimpleSelector::Id(id) => {
            (element.id()).is_some_and(|own| own == &**id || quirks && own.eq_ignore_ascii_case(id))
                || was.is_some_and(|was| is_among(&was.ids, id))
        }
        SimpleSelector::Attribute(attribute) => {
            let is_one = |name: &String| name.eq_ignore_ascii_case(&attribute.lower_name);
            if was.is_some_and(|was| was.attributes.iter().any(is_one)) {
                return true;
            }
            let html = element.is_html_element_in_html_document();
            let name = if html {
                &attribute.lower_name
            } else {
                &attribute.name
            };
            let matches = |value: &str| attribute_value_matches(attribute, value, html);
            element
                .attribute(attribute.namespace.as_deref(), name)
                .is_some_and(matches)
                || &*attribute.lower_name == "class"
                    && was.is_some_and(|was| {
                        // (How its classes were spaced is not known.)
                        let is_spaced =
                            attribute.operation.as_ref().is_some_and(|(_, expected)| {
                                expected.contains(|c: char| c.is_ascii_whitespace())
                            });
                        (was.class_lists.iter()).any(|list| is_spaced || matches(list))
                    })
        }
        SimpleSelector::PseudoClass(PseudoClass::Is(list) | PseudoClass::Where(list)) => {
            (list.selectors().iter()).any(|inner| {
                inner.compounds.len() > 1
                    || (inner.compounds.iter()).all(|inner| is_or_was(inner, element, was, quirks))
            })
        }
        SimpleSelector::Universal(_)
        | SimpleSelector::PseudoClass(_)
        | SimpleSelector::Nesting
        | SimpleSelector::RelativeAnchor
        | SimpleSelector::Slotted(_)
        | SimpleSelector::Part(_) => true,
    }
}

/// Whether a list in `selector` is about other elements than the one it is asked of
/// (`:is(.a .b)`, `:nth-child(2 of .a)`): any element can be one of those.
fn has_inner_combinators(selector: &Selector) -> bool {
    let is_about_others = |list: &SelectorList| {
        (list.selectors().iter())
            .any(|inner| inner.compounds.len() > 1 || has_inner_combinators(inner))
    };
    (selector.compounds.iter())
        .flat_map(|compound| &compound.simple)
        .any(|simple| match simple {
            SimpleSelector::PseudoClass(pseudo) => match pseudo {
                PseudoClass::Is(list) | PseudoClass::Where(list) | PseudoClass::Not(list) => {
                    is_about_others(list)
                }
                // (Which of its siblings are counted is asked of them.)
                PseudoClass::Nth(nth) => nth.of.is_some(),
                PseudoClass::Has(_) | PseudoClass::Host(_) | PseudoClass::HostContext(_) => true,
                _ => false,
            },
            SimpleSelector::Slotted(_) | SimpleSelector::Part(_) => true,
            _ => false,
        })
}
