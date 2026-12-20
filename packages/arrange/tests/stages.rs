//! The refined stages (network simplex, barycenter with transposition,
//! Brandes–Köpf) and flows against the axis (right to left, bottom to top).

use bmux_arrange::{
    Arranger, Coordinates, Direction, Flow, Input, Item, LayerOrdering, Options, Ranking, Rect,
    arrange,
};

fn chain_input(links: &[(&'static str, &'static str)]) -> Input<&'static str, &'static str> {
    let mut input = Input::default();
    let mut ids: Vec<&str> = links.iter().flat_map(|(a, b)| [*a, *b]).collect();
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        input.items.push(Item::new(id, 20.0, 3.0));
    }
    input.links.extend_from_slice(links);
    input
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.min_x < b.max_x && b.min_x < a.max_x && a.min_y < b.max_y && b.min_y < a.max_y
}

fn total_length(a: &bmux_arrange::Arrangement<&str, &str>) -> usize {
    a.connectors
        .iter()
        .map(|c| a.items[c.to].layer.abs_diff(a.items[c.from].layer))
        .sum()
}

#[test]
fn network_simplex_shortens_links_longest_path_leaves_long() {
    // e is a source with a sink child f and a child d three layers down:
    // longest path leaves e at layer 0, network simplex moves e (and f) next to d.
    let links = [("a", "b"), ("b", "c"), ("c", "d"), ("e", "d"), ("e", "f")];
    let mut input = chain_input(&links);
    let longest = arrange(&input);
    input.options.ranking = Ranking::NetworkSimplex;
    let simplex = arrange(&input);
    assert_eq!(longest.placement(&"e").unwrap().layer, 0);
    assert_eq!(simplex.placement(&"e").unwrap().layer, 2);
    assert_eq!(simplex.placement(&"d").unwrap().layer, 3);
    assert!(total_length(&simplex) < total_length(&longest));
    for c in &simplex.connectors {
        assert!(simplex.items[c.to].layer > simplex.items[c.from].layer);
    }
}

#[test]
fn refined_stages_keep_items_apart_and_chains_straight() {
    let mut input: Input<usize, usize> = Input {
        options: Options::refined(),
        ..Input::default()
    };
    for i in 0..30 {
        input
            .items
            .push(Item::new(i, 10.0 + (i % 4) as f64, 3.0).in_zones(vec![i % 3]));
    }
    for i in 0..29 {
        input.links.push((i, i + 1));
        if i % 5 == 0 && i + 7 < 30 {
            input.links.push((i, i + 7));
        }
    }
    input.links.push((40, 3)); // not an item: ignored
    let a = arrange(&input);
    for (i, p) in a.items.iter().enumerate() {
        for q in &a.items[i + 1..] {
            assert!(!overlaps(p.rect(), q.rect()), "{} overlaps {}", p.id, q.id);
        }
    }
    // Every zone stays contiguous in each layer: no other zone's item between
    // two items of one zone in a layer.
    for region in &a.regions {
        for span in &region.spans {
            for p in &a.items {
                if input.items[p.id].zones != region.zone {
                    let r = p.rect();
                    let inside =
                        r.min_x >= span.min_x && r.max_x <= span.max_x && overlaps(r, *span);
                    assert!(!inside, "{} inside zone {:?}", p.id, region.zone);
                }
            }
        }
    }

    // Brandes–Köpf aligns a plain chain on one line.
    let mut chain = chain_input(&[("a", "b"), ("b", "c"), ("c", "d")]);
    chain.options = Options::refined();
    let a = arrange(&chain);
    let y = a.placement(&"a").unwrap().y;
    for id in ["b", "c", "d"] {
        assert!((a.placement(&id).unwrap().y - y).abs() < 1e-9);
    }
}

#[test]
fn stages_can_be_chosen_one_by_one() {
    let links = [("a", "b"), ("a", "c"), ("b", "d"), ("c", "d"), ("a", "d")];
    for ordering in [LayerOrdering::Median, LayerOrdering::BarycenterTranspose] {
        for coordinates in [Coordinates::Pull, Coordinates::BrandesKopf] {
            let mut input = chain_input(&links);
            input.options.ordering = ordering;
            input.options.coordinates = coordinates;
            let a = arrange(&input);
            assert_eq!(a.placement(&"d").unwrap().layer, 2);
            assert_eq!(a.connectors.len(), 5);
            for c in &a.connectors {
                assert_eq!(c.points.len() % 2, 0);
            }
        }
    }
}

