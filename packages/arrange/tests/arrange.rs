//! Behaviour of `arrange`: bdag's layout tests, adapted, plus per-item
//! sizes, deeper zones, the top-to-bottom direction and folding details.

use std::collections::BTreeMap;

use bmux_arrange::{
    Arrangement, Direction, Input, Item, Options, Placement, Reach, Rect, Size, arrange,
};

type Spec<'a> = (&'a str, &'a [&'a str], &'a [&'a str]);

/// Uniform 30 × 4 items `(id, zones, upstream ids)`, sorted by (zones, id).
fn input(specs: &[Spec<'_>]) -> Input<String, String, (Vec<String>, String)> {
    let mut input = Input::default();
    for (id, zones, deps) in specs {
        let zones: Vec<String> = zones.iter().map(|z| (*z).to_owned()).collect();
        input.items.push(
            Item::new((*id).to_owned(), 30.0, 4.0)
                .in_zones(zones.clone())
                .sorted_by((zones, (*id).to_owned())),
        );
        for dep in *deps {
            input.links.push(((*dep).to_owned(), (*id).to_owned()));
        }
    }
    input
}

fn at<'a, Z>(a: &'a Arrangement<String, Z>, id: &str) -> &'a Placement<String> {
    a.placement(&id.to_owned()).unwrap()
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.min_x < b.max_x && b.min_x < a.max_x && a.min_y < b.max_y && b.min_y < a.max_y
}

fn assert_no_overlaps<Z>(a: &Arrangement<String, Z>) {
    for (i, p) in a.items.iter().enumerate() {
        for q in &a.items[i + 1..] {
            assert!(!overlaps(p.rect(), q.rect()), "{} overlaps {}", p.id, q.id);
        }
    }
}

/// Every route starts on its upstream item's far side, ends on its
/// downstream item's near side, and alternates gap / layer pairs: points
/// come in (enter, leave) pairs per layer passed, so the count is even.
fn assert_route_contract<Z>(a: &Arrangement<String, Z>) {
    for c in &a.connectors {
        let (from, to) = (&a.items[c.from], &a.items[c.to]);
        let (first, last) = (c.points[0], *c.points.last().unwrap());
        assert_eq!(c.points.len() % 2, 0, "{} → {}", from.id, to.id);
        // A link closing a cycle runs against the flow.
        let forward = from.layer < to.layer;
        let (s, e) = (from.rect(), to.rect());
        match a.direction {
            Direction::LeftToRight => {
                assert!((first.0 - s.max_x).abs() < 1e-9);
                assert!((last.0 - e.min_x).abs() < 1e-9);
                assert!(first.1 > s.min_y && first.1 < s.max_y);
                assert!(last.1 > e.min_y && last.1 < e.max_y);
                for pair in c.points.windows(2) {
                    assert!(!forward || pair[1].0 >= pair[0].0, "flows forward");
                }
                // Layer pairs run straight along the layer.
                for layer in c.points[1..c.points.len() - 1].chunks(2) {
                    assert!((layer[0].1 - layer[1].1).abs() < 1e-9);
                }
            }
            Direction::TopToBottom => {
                assert!((first.1 - s.max_y).abs() < 1e-9);
                assert!((last.1 - e.min_y).abs() < 1e-9);
                assert!(first.0 > s.min_x && first.0 < s.max_x);
                assert!(last.0 > e.min_x && last.0 < e.max_x);
                for pair in c.points.windows(2) {
                    assert!(!forward || pair[1].1 >= pair[0].1, "flows forward");
                }
                for layer in c.points[1..c.points.len() - 1].chunks(2) {
                    assert!((layer[0].0 - layer[1].0).abs() < 1e-9);
                }
            }
        }
    }
}

