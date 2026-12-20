//! The whole pipeline: index and fold items, split components, lay each
//! out, pack the blocks, and report regions.

use std::collections::{BTreeMap, BTreeSet};

use crate::hints::{Hints, Prior};
use crate::input::{Direction, Flow, Input, Item, Options, Size};
use crate::layers::{Block, Context, layout_component};
use crate::output::{Arrangement, Connector, Fold, Placement, Rect, Region};

/// Arrange `input` (see the crate docs for the pipeline and the connector
/// route contract).
#[must_use]
pub fn arrange<Id, Z, K>(input: &Input<Id, Z, K>) -> Arrangement<Id, Z>
where
    Id: Ord + Clone,
    Z: Ord + Clone,
    K: Ord,
{
    arrange_inner(input, None)
}

/// Arrange `input` following `hints`.
///
/// The result stays close to the previous arrangement, with pinned items
/// where they were pinned (see [`Hints`] for what stays put). Without a
/// previous arrangement and without pins, this is [`arrange`].
#[must_use]
pub fn arrange_with<Id, Z, K>(input: &Input<Id, Z, K>, hints: &Hints<Id>) -> Arrangement<Id, Z>
where
    Id: Ord + Clone,
    Z: Ord + Clone,
    K: Ord,
{
    arrange_inner(input, Some(hints))
}

