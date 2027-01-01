//! Which elements a change of the stylesheets reaches, so that a sheet that arrives late does
//! not style the whole document again.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::{
    CascadeData, Collector, Inputs, RestyleHint, RuleMap, StyleMap, StyledElement, Stylist,
    push_hashes,
};
use crate::cascade::change_nothing;
use crate::properties::custom::{CustomDeclarationValue, mentions};
use crate::properties::{PropertyDeclaration, PropertyDeclarationBlock};
use crate::selectors::{BloomFilter, MatchMemo, MatchingContext, QuirksMode, matches_selector};
use crate::stylesheet::{CssRule, Origin, Stylesheet};

/// What [`Stylist::replace_stylesheets`] changed.
#[derive(Debug)]
pub enum SheetsChange {
    /// No element's style.
    Nothing,
    /// The styles of the elements that [`Stylist::elements_reached`] gives (and of those that
    /// inherit from them).
    Rules(Box<ChangedRules>),
    /// Possibly every style.
    Everything,
}

/// The rules that came or went.
#[derive(Debug)]
pub struct ChangedRules {
    data: CascadeData,
    /// The custom properties whose registration changed. (No rule that stayed mentions them, but
    /// style attributes may.)
    registered: BTreeSet<Arc<str>>,
    /// Where the rules are among those there are, if rules only came.
    first: Option<u32>,
}

/// No stylist's rules have it.
const NO_RULES: u64 = 0;

/// A cascade layer: the origin and the names from the outermost layer on.
type LayerPath = (Origin, Vec<Arc<str>>);

impl Stylist {
    /// Replaces all non-user-agent stylesheets, as [`Stylist::set_stylesheets`] does, and tells
    /// which styles that can have changed.
    ///
    /// Changes of the tree before this have to be invalidated with the hints of the sheets that
    /// were there: the hints after this know nothing of a rule that went.
    pub fn replace_stylesheets(&mut self, sheets: Vec<Arc<Stylesheet>>) -> SheetsChange {
        let changed = self.changed_rules(&sheets);
        let layers = layer_order(&self.data);
        let before = self.data.registered.clone();
        let is_known = |registered: &BTreeSet<Arc<str>>, stylist: &Self| {
            !registered.is_empty() && stylist.mentions_any(registered)
        };
        // (Told of those that will be registered too, while the rules of before are there.)
        let mut registered: BTreeSet<Arc<str>> = BTreeSet::new();
        if let Some(changed) = &changed {
            registered.extend(changed.registered.keys().cloned());
        }
        let was_known = is_known(&registered, self);
        let (rules_id, had) = (self.rules_id, self.data.entries.len());
        self.set_stylesheets(sheets);
        registered.retain(|name| before.get(name) != self.data.registered.get(name));
        let Some(changed) = changed else {
            return SheetsChange::Everything;
        };
        // (Rules are in the order of the origins of their sheets.)
        let mut origins = changed.entries.iter().map(|entry| entry.origin);
        let origin = origins.next();
        let only_came = rules_id == self.rules_id
            && had + changed.entries.len() == self.data.entries.len()
            && origins.all(|other| Some(other) == origin);
        let first = u32::try_from(had).ok().filter(|_| only_came);
        // Rules that stayed are among those of before and those of now.
        if was_known && is_known(&registered, self)
            || !in_same_order(&layers, &layer_order(&self.data))
            // Most of the rules: restyling is hardly more work than looking for the elements.
            || first.is_none() && changed.entries.len() * 2 > self.data.entries.len()
        {
            return SheetsChange::Everything;
        }
        if changed.entries.is_empty() && registered.is_empty() {
            return SheetsChange::Nothing;
        }
        SheetsChange::Rules(Box::new(ChangedRules {
            data: changed,
            registered,
            first,
        }))
    }