#[test]
fn layers_follow_dependencies() {
    let a = arrange(&input(&[
        ("a", &["x"], &[]),
        ("b", &["x"], &["a"]),
        ("c", &["x"], &["b"]),
        ("d", &["x"], &["a", "c"]),
    ]));
    assert_eq!(at(&a, "a").layer, 0);
    assert_eq!(at(&a, "b").layer, 1);
    assert_eq!(at(&a, "c").layer, 2);
    assert_eq!(at(&a, "d").layer, 3);
    // a → d spans three layers: start, two dummies (two points each), end.
    let c = a
        .connectors
        .iter()
        .find(|c| a.items[c.from].layer == 0 && a.items[c.to].layer == 3)
        .unwrap();
    assert_eq!(c.points.len(), 6);
    assert_eq!(a.connectors.len(), 4);
    let d = a.position(&"d".to_owned()).unwrap();
    assert_eq!(a.parents(d).len(), 2);
    assert_route_contract(&a);
}

#[test]
fn sources_sit_next_to_their_dependents() {
    let a = arrange(&input(&[
        ("a", &["x"], &[]),
        ("b", &["x"], &["a"]),
        ("c", &["x"], &["b", "late"]),
        ("late", &["x"], &[]),
    ]));
    assert_eq!(at(&a, "late").layer, 1);
}

#[test]
fn items_in_a_layer_never_overlap() {
    let mut specs: Vec<(String, &[&str], Vec<String>)> = vec![("root".to_owned(), &["x"], vec![])];
    for i in 0..12 {
        specs.push((format!("mid{i}"), &["x"], vec!["root".to_owned()]));
        specs.push((format!("leaf{i}"), &["y"], vec![format!("mid{}", i % 5)]));
    }
    let deps: Vec<Vec<&str>> = specs
        .iter()
        .map(|(_, _, d)| d.iter().map(String::as_str).collect())
        .collect();
    let specs: Vec<Spec<'_>> = specs
        .iter()
        .zip(&deps)
        .map(|((id, zones, _), deps)| (id.as_str(), *zones, deps.as_slice()))
        .collect();
    let a = arrange(&input(&specs));
    let o = Options::default();
    let mut by_layer: BTreeMap<usize, Vec<f64>> = BTreeMap::new();
    for p in &a.items {
        by_layer.entry(p.layer).or_default().push(p.y);
    }
    for ys in by_layer.values_mut() {
        ys.sort_by(f64::total_cmp);
        for w in ys.windows(2) {
            assert!(w[1] - w[0] >= 4.0 + o.item_gap - 1e-9);
        }
    }
    assert_no_overlaps(&a);
    assert_route_contract(&a);
}

#[test]
fn crossing_reduction_untangles_a_simple_swap() {
    // a1→b2, a2→b1 would cross if kept in id order.
    let a = arrange(&input(&[
        ("a1", &["x"], &[]),
        ("a2", &["x"], &[]),
        ("b1", &["x"], &["a2"]),
        ("b2", &["x"], &["a1"]),
        ("c", &["x"], &["b1", "b2"]),
    ]));
    let y = |id| at(&a, id).y;
    assert_eq!(y("a1") < y("a2"), y("b2") < y("b1"));
}

#[test]
fn cycles_and_isolated_items_are_placed() {
    let a = arrange(&input(&[
        ("a", &["x"], &["b"]),
        ("b", &["x"], &["a"]),
        ("lonely", &["x"], &[]),
        ("lonely2", &["y"], &[]),
    ]));
    assert_eq!(a.len(), 4);
    assert_eq!(a.connectors.len(), 2);
    assert!(a.bounds.width() > 0.0 && a.bounds.height() > 0.0);
    assert_no_overlaps(&a);
    assert_route_contract(&a);
}

#[test]
fn links_to_missing_items_and_self_links_are_dropped() {
    let mut i = input(&[("b", &["x"], &["a"]), ("c", &["x"], &["b"])]);
    i.links.push(("c".to_owned(), "c".to_owned()));
    i.links.push(("b".to_owned(), "c".to_owned()));
    let a = arrange(&i);
    assert_eq!(a.len(), 2);
    assert_eq!(a.connectors.len(), 1);
    let c = a.position(&"c".to_owned()).unwrap();
    assert_eq!(a.reachable(c, Reach::Upstream).len(), 1);
    assert!(a.reachable(c, Reach::Downstream).is_empty());
}

