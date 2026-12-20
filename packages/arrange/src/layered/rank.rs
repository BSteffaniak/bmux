//! Layer assignment by network simplex (Gansner et al.), seeded by longest path.
//!
//! Each weakly connected component is ranked on its own and normalised so its lowest rank is
//! 0. An edge `(u, v)` with length `len` keeps `rank(v) - rank(u) >= len`, and the sum of
//! `weight × (rank(v) - rank(u))` is minimised, so long edges shorten and sources sit next
//! to their first dependent instead of at rank 0.

use std::collections::BTreeMap;

/// Rank nodes `0..n` with network simplex, per weakly connected component, normalised to 0.
///
/// `edges` maps `(from, to)` to `(minimum length, weight)`; the graph must be acyclic. At
/// most `max_pivots` pivots run per component.
pub fn network_simplex_ranks(
    n: usize,
    edges: &BTreeMap<(usize, usize), (usize, f64)>,
    max_pivots: usize,
) -> Vec<usize> {
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(u, v) in edges.keys() {
        adjacency[u].push(v);
        adjacency[v].push(u);
    }
    let mut component = vec![usize::MAX; n];
    let mut ranks = vec![0usize; n];
    for start in 0..n {
        if component[start] != usize::MAX {
            continue;
        }
        let mut members = vec![start];
        component[start] = start;
        let mut index = 0;
        while index < members.len() {
            let v = members[index];
            index += 1;
            for &w in &adjacency[v] {
                if component[w] == usize::MAX {
                    component[w] = start;
                    members.push(w);
                }
            }
        }
        members.sort_unstable();
        let local: BTreeMap<usize, usize> =
            members.iter().enumerate().map(|(i, &v)| (v, i)).collect();
        let local_edges: Vec<(usize, usize, i64, f64)> = edges
            .iter()
            .filter(|((u, _), _)| local.contains_key(u))
            .map(|(&(u, v), &(len, weight))| {
                (
                    local[&u],
                    local[&v],
                    i64::try_from(len).unwrap_or(2),
                    weight,
                )
            })
            .collect();
        let mut simplex = Simplex::new(members.len(), local_edges);
        simplex.run(max_pivots);
        let min = simplex.rank.iter().copied().min().unwrap_or(0);
        for (i, &v) in members.iter().enumerate() {
            ranks[v] = usize::try_from(simplex.rank[i] - min).unwrap_or(0);
        }
    }
    ranks
}

struct Simplex {
    n: usize,
    edges: Vec<(usize, usize, i64, f64)>,
    incident: Vec<Vec<usize>>,
    rank: Vec<i64>,
    in_tree: Vec<bool>,
    cut: Vec<f64>,
    low: Vec<usize>,
    lim: Vec<usize>,
    parent_edge: Vec<Option<usize>>,
}

impl Simplex {
    fn new(n: usize, edges: Vec<(usize, usize, i64, f64)>) -> Self {
        let mut incident = vec![Vec::new(); n];
        for (i, &(u, v, _, _)) in edges.iter().enumerate() {
            incident[u].push(i);
            incident[v].push(i);
        }
        let m = edges.len();
        Self {
            n,
            edges,
            incident,
            rank: vec![0; n],
            in_tree: vec![false; m],
            cut: vec![0.0; m],
            low: vec![0; n],
            lim: vec![0; n],
            parent_edge: vec![None; n],
        }
    }

    fn slack(&self, e: usize) -> i64 {
        let (u, v, len, _) = self.edges[e];
        self.rank[v] - self.rank[u] - len
    }

    fn other(&self, e: usize, v: usize) -> usize {
        let (a, b, _, _) = self.edges[e];
        if a == v { b } else { a }
    }

    fn longest_path(&mut self) {
        // Kahn order on the DAG, then assign from sinks upward: rank(u) = min(rank(v) - len).
        let mut indegree = vec![0usize; self.n];
        for &(_, v, _, _) in &self.edges {
            indegree[v] += 1;
        }
        let mut queue: Vec<usize> = (0..self.n).filter(|&v| indegree[v] == 0).collect();
        let mut topo = Vec::with_capacity(self.n);
        let mut head = 0;
        while head < queue.len() {
            let v = queue[head];
            head += 1;
            topo.push(v);
            for &e in &self.incident[v] {
                let (a, b, _, _) = self.edges[e];
                if a == v {
                    indegree[b] -= 1;
                    if indegree[b] == 0 {
                        queue.push(b);
                    }
                }
            }
        }
        let mut assigned = vec![false; self.n];
        for &v in topo.iter().rev() {
            let mut best: Option<i64> = None;
            for &e in &self.incident[v] {
                let (a, b, len, _) = self.edges[e];
                if a == v && assigned[b] {
                    let candidate = self.rank[b] - len;
                    best = Some(best.map_or(candidate, |x: i64| x.min(candidate)));
                }
            }
            self.rank[v] = best.unwrap_or(0);
            assigned[v] = true;
        }
    }

