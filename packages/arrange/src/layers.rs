//! One connected component, layered: cycle breaking, layering, dummy
//! points, crossing reduction and placement across the flow.
//!
//! Positions are computed in a flow frame — `main` along the flow, `cross`
//! across it — and converted to world x/y when the block is built.

use std::collections::BTreeMap;

use crate::input::{Coordinates, Direction, LayerOrdering, Options, Ranking};
use crate::layered::{
    LayeredGraph, brandes_kopf, count_crossings, network_simplex_ranks, transpose,
};

/// What every component shares, indexed by local id (the position of an
/// item among the placements).
pub struct Context<'a, K> {
    /// Sort key per local id.
    pub sort_keys: &'a [&'a K],
    /// Zone keys per local id, one per depth (all zero when zones need not
    /// stay contiguous).
    pub zone_keys: &'a [Vec<usize>],
    /// Extent along the flow per local id.
    pub main: &'a [f64],
    /// Extent across the flow per local id.
    pub cross: &'a [f64],
    /// Gaps.
    pub options: Options,
    /// Which axis is the flow.
    pub direction: Direction,
    /// Whether links run against the axis (the first layer at the far end).
    pub reversed: bool,
    /// Per local id, the layer and the order across the flow (a rank among
    /// every item placed before) of items that were placed before: layers
    /// are kept as floors and the order of these items in each layer is
    /// kept. `None` arranges from scratch.
    pub prior: Option<&'a [Option<(usize, f64)>]>,
}

impl<K: Ord> Context<'_, K> {
    const fn key(&self, l: usize) -> &K {
        self.sort_keys[l]
    }

    /// The previous layer and rank of local id `l`.
    fn prior(&self, l: usize) -> Option<(usize, f64)> {
        self.prior.and_then(|p| p[l])
    }
}

/// The least gap kept between the fitted keys of items whose order is kept.
const KEPT_ORDER_GAP: f64 = 1e-6;

/// The initial rank of an item placed for the first time: after every
/// previous item's rank.
const NEW_RANK: f64 = 1e12;

/// Upper bound on network simplex pivots per component.
const SIMPLEX_PIVOTS: usize = 2000;

/// Sweeps without fewer crossings after which barycenter ordering stops.
const STALE_SWEEPS: usize = 4;

/// A laid-out component (or the grid of unlinked items) at its own origin,
/// in world coordinates.
pub struct Block {
    /// (local id, (x, y, layer)).
    pub nodes: Vec<(usize, (f64, f64, usize))>,
    /// Routes by (upstream, downstream) local ids.
    pub routes: BTreeMap<(usize, usize), Vec<(f64, f64)>>,
    pub width: f64,
    pub height: f64,
    pub grid: bool,
    /// Its top-left corner in its own coordinates: `(0, 0)` for a block laid
    /// out here, the previous corner for a component placed as before.
    pub origin: (f64, f64),
    /// The zone keys of its first item, for ordering.
    pub zones: Vec<usize>,
    /// Its first item (local id; local ids follow id order).
    pub first: usize,
}

/// A vertex of a component's layered form: a real item or a dummy point.
#[derive(Debug, Clone)]
struct Vertex {
    /// Component-local index of a real item.
    real: Option<usize>,
    layer: usize,
    preds: Vec<usize>,
    succs: Vec<usize>,
    /// Center across the flow.
    y: f64,
}