#[test]
fn repeated_ids_keep_the_first_item() {
    let mut i = input(&[("a", &["x"], &[]), ("b", &["x"], &["a"])]);
    i.items
        .push(Item::new("a".to_owned(), 99.0, 99.0).sorted_by((Vec::new(), String::new())));
    let a = arrange(&i);
    assert_eq!(a.len(), 2);
    assert_eq!(at(&a, "a").size, Size::new(30.0, 4.0));
}

/// The zone path of each item in one layer, top to bottom.
fn column<'a>(
    a: &Arrangement<String, String>,
    zones: &'a BTreeMap<String, Vec<String>>,
    layer: usize,
) -> Vec<&'a [String]> {
    let mut column: Vec<(f64, &[String])> = a
        .items
        .iter()
        .filter(|p| p.layer == layer && !a.folds.contains_key(&a.position(&p.id).unwrap()))
        .map(|p| (p.y, zones[&p.id].as_slice()))
        .collect();
    column.sort_by(|x, y| x.0.total_cmp(&y.0));
    column.into_iter().map(|(_, z)| z).collect()
}

/// Each zone prefix (at every depth) forms one run in the column.
fn assert_contiguous(column: &[&[String]]) {
    let depth = column.iter().map(|z| z.len()).max().unwrap_or(0);
    for d in 0..depth {
        let cut: Vec<&[String]> = column.iter().map(|z| &z[..z.len().min(d + 1)]).collect();
        let mut seen = Vec::new();
        for (i, z) in cut.iter().enumerate() {
            if i == 0 || cut[i - 1] != *z {
                assert!(!seen.contains(z), "{z:?} split at depth {d}: {column:?}");
                seen.push(*z);
            }
        }
    }
}

fn zones_by_id(i: &Input<String, String, (Vec<String>, String)>) -> BTreeMap<String, Vec<String>> {
    i.items
        .iter()
        .map(|it| (it.id.clone(), it.zones.clone()))
        .collect()
}

#[test]
fn zones_stay_contiguous_in_each_layer() {
    // Two zones whose members interleave by id and by barycenter.
    let mut specs: Vec<(String, &[&str])> = vec![("src".to_owned(), &["a"])];
    for i in 0..8 {
        let zone: &[&str] = if i % 2 == 0 { &["a"] } else { &["b"] };
        specs.push((format!("n{i}"), zone));
    }
    let specs: Vec<Spec<'_>> = specs
        .iter()
        .map(|(id, z)| {
            let deps: &[&str] = if id == "src" { &[] } else { &["src"] };
            (id.as_str(), *z, deps)
        })
        .collect();
    let i = input(&specs);
    let a = arrange(&i);
    let zones = zones_by_id(&i);
    let col = column(&a, &zones, 1);
    let switches = col.windows(2).filter(|w| w[0] != w[1]).count();
    assert_eq!(switches, 1, "{col:?}");
    assert_eq!(a.regions.len(), 2);
    assert_eq!(a.regions.iter().map(|r| r.count).sum::<usize>(), 9);
}