    /// Has the elements under `root` (and `root`) that `changed` holds a rule for, or for a
    /// pseudo-element of, restyled in `map`, and gives them.
    pub fn invalidate_reached<E: StyledElement>(
        &self,
        root: &E,
        changed: &ChangedRules,
        map: &mut StyleMap,
    ) -> Vec<u64> {
        let reached = self.elements_reached(root, changed);
        let mut lists: BTreeSet<Arc<[u32]>> = BTreeSet::new();
        // Whether rules that came change a style, by its address and that of the one above. (None
        // goes meanwhile.)
        let mut changing: BTreeMap<(usize, usize, &[u32]), bool> = BTreeMap::new();
        for (id, came) in &reached {
            let Some(first) = changed.first else {
                map.invalidate(*id, RestyleHint::SELF);
                continue;
            };
            // What matched before still does: only what came is added to it.
            map.invalidate(*id, RestyleHint::STYLE);
            let Some((matched, style)) = map.matched_mut(*id, self.rules_id) else {
                continue;
            };
            // (What its style attribute refers to can have got another initial value.)
            let refers = |of: &Inputs| {
                of.style_attribute
                    .as_ref()
                    .is_some_and(|block| block_mentions(block, &changed.registered))
            };
            if !changed.registered.is_empty() && matched.of.as_ref().is_some_and(refers) {
                matched.of = None;
            }
            if came.is_empty() {
                // They are for its pseudo-elements.
                continue;
            }
            let is_simple =
                |&index: &u32| changed.data.entries[index as usize].containers.is_none();
            if !came.iter().all(is_simple) {
                matched.rules_id = NO_RULES;
                continue;
            }
            let mut rules = matched.rules.to_vec();
            rules.extend(came.iter().map(|index| first + index));
            rules.sort_unstable_by_key(|&index| self.data.entries[index as usize].order);
            rules.dedup();
            // Sheets often say again what others did, for every element.
            if let Some(Inputs { parent, root, .. }) = &matched.of {
                let above = parent
                    .as_ref()
                    .map_or(0, |parent| Arc::as_ptr(parent) as usize);
                let key = (Arc::as_ptr(style) as usize, above, came.as_slice());
                let is_changed = *changing.entry(key).or_insert_with(|| {
                    let inputs = self.inputs(
                        parent.as_deref(),
                        root.as_deref(),
                        parent.is_none(),
                        false,
                        None,
                    );
                    let declarations = came
                        .iter()
                        .flat_map(|&index| changed.data.entries[index as usize].declarations.iter())
                        .map(|(declaration, _)| declaration);
                    !change_nothing(declarations, style, &inputs)
                });
                if is_changed {
                    matched.of = None;
                }
            }
            matched.rules = lists.get(rules.as_slice()).cloned().unwrap_or_else(|| {
                let list: Arc<[u32]> = rules.into();
                lists.insert(Arc::clone(&list));
                list
            });
        }
        reached.into_iter().map(|(id, _)| id).collect()
    }

    /// The elements that `changed` holds a rule for, with those of its rules that are for the
    /// element itself.
    fn elements_reached<E: StyledElement>(
        &self,
        root: &E,
        changed: &ChangedRules,
    ) -> Vec<(u64, Vec<u32>)> {
        let data = &changed.data;
        if data.entries.is_empty() && changed.registered.is_empty() {
            return Vec::new();
        }
        let maps: Vec<&RuleMap> = data.pseudo_rules.values().collect();
        self.elements_matching(root, data, (Some(&data.rules), &maps), false, &|element| {
            !changed.registered.is_empty()
                && element
                    .style_attribute()
                    .is_some_and(|style| block_mentions(&style, &changed.registered))
        })
    }

    /// Whether a rule sets or refers to one of the custom properties `names`.
    fn mentions_any(&self, names: &BTreeSet<Arc<str>>) -> bool {
        let scoped = self.scoped.values().map(Arc::as_ref);
        std::iter::once(&self.data)
            .chain(scoped)
            .flat_map(|data| &data.entries)
            .any(|entry| block_mentions(&entry.declarations, names))
    }

    /// The elements under `root` (and `root`) whose style a change of what `:has()` finds can
    /// change, whichever change it was. `None` when that may be any element.
    #[must_use]
    pub fn elements_of_has<E: StyledElement>(&self, root: &E) -> Option<Vec<u64>> {
        (!self.data.has_rules_beyond && !self.shadows.has_rules_beyond).then(|| {
            let maps = [&self.data.has_rules];
            let found = self.elements_matching(root, &self.data, (None, &maps), true, &|_| false);
            found.into_iter().map(|(id, _)| id).collect()
        })
    }