#[allow(clippy::too_many_lines)] // the layering pipeline reads best as one sequence
pub fn layout_component<K: Ord>(
    members: &[usize],
    edges: &[(usize, usize)],
    ctx: &Context<'_, K>,
) -> Block {
    let options = ctx.options;
    // Re-index members 0..m.
    let idx: BTreeMap<usize, usize> = members.iter().enumerate().map(|(i, l)| (*l, i)).collect();
    let m = members.len();
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); m];
    for (a, b) in edges {
        succ[idx[a]].push(idx[b]);
    }

    // 1. Break cycles: reverse links that close a cycle in a DFS.
    let mut state = vec![0u8; m]; // 0 new, 1 on stack, 2 done
    let mut dag: Vec<(usize, usize, bool)> = Vec::new(); // (from, to, reversed)
    let mut roots: Vec<usize> = (0..m).collect();
    let stable = ctx.prior.is_some();
    if stable {
        // Items placed before first, in their previous layer and order.
        let order = |v: usize| {
            ctx.prior(members[v])
                .map_or((1, 0, 0.0), |(l, r)| (0, l, r))
        };
        roots.sort_by(|a, b| {
            let (oa, ob) = (order(*a), order(*b));
            (oa.0, oa.1)
                .cmp(&(ob.0, ob.1))
                .then(oa.2.total_cmp(&ob.2))
                .then_with(|| ctx.key(members[*a]).cmp(ctx.key(members[*b])))
        });
    } else {
        roots.sort_by(|a, b| ctx.key(members[*a]).cmp(ctx.key(members[*b])));
    }
    for root in roots {
        if state[root] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
        state[root] = 1;
        while let Some(&mut (v, ref mut next)) = stack.last_mut() {
            if *next < succ[v].len() {
                let w = succ[v][*next];
                *next += 1;
                match state[w] {
                    0 => {
                        dag.push((v, w, false));
                        state[w] = 1;
                        stack.push((w, 0));
                    }
                    1 => dag.push((w, v, true)),
                    _ => dag.push((v, w, false)),
                }
            } else {
                state[v] = 2;
                stack.pop();
            }
        }
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); m];
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); m];
    for (a, b, _) in &dag {
        if !succs[*a].contains(b) {
            succs[*a].push(*b);
            preds[*b].push(*a);
        }
    }

    // 2. Longest-path layering in topological order.
    let mut indeg: Vec<usize> = preds.iter().map(Vec::len).collect();
    let mut queue: Vec<usize> = (0..m).filter(|v| indeg[*v] == 0).collect();
    let mut topo = Vec::with_capacity(m);
    while let Some(v) = queue.pop() {
        topo.push(v);
        for w in &succs[v] {
            indeg[*w] -= 1;
            if indeg[*w] == 0 {
                queue.push(*w);
            }
        }
    }
    let mut layer = vec![0usize; m];
    // Network simplex, unless items placed before keep their layers.
    let simplex = options.ranking == Ranking::NetworkSimplex
        && !(stable && (0..m).any(|v| ctx.prior(members[v]).is_some()));
    if simplex {
        let rank_edges: BTreeMap<(usize, usize), (usize, f64)> = succs
            .iter()
            .enumerate()
            .flat_map(|(a, out)| out.iter().map(move |b| ((a, *b), (1, 1.0))))
            .collect();
        layer = network_simplex_ranks(m, &rank_edges, SIMPLEX_PIVOTS);
    } else {
        if stable {
            // Previous layers are floors: an item moves further along only when
            // an upstream item needs it to.
            for (v, l) in layer.iter_mut().enumerate() {
                *l = ctx.prior(members[v]).map_or(0, |(l, _)| l);
            }
        }
        for v in &topo {
            for w in &succs[*v] {
                layer[*w] = layer[*w].max(layer[*v] + 1);
            }
        }
        // Pull sources (and chains of single-parent ancestors) toward their
        // dependents: walk in reverse topological order. Items placed before
        // keep their layer.
        for v in topo.iter().rev() {
            if preds[*v].is_empty()
                && !(stable && ctx.prior(members[*v]).is_some())
                && let Some(min_child) = succs[*v].iter().map(|w| layer[*w]).min()
            {
                layer[*v] = min_child.saturating_sub(1);
            }
        }
    }
    if stable {
        // Start at layer 0 (previous layers of removed items may leave a gap).
        let lowest = layer.iter().copied().min().unwrap_or(0);
        for l in &mut layer {
            *l -= lowest;
        }
    }

    // 3. Vertices: real items, then dummies along long links.
    let mut verts: Vec<Vertex> = (0..m)
        .map(|v| Vertex {
            real: Some(v),
            layer: layer[v],
            preds: Vec::new(),
            succs: Vec::new(),
            y: 0.0,
        })
        .collect();
    // For each link, the vertex chain from upstream to downstream.
    let mut chains: Vec<((usize, usize), Vec<usize>)> = Vec::new();
    for (a, b, reversed) in &dag {
        let (a, b) = (*a, *b);
        let mut chain = vec![a];
        let mut prev = a;
        for l in (layer[a] + 1)..layer[b] {
            let d = verts.len();
            verts.push(Vertex {
                real: None,
                layer: l,
                preds: vec![prev],
                succs: Vec::new(),
                y: 0.0,
            });
            verts[prev].succs.push(d);
            chain.push(d);
            prev = d;
        }
        verts[prev].succs.push(b);
        verts[b].preds.push(prev);
        chain.push(b);
        let key = if *reversed {
            chain.reverse();
            (members[b], members[a])
        } else {
            (members[a], members[b])
        };
        // A reversed link's chain now runs downstream → upstream in layer
        // order; keep it as drawn (it only happens in a cycle).
        chains.push((key, chain));
    }

    // Whose zone keys each vertex takes: its item's; a dummy takes its
    // link's upstream end's.
    let mut zone_src: Vec<usize> = Vec::with_capacity(verts.len());
    for vert in &verts {
        let c = vert
            .real
            .map_or_else(|| zone_src[vert.preds[0]], |r| members[r]);
        zone_src.push(c);
    }
    let zones_of = |v: usize| ctx.zone_keys[zone_src[v]].as_slice();

    // 4. Order layers.
    let layers_n = verts.iter().map(|v| v.layer).max().unwrap_or(0) + 1;
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); layers_n];
    // Initial order: real items by zone (so every zone starts contiguous,
    // whatever the sort key says), then by sort key; dummies follow their
    // source, which keeps them inside its zone. Zone keys are all zero
    // when zones need not stay contiguous.
    let mut initial: Vec<usize> = (0..m).collect();
    initial.sort_by(|a, b| {
        let (a, b) = (members[*a], members[*b]);
        ctx.zone_keys[a]
            .cmp(&ctx.zone_keys[b])
            .then_with(|| ctx.key(a).cmp(ctx.key(b)))
    });
    let mut rank_of = vec![0.0_f64; verts.len()];
    for (r, v) in initial.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)] // rank of an item count
        {
            rank_of[*v] = r as f64;
        }
        if stable {
            // Items placed before start in their previous order, new ones
            // after them.
            rank_of[*v] = ctx
                .prior(members[*v])
                .map_or(NEW_RANK + rank_of[*v], |(_, r)| r);
        }
    }
    for v in m..verts.len() {
        rank_of[v] = rank_of[verts[v].preds[0]] + 0.5;
    }
    for (v, vert) in verts.iter().enumerate() {
        layers[vert.layer].push(v);
    }
    // A vertex's previous rank, when its order is kept.
    let kept = |v: usize| -> Option<f64> {
        verts[v]
            .real
            .and_then(|r| ctx.prior(members[r]))
            .map(|(_, r)| r)
    };
    let mut pos = vec![0usize; verts.len()];
    if stable {
        for (i, v) in (0..verts.len()).enumerate() {
            pos[v] = i;
        }
        for layer in &mut layers {
            let mut keyed: Vec<(f64, usize)> = layer.iter().map(|v| (rank_of[*v], *v)).collect();
            sort_zoned_kept(&mut keyed, &zones_of, &pos, &kept);
            *layer = keyed.into_iter().map(|(_, v)| v).collect();
        }
    } else {
        for layer in &mut layers {
            layer.sort_by(|a, b| rank_of[*a].total_cmp(&rank_of[*b]));
        }
    }
    let set_pos = |layers: &Vec<Vec<usize>>, pos: &mut Vec<usize>| {
        for layer in layers {
            for (i, v) in layer.iter().enumerate() {
                pos[*v] = i;
            }
        }
    };
    set_pos(&layers, &mut pos);
    let cross_extent: Vec<f64> = verts
        .iter()
        .map(|v| v.real.map_or(0.0, |r| ctx.cross[members[r]]))
        .collect();
    let view = ZoneView {
        verts: &verts,
        extent: &cross_extent,
        options,
    };
    let barycenter = options.ordering == LayerOrdering::BarycenterTranspose;
    // Transposition keeps zones contiguous (both in exactly the same zones) and
    // never swaps two items whose order is kept.
    let may_swap = |a: usize, b: usize| {
        zones_of(a) == zones_of(b) && !(stable && kept(a).is_some() && kept(b).is_some())
    };
    let mut best = layers.clone();
    let mut best_crossings = count_crossings(&view, &layers, &pos);
    let mut sweeps_since_best = 0;
    for iteration in 0..24 {
        if best_crossings == 0 {
            break;
        }
        let down = iteration % 2 == 0;
        let range: Vec<usize> = if down {
            (1..layers_n).collect()
        } else {
            (0..layers_n.saturating_sub(1)).rev().collect()
        };
        for l in range {
            let mut keyed: Vec<(f64, usize)> = layers[l]
                .iter()
                .map(|v| {
                    let nbrs = if down {
                        &verts[*v].preds
                    } else {
                        &verts[*v].succs
                    };
                    #[allow(clippy::cast_precision_loss)] // positions are small
                    let bary = if nbrs.is_empty() {
                        pos[*v] as f64
                    } else if barycenter {
                        nbrs.iter().map(|w| pos[*w] as f64).sum::<f64>() / nbrs.len() as f64
                    } else {
                        median(nbrs.iter().map(|w| pos[*w] as f64).collect())
                    };
                    (bary, *v)
                })
                .collect();
            if stable {
                sort_zoned_kept(&mut keyed, &zones_of, &pos, &kept);
            } else {
                sort_zoned(&mut keyed, &zones_of, &pos);
            }
            layers[l] = keyed.into_iter().map(|(_, v)| v).collect();
            for (i, v) in layers[l].iter().enumerate() {
                pos[*v] = i;
            }
        }
        if barycenter {
            transpose(&view, &mut layers, &mut pos, &may_swap);
        }
        let c = count_crossings(&view, &layers, &pos);
        if c < best_crossings {
            best_crossings = c;
            best.clone_from(&layers);
            sweeps_since_best = 0;
        } else if barycenter {
            sweeps_since_best += 1;
            if sweeps_since_best >= STALE_SWEEPS {
                break;
            }
        }
    }
    let layers = best;
    set_pos(&layers, &mut pos);

    // 5. Placement across the flow.
    let extent = |v: &Vertex| v.real.map_or(0.0, |r| ctx.cross[members[r]]);
    if options.coordinates == Coordinates::BrandesKopf {
        let xs = brandes_kopf(&view, &layers, &pos);
        for (vert, y) in verts.iter_mut().zip(xs) {
            vert.y = y;
        }
    } else {
        place_by_pulling(&mut verts, &layers, &cross_extent, options);
    }
    // Layer offsets along the flow. Equal item extents give a fixed pitch
    // (multiplied, so offsets carry no accumulated rounding); otherwise
    // each layer is as long as its longest item.
    let main_of = |r: usize| ctx.main[members[r]];
    let uniform = (1..m).all(|r| main_of(r).to_bits() == main_of(0).to_bits());
    let mut layer_extent = vec![0.0_f64; layers_n];
    for v in &verts {
        if let Some(r) = v.real {
            layer_extent[v.layer] = layer_extent[v.layer].max(main_of(r));
        }
    }
    let (offsets, length): (Vec<f64>, f64) = if uniform {
        let pitch = main_of(0) + options.layer_gap;
        #[allow(clippy::cast_precision_loss)] // layer indices and counts
        let offsets = (0..layers_n).map(|l| l as f64 * pitch).collect();
        #[allow(clippy::cast_precision_loss)] // layer count
        let length = (layers_n as f64).mul_add(pitch, -options.layer_gap);
        (offsets, length)
    } else {
        let mut offsets = Vec::with_capacity(layers_n);
        let mut at = 0.0_f64;
        for (l, extent) in layer_extent.iter().enumerate() {
            if l > 0 {
                at += options.layer_gap;
            }
            offsets.push(at);
            at += extent;
        }
        (offsets, at)
    };

    // Normalize: the item nearest the start of the cross axis at 0.
    let min_y = verts
        .iter()
        .map(|v| v.y - extent(v) / 2.0)
        .fold(f64::INFINITY, f64::min);
    let world = |main: f64, cross: f64| match ctx.direction {
        Direction::LeftToRight => (main, cross),
        Direction::TopToBottom => (cross, main),
    };
    // Against the axis, positions along the flow run back from the far end.
    let point = |main: f64, cross: f64| {
        if ctx.reversed {
            world(length - main, cross)
        } else {
            world(main, cross)
        }
    };
    let mut nodes = Vec::new();
    let mut max_y = 0.0_f64;
    for v in &verts {
        if let Some(r) = v.real {
            let along = offsets[v.layer];
            let h = extent(v);
            let across = v.y - h / 2.0 - min_y;
            max_y = max_y.max(across + h);
            let (x, y) = if ctx.reversed {
                world(length - along - main_of(r), across)
            } else {
                world(along, across)
            };
            nodes.push((members[r], (x, y, v.layer)));
        }
    }
    let mut routes = BTreeMap::new();
    for (key, chain) in chains {
        let mut points = Vec::new();
        let last = chain.len() - 1;
        for (i, v) in chain.iter().enumerate() {
            let vert = &verts[*v];
            let along = offsets[vert.layer];
            let across = vert.y - min_y;
            if i == 0 {
                let far = vert.real.map_or(layer_extent[vert.layer], main_of);
                points.push(point(along + far, across));
            } else if i == last {
                points.push(point(along, across));
            } else {
                points.push(point(along, across));
                points.push(point(along + layer_extent[vert.layer], across));
            }
        }
        routes.insert(key, points);
    }
    let first = members.iter().copied().min().unwrap_or(0);
    let (width, height) = world(length, max_y);
    Block {
        nodes,
        routes,
        width,
        height,
        grid: false,
        origin: (0.0, 0.0),
        zones: ctx.zone_keys[first].clone(),
        first,
    }
}

