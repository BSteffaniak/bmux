//! Arranging a growing input close to the previous arrangement
//! (`arrange_with`, `Hints`, `Arranger`): layers, order and component
//! positions stay; pins hold.

use std::collections::{BTreeMap, BTreeSet};

use bmux_arrange::{
    Arrangement, Arranger, Direction, Hints, Input, Item, Rect, arrange, arrange_with,
};

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n.max(1)).unwrap()).unwrap()
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.min_x < b.max_x && b.min_x < a.max_x && a.min_y < b.max_y && b.min_y < a.max_y
}

fn reaches(links: &[(u32, u32)], from: u32, to: u32) -> bool {
    let mut stack = vec![from];
    let mut seen = BTreeSet::new();
    while let Some(v) = stack.pop() {
        if v == to {
            return true;
        }
        if seen.insert(v) {
            stack.extend(links.iter().filter(|(a, _)| *a == v).map(|(_, b)| *b));
        }
    }
    false
}

/// Connected components by item id (links joining them).
fn components(input: &Input<u32, ()>) -> BTreeMap<u32, u32> {
    let mut root: BTreeMap<u32, u32> = input.items.iter().map(|i| (i.id, i.id)).collect();
    fn find(root: &mut BTreeMap<u32, u32>, v: u32) -> u32 {
        let mut v = v;
        while root[&v] != v {
            v = root[&v];
        }
        v
    }
    for (a, b) in &input.links {
        let (ra, rb) = (find(&mut root, *a), find(&mut root, *b));
        if ra != rb {
            root.insert(ra.max(rb), ra.min(rb));
        }
    }
    let ids: Vec<u32> = root.keys().copied().collect();
    ids.into_iter().map(|v| (v, find(&mut root, v))).collect()
}

fn size(rng: &mut Rng) -> (f64, f64) {
    let width = [20.0, 24.0, 30.0][rng.below(3)];
    let height = [3.0, 4.0, 5.0][rng.below(3)];
    (width, height)
}

/// Grow `input` by one step: new items linked from (and sometimes to)
/// existing ones, a new unlinked item or component now and then, and a few
/// new links between existing items. Never adds a cycle.
fn grow(rng: &mut Rng, input: &mut Input<u32, ()>, next_id: &mut u32) {
    let existing: Vec<u32> = input.items.iter().map(|i| i.id).collect();
    for _ in 0..=rng.below(3) {
        let id = *next_id;
        *next_id += 1;
        let (w, h) = size(rng);
        input.items.push(Item::new(id, w, h));
        if existing.is_empty() || rng.chance(10) {
            continue; // a new unlinked item
        }
        let from = existing[rng.below(existing.len())];
        input.links.push((from, id));
        if rng.chance(20) {
            let to = existing[rng.below(existing.len())];
            if to != from && !reaches(&input.links, to, id) {
                input.links.push((id, to));
            }
        }
    }
    if rng.chance(15) {
        // A new two-item component.
        let (a, b) = (*next_id, *next_id + 1);
        *next_id += 2;
        input.items.push(Item::new(a, 20.0, 3.0));
        input.items.push(Item::new(b, 20.0, 3.0));
        input.links.push((a, b));
    }
    if existing.len() > 2 && rng.chance(40) {
        let (a, b) = (
            existing[rng.below(existing.len())],
            existing[rng.below(existing.len())],
        );
        if a != b && !reaches(&input.links, b, a) && !input.links.contains(&(a, b)) {
            input.links.push((a, b));
        }
    }
}

/// The order key of a previous placement across the flow.
fn across(a: &Arrangement<u32, ()>, id: u32) -> (f64, f64, u32) {
    let p = a.placement(&id).unwrap();
    let (cx, cy) = p.center();
    match a.direction {
        Direction::LeftToRight => (cy, cx, id),
        Direction::TopToBottom => (cx, cy, id),
    }
}