#[test]
fn folded_zones_become_one_item_with_merged_links() {
    let mut i = input(&[
        ("raw", &["here", "ingest"], &[]),
        ("a", &["here", "mid"], &["raw"]),
        ("b", &["here", "mid"], &["a"]),
        ("c", &["here", "mid"], &["raw"]),
        ("out", &["here", "serve"], &["b", "c"]),
    ]);
    i.folded.insert(vec!["here".to_owned(), "mid".to_owned()]);
    let a = arrange(&i);
    assert_eq!(a.len(), 3, "raw, the mid zone, out");
    let mid = a.position(&"b".to_owned()).unwrap();
    assert_eq!(a.position(&"a".to_owned()), Some(mid));
    assert_eq!(a.items[mid].id, "a", "a fold stands at its first member");
    assert_eq!(a.folds[&mid].members, ["a", "b", "c"]);
    assert_eq!(a.folds[&mid].zone, ["here", "mid"]);
    // raw → mid → out, each once, and no self link for a → b.
    assert_eq!(a.connectors.len(), 2);
    assert_eq!(a.parents(mid).len(), 1);
    assert_eq!(a.children(mid).len(), 1);
    // The fold names its zone; the outer zone still counts every item.
    assert!(!a.regions.iter().any(|r| r.zone == ["here", "mid"]));
    let outer = a.regions.iter().find(|r| r.depth == 0).unwrap();
    assert_eq!(outer.count, 5);
}

#[test]
fn the_outermost_folded_zone_wins_and_fold_sizes_apply() {
    let mut i = input(&[
        ("raw", &["here", "ingest"], &[]),
        ("a", &["here", "mid"], &["raw"]),
        ("other", &["there", "x"], &["a"]),
    ]);
    i.folded.insert(vec!["here".to_owned()]);
    i.folded.insert(vec!["here".to_owned(), "mid".to_owned()]);
    i.fold_sizes
        .insert(vec!["here".to_owned()], Size::new(40.0, 6.0));
    let a = arrange(&i);
    assert_eq!(a.len(), 2);
    let here = a.position(&"raw".to_owned()).unwrap();
    assert_eq!(a.folds.len(), 1);
    assert_eq!(a.folds[&here].members, ["a", "raw"]);
    assert_eq!(a.items[here].size, Size::new(40.0, 6.0));
    // A folded outermost zone keeps its region (for colors).
    let region = a.regions.iter().find(|r| r.zone == ["here"]).unwrap();
    assert_eq!(region.count, 2);
    assert_route_contract(&a);
}

#[test]
fn items_of_different_sizes_get_their_own_room() {
    let mut i = input(&[
        ("a", &[], &[]),
        ("b", &[], &["a"]),
        ("c", &[], &["a"]),
        ("d", &[], &["b", "c"]),
        ("e", &[], &["a"]),
        ("f", &[], &["d", "e"]),
    ]);
    let sizes = [
        ("a", 10.0, 3.0),
        ("b", 40.0, 9.0),
        ("c", 25.0, 1.0),
        ("d", 12.0, 5.0),
        ("e", 6.0, 2.0),
        ("f", 18.0, 7.0),
    ];
    for item in &mut i.items {
        let (_, w, h) = sizes.iter().find(|(id, ..)| *id == item.id).unwrap();
        item.size = Size::new(*w, *h);
    }
    let a = arrange(&i);
    assert_no_overlaps(&a);
    assert_route_contract(&a);
    for (id, w, h) in sizes {
        assert_eq!(at(&a, id).size, Size::new(w, h));
    }
    // Each layer starts one gap after the previous layer's longest item.
    let mut layer_end: BTreeMap<usize, f64> = BTreeMap::new();
    let mut layer_start: BTreeMap<usize, f64> = BTreeMap::new();
    for p in &a.items {
        let end = layer_end.entry(p.layer).or_insert(f64::NEG_INFINITY);
        *end = end.max(p.x + p.size.width);
        layer_start.insert(p.layer, p.x);
    }
    for (layer, start) in &layer_start {
        if *layer > 0 {
            let expected = layer_end[&(layer - 1)] + Options::default().layer_gap;
            assert!((start - expected).abs() < 1e-9, "layer {layer}");
        }
    }
    // Items in a layer keep the gap between their edges.
    let mut by_layer: BTreeMap<usize, Vec<Rect>> = BTreeMap::new();
    for p in &a.items {
        by_layer.entry(p.layer).or_default().push(p.rect());
    }
    for rects in by_layer.values_mut() {
        rects.sort_by(|x, y| x.min_y.total_cmp(&y.min_y));
        for w in rects.windows(2) {
            assert!(w[1].min_y - w[0].max_y >= Options::default().item_gap - 1e-9);
        }
    }
}