/// A component's layered form, as the shared ordering and coordinate stages see it.
struct ZoneView<'a> {
    verts: &'a [Vertex],
    /// Extent across the flow per vertex (zero for dummies).
    extent: &'a [f64],
    options: Options,
}

impl LayeredGraph for ZoneView<'_> {
    fn vertex_count(&self) -> usize {
        self.verts.len()
    }

    fn preds(&self, v: usize) -> &[usize] {
        &self.verts[v].preds
    }

    fn succs(&self, v: usize) -> &[usize] {
        &self.verts[v].succs
    }

    fn layer(&self, v: usize) -> usize {
        self.verts[v].layer
    }

    fn is_dummy(&self, v: usize) -> bool {
        self.verts[v].real.is_none()
    }

    fn width(&self, v: usize) -> f64 {
        self.extent[v]
    }

    fn separation(&self, u: usize, v: usize) -> f64 {
        separation(self.verts, self.extent, self.options, u, v)
    }
}

/// Required distance between the centres of neighbours `a` and `b` in a layer.
fn separation(verts: &[Vertex], extent: &[f64], options: Options, a: usize, b: usize) -> f64 {
    let both_dummy = verts[a].real.is_none() && verts[b].real.is_none();
    let gap = if both_dummy {
        options.connector_gap
    } else {
        options.item_gap
    };
    f64::midpoint(extent[a], extent[b]) + gap
}