#[allow(clippy::too_many_lines)] // index, fold, split, lay out, pack: one pipeline
fn arrange_inner<Id, Z, K>(input: &Input<Id, Z, K>, hints: Option<&Hints<Id>>) -> Arrangement<Id, Z>
where
    Id: Ord + Clone,
    Z: Ord + Clone,
    K: Ord,
{
    let options = input.options;
    let direction = input.direction;
    let flow = input.flow();

    // Items in id order (the first item wins for a repeated id); a member
    // is an item's position in that order.
    let mut ordinal_of: BTreeMap<&Id, usize> = BTreeMap::new();
    let mut members: Vec<usize> = Vec::new(); // member → index into input.items
    {
        let mut by_id: BTreeMap<&Id, usize> = BTreeMap::new();
        for (i, item) in input.items.iter().enumerate() {
            by_id.entry(&item.id).or_insert(i);
        }
        for (id, i) in by_id {
            ordinal_of.insert(id, members.len());
            members.push(i);
        }
    }
    let item = |m: usize| &input.items[members[m]];

    // Each member's representative: itself, or the first member of the
    // outermost folded zone on its path.
    let mut rep_of: Vec<usize> = Vec::with_capacity(members.len());
    let mut first: BTreeMap<&[Z], usize> = BTreeMap::new();
    let mut folds: BTreeMap<usize, (&[Z], Vec<usize>)> = BTreeMap::new();
    for m in 0..members.len() {
        let zones = item(m).zones.as_slice();
        let folded = if input.folded.is_empty() {
            None
        } else {
            (1..=zones.len())
                .map(|k| &zones[..k])
                .find(|prefix| input.folded.contains(*prefix))
        };
        let rep = folded.map_or(m, |zone| {
            let rep = *first.entry(zone).or_insert(m);
            folds.entry(rep).or_insert((zone, Vec::new())).1.push(m);
            rep
        });
        rep_of.push(rep);
    }
    // Placements (local ids): representatives, in member order.
    let subset: Vec<usize> = (0..members.len()).filter(|m| rep_of[*m] == *m).collect();
    let mut local_of = vec![usize::MAX; members.len()];
    for (l, m) in subset.iter().enumerate() {
        local_of[*m] = l;
    }
    let n = subset.len();
    let local = |m: usize| local_of[rep_of[m]];

    // Links between placements, deduplicated, without self links.
    let mut link_set: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (from, to) in &input.links {
        if let (Some(a), Some(b)) = (ordinal_of.get(from), ordinal_of.get(to)) {
            let (a, b) = (local(*a), local(*b));
            if a != b {
                link_set.insert((a, b));
            }
        }
    }
    let edges: Vec<(usize, usize)> = link_set.into_iter().collect();

    // Connected components.
    let mut parent: Vec<usize> = (0..n).collect();
    for (a, b) in &edges {
        union(&mut parent, *a, *b);
    }
    let mut components: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for v in 0..n {
        let root = find(&mut parent, v);
        components.entry(root).or_default().push(v);
    }

    // Per placement: its zones (a fold takes its first member's), size and
    // sort key.
    let zones_of: Vec<&[Z]> = subset.iter().map(|m| item(*m).zones.as_slice()).collect();
    let sizes: Vec<Size> = subset
        .iter()
        .map(|m| {
            folds
                .get(m)
                .and_then(|(zone, _)| input.fold_sizes.get(*zone))
                .copied()
                .unwrap_or_else(|| item(*m).size)
        })
        .collect();
    let sort_keys: Vec<&K> = subset.iter().map(|m| &item(*m).sort_key).collect();

    // Zone keys: per depth, a dense id of the zone path cut to that depth
    // (a shorter path keys by itself, so items directly in a zone form
    // their own run beside its inner zones). Ids follow path order.
    let depth = zones_of.iter().map(|z| z.len()).max().unwrap_or(0);
    let zone_keys: Vec<Vec<usize>> = if options.contiguous_zones {
        let mut keys = vec![Vec::with_capacity(depth); n];
        for d in 0..depth {
            let cut = |z: &[Z]| -> usize { z.len().min(d + 1) };
            let ids: BTreeMap<&[Z], usize> = zones_of
                .iter()
                .map(|z| &z[..cut(z)])
                .collect::<BTreeSet<_>>()
                .into_iter()
                .enumerate()
                .map(|(i, z)| (z, i))
                .collect();
            for (l, z) in zones_of.iter().enumerate() {
                keys[l].push(ids[&z[..cut(z)]]);
            }
        }
        keys
    } else {
        vec![vec![0; depth]; n]
    };

    let (main, cross): (Vec<f64>, Vec<f64>) = sizes
        .iter()
        .map(|s| match direction {
            Direction::LeftToRight => (s.width, s.height),
            Direction::TopToBottom => (s.height, s.width),
        })
        .unzip();
    // Hints per placement: where it was before (when the previous
    // arrangement flowed the same way) and where it is pinned.
    let stable = hints.is_some_and(|h| h.stable_in(flow));
    let prior_of: Vec<Option<Prior>> = subset
        .iter()
        .map(|m| {
            hints
                .filter(|_| stable)
                .and_then(|h| h.prior(&item(*m).id, flow))
        })
        .collect();
    let pin_of: Vec<Option<(f64, f64)>> = subset
        .iter()
        .map(|m| hints.and_then(|h| h.pins().get(&item(*m).id).copied()))
        .collect();
    let prior_ranks: Option<Vec<Option<(usize, f64)>>> =
        stable.then(|| prior_ranks(&prior_of, direction));
    let ctx = Context {
        sort_keys: &sort_keys,
        zone_keys: &zone_keys,
        main: &main,
        cross: &cross,
        options,
        direction,
        reversed: input.reversed,
        prior: prior_ranks.as_deref(),
    };

    let mut placed: Vec<Option<(f64, f64, usize)>> = vec![None; n];
    let mut routes: BTreeMap<(usize, usize), Vec<(f64, f64)>> = BTreeMap::new();
    let mut blocks: Vec<Block> = Vec::new();
    let mut singletons: Vec<usize> = Vec::new();

    // Zones in a flow of their own: each arranged on its own, as one block.
    let flowed = flowed_zones(input, flow, &zones_of, &edges);
    let mut flowed_of: Vec<Option<usize>> = vec![None; n];
    let mut flowed_blocks: Vec<(usize, Arrangement<Id, Z>)> = Vec::with_capacity(flowed.len());
    for (k, (zone, zone_flow)) in flowed.iter().enumerate() {
        for (l, z) in zones_of.iter().enumerate() {
            if z.starts_with(zone) {
                flowed_of[l] = Some(k);
            }
        }
        let arranged = arrange_zone(input, zone, *zone_flow, &ordinal_of, &members);
        let block = zone_block(&arranged, &ordinal_of, &local_of, &zone_keys);
        flowed_blocks.push((blocks.len(), arranged));
        blocks.push(block);
    }

    let unchanged = match hints {
        Some(h) if stable => {
            unchanged_components(h, &components, &edges, &prior_of, &pin_of, &sizes, |l| {
                &item(subset[l]).id
            })
        }
        _ => BTreeSet::new(),
    };
    for (root, component) in &components {
        if flowed_of[component[0]].is_some() {
            continue;
        }
        if component.len() == 1 {
            singletons.push(component[0]);
            continue;
        }
        let member_set: BTreeSet<usize> = component.iter().copied().collect();
        let comp_edges: Vec<(usize, usize)> = edges
            .iter()
            .filter(|(a, _)| member_set.contains(a))
            .copied()
            .collect();
        if let (true, Some(h)) = (unchanged.contains(root), hints) {
            blocks.push(previous_block(
                h,
                component,
                &comp_edges,
                &prior_of,
                &zone_keys,
                |l| &item(subset[l]).id,
            ));
            continue;
        }
        blocks.push(layout_component(component, &comp_edges, &ctx));
    }

    // Pinned unlinked items stand where they are pinned, outside the grid.
    singletons.retain(|l| pin_of[*l].is_none());
    if stable {
        // Unlinked items placed before stay where they were, each its own
        // block; new ones share a grid.
        singletons.retain(|l| {
            if prior_of[*l].is_none() {
                return true;
            }
            blocks.push(Block {
                nodes: vec![(*l, (0.0, 0.0, 0))],
                routes: BTreeMap::new(),
                width: sizes[*l].width,
                height: sizes[*l].height,
                grid: true,
                origin: (0.0, 0.0),
                zones: zone_keys[*l].clone(),
                first: *l,
            });
            false
        });
    }
    // Unlinked items form one grid block, by zone, then in sort-key order.
    if !singletons.is_empty() {
        singletons.sort_by(|a, b| {
            zone_keys[*a]
                .cmp(&zone_keys[*b])
                .then_with(|| sort_keys[*a].cmp(sort_keys[*b]))
        });
        blocks.push(grid_block(
            &singletons,
            &sizes,
            &zone_keys,
            input,
            blocks.is_empty(),
        ));
    }

    let offsets = if stable {
        pack_stable(&blocks, &sizes, &prior_of, &pin_of, options)
    } else {
        let all: Vec<usize> = (0..blocks.len()).collect();
        pack_shelves(&blocks, &all, &sizes, options, None)
    };
    // Each flowed zone's block, where it was packed (blocks of zones have
    // their origin at (0, 0)).
    let flowed_rects: Vec<Rect> = flowed_blocks
        .iter()
        .map(|(bi, _)| {
            let ((x, y), block) = (offsets[*bi], &blocks[*bi]);
            Rect {
                min_x: x,
                min_y: y,
                max_x: x + block.width,
                max_y: y + block.height,
            }
        })
        .collect();
    for (block, (x, y)) in blocks.iter().zip(offsets) {
        for (l, (bx, by, layer)) in &block.nodes {
            placed[*l] = Some((x + bx, y + by, *layer));
        }
        for (key, points) in &block.routes {
            routes.insert(
                *key,
                points.iter().map(|(px, py)| (x + px, y + py)).collect(),
            );
        }
    }

    let mut out = Arrangement {
        direction,
        reversed: input.reversed,
        ..Arrangement::default()
    };
    for (l, m) in subset.iter().enumerate() {
        let (x, y, layer) = placed[l].unwrap_or((0.0, 0.0, 0));
        let id = item(*m).id.clone();
        out.by_id.insert(id.clone(), out.items.len());
        out.items.push(Placement {
            id,
            x,
            y,
            size: sizes[l],
            layer,
        });
    }
    for (l, pin) in pin_of.iter().enumerate() {
        if let Some((x, y)) = *pin {
            out.items[l].x = x;
            out.items[l].y = y;
        }
    }
    out.incoming = vec![Vec::new(); n];
    out.outgoing = vec![Vec::new(); n];
    for (from, to) in edges {
        let points = if pin_of[from].is_some() || pin_of[to].is_some() {
            // A pinned end: one curve from far side to near side.
            pinned_route(&out.items[from], &out.items[to], flow)
        } else {
            routes.remove(&(from, to)).unwrap_or_default()
        };
        let c = out.connectors.len();
        out.outgoing[from].push(c);
        out.incoming[to].push(c);
        out.connectors.push(Connector { from, to, points });
    }
    out.bounds = bounds_of(&out.items);
    let mut fold_depth: BTreeMap<usize, usize> = BTreeMap::new();
    for (rep, (zone, fold_members)) in folds {
        let position = local_of[rep];
        let ids: Vec<Id> = fold_members.iter().map(|m| item(*m).id.clone()).collect();
        for id in &ids {
            out.by_id.insert(id.clone(), position);
        }
        fold_depth.insert(position, zone.len());
        out.folds.insert(
            position,
            Fold {
                zone: zone.to_vec(),
                members: ids,
            },
        );
    }
    let in_flowed: Vec<bool> = flowed_of.iter().map(Option::is_some).collect();
    let flowed_entries: Vec<(Rect, &[Z], usize)> = flowed
        .iter()
        .zip(&flowed_rects)
        .map(|((zone, _), rect)| {
            let count = (0..members.len())
                .filter(|m| item(*m).zones.starts_with(zone))
                .count();
            (*rect, *zone, count)
        })
        .collect();
    out.regions = regions(&out, &zones_of, &fold_depth, &in_flowed, &flowed_entries);
    if !flowed.is_empty() {
        // Zones in their own flow, and the zones inside them, take their
        // regions from their own arrangement.
        let outermost = outermost_ids(&zones_of);
        for (((zone, zone_flow), (_, arranged)), rect) in
            flowed.iter().zip(&flowed_blocks).zip(&flowed_rects)
        {
            let (dx, dy) = (
                rect.min_x - arranged.bounds.min_x,
                rect.min_y - arranged.bounds.min_y,
            );
            out.zone_flows.insert(zone.to_vec(), *zone_flow);
            out.zone_flows.extend(arranged.zone_flows.clone());
            for region in &arranged.regions {
                if region.depth + 1 < zone.len() {
                    continue;
                }
                let mut region = region.clone();
                region.outermost = outermost[&region.zone[0]];
                for span in &mut region.spans {
                    span.min_x += dx;
                    span.max_x += dx;
                    span.min_y += dy;
                    span.max_y += dy;
                }
                out.regions.push(region);
            }
        }
        out.regions
            .sort_by(|a, b| (a.depth, &a.zone).cmp(&(b.depth, &b.zone)));
    }
    out
}