    /// Replaces the author stylesheets of shadow trees, as [`Stylist::set_scoped_stylesheets`]
    /// does, and gives the shadow roots whose sheets changed: their hosts are to be restyled
    /// with everything in them.
    pub fn replace_scoped_stylesheets(
        &mut self,
        sheets: BTreeMap<u64, Vec<Arc<Stylesheet>>>,
    ) -> Vec<u64> {
        let same = |a: &[Arc<Stylesheet>], b: &[Arc<Stylesheet>]| {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| Arc::ptr_eq(a, b))
        };
        let differs = |scope: &u64| match (sheets.get(scope), self.scoped_sheets.get(scope)) {
            (Some(a), Some(b)) => !same(a, b),
            _ => true,
        };
        let changed: BTreeSet<u64> = sheets
            .keys()
            .chain(self.scoped_sheets.keys())
            .copied()
            .filter(differs)
            .collect();
        if !changed.is_empty() {
            self.scoped_sheets = sheets;
            self.rebuild_scoped(|scope| changed.contains(&scope));
        }
        changed.into_iter().collect()
    }

    /// The elements under `root` (and `root`) that a rule of `data` matches, or could match with
    /// `supposes_has`, and those that are `others`: with all of the rules in the first map that
    /// do, or for any rule in the other maps.
    fn elements_matching<E: StyledElement>(
        &self,
        root: &E,
        data: &CascadeData,
        (listed, maps): (Option<&RuleMap>, &[&RuleMap]),
        supposes_has: bool,
        others: &dyn Fn(&E) -> bool,
    ) -> Vec<(u64, Vec<u32>)> {
        enum Frame<E> {
            Enter(E),
            Exit(E),
        }
        let quirks = self.quirks_mode == QuirksMode::Quirks;
        let memo = MatchMemo::default();
        let mut bloom = BloomFilter::new();
        let mut ancestors = Vec::new();
        let mut current = root.parent_element();
        while let Some(element) = current {
            current = element.parent_element();
            ancestors.push(element);
        }
        for ancestor in &ancestors {
            push_hashes(&mut bloom, ancestor, true);
        }
        let mut out = Vec::new();
        let mut candidates = Vec::new();
        let mut stack = vec![Frame::Enter(root.clone())];
        while let Some(frame) = stack.pop() {
            let element = match frame {
                Frame::Exit(element) => {
                    push_hashes(&mut bloom, &element, false);
                    continue;
                }
                Frame::Enter(element) => element,
            };
            let mut context =
                MatchingContext::with_bloom(self.quirks_mode, &bloom).remembering(&memo);
            if supposes_has {
                context = context.supposing_has();
            }
            let is_match = |&index: &u32| {
                matches_selector(&data.entries[index as usize].selector, &element, &context)
            };
            let mut list = Vec::new();
            if let Some(map) = listed {
                map.candidates(&element, quirks, &mut list);
                list.retain(is_match);
            }
            let is_reached = !list.is_empty() || others(&element) || {
                candidates.clear();
                for map in maps {
                    map.candidates(&element, quirks, &mut candidates);
                }
                candidates.iter().any(is_match)
            };
            if is_reached {
                out.push((element.opaque_id(), list));
            }
            let mut children = Vec::new();
            element.style_children(&mut children);
            // (Nobody asks for the ancestors of what is in an element without children.)
            if !children.is_empty() {
                push_hashes(&mut bloom, &element, true);
                stack.push(Frame::Exit(element));
                stack.extend(children.into_iter().map(Frame::Enter));
            }
        }
        out
    }

    /// The rules that are only in the sheets there are or only in `sheets`. `None` when the
    /// change is more than rules that come and go.
    fn changed_rules(&self, sheets: &[Arc<Stylesheet>]) -> Option<CascadeData> {
        let changed = changed_lists(&self.sheets, sheets)?;
        let mut data = CascadeData::default();
        let mut collector = Collector {
            data: &mut data,
            is_brief: true,
            is_host: false,
            device: &self.device,
            quirks: self.quirks_mode == QuirksMode::Quirks,
            order: 0,
            began: 0,
            anonymous_layers: 0,
        };
        for (origin, rules) in changed {
            collector.rules(rules, origin, None, None);
        }
        // Rules of shadow trees reach elements by another way, and layers without a name are
        // told apart by how many there are before them.
        let is_beyond = !data.host_rules.is_empty()
            || !data.slotted_rules.is_empty()
            || !data.part_rules.is_empty()
            || data
                .layers
                .iter()
                .any(|layer| layer.name.as_ref().is_some_and(|n| n.starts_with('\0')));
        (!is_beyond).then_some(data)
    }
}

