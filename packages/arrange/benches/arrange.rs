//! Arrangement throughput on large graphs.
//!
//! `cargo bench -p bmux_arrange --bench arrange`

use std::hint::black_box;
use std::time::{Duration, Instant};

use bmux_arrange::{Arranger, Flow, Input, Item, Options, arrange};

/// Run `f` repeatedly for about two seconds (at least three times) and return the mean time
/// per call.
fn measure(mut f: impl FnMut()) -> Duration {
    f();
    let start = Instant::now();
    let mut runs = 0u32;
    while runs < 3 || start.elapsed() < Duration::from_secs(2) {
        f();
        runs += 1;
    }
    start.elapsed() / runs
}

/// A small deterministic generator (64-bit LCG), so every run lays out the same graphs.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next()).unwrap_or(0) % n.max(1)
    }
}

/// `nodes` items and about `edges` links, each from an item to a later one nearby (a layered
/// DAG with long links mixed in), no zones.
fn random_dag(nodes: usize, edges: usize) -> Input<usize, usize> {
    let mut rng = Lcg(0x5eed);
    let mut input = Input::default();
    for i in 0..nodes {
        input.items.push(Item::new(i, 20.0, 3.0));
    }
    for _ in 0..edges {
        let a = rng.below(nodes - 1);
        let reach = if rng.below(8) == 0 { 200 } else { 40 };
        let span = 1 + rng.below(reach);
        let b = (a + span).min(nodes - 1);
        input.links.push((a, b));
    }
    input
}

/// A bdag-like asset graph: items in `location / group` zones, links mostly inside a group,
/// some between groups of a location and a few across locations.
fn zoned_graph(locations: usize, groups: usize, per_group: usize) -> Input<usize, usize> {
    let mut rng = Lcg(0xbda9);
    let mut input = Input::default();
    let mut id = 0;
    let mut group_items: Vec<Vec<usize>> = Vec::new();
    for location in 0..locations {
        for group in 0..groups {
            let mut items = Vec::new();
            for _ in 0..per_group {
                input
                    .items
                    .push(Item::new(id, 24.0, 3.0).in_zones(vec![location, group]));
                items.push(id);
                id += 1;
            }
            group_items.push(items);
        }
    }
    for (g, items) in group_items.iter().enumerate() {
        for (k, &item) in items.iter().enumerate().skip(1) {
            let parent = items[rng.below(k)];
            input.links.push((parent, item));
        }
        let location = g / groups;
        if g % groups + 1 < groups && rng.below(2) == 0 {
            let next = &group_items[g + 1];
            input
                .links
                .push((items[rng.below(items.len())], next[rng.below(next.len())]));
        }
        if location + 1 < locations && rng.below(4) == 0 {
            let other = &group_items[(location + 1) * groups + rng.below(groups)];
            input
                .links
                .push((items[rng.below(items.len())], other[rng.below(other.len())]));
        }
    }
    input
}

fn report(name: &str, input: &Input<usize, usize>) {
    let time = measure(|| {
        black_box(arrange(black_box(input)));
    });
    println!(
        "{name:<44} {:>5} items {:>5} links  {:>9.2} ms",
        input.items.len(),
        input.links.len(),
        time.as_secs_f64() * 1000.0
    );
}

fn main() {
    let dag = random_dag(2000, 4000);
    let zoned = zoned_graph(6, 10, 25);
    report("random DAG", &dag);
    report("nested zones (bdag-like)", &zoned);
    let refined = |input: &Input<usize, usize>| Input {
        options: Options::refined(),
        ..input.clone()
    };
    report("random DAG, refined stages", &refined(&dag));
    report("nested zones, refined stages", &refined(&zoned));
    let mut upward = zoned.clone();
    upward.set_flow(Flow::BottomToTop);
    report("nested zones, bottom to top", &upward);

    // A graph growing one item at a time, arranged close to the previous arrangement.
    let mut growing = zoned_graph(6, 10, 25);
    let extra: Vec<_> = growing.items.split_off(growing.items.len() - 50);
    let time = measure(|| {
        let mut input = growing.clone();
        let mut arranger = Arranger::new();
        arranger.arrange(&input);
        for item in &extra {
            input.items.push(item.clone());
            black_box(arranger.arrange(&input));
        }
    });
    println!(
        "{:<44} {:>5} items {:>5} links  {:>9.2} ms",
        "incremental: 50 additions (Arranger)",
        growing.items.len() + extra.len(),
        growing.links.len(),
        time.as_secs_f64() * 1000.0
    );
}