/// Placement across the flow by pulling: start packed in order, then repeated
/// sweeps pull each vertex toward the mean of its neighbours, and a weighted
/// isotonic regression keeps the order and minimum gaps.
fn place_by_pulling(verts: &mut [Vertex], layers: &[Vec<usize>], extent: &[f64], options: Options) {
    let layers_n = layers.len();
    let sep = |a: usize, b: usize, verts: &[Vertex]| separation(verts, extent, options, a, b);
    // Initial: packed in order.
    for layer in layers {
        let mut y = 0.0;
        for (i, v) in layer.iter().enumerate() {
            if i > 0 {
                y += sep(layer[i - 1], *v, verts);
            }
            verts[*v].y = y;
        }
    }
    for iteration in 0..16 {
        let pass = iteration % 3; // 0 down, 1 up, 2 both
        let range: Vec<usize> = if pass == 1 {
            (0..layers_n).rev().collect()
        } else {
            (0..layers_n).collect()
        };
        for l in range {
            let layer = &layers[l];
            let desired: Vec<(f64, f64)> = layer
                .iter()
                .map(|v| {
                    let vert = &verts[*v];
                    let nbrs: Vec<usize> = match pass {
                        0 => vert.preds.clone(),
                        1 => vert.succs.clone(),
                        _ => vert.preds.iter().chain(&vert.succs).copied().collect(),
                    };
                    // Dummies weigh more so long links straighten.
                    let weight = if vert.real.is_some() { 1.0 } else { 2.0 };
                    if nbrs.is_empty() {
                        (vert.y, weight * 0.25)
                    } else {
                        #[allow(clippy::cast_precision_loss)] // neighbor counts
                        let mean =
                            nbrs.iter().map(|w| verts[*w].y).sum::<f64>() / nbrs.len() as f64;
                        (mean, weight)
                    }
                })
                .collect();
            let gaps: Vec<f64> = (1..layer.len())
                .map(|i| sep(layer[i - 1], layer[i], verts))
                .collect();
            let placed = place_ordered(&desired, &gaps);
            for (v, y) in layer.iter().zip(placed) {
                verts[*v].y = y;
            }
        }
    }
}