#[test]
fn three_level_zones_stay_contiguous_and_report_regions() {
    let mut specs: Vec<(String, Vec<&str>, Vec<String>)> =
        vec![("root".to_owned(), vec!["p", "q", "r"], vec![])];
    let paths: [&[&str]; 6] = [
        &["p", "q", "r"],
        &["p", "q", "s"],
        &["p", "t", "u"],
        &["v", "w", "x"],
        &["p", "q", "r"],
        &["v", "w", "y"],
    ];
    for i in 0..24 {
        specs.push((
            format!("m{i:02}"),
            paths[i % 6].to_vec(),
            vec!["root".to_owned()],
        ));
        specs.push((
            format!("n{i:02}"),
            paths[(i * 5 + 1) % 6].to_vec(),
            vec![format!("m{:02}", (i * 7) % 24)],
        ));
    }
    let deps: Vec<Vec<&str>> = specs
        .iter()
        .map(|(_, _, d)| d.iter().map(String::as_str).collect())
        .collect();
    let specs: Vec<Spec<'_>> = specs
        .iter()
        .zip(&deps)
        .map(|((id, zones, _), deps)| (id.as_str(), zones.as_slice(), deps.as_slice()))
        .collect();
    let mut i = input(&specs);
    let zones = zones_by_id(&i);
    let a = arrange(&i);
    for layer in 0..3 {
        assert_contiguous(&column(&a, &zones, layer));
    }
    assert_no_overlaps(&a);
    assert_route_contract(&a);
    let depth2: Vec<&Vec<String>> = a
        .regions
        .iter()
        .filter(|r| r.depth == 2)
        .map(|r| &r.zone)
        .collect();
    assert_eq!(depth2.len(), 5);
    let count = |zone: &[&str]| {
        a.regions
            .iter()
            .find(|r| r.zone == zone)
            .map_or(0, |r| r.count)
    };
    assert_eq!(count(&["p"]) + count(&["v"]), 49);
    assert_eq!(
        count(&["p", "q"]),
        count(&["p", "q", "r"]) + count(&["p", "q", "s"])
    );
    // Outermost indexes follow zone order.
    for r in &a.regions {
        assert_eq!(r.outermost, usize::from(r.zone[0] == "v"));
    }

    // Folding a depth-1 zone keeps its outer zone's region, drops its own
    // and those inside it.
    i.folded.insert(vec!["p".to_owned(), "q".to_owned()]);
    let a = arrange(&i);
    assert!(
        a.regions
            .iter()
            .all(|r| !r.zone.starts_with(&["p".to_owned(), "q".to_owned()]))
    );
    assert_eq!(
        count(&["p"]),
        a.regions.iter().find(|r| r.zone == ["p"]).unwrap().count
    );
    assert_route_contract(&a);
    // Folding a depth-2 zone keeps both zones around it.
    i.folded.clear();
    i.folded
        .insert(vec!["v".to_owned(), "w".to_owned(), "x".to_owned()]);
    let a = arrange(&i);
    assert!(a.regions.iter().any(|r| r.zone == ["v", "w"]));
    assert!(!a.regions.iter().any(|r| r.zone == ["v", "w", "x"]));
    assert_eq!(
        a.regions
            .iter()
            .find(|r| r.zone == ["v", "w"])
            .unwrap()
            .count,
        count(&["v", "w"])
    );
}