/// Zones of `input.zone_flows` laid out in their own flow: those flowing
/// otherwise than `flow`, with placements, not folded or inside a folded
/// zone, that no link crosses, outermost first (a zone inside a chosen one is
/// left to that zone's own arrangement).
fn flowed_zones<'a, Id, Z: Ord, K>(
    input: &'a Input<Id, Z, K>,
    flow: Flow,
    zones_of: &[&[Z]],
    edges: &[(usize, usize)],
) -> Vec<(&'a [Z], Flow)> {
    let mut chosen: Vec<(&[Z], Flow)> = Vec::new();
    for (zone, zone_flow) in &input.zone_flows {
        let zone = zone.as_slice();
        if *zone_flow == flow
            || zone.is_empty()
            || (1..=zone.len()).any(|k| input.folded.contains(&zone[..k]))
            || chosen.iter().any(|(c, _)| zone.starts_with(c))
        {
            continue;
        }
        let inside = |l: usize| zones_of[l].starts_with(zone);
        if !(0..zones_of.len()).any(inside) || edges.iter().any(|(a, b)| inside(*a) != inside(*b)) {
            continue;
        }
        chosen.push((zone, *zone_flow));
    }
    chosen
}

/// The items of `zone` arranged on their own in `flow` (sort keys become
/// dense ranks, so ties stay ties).
fn arrange_zone<Id, Z, K>(
    input: &Input<Id, Z, K>,
    zone: &[Z],
    flow: Flow,
    ordinal_of: &BTreeMap<&Id, usize>,
    members: &[usize],
) -> Arrangement<Id, Z>
where
    Id: Ord + Clone,
    Z: Ord + Clone,
    K: Ord,
{
    let item = |m: usize| &input.items[members[m]];
    let inside: Vec<usize> = (0..members.len())
        .filter(|m| item(*m).zones.starts_with(zone))
        .collect();
    let mut by_key: Vec<usize> = inside.clone();
    by_key.sort_by(|a, b| item(*a).sort_key.cmp(&item(*b).sort_key));
    let mut rank: BTreeMap<usize, usize> = BTreeMap::new();
    for (i, m) in by_key.iter().enumerate() {
        let r = if i > 0 && item(by_key[i - 1]).sort_key == item(*m).sort_key {
            rank[&by_key[i - 1]]
        } else {
            i
        };
        rank.insert(*m, r);
    }
    let mut sub: Input<Id, Z, usize> = Input {
        direction: flow.direction(),
        reversed: flow.is_reversed(),
        options: input.options,
        ..Input::default()
    };
    for m in &inside {
        let it = item(*m);
        sub.items.push(Item {
            id: it.id.clone(),
            size: it.size,
            zones: it.zones.clone(),
            sort_key: rank[m],
        });
    }
    let member_set: BTreeSet<usize> = inside.iter().copied().collect();
    for (from, to) in &input.links {
        if let (Some(a), Some(b)) = (ordinal_of.get(from), ordinal_of.get(to))
            && member_set.contains(a)
            && member_set.contains(b)
        {
            sub.links.push((from.clone(), to.clone()));
        }
    }
    sub.folded = input
        .folded
        .iter()
        .filter(|f| f.starts_with(zone))
        .cloned()
        .collect();
    sub.fold_sizes = input
        .fold_sizes
        .iter()
        .filter(|(f, _)| f.starts_with(zone))
        .map(|(f, s)| (f.clone(), *s))
        .collect();
    sub.zone_flows = input
        .zone_flows
        .iter()
        .filter(|(z, _)| z.len() > zone.len() && z.starts_with(zone))
        .map(|(z, f)| (z.clone(), *f))
        .collect();
    arrange_inner(&sub, None)
}