fn check_step(
    before: &Arrangement<u32, ()>,
    before_input: &Input<u32, ()>,
    after: &Arrangement<u32, ()>,
    after_input: &Input<u32, ()>,
) {
    let old: Vec<u32> = before_input.items.iter().map(|i| i.id).collect();
    // Layers: kept, or pushed exactly one past an upstream item.
    for id in &old {
        let (was, now) = (
            before.placement(id).unwrap().layer,
            after.placement(id).unwrap().layer,
        );
        if now != was {
            assert!(now > was, "item {id} moved back from layer {was} to {now}");
            let position = after.position(id).unwrap();
            let forced = after
                .parents(position)
                .iter()
                .any(|p| after.items[*p].layer + 1 == now);
            assert!(forced, "item {id} moved from layer {was} to {now} unforced");
        }
    }
    // Order within each layer of each component: kept.
    let comp = components(after_input);
    for (i, a) in old.iter().enumerate() {
        for b in &old[i + 1..] {
            let (pa, pb) = (after.placement(a).unwrap(), after.placement(b).unwrap());
            if comp[a] != comp[b] || pa.layer != pb.layer {
                continue;
            }
            let was = across(before, *a) < across(before, *b);
            let is = across(after, *a) < across(after, *b);
            assert_eq!(was, is, "items {a} and {b} swapped in layer {}", pa.layer);
        }
    }
    // Nothing overlaps.
    for (i, p) in after.items.iter().enumerate() {
        for q in &after.items[i + 1..] {
            assert!(!overlaps(p.rect(), q.rect()), "{} overlaps {}", p.id, q.id);
        }
    }
    // A component that did not change moves rigidly (when at all).
    {
        let before_comp = components(before_input);
        let mut changed: BTreeSet<u32> = BTreeSet::new();
        for id in after_input.items.iter().map(|i| i.id) {
            if !old.contains(&id) {
                changed.insert(comp[&id]);
            }
        }
        for (a, b) in &after_input.links {
            if !before_input.links.contains(&(*a, *b)) {
                changed.insert(comp[a]);
                changed.insert(comp[b]);
            }
        }
        let mut deltas: BTreeMap<u32, (f64, f64)> = BTreeMap::new();
        for id in &old {
            if changed.contains(&comp[id]) {
                continue;
            }
            let (p, q) = (before.placement(id).unwrap(), after.placement(id).unwrap());
            let delta = (q.x - p.x, q.y - p.y);
            let first = *deltas.entry(before_comp[id]).or_insert(delta);
            assert!(
                (first.0 - delta.0).abs() < 1e-6 && (first.1 - delta.1).abs() < 1e-6,
                "unchanged component of item {id} was rearranged"
            );
        }
    }
}

fn grow_and_check(direction: Direction, seed: u64) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut input: Input<u32, ()> = Input {
        direction,
        ..Input::default()
    };
    let mut next_id = 0;
    for _ in 0..4 {
        grow(&mut rng, &mut input, &mut next_id);
    }
    let mut arranger = Arranger::new();
    let mut before = arranger.arrange(&input).clone();
    let mut before_input = input.clone();
    for step in 0..14 {
        grow(&mut rng, &mut input, &mut next_id);
        let after = arranger.arrange(&input).clone();
        check_step(&before, &before_input, &after, &input);
        // Deterministic.
        assert_eq!(
            arrange_with(&input, &Hints::from_previous(&before)),
            after,
            "seed {seed} step {step}"
        );
        before = after;
        before_input = input.clone();
    }
}

#[test]
fn growing_graphs_keep_layers_order_and_components() {
    for seed in 0..40 {
        grow_and_check(Direction::LeftToRight, seed);
    }
}

#[test]
fn growing_graphs_flowing_down_keep_layers_order_and_components() {
    for seed in 100..120 {
        grow_and_check(Direction::TopToBottom, seed);
    }
}

fn chain(ids: &[u32]) -> Input<u32, ()> {
    let mut input = Input::default();
    for id in ids {
        input.items.push(Item::new(*id, 20.0, 3.0));
    }
    for pair in ids.windows(2) {
        input.links.push((pair[0], pair[1]));
    }
    input
}

#[test]
fn without_history_or_pins_it_is_a_full_arrange() {
    let mut input = chain(&[1, 2, 3]);
    input.items.push(Item::new(9, 20.0, 3.0));
    input.links.push((1, 3));
    assert_eq!(arrange_with(&input, &Hints::new()), arrange(&input));
    let mut arranger = Arranger::new();
    arranger.arrange(&input);
    input.items.push(Item::new(4, 20.0, 3.0));
    input.links.push((3, 4));
    arranger.arrange(&input);
    assert_eq!(arranger.rearrange(&input), &arrange(&input));
}

#[test]
fn new_components_are_appended_and_old_ones_stay_put() {
    let mut input = chain(&[1, 2, 3]);
    input
        .items
        .extend([Item::new(10, 20.0, 3.0), Item::new(11, 20.0, 3.0)]);
    input.links.push((10, 11));
    let mut arranger = Arranger::new();
    arranger.arrange(&input);
    let before = arranger.arrange(&input).clone();
    // A new component and a new unlinked item.
    input
        .items
        .extend([Item::new(20, 20.0, 3.0), Item::new(21, 20.0, 3.0)]);
    input.links.push((20, 21));
    input.items.push(Item::new(30, 20.0, 3.0));
    let after = arranger.arrange(&input);
    for id in [1, 2, 3, 10, 11] {
        assert_eq!(
            before.placement(&id).map(|p| (p.x, p.y)),
            after.placement(&id).map(|p| (p.x, p.y)),
            "item {id} moved"
        );
    }
    for id in [20, 21, 30] {
        assert!(
            after.placement(&id).unwrap().y > before.bounds.max_y,
            "item {id} is not below the old components"
        );
    }
}

#[test]
fn a_new_link_pushes_an_item_only_as_far_as_it_must() {
    let mut input = chain(&[1, 2, 3]);
    input.items.push(Item::new(4, 20.0, 3.0));
    input.links.push((1, 4));
    let mut arranger = Arranger::new();
    arranger.arrange(&input);
    assert_eq!(arranger.last().unwrap().placement(&4).unwrap().layer, 1);
    input.links.push((3, 4));
    let after = arranger.arrange(&input);
    assert_eq!(after.placement(&4).unwrap().layer, 3);
    for (id, layer) in [(1, 0), (2, 1), (3, 2)] {
        assert_eq!(after.placement(&id).unwrap().layer, layer);
    }
}

