//! The whole pipeline: index and fold items, split components, lay each
//! out, pack the blocks, and report regions.

use std::collections::{BTreeMap, BTreeSet};

use crate::input::{Direction, Input, Size};
use crate::layers::{Block, Context, layout_component};
use crate::output::{Arrangement, Connector, Fold, Placement, Rect, Region};

/// Arrange `input` (see the crate docs for the pipeline and the connector
/// route contract).
#[must_use]
#[allow(clippy::too_many_lines)] // index, fold, split, lay out, pack: one pipeline
pub fn arrange<Id, Z, K>(input: &Input<Id, Z, K>) -> Arrangement<Id, Z>
where
    Id: Ord + Clone,
    Z: Ord + Clone,
    K: Ord,
{
    let options = input.options;
    let direction = input.direction;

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
    let ctx = Context {
        sort_keys: &sort_keys,
        zone_keys: &zone_keys,
        main: &main,
        cross: &cross,
        options,
        direction,
    };

    let mut placed: Vec<Option<(f64, f64, usize)>> = vec![None; n];
    let mut routes: BTreeMap<(usize, usize), Vec<(f64, f64)>> = BTreeMap::new();
    let mut blocks: Vec<Block> = Vec::new();
    let mut singletons: Vec<usize> = Vec::new();

    for component in components.values() {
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
        blocks.push(layout_component(component, &comp_edges, &ctx));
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

    // Pack blocks onto shelves; within a shelf, short blocks stack into
    // columns so small components fill the space beside a tall one instead
    // of trailing off in a single row.
    let area: f64 = blocks.iter().map(|b| b.width * b.height).sum();
    let widest = blocks.iter().map(|b| b.width).fold(0.0, f64::max);
    let tallest = blocks.iter().map(|b| b.height).fold(0.0, f64::max);
    let tallest_item = sizes.iter().map(|s| s.height).fold(0.0, f64::max);
    let target_h = (area / options.aspect).sqrt().max(tallest_item);
    let target_w = widest.max(target_h * options.aspect);
    let mut order: Vec<usize> = (0..blocks.len()).collect();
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
        let (x, y) = (col_x, shelf_y + col_y);
        for (l, (bx, by, layer)) in &block.nodes {
            placed[*l] = Some((x + bx, y + by, *layer));
        }
        for (key, points) in &block.routes {
            routes.insert(
                *key,
                points.iter().map(|(px, py)| (x + px, y + py)).collect(),
            );
        }
        col_y += block.height + gap;
        col_w = col_w.max(block.width);
    }

    let mut out = Arrangement {
        direction,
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
    out.incoming = vec![Vec::new(); n];
    out.outgoing = vec![Vec::new(); n];
    for (from, to) in edges {
        let points = routes.remove(&(from, to)).unwrap_or_default();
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
    out.regions = regions(&out, &zones_of, &fold_depth);
    out
}

/// Layer spans of every zone.
fn regions<Id, Z: Ord + Clone>(
    out: &Arrangement<Id, Z>,
    zones_of: &[&[Z]],
    fold_depth: &BTreeMap<usize, usize>,
) -> Vec<Region<Z>> {
    // (depth, zone) → layer start (as bits, exact) → (layer end, cross
    // start, cross end).
    type Spans = BTreeMap<u64, (f64, f64, f64)>;
    let horizontal = out.direction == Direction::LeftToRight;
    let mut spans: BTreeMap<(usize, &[Z]), Spans> = BTreeMap::new();
    let mut counts: BTreeMap<(usize, &[Z]), usize> = BTreeMap::new();
    for (i, p) in out.items.iter().enumerate() {
        let zones = zones_of[i];
        // A fold already names its zone: it adds to the zones around it,
        // and always to its outermost zone.
        let depths = fold_depth
            .get(&i)
            .map_or(zones.len(), |k| k.saturating_sub(1).max(1));
        let r = p.rect();
        let (along, along_end, across, across_end) = if horizontal {
            (r.min_x, r.max_x, r.min_y, r.max_y)
        } else {
            (r.min_y, r.max_y, r.min_x, r.max_x)
        };
        for d in 0..depths.min(zones.len()) {
            let key = (d, &zones[..=d]);
            let span = spans
                .entry(key)
                .or_default()
                .entry(along.to_bits())
                .or_insert((f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY));
            span.0 = span.0.max(along_end);
            span.1 = span.1.min(across);
            span.2 = span.2.max(across_end);
            *counts.entry(key).or_default() += out.folds.get(&i).map_or(1, |f| f.members.len());
        }
    }
    let outermost: BTreeMap<&Z, usize> = zones_of
        .iter()
        .filter_map(|z| z.first())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .enumerate()
        .map(|(i, z)| (z, i))
        .collect();
    spans
        .into_iter()
        .map(|((depth, zone), columns)| {
            let mut spans: Vec<Rect> = columns
                .into_iter()
                .map(|(start, (end, c0, c1))| {
                    let start = f64::from_bits(start);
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