/// A zone's own arrangement as a block (local ids, its corner at (0, 0)).
fn zone_block<Id: Ord, Z>(
    arranged: &Arrangement<Id, Z>,
    ordinal_of: &BTreeMap<&Id, usize>,
    local_of: &[usize],
    zone_keys: &[Vec<usize>],
) -> Block {
    let b = arranged.bounds;
    let local = |id: &Id| {
        ordinal_of
            .get(id)
            .map(|m| local_of[*m])
            .filter(|l| *l != usize::MAX)
    };
    let nodes: Vec<(usize, (f64, f64, usize))> = arranged
        .items
        .iter()
        .filter_map(|p| local(&p.id).map(|l| (l, (p.x - b.min_x, p.y - b.min_y, p.layer))))
        .collect();
    let routes = arranged
        .connectors
        .iter()
        .filter_map(|c| {
            let key = (
                local(&arranged.items[c.from].id)?,
                local(&arranged.items[c.to].id)?,
            );
            let points = c
                .points
                .iter()
                .map(|(x, y)| (x - b.min_x, y - b.min_y))
                .collect();
            Some((key, points))
        })
        .collect();
    let first = nodes.iter().map(|(l, _)| *l).min().unwrap_or(0);
    Block {
        nodes,
        routes,
        width: b.width(),
        height: b.height(),
        grid: false,
        origin: (0.0, 0.0),
        zones: zone_keys.get(first).cloned().unwrap_or_default(),
        first,
    }
}

/// Index of each outermost zone among the outermost zones placed, in zone
/// order.
fn outermost_ids<'a, Z: Ord>(zones_of: &[&'a [Z]]) -> BTreeMap<&'a Z, usize> {
    zones_of
        .iter()
        .filter_map(|z| z.first())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .enumerate()
        .map(|(i, z)| (z, i))
        .collect()
}