/// Whether a declaration sets or refers to one of the custom properties `names`.
fn block_mentions(block: &PropertyDeclarationBlock, names: &BTreeSet<Arc<str>>) -> bool {
    let is_one = |name: &str| names.contains(name);
    block.iter().any(|(declaration, _)| match declaration {
        PropertyDeclaration::Custom(name, value) => {
            is_one(name)
                || matches!(value, CustomDeclarationValue::Value(value)
                    if value.has_references && mentions(&value.values, &is_one))
        }
        PropertyDeclaration::WithVariables(_, unparsed) => mentions(&unparsed.values, &is_one),
        _ => false,
    })
}

/// The lists of rules that are only in one of `old` and `new`. `None` when sheets of both are in
/// another order.
fn changed_lists<'a>(
    old: &'a [Arc<Stylesheet>],
    new: &'a [Arc<Stylesheet>],
) -> Option<Vec<(Origin, &'a [CssRule])>> {
    // One sheet in the place of another: often the same with a rule more.
    if old.len() == new.len() {
        let mut others = old.iter().zip(new).filter(|(a, b)| !Arc::ptr_eq(a, b));
        if let (Some((a, b)), None) = (others.next(), others.next())
            && a.origin == b.origin
        {
            let (gone, came) = without_common(&a.rules, &b.rules);
            return Some(vec![(a.origin, gone), (b.origin, came)]);
        }
    }
    let mut counts: BTreeMap<*const Stylesheet, (usize, usize)> = BTreeMap::new();
    for sheet in old {
        counts.entry(Arc::as_ptr(sheet)).or_default().0 += 1;
    }
    for sheet in new {
        counts.entry(Arc::as_ptr(sheet)).or_default().1 += 1;
    }
    let stays = |sheet: &&Arc<Stylesheet>| {
        counts
            .get(&Arc::as_ptr(sheet))
            .is_some_and(|(old, new)| old == new)
    };
    if !old
        .iter()
        .filter(stays)
        .map(Arc::as_ptr)
        .eq(new.iter().filter(stays).map(Arc::as_ptr))
    {
        return None;
    }
    Some(
        old.iter()
            .chain(new)
            .filter(|sheet| !stays(sheet))
            .map(|sheet| (sheet.origin, &sheet.rules[..]))
            .collect(),
    )
}

/// `a` and `b` without the rules that both begin and end with.
fn without_common<'a>(a: &'a [CssRule], b: &'a [CssRule]) -> (&'a [CssRule], &'a [CssRule]) {
    let start = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let (a, b) = (&a[start..], &b[start..]);
    let end = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (&a[..a.len() - end], &b[..b.len() - end])
}

/// The layers of `data` from the weakest to the strongest, by origin.
fn layer_order(data: &CascadeData) -> Vec<LayerPath> {
    let mut found: Vec<(Origin, u16, Vec<Arc<str>>)> = Vec::new();
    let mut stack: Vec<(usize, Vec<Arc<str>>)> = data
        .layers
        .iter()
        .enumerate()
        .filter(|(_, layer)| layer.name.is_none())
        .map(|(index, _)| (index, Vec::new()))
        .collect();
    while let Some((index, path)) = stack.pop() {
        let layer = &data.layers[index];
        for &child in &layer.children {
            let mut path = path.clone();
            path.extend(data.layers[child].name.clone());
            stack.push((child, path));
        }
        found.push((layer.origin, layer.order, path));
    }
    found.sort_by_key(|(origin, order, _)| (*origin, *order));
    found
        .into_iter()
        .map(|(origin, _, path)| (origin, path))
        .collect()
}

/// Whether the layers that `old` and `new` have in common are in the same order.
fn in_same_order(old: &[LayerPath], new: &[LayerPath]) -> bool {
    old.iter()
        .filter(|layer| new.contains(layer))
        .eq(new.iter().filter(|layer| old.contains(layer)))
}