#[test]
fn right_to_left_mirrors_left_to_right() {
    let links = [("a", "b"), ("a", "c"), ("b", "d"), ("c", "d"), ("a", "d")];
    let forward = arrange(&chain_input(&links));
    let mut input = chain_input(&links);
    input.set_flow(Flow::RightToLeft);
    assert_eq!(input.flow(), Flow::RightToLeft);
    let backward = arrange(&input);
    assert_eq!(backward.flow(), Flow::RightToLeft);
    assert_eq!(backward.direction, Direction::LeftToRight);
    let width = forward.bounds.max_x;
    for (f, b) in forward.items.iter().zip(&backward.items) {
        assert_eq!(f.layer, b.layer);
        assert!(
            (b.x - (width - f.x - f.size.width)).abs() < 1e-9,
            "{}",
            f.id
        );
        assert!((b.y - f.y).abs() < 1e-9);
    }
    // Routes run from the upstream item's far (left) side to the downstream
    // item's near (right) side.
    for c in &backward.connectors {
        let (from, to) = (backward.items[c.from].rect(), backward.items[c.to].rect());
        assert!((c.points[0].0 - from.min_x).abs() < 1e-9);
        assert!((c.points.last().unwrap().0 - to.max_x).abs() < 1e-9);
        for pair in c.points.windows(2) {
            assert!(pair[1].0 <= pair[0].0 + 1e-9, "{:?}", c.points);
        }
    }
}

#[test]
fn bottom_to_top_runs_up_and_regions_list_spans_in_flow_order() {
    let mut input = chain_input(&[("a", "b"), ("b", "c")]);
    for item in &mut input.items {
        item.zones = vec!["z"];
        item.size.height = if item.id == "b" { 5.0 } else { 3.0 };
    }
    input.set_flow(Flow::BottomToTop);
    let a = arrange(&input);
    let y = |id: &str| a.placement(&id).unwrap().rect();
    assert!(y("a").min_y > y("b").max_y && y("b").min_y > y("c").max_y);
    let spans = &a.regions[0].spans;
    assert_eq!(spans.len(), 3);
    assert!(spans[0].min_y > spans[1].min_y && spans[1].min_y > spans[2].min_y);
    // Each layer's span covers its item exactly, whatever its height.
    assert!((spans[1].min_y - y("b").min_y).abs() < 1e-9);
    assert!((spans[1].max_y - y("b").max_y).abs() < 1e-9);
    for c in &a.connectors {
        let (from, to) = (a.items[c.from].rect(), a.items[c.to].rect());
        assert!((c.points[0].1 - from.min_y).abs() < 1e-9);
        assert!((c.points.last().unwrap().1 - to.max_y).abs() < 1e-9);
    }
}

#[test]
fn keys_cover_flow_and_stages() {
    let base = chain_input(&[("a", "b")]);
    let mut reversed = base.clone();
    reversed.reversed = true;
    let mut refined = base.clone();
    refined.options = Options::refined();
    let mut flowed = base.clone();
    flowed.zone_flows.insert(vec!["z"], Flow::TopToBottom);
    assert_ne!(base.key(), reversed.key());
    assert_ne!(base.key(), refined.key());
    assert_ne!(base.key(), flowed.key());
}

#[test]
fn arranging_again_keeps_layers_against_the_axis_and_with_refined_stages() {
    let mut input = chain_input(&[("a", "b"), ("b", "c")]);
    input.set_flow(Flow::RightToLeft);
    input.options = Options::refined();
    let mut arranger = Arranger::new();
    let before = arranger.arrange(&input).clone();
    input.items.push(Item::new("d", 20.0, 3.0));
    input.links.push(("a", "d"));
    let after = arranger.arrange(&input);
    for id in ["a", "b", "c"] {
        assert_eq!(
            after.placement(&id).unwrap().layer,
            before.placement(&id).unwrap().layer
        );
    }
    assert_eq!(after.placement(&"d").unwrap().layer, 1);
    // A previous arrangement in another flow is not reused.
    input.reversed = false;
    let fresh = arrange(&input);
    assert_eq!(arranger.arrange(&input), &fresh);
}