/// Components (by root) whose items all were placed before at their current
/// size, unpinned, whose links are exactly the previous links touching them.
fn unchanged_components<'a, Id: Ord + Clone + 'a>(
    hints: &Hints<Id>,
    components: &BTreeMap<usize, Vec<usize>>,
    edges: &[(usize, usize)],
    prior_of: &[Option<Prior>],
    pin_of: &[Option<(f64, f64)>],
    sizes: &[Size],
    id_of: impl Fn(usize) -> &'a Id,
) -> BTreeSet<usize> {
    let mut root_of: BTreeMap<&Id, usize> = BTreeMap::new();
    let mut candidates: BTreeMap<usize, usize> = BTreeMap::new(); // root → prior links inside
    for (root, component) in components {
        let same = component.len() > 1
            && component.iter().all(|l| {
                pin_of[*l].is_none()
                    && prior_of[*l].is_some_and(|p| {
                        p.size.0.to_bits() == sizes[*l].width.to_bits()
                            && p.size.1.to_bits() == sizes[*l].height.to_bits()
                    })
            });
        if same {
            candidates.insert(*root, 0);
        }
        for l in component {
            root_of.insert(id_of(*l), *root);
        }
    }
    let edge_set: BTreeSet<(&Id, &Id)> =
        edges.iter().map(|(a, b)| (id_of(*a), id_of(*b))).collect();
    for (a, b) in hints.routes().keys() {
        let (ra, rb) = (root_of.get(a).copied(), root_of.get(b).copied());
        match (ra, rb) {
            (Some(ra), Some(rb)) if ra == rb && edge_set.contains(&(a, b)) => {
                if let Some(count) = candidates.get_mut(&ra) {
                    *count += 1;
                }
            }
            _ => {
                // A link that is gone, or now joins other components.
                for r in [ra, rb].into_iter().flatten() {
                    candidates.remove(&r);
                }
            }
        }
    }
    candidates
        .into_iter()
        .filter(|(root, inside)| {
            let members: BTreeSet<usize> = components[root].iter().copied().collect();
            edges.iter().filter(|(a, _)| members.contains(a)).count() == *inside
        })
        .map(|(root, _)| root)
        .collect()
}

/// An unchanged component as a block holding its previous placements and
/// routes as they were (its origin at their previous top-left corner).
fn previous_block<'a, Id: Ord + Clone + 'a>(
    hints: &Hints<Id>,
    component: &[usize],
    comp_edges: &[(usize, usize)],
    prior_of: &[Option<Prior>],
    zone_keys: &[Vec<usize>],
    id_of: impl Fn(usize) -> &'a Id,
) -> Block {
    let mut nodes = Vec::with_capacity(component.len());
    let (mut min_x, mut min_y) = (f64::INFINITY, f64::INFINITY);
    let (mut max_x, mut max_y) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for l in component {
        if let Some(p) = prior_of[*l] {
            nodes.push((*l, (p.x, p.y, p.layer)));
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x + p.size.0);
            max_y = max_y.max(p.y + p.size.1);
        }
    }
    let routes = comp_edges
        .iter()
        .map(|(a, b)| {
            let key = (id_of(*a).clone(), id_of(*b).clone());
            let points = hints.routes().get(&key).cloned().unwrap_or_default();
            ((*a, *b), points)
        })
        .collect();
    let first = component.iter().copied().min().unwrap_or(0);
    Block {
        nodes,
        routes,
        width: max_x - min_x,
        height: max_y - min_y,
        grid: false,
        origin: (min_x, min_y),
        zones: zone_keys[first].clone(),
        first,
    }
}

/// Each placement's rank across the flow among those placed before (by
/// their previous center across the flow, then along it, then position),
/// with its previous layer.
fn prior_ranks(prior_of: &[Option<Prior>], direction: Direction) -> Vec<Option<(usize, f64)>> {
    let key = |p: &Prior| match direction {
        Direction::LeftToRight => (p.center.1, p.center.0),
        Direction::TopToBottom => (p.center.0, p.center.1),
    };
    let mut order: Vec<(usize, &Prior)> = prior_of
        .iter()
        .enumerate()
        .filter_map(|(l, p)| p.as_ref().map(|p| (l, p)))
        .collect();
    order.sort_by(|(la, a), (lb, b)| {
        let (ka, kb) = (key(a), key(b));
        ka.0.total_cmp(&kb.0)
            .then(ka.1.total_cmp(&kb.1))
            .then(la.cmp(lb))
    });
    let mut ranks = vec![None; prior_of.len()];
    for (rank, (l, p)) in order.into_iter().enumerate() {
        #[allow(clippy::cast_precision_loss)] // a rank among items, far below 2^52
        {
            ranks[l] = Some((p.layer, rank as f64));
        }
    }
    ranks
}