/// Sort a layer by barycenter, keeping zones contiguous at every depth:
/// zones are ordered by their members' mean barycenter, outermost first.
fn sort_zoned<'z>(
    keyed: &mut [(f64, usize)],
    zones_of: &dyn Fn(usize) -> &'z [usize],
    pos: &[usize],
) {
    let depth = keyed.first().map_or(0, |(_, v)| zones_of(*v).len());
    let mut means: Vec<BTreeMap<usize, (f64, f64)>> = vec![BTreeMap::new(); depth];
    for (bary, v) in keyed.iter() {
        for (d, zone) in zones_of(*v).iter().enumerate() {
            let e = means[d].entry(*zone).or_insert((0.0, 0.0));
            *e = (e.0 + bary, e.1 + 1.0);
        }
    }
    let mean = |d: usize, k: usize| {
        let (sum, n) = means[d][&k];
        sum / n
    };
    keyed.sort_by(|a, b| {
        let (za, zb) = (zones_of(a.1), zones_of(b.1));
        let mut order = std::cmp::Ordering::Equal;
        for d in 0..depth {
            order = order
                .then(mean(d, za[d]).total_cmp(&mean(d, zb[d])))
                .then(za[d].cmp(&zb[d]));
        }
        order
            .then(a.0.total_cmp(&b.0))
            .then(pos[a.1].cmp(&pos[b.1]))
    });
}

