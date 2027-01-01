//! Styles that stay as they are when only custom properties above them changed.
//!
//! Design systems keep their colors and sizes in custom properties of the root element, and
//! every stylesheet of theirs that comes adds some. All elements inherit them, but few have a
//! rule that refers to one of those that changed: the others need no cascade.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use super::{CascadeData, ElementStyles, Inputs, Stylist, has_font_of};
use crate::cascade::cascade_custom;
use crate::names::NameMap;
use crate::properties::custom::{
    CustomDeclarationValue, CustomProperties, CustomValue, compute_custom_properties, mentions,
};
use crate::properties::{ComputedValues, PropertyDeclaration, PropertyDeclarationBlock};

/// Names of custom properties.
type Names = NameMap<()>;
type Shared = Arc<NameMap<Arc<CustomValue>>>;

/// What the rules of a stylist have to do with the custom properties that may differ between two
/// styles.
struct Difference {
    /// Kept, for nothing else to be at their addresses.
    _of: (Arc<CustomProperties>, Arc<CustomProperties>),
    /// What is different in what each shares with others, and what else is.
    names: (Rc<Names>, Names),
    /// What each rule does, once it was asked for.
    rules: Vec<Option<Part>>,
}

/// What a rule has to do with a [`Difference`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    None,
    /// It sets custom properties, to something that is not different.
    Sets,
    /// It refers to one of those that are different.
    Refers,
}

impl Difference {
    fn part_of_rule(&mut self, data: &CascadeData, rule: u32) -> Part {
        let Self { names, rules, .. } = self;
        let rule = rule as usize;
        *rules[rule].get_or_insert_with(|| part_of(&data.entries[rule].declarations, names))
    }
}

fn part_of(block: &PropertyDeclarationBlock, (names, more): &(Rc<Names>, Names)) -> Part {
    let is_one = |name: &str| names.contains(name) || more.contains(name);
    let mut part = Part::None;
    for (declaration, _) in block.iter() {
        let values = match declaration {
            PropertyDeclaration::WithVariables(_, unparsed) => &unparsed.values,
            PropertyDeclaration::Custom(_, value) => {
                part = Part::Sets;
                match value {
                    CustomDeclarationValue::Value(value) if value.has_references => &value.values,
                    _ => continue,
                }
            }
            _ => continue,
        };
        if mentions(values, &is_one) {
            return Part::Refers;
        }
    }
    part
}

/// The differences that one restyle came across, by what they are between.
#[derive(Default)]
pub(super) struct Differences {
    all: BTreeMap<(usize, usize), Difference>,
    /// Those of what many share, which is by far the most.
    shared: BTreeMap<(usize, usize), Rc<Names>>,
}

/// The most that are kept. (Elements that change custom properties for what is in them are few.)
const MAX_DIFFERENCES: usize = 256;

fn differing(old: &Shared, new: &Shared) -> Names {
    let mut names = Names::default();
    if Arc::ptr_eq(old, new) {
        return names;
    }
    for (name, value) in new.iter() {
        let is_same = |old: &Arc<CustomValue>| Arc::ptr_eq(old, value) || old == value;
        if !old.get(name).is_some_and(is_same) {
            names.insert(Arc::clone(name), ());
        }
    }
    for (name, _) in old.iter().filter(|(name, _)| !new.contains(name)) {
        names.insert(Arc::clone(name), ());
    }
    names
}

impl Differences {
    fn between(
        &mut self,
        old: &Arc<CustomProperties>,
        new: &Arc<CustomProperties>,
        data: &CascadeData,
    ) -> Option<&mut Difference> {
        let key = (Arc::as_ptr(old) as usize, Arc::as_ptr(new) as usize);
        if self.all.len() >= MAX_DIFFERENCES && !self.all.contains_key(&key) {
            return None;
        }
        let shared = &mut self.shared;
        Some(self.all.entry(key).or_insert_with(|| {
            // (They are kept with those that share them.)
            let (was, is) = (old.shared(), new.shared());
            let names = shared
                .entry((Arc::as_ptr(was) as usize, Arc::as_ptr(is) as usize))
                .or_insert_with(|| Rc::new(differing(was, is)));
            let mut more = Names::default();
            if key.0 != key.1 {
                for name in old.changed().chain(new.changed()) {
                    if old.get(name) != new.get(name) {
                        more.insert(Arc::clone(name), ());
                    }
                }
            }
            Difference {
                _of: (Arc::clone(old), Arc::clone(new)),
                names: (Rc::clone(names), more),
                rules: vec![None; data.entries.len()],
            }
        }))
    }
}

impl Stylist {
    /// The style that an element which `had` a style has with the same rules and `inputs`, if
    /// nothing changed above it but custom properties that it does not refer to. `None` when that has to be found out with the cascade.
    pub(super) fn carried(
        &self,
        had: &ElementStyles,
        rules: &Arc<[u32]>,
        with_host: bool,
        inputs: &Inputs,
        differences: &mut Differences,
    ) -> Option<ComputedValues> {
        let before = had.matched.as_ref()?;
        let of = before.of.as_ref()?;
        let (old_parent, parent) = (of.parent.as_ref()?, inputs.parent.as_ref()?);
        let style = &had.primary;
        let is_same_above = before.rules_id == self.rules_id
            && before.rules == *rules
            && of.has_blocks_of(inputs)
            && (Arc::ptr_eq(&old_parent.inherited, &parent.inherited)
                || old_parent.inherited == parent.inherited)
            // (A flex container makes blocks of what is in it.)
            && old_parent.reset.display == parent.reset.display
            && (!style.inherits_reset
                || Arc::ptr_eq(&old_parent.reset, &parent.reset)
                || old_parent.reset == parent.reset)
            && has_font_of(of.root.as_ref(), inputs.root.as_ref());
        if !is_same_above {
            return None;
        }
        let difference = differences.between(&old_parent.custom, &parent.custom, &self.data)?;
        // (What the element sets itself is as before, then, and what it inherits is different in
        // nothing that it refers to.)
        let mut sets_some = false;
        let (style_attribute, hints) = (inputs.style_attribute.as_ref(), inputs.hints.as_ref());
        let own: Vec<Part> = (style_attribute.iter().chain(&hints))
            .map(|block| part_of(block, &difference.names))
            .collect();
        let parts = rules
            .iter()
            .map(|&rule| difference.part_of_rule(&self.data, rule));
        for part in own.into_iter().chain(parts) {
            match part {
                Part::None => {}
                Part::Sets => sets_some = true,
                Part::Refers => return None,
            }
        }
        let registered = &self.data.registered;
        let custom = if sets_some {
            let declarations = self.applicable(rules, with_host, style_attribute, hints);
            cascade_custom(&declarations, &parent.custom, registered)
        } else {
            compute_custom_properties(&parent.custom, &[], registered)
        };
        Some(ComputedValues {
            inherited: Arc::clone(&style.inherited),
            reset: Arc::clone(&style.reset),
            custom,
            inherits_reset: style.inherits_reset,
        })
    }
}