/// A route straight from `from`'s far side to `to`'s near side (one gap
/// pair), for links with a pinned end.
fn pinned_route<Id>(from: &Placement<Id>, to: &Placement<Id>, flow: Flow) -> Vec<(f64, f64)> {
    let (a, b) = (from.rect(), to.rect());
    match flow {
        Flow::LeftToRight => vec![
            (a.max_x, f64::midpoint(a.min_y, a.max_y)),
            (b.min_x, f64::midpoint(b.min_y, b.max_y)),
        ],
        Flow::RightToLeft => vec![
            (a.min_x, f64::midpoint(a.min_y, a.max_y)),
            (b.max_x, f64::midpoint(b.min_y, b.max_y)),
        ],
        Flow::TopToBottom => vec![
            (f64::midpoint(a.min_x, a.max_x), a.max_y),
            (f64::midpoint(b.min_x, b.max_x), b.min_y),
        ],
        Flow::BottomToTop => vec![
            (f64::midpoint(a.min_x, a.max_x), a.min_y),
            (f64::midpoint(b.min_x, b.max_x), b.max_y),
        ],
    }
}

/// Offsets of `blocks` packed onto shelves (see the crate docs), for the
/// blocks listed in `subset`; the others get `(0, 0)`. With `origin`, the
/// shelves start there instead of at `(0, 0)`.
fn pack_shelves(
    blocks: &[Block],
    subset: &[usize],
    sizes: &[Size],
    options: Options,
    origin: Option<(f64, f64)>,
) -> Vec<(f64, f64)> {
    let mut offsets = vec![(0.0, 0.0); blocks.len()];
    // Pack blocks onto shelves; within a shelf, short blocks stack into
    // columns so small components fill the space beside a tall one instead
    // of trailing off in a single row.
    let area: f64 = subset
        .iter()
        .map(|b| blocks[*b].width * blocks[*b].height)
        .sum();
    let widest = subset.iter().map(|b| blocks[*b].width).fold(0.0, f64::max);
    let tallest = subset.iter().map(|b| blocks[*b].height).fold(0.0, f64::max);
    let tallest_item = sizes.iter().map(|s| s.height).fold(0.0, f64::max);
    let target_h = (area / options.aspect).sqrt().max(tallest_item);
    let target_w = widest.max(target_h * options.aspect);
    let mut order: Vec<usize> = subset.to_vec();
    // Big components first, tallest first; the small ones by zone so
    // related components sit together; unlinked items last.
    order.sort_by(|a, b| {
        let (a, b) = (&blocks[*a], &blocks[*b]);
        let big = |x: &Block| !x.grid && x.height >= tallest * 0.25;
        big(b).cmp(&big(a)).then(a.grid.cmp(&b.grid)).then_with(|| {
            if big(a) {
                b.height.total_cmp(&a.height)
            } else {
                (&a.zones, a.first).cmp(&(&b.zones, b.first))
            }
        })
    });
    let gap = options.component_gap;
    let (mut shelf_y, mut shelf_h) = (0.0_f64, 0.0_f64);
    let (mut col_x, mut col_y, mut col_w) = (0.0_f64, 0.0_f64, 0.0_f64);
    for bi in order {
        let block = &blocks[bi];
        if shelf_h == 0.0 {
            shelf_h = block.height.max(target_h);
        } else if col_y > 0.0 && col_y + block.height > shelf_h {
            col_x += gap.mul_add(2.0, col_w);
            col_y = 0.0;
            col_w = 0.0;
        }
        if col_x > 0.0 && col_y == 0.0 && col_x + block.width > target_w {
            shelf_y += gap.mul_add(2.0, shelf_h);
            shelf_h = block.height.max(target_h);
            col_x = 0.0;
            col_w = 0.0;
        }
        offsets[bi] = match origin {
            None => (col_x, shelf_y + col_y),
            Some((ox, oy)) => (ox + col_x, oy + (shelf_y + col_y)),
        };
        col_y += block.height + gap;
        col_w = col_w.max(block.width);
    }
    offsets
}