fn zoned(specs: &[(&'static str, &[&'static str])]) -> Input<&'static str, &'static str> {
    let mut input = Input::default();
    for (id, zones) in specs {
        input
            .items
            .push(Item::new(*id, 20.0, 3.0).in_zones(zones.to_vec()));
    }
    input
}

#[test]
fn a_zone_with_its_own_flow_is_laid_out_in_it() {
    let mut input = zoned(&[
        ("a", &["z"]),
        ("b", &["z"]),
        ("c", &["z"]),
        ("x", &[]),
        ("y", &[]),
    ]);
    input.links = vec![("a", "b"), ("b", "c"), ("x", "y")];
    input.zone_flows.insert(vec!["z"], Flow::TopToBottom);
    let a = arrange(&input);
    let r = |id: &str| a.placement(&id).unwrap().rect();
    // Inside the zone, links run top to bottom; outside, left to right.
    assert!(r("a").max_y < r("b").min_y && r("b").max_y < r("c").min_y);
    assert!((r("a").min_x - r("b").min_x).abs() < 1e-9);
    assert!(r("x").max_x < r("y").min_x);
    assert_eq!(a.placement(&"c").unwrap().layer, 2);
    assert_eq!(a.zone_flows.get(&vec!["z"]), Some(&Flow::TopToBottom));
    // The zone's region has one span per row.
    let region = a.regions.iter().find(|g| g.zone == ["z"]).unwrap();
    assert_eq!(region.spans.len(), 3);
    assert_eq!(region.count, 3);
    for (i, p) in a.items.iter().enumerate() {
        for q in &a.items[i + 1..] {
            assert!(!overlaps(p.rect(), q.rect()), "{} overlaps {}", p.id, q.id);
        }
    }
    // Routes inside the zone run from a bottom edge to a top edge.
    let c = &a.connectors[a.outgoing[a.position(&"a").unwrap()][0]];
    assert!((c.points[0].1 - r("a").max_y).abs() < 1e-9);
    assert!((c.points.last().unwrap().1 - r("b").min_y).abs() < 1e-9);
    assert_eq!(arrange(&input), a);
}

#[test]
fn zone_flows_are_ignored_when_links_cross_or_the_zone_is_folded() {
    let mut input = zoned(&[("a", &["z"]), ("b", &["z"]), ("x", &[])]);
    input.links = vec![("a", "b"), ("b", "x")];
    input.zone_flows.insert(vec!["z"], Flow::TopToBottom);
    let crossing = arrange(&input);
    assert!(crossing.zone_flows.is_empty());
    let mut plain = input.clone();
    plain.zone_flows.clear();
    assert_eq!(crossing.items, arrange(&plain).items);

    input.links = vec![("a", "b")];
    input.folded.insert(vec!["z"]);
    let folded = arrange(&input);
    assert!(folded.zone_flows.is_empty());
    assert_eq!(folded.folds.len(), 1);
}

#[test]
fn zones_inside_a_flowed_zone_can_flow_their_own_way() {
    let mut input = zoned(&[
        ("a", &["z"]),
        ("b", &["z"]),
        ("c", &["z", "w"]),
        ("d", &["z", "w"]),
        ("e", &["v"]),
    ]);
    input.links = vec![("a", "b"), ("c", "d")];
    input.zone_flows.insert(vec!["z"], Flow::TopToBottom);
    input.zone_flows.insert(vec!["z", "w"], Flow::RightToLeft);
    let a = arrange(&input);
    let r = |id: &str| a.placement(&id).unwrap().rect();
    assert!(r("a").max_y < r("b").min_y);
    assert!(r("c").min_x > r("d").max_x);
    assert_eq!(a.zone_flows.len(), 2);
    let depths: Vec<(usize, Vec<&str>)> = a
        .regions
        .iter()
        .map(|g| (g.depth, g.zone.clone()))
        .collect();
    assert_eq!(
        depths,
        vec![(0, vec!["v"]), (0, vec!["z"]), (1, vec!["z", "w"])]
    );
    let outer = a.regions.iter().find(|g| g.zone == ["z"]).unwrap();
    assert_eq!(outer.count, 4);
    assert_eq!(outer.outermost, 1);
}
