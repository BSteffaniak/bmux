//! Which elements a change of the stylesheets reaches, so that a sheet that arrives late does
//! not style the whole document again.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::{CascadeData, Collector, RuleMap, StyledElement, Stylist, push_hashes};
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
}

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
        let registered = self.data.registered.clone();
        self.set_stylesheets(sheets);
        let Some(changed) = changed else {
            return SheetsChange::Everything;
        };
        if registered != self.data.registered
            || !in_same_order(&layers, &layer_order(&self.data))
            // Most of the rules: restyling is hardly more work than looking for the elements.
            || changed.entries.len() * 2 > self.data.entries.len()
        {
            return SheetsChange::Everything;
        }
        if changed.entries.is_empty() {
            return SheetsChange::Nothing;
        }
        SheetsChange::Rules(Box::new(ChangedRules { data: changed }))
    }

    /// The elements under `root` (and `root`) that `changed` holds a rule for, or for a
    /// pseudo-element of.
    #[must_use]
    pub fn elements_reached<E: StyledElement>(&self, root: &E, changed: &ChangedRules) -> Vec<u64> {
        let data = &changed.data;
        let maps: Vec<&RuleMap> = std::iter::once(&data.rules)
            .chain(data.pseudo_rules.values())
            .collect();
        self.elements_matching(root, data, &maps, false)
    }

    /// The elements under `root` (and `root`) whose style a change of what `:has()` finds can
    /// change, whichever change it was. `None` when that may be any element.
    #[must_use]
    pub fn elements_of_has<E: StyledElement>(&self, root: &E) -> Option<Vec<u64>> {
        (!self.data.has_rules_beyond && !self.shadows.has_rules_beyond)
            .then(|| self.elements_matching(root, &self.data, &[&self.data.has_rules], true))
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

    /// The elements under `root` (and `root`) that a rule of `maps`, which are of `data`,
    /// matches, or could match with `supposes_has`.
    fn elements_matching<E: StyledElement>(
        &self,
        root: &E,
        data: &CascadeData,
        maps: &[&RuleMap],
        supposes_has: bool,
    ) -> Vec<u64> {
        enum Frame<E> {
            Enter(E),
            Exit(E),
        }
        if maps.iter().all(|map| map.is_empty()) {
            return Vec::new();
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
            candidates.clear();
            for map in maps {
                map.candidates(&element, quirks, &mut candidates);
            }
            let mut context =
                MatchingContext::with_bloom(self.quirks_mode, &bloom).remembering(&memo);
            if supposes_has {
                context = context.supposing_has();
            }
            if candidates.iter().any(|&index| {
                matches_selector(&data.entries[index as usize].selector, &element, &context)
            }) {
                out.push(element.opaque_id());
            }
            push_hashes(&mut bloom, &element, true);
            let mut children = Vec::new();
            element.style_children(&mut children);
            stack.push(Frame::Exit(element));
            stack.extend(children.into_iter().map(Frame::Enter));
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
            is_host: false,
            device: &self.device,
            quirks: self.quirks_mode == QuirksMode::Quirks,
            order: 0,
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
