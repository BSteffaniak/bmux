//! Selectors Level 4: parsing, specificity and matching.

pub mod bloom;
pub mod matching;
pub mod names;
pub mod parser;

pub use bloom::BloomFilter;
pub use matching::{
    Element, MatchMemo, MatchingContext, QuirksMode, matches_selector, matches_selector_list,
};
pub(crate) use matching::{attribute_value_matches, matches_type};
pub use names::Names;
pub use parser::{
    AttributeCase, AttributeOperator, AttributeSelector, Combinator, Compound, Direction,
    ElementState, HTML_NAMESPACE, MATHML_NAMESPACE, NamespaceConstraint, Namespaces, Nth, NthKind,
    PseudoClass, PseudoElement, RelativeSelector, SVG_NAMESPACE, Selector, SelectorContext,
    SelectorFlags, SelectorList, SimpleSelector, Specificity, parse_forgiving_selector_list,
    parse_selector_list, parse_selectors,
};

#[cfg(test)]
mod tests;