#[test]
fn order_in_a_layer_survives_a_new_sibling() {
    // 1 fans out to 2..=5; the order of 2..=5 must survive new siblings
    // wherever they land.
    let mut input: Input<u32, ()> = Input::default();
    for id in 1..=5 {
        input.items.push(Item::new(id, 20.0, 3.0));
    }
    for id in 2..=5 {
        input.links.push((1, id));
    }
    let mut arranger = Arranger::new();
    let order = |a: &Arrangement<u32, ()>| {
        let mut ids: Vec<u32> = (2..=5).collect();
        ids.sort_by(|x, y| {
            let (px, py) = (a.placement(x).unwrap(), a.placement(y).unwrap());
            px.y.total_cmp(&py.y)
        });
        ids
    };
    let first = order(arranger.arrange(&input));
    for id in 6..=9 {
        input.items.push(Item::new(id, 20.0, 3.0));
        input.links.push((1, id));
        input.links.push((id, 10 + id));
        input.items.push(Item::new(10 + id, 20.0, 3.0));
        assert_eq!(order(arranger.arrange(&input)), first);
    }
}

#[test]
fn zones_stay_contiguous_while_order_is_kept() {
    let mut input: Input<u32, &str> = Input::default();
    for (id, zone) in [(1, "a"), (2, "a"), (3, "b"), (4, "b"), (5, "a")] {
        input
            .items
            .push(Item::new(id, 20.0, 3.0).in_zones(vec![zone]));
    }
    input.links.extend([(1, 3), (1, 4), (2, 5)]);
    let mut arranger = Arranger::new();
    arranger.arrange(&input);
    for id in 6..12 {
        let zone = if id % 2 == 0 { "a" } else { "b" };
        input
            .items
            .push(Item::new(id, 20.0, 3.0).in_zones(vec![zone]));
        input.links.push((1 + (id % 2), id));
        let a = arranger.arrange(&input);
        // Each layer of each component reads as runs of whole zones.
        let root = |id: u32| {
            let mut id = id;
            while let Some((from, _)) = input.links.iter().find(|(_, to)| *to == id) {
                id = *from;
            }
            id
        };
        let mut layers: BTreeMap<(u32, usize), Vec<(f64, &str)>> = BTreeMap::new();
        for p in &a.items {
            let zone = input.items.iter().find(|i| i.id == p.id).unwrap().zones[0];
            layers
                .entry((root(p.id), p.layer))
                .or_default()
                .push((p.y, zone));
        }
        for column in layers.values_mut() {
            column.sort_by(|x, y| x.0.total_cmp(&y.0));
            let runs = column.windows(2).filter(|w| w[0].1 != w[1].1).count();
            let zones: BTreeSet<&str> = column.iter().map(|(_, z)| *z).collect();
            assert!(runs < zones.len(), "a zone is split: {column:?}");
        }
    }
}

#[test]
fn pinned_items_stand_where_pinned_and_route_one_curve() {
    let mut input = chain(&[1, 2, 3]);
    input.items.push(Item::new(7, 20.0, 3.0));
    let mut arranger = Arranger::new();
    arranger.pin(2, 100.0, -40.0);
    arranger.pin(7, -60.0, 5.0);
    let a = arranger.arrange(&input).clone();
    let two = a.placement(&2).unwrap();
    assert_eq!((two.x, two.y), (100.0, -40.0));
    let seven = a.placement(&7).unwrap();
    assert_eq!((seven.x, seven.y), (-60.0, 5.0));
    for c in &a.connectors {
        let (from, to) = (a.items[c.from].rect(), a.items[c.to].rect());
        assert_eq!(
            c.points.len(),
            2,
            "{} → {}",
            a.items[c.from].id,
            a.items[c.to].id
        );
        assert!((c.points[0].0 - from.max_x).abs() < 1e-9);
        assert!((c.points[1].0 - to.min_x).abs() < 1e-9);
    }
    assert!(a.bounds.min_x <= -60.0 && a.bounds.min_y <= -40.0);
    // Pins survive relayout, growth and a full re-arrange.
    input.items.push(Item::new(4, 20.0, 3.0));
    input.links.push((3, 4));
    for a in [
        arranger.arrange(&input).clone(),
        arranger.rearrange(&input).clone(),
    ] {
        let two = a.placement(&2).unwrap();
        assert_eq!((two.x, two.y), (100.0, -40.0));
    }
    assert_eq!(arranger.unpin(&2), Some((100.0, -40.0)));
    assert!(arranger.pins().contains_key(&7));
}

#[test]
fn a_previous_arrangement_in_another_direction_is_ignored() {
    let input = chain(&[1, 2, 3]);
    let across = arrange(&Input {
        direction: Direction::TopToBottom,
        ..input.clone()
    });
    assert_eq!(
        arrange_with(&input, &Hints::from_previous(&across)),
        arrange(&input)
    );
}