/// Offsets of `blocks` staying where their items were before: each block
/// holding items placed before goes where the (lower) median of its
/// unpinned items' moves puts them back, then steps right or down (the
/// shorter way) until it clears the blocks already placed; blocks of only
/// new items are packed onto shelves below everything.
fn pack_stable(
    blocks: &[Block],
    sizes: &[Size],
    prior_of: &[Option<Prior>],
    pin_of: &[Option<(f64, f64)>],
    options: Options,
) -> Vec<(f64, f64)> {
    let gap = options.component_gap;
    let mut offsets = vec![(0.0, 0.0); blocks.len()];
    let mut kept: Vec<(usize, (f64, f64))> = Vec::new();
    let mut fresh: Vec<usize> = Vec::new();
    for (bi, block) in blocks.iter().enumerate() {
        let (mut dx, mut dy): (Vec<f64>, Vec<f64>) = block
            .nodes
            .iter()
            .filter(|(l, _)| pin_of[*l].is_none())
            .filter_map(|(l, (bx, by, _))| prior_of[*l].map(|p| (p.x - bx, p.y - by)))
            .unzip();
        if dx.is_empty() {
            fresh.push(bi);
            continue;
        }
        dx.sort_by(f64::total_cmp);
        dy.sort_by(f64::total_cmp);
        let mid = (dx.len() - 1) / 2;
        kept.push((bi, (dx[mid], dy[mid])));
    }
    // Top to bottom, then left to right, by where each block wants to be.
    let corner = |(bi, (dx, dy)): &(usize, (f64, f64))| {
        (dx + blocks[*bi].origin.0, dy + blocks[*bi].origin.1)
    };
    kept.sort_by(|a, b| {
        let ((ax, ay), (bx, by)) = (corner(a), corner(b));
        ay.total_cmp(&by)
            .then(ax.total_cmp(&bx))
            .then(a.0.cmp(&b.0))
    });
    let mut taken: Vec<Rect> = Vec::with_capacity(kept.len());
    for (bi, (dx, dy)) in kept {
        let block = &blocks[bi];
        let want = (dx + block.origin.0, dy + block.origin.1);
        let (x, y) = clear_of(&taken, want, (block.width, block.height), gap);
        offsets[bi] = if (x, y) == want {
            (dx, dy)
        } else {
            (x - block.origin.0, y - block.origin.1)
        };
        taken.push(Rect {
            min_x: x,
            min_y: y,
            max_x: x + block.width,
            max_y: y + block.height,
        });
    }
    if !fresh.is_empty() {
        let origin = if taken.is_empty() {
            (0.0, 0.0)
        } else {
            let min_x = taken.iter().map(|r| r.min_x).fold(f64::INFINITY, f64::min);
            let max_y = taken
                .iter()
                .map(|r| r.max_y)
                .fold(f64::NEG_INFINITY, f64::max);
            (min_x, gap.mul_add(2.0, max_y))
        };
        let packed = pack_shelves(blocks, &fresh, sizes, options, Some(origin));
        for bi in fresh {
            offsets[bi] = packed[bi];
        }
    }
    offsets
}

/// Where a `size` block wanted at `at` goes so that it keeps `gap` from
/// every rectangle in `taken`: it steps right or down past whichever
/// rectangle it meets, the shorter way (down on a tie), until it meets none.
fn clear_of(taken: &[Rect], at: (f64, f64), size: (f64, f64), gap: f64) -> (f64, f64) {
    let (mut x, mut y) = at;
    let (w, h) = size;
    // Every step moves past an edge of `taken`, so this ends; the cap only
    // guards against non-finite input.
    for _ in 0..=(taken.len() * taken.len() * 2 + 2) {
        let Some(hit) = taken.iter().find(|r| {
            x < r.max_x + gap && r.min_x < x + w + gap && y < r.max_y + gap && r.min_y < y + h + gap
        }) else {
            return (x, y);
        };
        let right = hit.max_x + gap - x;
        let down = hit.max_y + gap - y;
        if right < down {
            x += right;
        } else {
            y += down;
        }
    }
    let below = taken
        .iter()
        .map(|r| r.max_y)
        .fold(f64::NEG_INFINITY, f64::max);
    (x, below + gap)
}

/// Layer spans of every zone.
///
/// Items in a zone laid out in its own flow (`in_flowed`) are left out; each
/// such zone (`flowed`: its block, path and item count) adds its block to the
/// zones around it instead.
fn regions<Id, Z: Ord + Clone>(
    out: &Arrangement<Id, Z>,
    zones_of: &[&[Z]],
    fold_depth: &BTreeMap<usize, usize>,
    in_flowed: &[bool],
    flowed: &[(Rect, &[Z], usize)],
) -> Vec<Region<Z>> {
    // (depth, zone) → layer start (as bits, exact) → (layer end, cross
    // start, cross end). Against the axis, items in a layer share their far
    // edge instead, so layers key by their end and keep their start.
    type Spans = BTreeMap<u64, (f64, f64, f64)>;
    let horizontal = out.direction.is_horizontal();
    let reversed = out.reversed;
    let mut spans: BTreeMap<(usize, &[Z]), Spans> = BTreeMap::new();
    let mut counts: BTreeMap<(usize, &[Z]), usize> = BTreeMap::new();
    // (rect, zones, depths it adds to, item count) per entry.
    let entries = out
        .items
        .iter()
        .enumerate()
        .filter(|(i, _)| !in_flowed[*i])
        .map(|(i, p)| {
            let zones = zones_of[i];
            // A fold already names its zone: it adds to the zones around it,
            // and always to its outermost zone.
            let depths = fold_depth
                .get(&i)
                .map_or(zones.len(), |k| k.saturating_sub(1).max(1));
            let count = out.folds.get(&i).map_or(1, |f| f.members.len());
            (p.rect(), zones, depths, count)
        })
        .chain(
            flowed
                .iter()
                .map(|(rect, zone, count)| (*rect, *zone, zone.len() - 1, *count)),
        );
    for (r, zones, depths, count) in entries {
        let (along, along_end, across, across_end) = if horizontal {
            (r.min_x, r.max_x, r.min_y, r.max_y)
        } else {
            (r.min_y, r.max_y, r.min_x, r.max_x)
        };
        let (along, along_end) = if reversed {
            (along_end, along)
        } else {
            (along, along_end)
        };
        for d in 0..depths.min(zones.len()) {
            let key = (d, &zones[..=d]);
            let span = spans
                .entry(key)
                .or_default()
                .entry(along.to_bits())
                .or_insert((
                    if reversed {
                        f64::INFINITY
                    } else {
                        f64::NEG_INFINITY
                    },
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                ));
            span.0 = if reversed {
                span.0.min(along_end)
            } else {
                span.0.max(along_end)
            };
            span.1 = span.1.min(across);
            span.2 = span.2.max(across_end);
            *counts.entry(key).or_default() += count;
        }
    }
    let outermost = outermost_ids(zones_of);
    spans
        .into_iter()
        .map(|((depth, zone), columns)| {
            let spans = layer_spans(columns, horizontal, reversed);
            Region {
                depth,
                zone: zone.to_vec(),
                outermost: outermost[&zone[0]],
                spans,
                count: counts[&(depth, zone)],
            }
        })
        .collect()
}

