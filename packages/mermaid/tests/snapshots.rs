//! Fixture and snapshot tests.
//!
//! Every `tests/fixtures/<kind>/<name>.mmd` must parse as that diagram kind, lay out, and
//! render; its cell rendering and SVG are compared with `tests/snapshots/<kind>/<name>.txt`
//! and `.svg`. Every `tests/fixtures/invalid/<name>.mmd` must fail to parse; its error text is
//! compared with `tests/snapshots/invalid/<name>.txt`.
//!
//! Run with `BMUX_UPDATE_MERMAID_SNAPSHOTS=1` to write the snapshots after an intended change.

use std::path::{Path, PathBuf};

use bmux_mermaid::{CellOptions, DiagramKind, SvgOptions};

const UPDATE_ENV: &str = "BMUX_UPDATE_MERMAID_SNAPSHOTS";

fn kind_for(dir: &str) -> Option<DiagramKind> {
    Some(match dir {
        "flowchart" => DiagramKind::Flowchart,
        "sequence" => DiagramKind::Sequence,
        "class" => DiagramKind::Class,
        "state" => DiagramKind::State,
        "er" => DiagramKind::Er,
        "gantt" => DiagramKind::Gantt,
        "pie" => DiagramKind::Pie,
        "mindmap" => DiagramKind::Mindmap,
        "timeline" => DiagramKind::Timeline,
        "gitgraph" => DiagramKind::GitGraph,
        "journey" => DiagramKind::Journey,
        "quadrant" => DiagramKind::Quadrant,
        "xychart" => DiagramKind::XyChart,
        "requirement" => DiagramKind::Requirement,
        "c4" => DiagramKind::C4,
        "sankey" => DiagramKind::Sankey,
        "block" => DiagramKind::Block,
        "packet" => DiagramKind::Packet,
        "kanban" => DiagramKind::Kanban,
        "architecture" => DiagramKind::Architecture,
        "radar" => DiagramKind::Radar,
        "treemap" => DiagramKind::Treemap,
        _ => return None,
    })
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|read| read.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    entries.sort();
    entries
}

/// Compare or update one snapshot; returns a failure description.
fn check(path: &Path, actual: &str) -> Option<String> {
    if std::env::var_os(UPDATE_ENV).is_some() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create snapshot dir");
        }
        if std::fs::read_to_string(path).ok().as_deref() != Some(actual) {
            std::fs::write(path, actual).expect("write snapshot");
        }
        return None;
    }
    let Ok(expected) = std::fs::read_to_string(path) else {
        return Some(format!(
            "missing snapshot {} (run with {UPDATE_ENV}=1)",
            path.display()
        ));
    };
    if expected == actual {
        return None;
    }
    let line = expected
        .lines()
        .zip(actual.lines())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
    Some(format!(
        "snapshot {} differs at line {}:\n  expected: {:?}\n  actual:   {:?}\n--- actual\n{actual}",
        path.display(),
        line + 1,
        expected.lines().nth(line).unwrap_or("<end>"),
        actual.lines().nth(line).unwrap_or("<end>"),
    ))
}

#[test]
fn fixtures_parse_render_and_match_snapshots() {
    let fixtures = root().join("fixtures");
    let snapshots = root().join("snapshots");
    let mut failures = Vec::new();
    let mut count = 0;
    for dir in sorted_entries(&fixtures) {
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if name == "invalid" {
            continue;
        }
        let Some(kind) = kind_for(&name) else {
            failures.push(format!("unknown fixture directory {name}"));
            continue;
        };
        for file in sorted_entries(&dir) {
            if file.extension().and_then(|e| e.to_str()) != Some("mmd") {
                continue;
            }
            count += 1;
            let stem = file
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let source = std::fs::read_to_string(&file).expect("read fixture");
            let parsed = match bmux_mermaid::parse(&source) {
                Ok(parsed) => parsed,
                Err(error) => {
                    failures.push(format!("{}: parse failed: {error}", file.display()));
                    continue;
                }
            };
            if parsed.diagram.kind() != kind {
                failures.push(format!(
                    "{}: parsed as {:?}",
                    file.display(),
                    parsed.diagram.kind()
                ));
                continue;
            }
            let cells = parsed.to_cells(&CellOptions::default()).to_text();
            let svg = parsed.to_svg(&SvgOptions::default());
            if !svg.starts_with("<svg") || !svg.ends_with("</svg>") {
                failures.push(format!("{}: malformed svg", file.display()));
            }
            failures.extend(check(
                &snapshots.join(&name).join(format!("{stem}.txt")),
                &cells,
            ));
            failures.extend(check(
                &snapshots.join(&name).join(format!("{stem}.svg")),
                &svg,
            ));
        }
    }
    for file in sorted_entries(&fixtures.join("invalid")) {
        if file.extension().and_then(|e| e.to_str()) != Some("mmd") {
            continue;
        }
        count += 1;
        let stem = file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let source = std::fs::read_to_string(&file).expect("read fixture");
        match bmux_mermaid::parse(&source) {
            Ok(_) => failures.push(format!("{}: parsed but should fail", file.display())),
            Err(error) => {
                let text = format!("{error}\n");
                failures.extend(check(
                    &snapshots.join("invalid").join(format!("{stem}.txt")),
                    &text,
                ));
            }
        }
    }
    assert!(count > 0, "no fixtures found");
    assert!(
        failures.is_empty(),
        "{} of {count} fixtures failed:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}