#[test]
fn items_with_shallower_or_no_zones_mix_with_deeper_ones() {
    let i = input(&[
        ("src", &[], &[]),
        ("a", &["p"], &["src"]),
        ("b", &["p", "q"], &["src"]),
        ("c", &["p"], &["src"]),
        ("d", &[], &["src"]),
        ("e", &["p", "q"], &["src"]),
        ("f", &["p", "r"], &["src"]),
    ]);
    let zones = zones_by_id(&i);
    let a = arrange(&i);
    assert_contiguous(&column(&a, &zones, 1));
    let p = a.regions.iter().find(|r| r.zone == ["p"]).unwrap();
    assert_eq!(p.count, 5);
    assert_eq!(a.regions.len(), 3, "p, p/q, p/r");
}

/// Swap an input's direction and every item's width and height.
fn transposed(
    i: &Input<String, String, (Vec<String>, String)>,
) -> Input<String, String, (Vec<String>, String)> {
    let mut t = i.clone();
    t.direction = Direction::TopToBottom;
    for item in &mut t.items {
        item.size = Size::new(item.size.height, item.size.width);
    }
    t
}

#[test]
fn top_to_bottom_is_left_to_right_transposed() {
    let mut i = input(&[
        ("a", &["x", "1"], &[]),
        ("b", &["x", "1"], &["a"]),
        ("c", &["x", "2"], &["b"]),
        ("d", &["y", "1"], &["a", "c"]),
        ("e", &["y", "1"], &["a"]),
        ("f", &["x", "2"], &["e", "b"]),
    ]);
    i.items[2].size = Size::new(12.0, 7.0);
    let ltr = arrange(&i);
    let ttb = arrange(&transposed(&i));
    assert_eq!(ttb.direction, Direction::TopToBottom);
    assert_eq!(ltr.len(), ttb.len());
    for (l, t) in ltr.items.iter().zip(&ttb.items) {
        assert_eq!((l.id.as_str(), l.layer), (t.id.as_str(), t.layer));
        assert_eq!((l.x, l.y), (t.y, t.x), "{}", l.id);
        assert_eq!((l.size.width, l.size.height), (t.size.height, t.size.width));
    }
    for (l, t) in ltr.connectors.iter().zip(&ttb.connectors) {
        let swapped: Vec<(f64, f64)> = l.points.iter().map(|(x, y)| (*y, *x)).collect();
        assert_eq!(swapped, t.points);
    }
    for (l, t) in ltr.regions.iter().zip(&ttb.regions) {
        assert_eq!(l.zone, t.zone);
        let swapped: Vec<(f64, f64, f64, f64)> = l
            .spans
            .iter()
            .map(|s| (s.min_y, s.min_x, s.max_y, s.max_x))
            .collect();
        let spans: Vec<(f64, f64, f64, f64)> = t
            .spans
            .iter()
            .map(|s| (s.min_x, s.min_y, s.max_x, s.max_y))
            .collect();
        assert_eq!(swapped, spans);
        let (lm, tm) = (l.main_span(ltr.direction), t.main_span(ttb.direction));
        assert_eq!((lm.min_x, lm.max_y), (tm.min_y, tm.max_x));
    }
    assert_route_contract(&ttb);
    assert_no_overlaps(&ttb);
}

#[test]
fn top_to_bottom_packs_components_and_unlinked_items() {
    let mut specs: Vec<(String, Vec<String>)> = Vec::new();
    for c in 0..6 {
        for k in 0..4 {
            let deps = if k == 0 {
                vec![]
            } else {
                vec![format!("c{c}k{}", k - 1)]
            };
            specs.push((format!("c{c}k{k}"), deps));
        }
    }
    for s in 0..7 {
        specs.push((format!("solo{s}"), vec![]));
    }
    let deps: Vec<Vec<&str>> = specs
        .iter()
        .map(|(_, d)| d.iter().map(String::as_str).collect())
        .collect();
    let specs: Vec<Spec<'_>> = specs
        .iter()
        .zip(&deps)
        .map(|((id, _), deps)| (id.as_str(), &[][..], deps.as_slice()))
        .collect();
    let mut i = input(&specs);
    i.direction = Direction::TopToBottom;
    let a = arrange(&i);
    assert_no_overlaps(&a);
    assert_route_contract(&a);
    // Chains run downward.
    assert!(at(&a, "c0k3").y > at(&a, "c0k0").y);
    assert_eq!(at(&a, "c0k3").x, at(&a, "c0k0").x);
    let b = a.bounds;
    assert!(b.width() > 0.0 && b.height() > 0.0);
}

