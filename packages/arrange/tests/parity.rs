//! Bit-exact parity with the layout `bmux_arrange` was generalized from.
//!
//! Each fixture in `tests/fixtures/` was produced by running bdag's
//! `bdag_graph::layout_folded` (bdagster `b4b1ae42`, default
//! `LayoutOptions`) on a graph and dumping its input and output. Inputs
//! there are uniform 30 × 4 items flowing left to right in two zone levels
//! (code location, group), sorted by (location, group, key path); item ids
//! are graph indices, which follow key order.
//!
//! Every float is compared through its shortest round-trip text (`{:?}`),
//! which is exact. Large fixtures store each connector route as its point
//! count and the 64-bit FNV-1a digest of that text (`x,y,x,y,…`).

use std::collections::BTreeSet;
use std::path::PathBuf;

use bmux_arrange::{Arrangement, Input, Item, Options, Reach, unique_suffix_labels};
use serde_json::{Value, json};

type SortKey = (String, String, Vec<String>);

struct Fixture {
    name: String,
    input: Input<usize, String, SortKey>,
    keys: Vec<(usize, Vec<String>)>,
    expected: Value,
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

fn index(v: &Value) -> usize {
    usize::try_from(v.as_u64().unwrap()).unwrap()
}

fn load(name: &str) -> Fixture {
    let text = std::fs::read_to_string(fixtures_dir().join(format!("{name}.json"))).unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    let mut input: Input<usize, String, SortKey> = Input {
        options: Options {
            contiguous_zones: v["contiguous"].as_bool().unwrap(),
            ..Options::default()
        },
        ..Input::default()
    };
    let mut keys = Vec::new();
    for item in v["items"].as_array().unwrap() {
        let id = index(&item[0]);
        let path = strings(&item[1]);
        let location = item[2].as_str().unwrap().to_owned();
        let group = item[3].as_str().unwrap().to_owned();
        input.items.push(
            Item::new(id, 30.0, 4.0)
                .in_zones(vec![location.clone(), group.clone()])
                .sorted_by((location, group, path.clone())),
        );
        keys.push((id, path));
    }
    for link in v["links"].as_array().unwrap() {
        input.links.push((index(&link[0]), index(&link[1])));
    }
    for zone in v["folded"].as_array().unwrap() {
        input.folded.insert(strings(zone));
    }
    Fixture {
        name: v["name"].as_str().unwrap().to_owned(),
        input,
        keys,
        expected: v["expected"].clone(),
    }
}

fn f(v: f64) -> Value {
    Value::String(format!("{v:?}"))
}

fn fnv(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The canonical form the fixtures use.
fn canonical(
    a: &Arrangement<usize, String>,
    keys: &[(usize, Vec<String>)],
    digests: bool,
) -> Value {
    let items: Vec<Value> = a
        .items
        .iter()
        .map(|p| json!([p.id, f(p.x), f(p.y), p.layer]))
        .collect();
    let connectors: Vec<Value> = a
        .connectors
        .iter()
        .map(|c| {
            let raw: Vec<String> = c
                .points
                .iter()
                .flat_map(|(x, y)| [format!("{x:?}"), format!("{y:?}")])
                .collect();
            if digests {
                json!([
                    c.from,
                    c.to,
                    c.points.len(),
                    format!("{:016x}", fnv(&raw.join(",")))
                ])
            } else {
                json!([c.from, c.to, raw])
            }
        })
        .collect();
    let b = a.bounds;
    // Labels as bdag makes them: shortest unique key suffixes, and a fold's
    // zone name in place of its first member's.
    let paths: Vec<&[String]> = a
        .items
        .iter()
        .map(|p| {
            keys.iter()
                .find(|(id, _)| *id == p.id)
                .map(|(_, path)| path.as_slice())
                .unwrap()
        })
        .collect();
    let mut labels = unique_suffix_labels(&paths, "/");
    for (position, fold) in &a.folds {
        labels[*position].clone_from(fold.zone.last().unwrap());
    }
    let regions: Vec<Value> = a
        .regions
        .iter()
        .map(|r| {
            let spans: Vec<Value> = r
                .spans
                .iter()
                .map(|s| json!([f(s.min_x), f(s.min_y), f(s.max_x), f(s.max_y)]))
                .collect();
            json!([r.depth, r.zone, r.outermost, r.count, spans])
        })
        .collect();
    let folds: Vec<Value> = a
        .folds
        .iter()
        .map(|(p, fold)| json!([p, fold.zone, fold.members]))
        .collect();
    let positions: Vec<Value> = keys
        .iter()
        .map(|(id, _)| json!([id, a.position(id).unwrap()]))
        .collect();
    json!({
        "items": items,
        "connectors": connectors,
        "bounds": [f(b.min_x), f(b.min_y), f(b.max_x), f(b.max_y)],
        "labels": labels,
        "regions": regions,
        "folds": folds,
        "positions": positions,
    })
}

fn check(name: &str) {
    let fixture = load(name);
    assert_eq!(fixture.name, name);
    let a = bmux_arrange::arrange(&fixture.input);
    let digests = fixture.keys.len() > 100;
    let got = canonical(&a, &fixture.keys, digests);
    for section in [
        "items",
        "connectors",
        "bounds",
        "labels",
        "regions",
        "folds",
        "positions",
    ] {
        let (want, have) = (&fixture.expected[section], &got[section]);
        if want != have {
            let (Some(want), Some(have)) = (want.as_array(), have.as_array()) else {
                panic!("{name}: {section} differs: want {want} have {have}");
            };
            let at = want.iter().zip(have).position(|(w, h)| w != h);
            panic!(
                "{name}: {section} differs (lengths {} vs {}), first at {at:?}: want {} have {}",
                want.len(),
                have.len(),
                at.map_or(Value::Null, |i| want[i].clone()),
                at.map_or(Value::Null, |i| have[i].clone()),
            );
        }
    }
    assert_eq!(fixture.expected, got, "{name}");
}

macro_rules! parity {
    ($($name:ident),* $(,)?) => {
        const FIXTURES: &[&str] = &[$(stringify!($name)),*];
        $(
            #[test]
            fn $name() {
                check(stringify!($name));
            }
        )*
    };
}

parity!(
    layers_follow_dependencies,
    sources_sit_next_to_their_dependents,
    nodes_in_a_layer_never_overlap,
    crossing_reduction_untangles_a_simple_swap,
    cycles_and_isolated_nodes_are_placed,
    subsets_drop_outside_edges,
    groups_stay_contiguous_in_each_layer,
    labels_are_the_shortest_unique_suffix,
    folded_groups_become_one_node_with_merged_edges,
    folded_location_is_one_node,
    folded_location_replaces_its_groups,
    folded_group_in_contiguous_layer,
    unfolded_absent_zone_is_ignored,
    unclustered_contiguous_layer,
    synthetic,
    synthetic_folded,
    synthetic_unclustered,
    synthetic_subset,
);

#[test]
fn every_fixture_is_checked() {
    let on_disk: BTreeSet<String> = std::fs::read_dir(fixtures_dir())
        .unwrap()
        .map(|e| {
            let path = e.unwrap().path();
            path.file_stem().unwrap().to_str().unwrap().to_owned()
        })
        .collect();
    let checked: BTreeSet<String> = FIXTURES.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(on_disk, checked);
}

#[test]
fn input_order_does_not_change_the_arrangement() {
    let fixture = load("synthetic_folded");
    let mut shuffled = fixture.input.clone();
    shuffled.items.reverse();
    shuffled.links.reverse();
    // Repeats are ignored.
    shuffled
        .links
        .extend(fixture.input.links.iter().take(50).copied());
    assert_eq!(fixture.input.key(), shuffled.key());
    assert_eq!(
        bmux_arrange::arrange(&fixture.input),
        bmux_arrange::arrange(&shuffled)
    );
    let mut other = fixture.input.clone();
    other.options.layer_gap += 1.0;
    assert_ne!(fixture.input.key(), other.key());
}

#[test]
fn large_arrangements_answer_lineage_queries() {
    let fixture = load("synthetic");
    let a = bmux_arrange::arrange(&fixture.input);
    for p in 0..a.len() {
        for parent in a.parents(p) {
            assert!(a.children(parent).contains(&p));
            assert!(a.reachable(p, Reach::Upstream).contains(&parent));
        }
    }
}
