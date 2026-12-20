//! Crossing counting and adjacent transposition, shared by both layered pipelines.

use super::graph::LayeredGraph;

/// Edge crossings between adjacent layers, given each vertex's position in its layer.
///
/// Counts inversions with a Fenwick tree: `O(E log V)` per layer pair.
pub fn count_crossings<G: LayeredGraph>(
    graph: &G,
    layers: &[Vec<usize>],
    order: &[usize],
) -> usize {
    let mut total = 0;
    for r in 0..layers.len().saturating_sub(1) {
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        for &u in &layers[r] {
            for &v in graph.succs(u) {
                if graph.layer(v) == r + 1 {
                    pairs.push((order[u], order[v]));
                }
            }
        }
        pairs.sort_unstable();
        // Count inversions of the second coordinate with a Fenwick tree.
        let size = layers[r + 1].len() + 1;
        let mut tree = vec![0usize; size + 1];
        for (seen, &(_, v)) in pairs.iter().enumerate() {
            // Number already inserted with position > v.
            let mut i = v + 1;
            let mut not_greater = 0;
            while i > 0 {
                not_greater += tree[i];
                i &= i - 1;
            }
            total += seen - not_greater;
            let mut i = v + 1;
            while i <= size {
                tree[i] += 1;
                i += i.isolate_lowest_one();
            }
        }
    }
    total
}

/// Crossings among the edges of `a` and `b` when `a` is just before `b`.
fn pair_crossings<G: LayeredGraph>(graph: &G, order: &[usize], a: usize, b: usize) -> usize {
    let mut count = 0;
    for neighbors in [
        (graph.preds(a), graph.preds(b)),
        (graph.succs(a), graph.succs(b)),
    ] {
        for &na in neighbors.0 {
            for &nb in neighbors.1 {
                if order[na] > order[nb] && graph.layer(na) == graph.layer(nb) {
                    count += 1;
                }
            }
        }
    }
    count
}

/// Swap adjacent vertices while that removes crossings (up to eight rounds over every
/// layer). Only pairs `may_swap` allows are considered, so callers keep zones contiguous
/// and kept orders intact.
pub fn transpose<G: LayeredGraph>(
    graph: &G,
    layers: &mut [Vec<usize>],
    order: &mut [usize],
    may_swap: &dyn Fn(usize, usize) -> bool,
) {
    for _ in 0..8 {
        let mut improved = false;
        for layer in layers.iter_mut() {
            for i in 0..layer.len().saturating_sub(1) {
                let (a, b) = (layer[i], layer[i + 1]);
                if !may_swap(a, b) {
                    continue;
                }
                let before = pair_crossings(graph, order, a, b);
                let after = pair_crossings(graph, order, b, a);
                if after < before {
                    layer.swap(i, i + 1);
                    order[a] = i + 1;
                    order[b] = i;
                    improved = true;
                }
            }
        }
        if !improved {
            break;
        }
    }
}