    #[allow(clippy::many_single_char_names, clippy::needless_range_loop)] // Graph notation; ranks shift by node index.
    fn feasible_tree(&mut self) {
        if self.n == 0 {
            return;
        }
        let mut in_tree_node = vec![false; self.n];
        in_tree_node[0] = true;
        let mut size = 1;
        let mut guard = 0;
        loop {
            // Grow along tight edges.
            let mut stack: Vec<usize> = (0..self.n).filter(|&v| in_tree_node[v]).collect();
            while let Some(v) = stack.pop() {
                for &e in &self.incident[v].clone() {
                    let w = self.other(e, v);
                    if !in_tree_node[w] && self.slack(e) == 0 {
                        in_tree_node[w] = true;
                        self.in_tree[e] = true;
                        size += 1;
                        stack.push(w);
                    }
                }
            }
            if size >= self.n {
                break;
            }
            guard += 1;
            if guard > self.n * 2 + 8 {
                break;
            }
            // Find the minimum-slack edge with exactly one end in the tree.
            let mut best: Option<(i64, usize)> = None;
            for (e, &(u, v, _, _)) in self.edges.iter().enumerate() {
                if in_tree_node[u] != in_tree_node[v] {
                    let s = self.slack(e);
                    if best.is_none_or(|(b, _)| s < b) {
                        best = Some((s, e));
                    }
                }
            }
            let Some((min_slack, e)) = best else { break };
            let (u, _, _, _) = self.edges[e];
            let delta = if in_tree_node[u] {
                min_slack
            } else {
                -min_slack
            };
            for v in 0..self.n {
                if in_tree_node[v] {
                    self.rank[v] += delta;
                }
            }
        }
    }

    fn tree_neighbors(&self, v: usize) -> impl Iterator<Item = usize> + '_ {
        self.incident[v]
            .iter()
            .copied()
            .filter(|&e| self.in_tree[e])
    }

    fn init_low_lim(&mut self) {
        if self.n == 0 {
            return;
        }
        let mut visited = vec![false; self.n];
        let mut next_lim = 1;
        // Iterative DFS from node 0 assigning low / lim in postorder.
        let mut stack: Vec<(usize, usize, usize)> = vec![(0, 0, next_lim)];
        visited[0] = true;
        self.parent_edge[0] = None;
        while let Some(&mut (v, ref mut cursor, low)) = stack.last_mut() {
            let tree: Vec<usize> = self.tree_neighbors(v).collect();
            if *cursor < tree.len() {
                let e = tree[*cursor];
                *cursor += 1;
                let w = self.other(e, v);
                if !visited[w] {
                    visited[w] = true;
                    self.parent_edge[w] = Some(e);
                    stack.push((w, 0, next_lim));
                }
            } else {
                self.low[v] = low;
                self.lim[v] = next_lim;
                next_lim += 1;
                stack.pop();
            }
        }
    }

    fn postorder(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.n).collect();
        order.sort_by_key(|&v| self.lim[v]);
        order
    }

    fn init_cut_values(&mut self) {
        let order = self.postorder();
        for &v in &order {
            if let Some(e) = self.parent_edge[v] {
                self.cut[e] = self.calc_cut_value(v, e);
            }
        }
    }

    fn calc_cut_value(&self, child: usize, tree_edge: usize) -> f64 {
        let parent = self.other(tree_edge, child);
        let child_is_tail = self.edges[tree_edge].0 == child;
        let mut cut = self.edges[tree_edge].3;
        for &e in &self.incident[child] {
            if e == tree_edge {
                continue;
            }
            let (a, b, _, weight) = self.edges[e];
            let is_out = a == child;
            let other = if is_out { b } else { a };
            if other == parent {
                continue;
            }
            let points_to_head = is_out == child_is_tail;
            cut += if points_to_head { weight } else { -weight };
            if self.in_tree[e] {
                let other_cut = self.cut[e];
                cut += if points_to_head {
                    -other_cut
                } else {
                    other_cut
                };
            }
        }
        cut
    }

    fn is_descendant(&self, v: usize, root: usize) -> bool {
        self.low[root] <= self.low[v] && self.lim[v] <= self.lim[root]
    }

    fn run(&mut self, max_pivots: usize) {
        if self.n <= 1 || self.edges.is_empty() {
            return;
        }
        self.longest_path();
        self.feasible_tree();
        self.init_low_lim();
        self.init_cut_values();
        for _ in 0..max_pivots {
            let Some(leave) =
                (0..self.edges.len()).find(|&e| self.in_tree[e] && self.cut[e] < -1e-9)
            else {
                break;
            };
            let (v, w, _, _) = self.edges[leave];
            let (tail, flip) = if self.lim[v] > self.lim[w] {
                (w, true)
            } else {
                (v, false)
            };
            let mut enter: Option<(i64, usize)> = None;
            for (e, &(a, b, _, _)) in self.edges.iter().enumerate() {
                if e == leave {
                    continue;
                }
                if flip == self.is_descendant(a, tail) && flip != self.is_descendant(b, tail) {
                    let s = self.slack(e);
                    if enter.is_none_or(|(best, _)| s < best) {
                        enter = Some((s, e));
                    }
                }
            }
            let Some((_, enter)) = enter else { break };
            self.in_tree[leave] = false;
            self.in_tree[enter] = true;
            self.init_low_lim();
            self.init_cut_values();
            self.update_ranks();
        }
    }

    fn update_ranks(&mut self) {
        let mut order: Vec<usize> = (0..self.n).collect();
        // Preorder: parents before children (descending lim within subtree order works
        // because a parent's lim exceeds its descendants'; sort by -lim gives root first and
        // every parent before its children).
        order.sort_by_key(|&v| std::cmp::Reverse(self.lim[v]));
        for &v in &order {
            if let Some(e) = self.parent_edge[v] {
                let parent = self.other(e, v);
                let (a, _, len, _) = self.edges[e];
                self.rank[v] = if a == v {
                    self.rank[parent] - len
                } else {
                    self.rank[parent] + len
                };
            }
        }
    }
}