/// [`sort_zoned`], keeping the order of vertices with a previous rank
/// (`kept`): their barycenters are first fitted, in previous order, to the
/// nearest strictly increasing sequence, and a zone holding any of them is
/// ordered by the first of them rather than by its members' mean. Other
/// vertices fall between them by barycenter.
///
/// The kept order survives whenever it already keeps every zone contiguous
/// (as a previous arrangement with contiguous zones does).
fn sort_zoned_kept<'z>(
    keyed: &mut [(f64, usize)],
    zones_of: &dyn Fn(usize) -> &'z [usize],
    pos: &[usize],
    kept: &dyn Fn(usize) -> Option<f64>,
) {
    let mut fixed: Vec<(f64, usize)> = keyed
        .iter()
        .enumerate()
        .filter_map(|(i, (_, v))| kept(*v).map(|r| (r, i)))
        .collect();
    fixed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    if !fixed.is_empty() {
        let desired: Vec<(f64, f64)> = fixed.iter().map(|(_, i)| (keyed[*i].0, 1.0)).collect();
        let gaps = vec![KEPT_ORDER_GAP; fixed.len() - 1];
        for ((_, i), fitted) in fixed.iter().zip(place_ordered(&desired, &gaps)) {
            keyed[*i].0 = fitted;
        }
    }
    let depth = keyed.first().map_or(0, |(_, v)| zones_of(*v).len());
    // Per depth and zone: (first kept key, sum of keys, count).
    let mut zone_keys: Vec<BTreeMap<usize, (f64, f64, f64)>> = vec![BTreeMap::new(); depth];
    for (bary, v) in keyed.iter() {
        let is_kept = kept(*v).is_some();
        for (d, zone) in zones_of(*v).iter().enumerate() {
            let e = zone_keys[d]
                .entry(*zone)
                .or_insert((f64::INFINITY, 0.0, 0.0));
            if is_kept {
                e.0 = e.0.min(*bary);
            }
            e.1 += bary;
            e.2 += 1.0;
        }
    }
    let zone_key = |d: usize, k: usize| {
        let (first, sum, n) = zone_keys[d][&k];
        if first.is_finite() { first } else { sum / n }
    };
    keyed.sort_by(|a, b| {
        let (za, zb) = (zones_of(a.1), zones_of(b.1));
        let mut order = std::cmp::Ordering::Equal;
        for d in 0..depth {
            order = order
                .then(zone_key(d, za[d]).total_cmp(&zone_key(d, zb[d])))
                .then(za[d].cmp(&zb[d]));
        }
        order
            .then(a.0.total_cmp(&b.0))
            .then(pos[a.1].cmp(&pos[b.1]))
    });
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        f64::midpoint(values[n / 2 - 1], values[n / 2])
    }
}