/// A zone's spans in flow order, from layer key (start, or far end against
/// the axis, as bits) to (other end, cross start, cross end).
fn layer_spans(
    columns: BTreeMap<u64, (f64, f64, f64)>,
    horizontal: bool,
    reversed: bool,
) -> Vec<Rect> {
    let mut spans: Vec<Rect> = columns
        .into_iter()
        .map(|(start, (end, c0, c1))| {
            let start = f64::from_bits(start);
            let (start, end) = if reversed { (end, start) } else { (start, end) };
            if horizontal {
                Rect {
                    min_x: start,
                    min_y: c0,
                    max_x: end,
                    max_y: c1,
                }
            } else {
                Rect {
                    min_x: c0,
                    min_y: start,
                    max_x: c1,
                    max_y: end,
                }
            }
        })
        .collect();
    if horizontal {
        spans.sort_by(|a, b| a.min_x.total_cmp(&b.min_x));
    } else {
        spans.sort_by(|a, b| a.min_y.total_cmp(&b.min_y));
    }
    if reversed {
        // In flow order.
        spans.reverse();
    }
    spans
}

/// Unlinked items as a grid of equal cells, in `members` order.
fn grid_block<Id, Z, K>(
    members: &[usize],
    sizes: &[Size],
    zone_keys: &[Vec<usize>],
    input: &Input<Id, Z, K>,
    alone: bool,
) -> Block {
    let options = input.options;
    let (gap_x, gap_y) = match input.direction {
        Direction::LeftToRight => (options.layer_gap, options.item_gap),
        Direction::TopToBottom => (options.item_gap, options.layer_gap),
    };
    let cell_w = members.iter().map(|l| sizes[*l].width).fold(0.0, f64::max);
    let cell_h = members.iter().map(|l| sizes[*l].height).fold(0.0, f64::max);
    let pitch_x = cell_w + gap_x;
    let pitch_y = cell_h + gap_y;
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )] // an item count, far below 2^52
    let cols = if alone {
        // Only unlinked items: a wide grid.
        ((members.len() as f64 * 2.0).sqrt().ceil() as usize).max(1)
    } else {
        (members.len() as f64).sqrt().ceil().clamp(1.0, 6.0) as usize
    };
    let mut nodes = Vec::new();
    for (i, l) in members.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)] // small grid coordinates
        let (cx, cy) = ((i % cols) as f64, (i / cols) as f64);
        nodes.push((*l, (cx * pitch_x, cy * pitch_y, 0)));
    }
    let rows = members.len().div_ceil(cols);
    #[allow(clippy::cast_precision_loss)] // small grid sizes
    let (width, height) = (
        (cols.min(members.len()) as f64).mul_add(pitch_x, -gap_x),
        (rows as f64).mul_add(pitch_y, -gap_y),
    );
    let depth = zone_keys.first().map_or(0, Vec::len);
    Block {
        nodes,
        routes: BTreeMap::new(),
        width,
        height,
        grid: true,
        origin: (0.0, 0.0),
        zones: vec![usize::MAX; depth],
        first: members.first().copied().unwrap_or(0),
    }
}

const fn find(parent: &mut [usize], mut v: usize) -> usize {
    while parent[v] != v {
        parent[v] = parent[parent[v]];
        v = parent[v];
    }
    v
}

fn union(parent: &mut [usize], a: usize, b: usize) {
    let (ra, rb) = (find(parent, a), find(parent, b));
    if ra != rb {
        parent[ra.max(rb)] = ra.min(rb);
    }
}

fn bounds_of<Id>(items: &[Placement<Id>]) -> Rect {
    if items.is_empty() {
        return Rect::default();
    }
    let mut b = Rect {
        min_x: f64::INFINITY,
        min_y: f64::INFINITY,
        max_x: f64::NEG_INFINITY,
        max_y: f64::NEG_INFINITY,
    };
    for p in items {
        let r = p.rect();
        b.min_x = b.min_x.min(r.min_x);
        b.min_y = b.min_y.min(r.min_y);
        b.max_x = b.max_x.max(r.max_x);
        b.max_y = b.max_y.max(r.max_y);
    }
    b
}