#[test]
fn empty_input_arranges_to_nothing() {
    let i: Input<u32, u32> = Input::default();
    let a = arrange(&i);
    assert!(a.is_empty());
    assert_eq!(a.bounds, Rect::default());
    assert!(a.regions.is_empty() && a.connectors.is_empty());
}

#[test]
fn keys_follow_inputs() {
    let i = input(&[("a", &["x"], &[]), ("b", &["x"], &["a"])]);
    let mut j = i.clone();
    j.items.reverse();
    assert_eq!(i.key(), j.key());
    j.items[0].size.width += 1.0;
    assert_ne!(i.key(), j.key());
    let mut k = i.clone();
    k.folded.insert(vec!["x".to_owned()]);
    assert_ne!(i.key(), k.key());
    let mut d = i.clone();
    d.direction = Direction::TopToBottom;
    assert_ne!(i.key(), d.key());
}

/// bdag's `graph_scale_timing`, without the rendering: arrange a large
/// synthetic input (`BMUX_ARRANGE_N` items, default 3000) and print the
/// time taken.
#[test]
#[ignore = "timing on a large synthetic input"]
fn arrangement_scale_timing() {
    let n: usize = std::env::var("BMUX_ARRANGE_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000);
    let mut seed: u64 = 7;
    let mut rand = move |m: usize| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        usize::try_from(seed >> 33).unwrap() % m.max(1)
    };
    let mut i: Input<String, String, (Vec<String>, String)> = Input::default();
    for k in 0..n {
        let id = format!("g{}/a{k}", k % 40);
        let zones = vec!["loc".to_owned(), format!("grp{}", k % 40)];
        if k >= n / 10 {
            for _ in 0..=rand(3) {
                let up = rand(k);
                i.links.push((format!("g{}/a{up}", up % 40), id.clone()));
            }
        }
        i.items.push(
            Item::new(id.clone(), 30.0, 4.0)
                .in_zones(zones.clone())
                .sorted_by((zones, id)),
        );
    }
    let t = std::time::Instant::now();
    let a = arrange(&i);
    println!(
        "arrangement of {n}: {:?} ({} connectors, {} regions)",
        t.elapsed(),
        a.connectors.len(),
        a.regions.len()
    );
    assert_eq!(a.len(), n);
}

/// The zone path of each item in one layer, top to bottom, for any item
/// type.
fn column_of<K>(
    i: &Input<String, String, K>,
    a: &Arrangement<String, String>,
    layer: usize,
) -> Vec<Vec<String>> {
    let zones: BTreeMap<String, Vec<String>> = i
        .items
        .iter()
        .map(|it| (it.id.clone(), it.zones.clone()))
        .collect();
    let mut column: Vec<(f64, Vec<String>)> = a
        .items
        .iter()
        .filter(|p| p.layer == layer)
        .map(|p| (p.y, zones[&p.id].clone()))
        .collect();
    column.sort_by(|x, y| x.0.total_cmp(&y.0));
    column.into_iter().map(|(_, z)| z).collect()
}

/// Regions at the same depth never overlap within a layer.
fn assert_regions_apart<Z: std::fmt::Debug>(a: &Arrangement<String, Z>) {
    for (i, r) in a.regions.iter().enumerate() {
        for q in &a.regions[i + 1..] {
            if r.depth != q.depth {
                continue;
            }
            for s in &r.spans {
                for t in &q.spans {
                    assert!(
                        !overlaps(*s, *t),
                        "{:?} {s:?} overlaps {:?} {t:?}",
                        r.zone,
                        q.zone
                    );
                }
            }
        }
    }
}

