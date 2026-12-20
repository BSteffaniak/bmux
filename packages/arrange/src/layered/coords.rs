//! Brandes–Köpf coordinate assignment across the flow, shared by both layered pipelines.

use std::collections::{BTreeMap, BTreeSet};

use super::graph::{BorderSide, LayeredGraph};

#[allow(clippy::too_many_lines)] // Four alignments, compaction and balancing in one place.
pub fn brandes_kopf<G: LayeredGraph>(
    graph: &G,
    layers: &[Vec<usize>],
    order: &[usize],
) -> Vec<f64> {
    let total = graph.vertex_count();
    if total == 0 {
        return Vec::new();
    }
    // Type-1 conflicts: non-inner segments crossing inner (dummy–dummy) segments.
    let mut conflicts: BTreeSet<(usize, usize)> = BTreeSet::new();
    for r in 1..layers.len() {
        let prev_len = layers[r - 1].len();
        let layer = &layers[r];
        let mut k0 = 0;
        let mut scan = 0;
        for (i, &v) in layer.iter().enumerate() {
            let inner = if graph.is_dummy(v) {
                graph.preds(v).iter().copied().find(|&u| graph.is_dummy(u))
            } else {
                None
            };
            let k1 = inner.map_or(prev_len, |w| order[w]);
            if inner.is_some() || i + 1 == layer.len() {
                for &scan_node in &layer[scan..=i] {
                    for &u in graph.preds(scan_node) {
                        let pos = order[u];
                        if (pos < k0 || k1 < pos)
                            && !(graph.is_dummy(u) && graph.is_dummy(scan_node))
                        {
                            conflicts.insert((u.min(scan_node), u.max(scan_node)));
                        }
                    }
                }
                scan = i + 1;
                k0 = k1;
            }
        }
    }

    let mut results: Vec<Vec<f64>> = Vec::new();
    for vertical_up in [true, false] {
        for left in [true, false] {
            let mut adjusted: Vec<Vec<usize>> = if vertical_up {
                layers.to_vec()
            } else {
                layers.iter().rev().cloned().collect()
            };
            if !left {
                for layer in &mut adjusted {
                    layer.reverse();
                }
            }
            let mut pos = vec![0usize; total];
            for layer in &adjusted {
                for (i, &v) in layer.iter().enumerate() {
                    pos[v] = i;
                }
            }
            let mut root: Vec<usize> = (0..total).collect();
            let mut align: Vec<usize> = (0..total).collect();
            for layer in &adjusted {
                let mut prev_idx: isize = -1;
                for &v in layer {
                    let mut ws: Vec<usize> = if vertical_up {
                        graph.preds(v).to_vec()
                    } else {
                        graph.succs(v).to_vec()
                    };
                    if ws.is_empty() {
                        continue;
                    }
                    ws.sort_by_key(|&w| pos[w]);
                    ws.dedup();
                    #[allow(clippy::cast_precision_loss)] // Neighbour counts are small.
                    let mid = (ws.len() - 1) as f64 / 2.0;
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    // Small, non-negative.
                    let (lo, hi) = (mid.floor() as usize, mid.ceil() as usize);
                    for &w in &ws[lo..=hi] {
                        let w_pos = isize::try_from(pos[w]).unwrap_or(isize::MAX);
                        if align[v] == v
                            && prev_idx < w_pos
                            && !conflicts.contains(&(v.min(w), v.max(w)))
                        {
                            align[w] = v;
                            root[v] = root[w];
                            align[v] = root[v];
                            prev_idx = w_pos;
                        }
                    }
                }
            }
            let mut xs = horizontal_compaction(graph, &adjusted, &root, !left);
            if !left {
                for x in &mut xs {
                    *x = -*x;
                }
            }
            results.push(xs);
        }
    }

    // Align to the narrowest layout and balance.
    let real: Vec<usize> = (0..total).collect();
    let width_of = |xs: &[f64]| {
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        for &v in &real {
            min = min.min(xs[v] - graph.width(v) / 2.0);
            max = max.max(xs[v] + graph.width(v) / 2.0);
        }
        (min, max)
    };
    let smallest = (0..results.len())
        .min_by(|&a, &b| {
            let (amin, amax) = width_of(&results[a]);
            let (bmin, bmax) = width_of(&results[b]);
            (amax - amin).total_cmp(&(bmax - bmin))
        })
        .unwrap_or(0);
    let (target_min, target_max) = {
        let xs = &results[smallest];
        (
            xs.iter().copied().fold(f64::INFINITY, f64::min),
            xs.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        )
    };
    for (index, xs) in results.iter_mut().enumerate() {
        if index == smallest {
            continue;
        }
        let left = index % 2 == 0;
        let delta = if left {
            target_min - xs.iter().copied().fold(f64::INFINITY, f64::min)
        } else {
            target_max - xs.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        };
        for x in xs.iter_mut() {
            *x += delta;
        }
    }
    let mut out = vec![0.0; total];
    for v in 0..total {
        let mut values = [results[0][v], results[1][v], results[2][v], results[3][v]];
        values.sort_by(f64::total_cmp);
        out[v] = f64::midpoint(values[1], values[2]);
    }
    // Balancing can violate separation, and Brandes–Köpf need not align a cluster's border
    // dummies across layers. Align each cluster's borders to its rightmost ones and restore
    // separation by pushing right, until stable: every move is rightward, so this converges
    // and leaves cluster boxes that no other node overlaps.
    let mut borders: BTreeMap<(usize, bool), Vec<usize>> = BTreeMap::new();
    for v in 0..total {
        if let Some((c, side)) = graph.border(v) {
            borders
                .entry((c, side == BorderSide::Left))
                .or_default()
                .push(v);
        }
    }
    for _ in 0..graph.settle_rounds() {
        let mut changed = false;
        for layer in layers {
            for i in 1..layer.len() {
                let (u, v) = (layer[i - 1], layer[i]);
                let need = graph.separation(u, v);
                if out[v] - out[u] < need - 1e-6 {
                    out[v] = out[u] + need;
                    changed = true;
                }
            }
        }
        for members in borders.values() {
            let max = members
                .iter()
                .map(|&v| out[v])
                .fold(f64::NEG_INFINITY, f64::max);
            for &v in members {
                if out[v] < max - 1e-6 {
                    out[v] = max;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    out
}

fn horizontal_compaction<G: LayeredGraph>(
    graph: &G,
    layers: &[Vec<usize>],
    root: &[usize],
    reverse_sep: bool,
) -> Vec<f64> {
    let total = graph.vertex_count();
    // Block graph: edges between roots of adjacent nodes with the required separation.
    let mut block_edges: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    for layer in layers {
        for pair in layer.windows(2) {
            let (u, v) = (pair[0], pair[1]);
            let sep = if reverse_sep {
                graph.separation(v, u)
            } else {
                graph.separation(u, v)
            };
            let key = (root[u], root[v]);
            let entry = block_edges.entry(key).or_insert(0.0);
            *entry = entry.max(sep);
        }
    }
    let mut blocks: Vec<usize> = (0..total).filter(|&v| root[v] == v).collect();
    blocks.sort_unstable();
    let mut indegree: BTreeMap<usize, usize> = blocks.iter().map(|&b| (b, 0)).collect();
    let mut out_edges: BTreeMap<usize, Vec<(usize, f64)>> = BTreeMap::new();
    let mut in_edges: BTreeMap<usize, Vec<(usize, f64)>> = BTreeMap::new();
    for (&(a, b), &sep) in &block_edges {
        if a == b {
            continue;
        }
        out_edges.entry(a).or_default().push((b, sep));
        in_edges.entry(b).or_default().push((a, sep));
        *indegree.entry(b).or_insert(0) += 1;
    }
    let mut queue: Vec<usize> = blocks
        .iter()
        .copied()
        .filter(|b| indegree[b] == 0)
        .collect();
    let mut topo = Vec::with_capacity(blocks.len());
    let mut head = 0;
    while head < queue.len() {
        let b = queue[head];
        head += 1;
        topo.push(b);
        if let Some(edges) = out_edges.get(&b) {
            for &(next, _) in edges {
                if let Some(d) = indegree.get_mut(&next) {
                    *d -= 1;
                    if *d == 0 {
                        queue.push(next);
                    }
                }
            }
        }
    }
    if topo.len() < blocks.len() {
        // Defensive: a cycle should not happen; append the rest in id order.
        let seen: BTreeSet<usize> = topo.iter().copied().collect();
        topo.extend(blocks.iter().copied().filter(|b| !seen.contains(b)));
    }
    let mut xs: BTreeMap<usize, f64> = BTreeMap::new();
    for &b in &topo {
        let x = in_edges.get(&b).map_or(0.0, |edges| {
            edges
                .iter()
                .map(|&(a, sep)| xs.get(&a).copied().unwrap_or(0.0) + sep)
                .fold(0.0, f64::max)
        });
        xs.insert(b, x);
    }
    let border_blocked = if reverse_sep {
        BorderSide::Left
    } else {
        BorderSide::Right
    };
    for &b in topo.iter().rev() {
        let Some(edges) = out_edges.get(&b) else {
            continue;
        };
        let min = edges
            .iter()
            .map(|&(next, sep)| xs.get(&next).copied().unwrap_or(0.0) - sep)
            .fold(f64::INFINITY, f64::min);
        if min.is_finite() && graph.border(b).map(|(_, side)| side) != Some(border_blocked) {
            let current = xs.get(&b).copied().unwrap_or(0.0);
            xs.insert(b, current.max(min));
        }
    }
    (0..total)
        .map(|v| xs.get(&root[v]).copied().unwrap_or(0.0))
        .collect()
}