/// Weighted least-squares placement of an ordered sequence: positions as
/// close as possible to `desired` (value, weight) while keeping
/// `y[i+1] - y[i] >= gaps[i]`. Pool-adjacent-violators on shifted values.
pub fn place_ordered(desired: &[(f64, f64)], gaps: &[f64]) -> Vec<f64> {
    let n = desired.len();
    let mut offset = vec![0.0; n];
    for i in 1..n {
        offset[i] = offset[i - 1] + gaps[i - 1];
    }
    // Blocks of (weighted sum, weight, count).
    let mut blocks: Vec<(f64, f64, usize)> = Vec::new();
    for i in 0..n {
        let (value, weight) = desired[i];
        blocks.push(((value - offset[i]) * weight, weight, 1));
        while blocks.len() > 1 {
            let (s2, w2, c2) = blocks[blocks.len() - 1];
            let (s1, w1, c1) = blocks[blocks.len() - 2];
            if s1 / w1 <= s2 / w2 {
                break;
            }
            blocks.pop();
            let last = blocks.len() - 1;
            blocks[last] = (s1 + s2, w1 + w2, c1 + c2);
        }
    }
    let mut out = Vec::with_capacity(n);
    for (s, w, c) in blocks {
        let z = s / w;
        for _ in 0..c {
            let i = out.len();
            out.push(z + offset[i]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_respects_gaps() {
        let y = place_ordered(&[(5.0, 1.0), (5.0, 1.0), (5.0, 1.0)], &[2.0, 2.0]);
        assert!((y[0] - 3.0).abs() < 1e-9 && (y[2] - 7.0).abs() < 1e-9);
        let y = place_ordered(&[(0.0, 1.0), (10.0, 1.0)], &[2.0]);
        assert!((y[0]).abs() < 1e-9 && (y[1] - 10.0).abs() < 1e-9);
    }

    #[test]
    fn median_of_even_counts_is_the_midpoint() {
        assert!((median(vec![3.0, 1.0]) - 2.0).abs() < 1e-12);
        assert!((median(vec![3.0, 1.0, 7.0]) - 3.0).abs() < 1e-12);
    }
}