fn zoned(id: &str, zone: &str) -> Item<String, String> {
    Item::new(id.to_owned(), 30.0, 4.0).in_zones(vec![zone.to_owned()])
}

#[test]
fn zones_stay_contiguous_when_the_sort_key_disagrees() {
    // The sort key interleaves the zones, and that order already has no
    // crossings, so no sweep would ever regroup it.
    let mut i: Input<String, String, u32> = Input::default();
    for (key, (id, zone)) in [("src", "A"), ("a1", "A"), ("b1", "B"), ("a2", "A")]
        .into_iter()
        .enumerate()
    {
        i.items
            .push(zoned(id, zone).sorted_by(u32::try_from(key).unwrap()));
    }
    for id in ["a1", "b1", "a2"] {
        i.links.push(("src".to_owned(), id.to_owned()));
    }
    let a = arrange(&i);
    let col = column_of(&i, &a, 1);
    let switches = col.windows(2).filter(|w| w[0] != w[1]).count();
    assert_eq!(switches, 1, "{col:?}");
    assert_regions_apart(&a);
    assert_no_overlaps(&a);
}

#[test]
fn zones_stay_contiguous_with_the_default_sort_key() {
    // With no sort key, ids decide: a, b, c interleaves A, B, A.
    let mut i: Input<String, String> = Input::default();
    for (id, zone) in [("a", "A"), ("b", "B"), ("c", "A"), ("s", "A")] {
        i.items.push(zoned(id, zone));
    }
    for id in ["a", "b", "c"] {
        i.links.push(("s".to_owned(), id.to_owned()));
    }
    let a = arrange(&i);
    let col = column_of(&i, &a, 1);
    let switches = col.windows(2).filter(|w| w[0] != w[1]).count();
    assert_eq!(switches, 1, "{col:?}");
    assert_regions_apart(&a);
}

#[test]
fn nested_zones_stay_contiguous_when_the_sort_key_disagrees() {
    // Two levels, keyed in reverse id order so the key splits every zone.
    let specs: [(&str, &[&str]); 7] = [
        ("s", &["x", "p"]),
        ("t1", &["x", "p"]),
        ("t2", &["y", "q"]),
        ("t3", &["x", "r"]),
        ("t4", &["y", "q"]),
        ("t5", &["x", "p"]),
        ("t6", &["x", "r"]),
    ];
    let mut i: Input<String, String, std::cmp::Reverse<String>> = Input::default();
    for (id, zones) in specs {
        i.items.push(
            Item::new(id.to_owned(), 30.0, 4.0)
                .in_zones(zones.iter().map(|z| (*z).to_owned()).collect())
                .sorted_by(std::cmp::Reverse(id.to_owned())),
        );
        if id != "s" {
            i.links.push(("s".to_owned(), id.to_owned()));
        }
    }
    let a = arrange(&i);
    let col = column_of(&i, &a, 1);
    let col: Vec<&[String]> = col.iter().map(Vec::as_slice).collect();
    assert_contiguous(&col);
    assert_regions_apart(&a);
}

#[test]
fn unlinked_items_group_by_zone_before_the_sort_key() {
    let mut i: Input<String, String, u32> = Input::default();
    for (key, (id, zone)) in [("a1", "A"), ("b1", "B"), ("a2", "A"), ("b2", "B")]
        .into_iter()
        .enumerate()
    {
        i.items
            .push(zoned(id, zone).sorted_by(u32::try_from(key).unwrap()));
    }
    let a = arrange(&i);
    // Row-major grid order.
    let mut order: Vec<(f64, f64, &str)> =
        a.items.iter().map(|p| (p.y, p.x, p.id.as_str())).collect();
    order.sort_by(|p, q| p.0.total_cmp(&q.0).then(p.1.total_cmp(&q.1)));
    let ids: Vec<&str> = order.iter().map(|o| o.2).collect();
    assert_eq!(ids, ["a1", "a2", "b1", "b2"]);
}
