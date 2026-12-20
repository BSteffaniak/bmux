//! Parser robustness: random text and mutated fixtures must never panic, and whatever parses
//! must lay out and render without panicking. Rendered cell text never contains control
//! characters, and SVG output never contains raw `<script`.

use std::path::Path;

use bmux_mermaid::{CellOptions, SvgOptions};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed};

fn config(cases: u32) -> Config {
    Config {
        cases,
        rng_seed: RngSeed::Fixed(0x000f_0000_7a22),
        failure_persistence: None,
        ..Config::default()
    }
}

fn fixtures() -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut out = Vec::new();
    let mut dirs: Vec<_> = std::fs::read_dir(&root)
        .map(|r| r.filter_map(Result::ok).map(|e| e.path()).collect())
        .unwrap_or_default();
    dirs.sort();
    for dir in dirs {
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .map(|r| r.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default();
        files.sort();
        for file in files {
            if let Ok(text) = std::fs::read_to_string(&file) {
                out.push(text);
            }
        }
    }
    out
}

fn exercise(source: &str) -> Result<(), TestCaseError> {
    if let Ok(parsed) = bmux_mermaid::parse(source) {
        if parsed.diagram.element_count() > 400 {
            return Ok(());
        }
        let cells = parsed.to_cells(&CellOptions::default()).to_text();
        prop_assert!(
            !cells.chars().any(|c| c.is_control() && c != '\n'),
            "control character in cells for {:?}",
            source
        );
        let svg = parsed.to_svg(&SvgOptions::default());
        prop_assert!(svg.starts_with("<svg") && svg.ends_with("</svg>"));
        prop_assert!(!svg.contains("<script"), "script in svg for {:?}", source);
    }
    Ok(())
}

const TOKENS: &[&str] = &[
    "-->",
    "---",
    "-.->",
    "==>",
    "<-->",
    "--o",
    "--x",
    "|label|",
    "[",
    "]",
    "(",
    ")",
    "{",
    "}",
    "((",
    "))",
    "[[",
    "]]",
    "subgraph x",
    "end",
    "\n",
    ";",
    "&",
    ":::c",
    "@{",
    "\"",
    "`",
    "%%",
    "%%{init: {}}%%",
    "---\n",
    "classDef c fill:#f00",
    "style A fill:red",
    "linkStyle 0 stroke:red",
    "click A \"javascript:alert(1)\"",
    "<script>",
    "\u{1b}[31m",
    "#quot;",
    "participant",
    "->>",
    "-->>",
    "Note over A,B:",
    "loop",
    "alt",
    "else",
    "opt",
    "par",
    "and",
    "activate A",
    "+",
    "-",
    "class A",
    "<|--",
    "*--",
    "o--",
    "..>",
    "state",
    "[*]",
    "<<choice>>",
    "||--o{",
    "}|..|{",
    "section",
    "dateFormat",
    "after a1",
    "3d",
    ":",
    "title",
    "x-axis",
    "y-axis",
    "quadrant-1",
    "bar",
    "line",
    "0.5",
    "\t",
    " ",
    "漢字",
    "🙂",
];

proptest! {
    #![proptest_config(config(512))]

    #[test]
    fn random_text_never_panics(body in "[ -~\n\t]{0,200}", kind in 0usize..14) {
        let keyword = ["flowchart TD", "graph LR", "sequenceDiagram", "classDiagram", "stateDiagram-v2", "erDiagram", "gantt", "pie", "mindmap", "timeline", "gitGraph", "journey", "quadrantChart", "xychart-beta"][kind];
        exercise(&format!("{keyword}\n{body}"))?;
        exercise(&body)?;
    }

    #[test]
    fn token_soup_never_panics(tokens in prop::collection::vec(prop::sample::select(TOKENS), 0..40), kind in 0usize..14) {
        let keyword = ["flowchart TD", "graph LR", "sequenceDiagram", "classDiagram", "stateDiagram-v2", "erDiagram", "gantt", "pie", "mindmap", "timeline", "gitGraph", "journey", "quadrantChart", "xychart-beta"][kind];
        let body: String = tokens.iter().map(|t| format!("{t} ")).collect();
        exercise(&format!("{keyword}\n  A {body}\n"))?;
    }
}

proptest! {
    #![proptest_config(config(384))]

    #[test]
    fn mutated_fixtures_never_panic(seed in any::<u64>(), edits in prop::collection::vec((any::<u16>(), any::<u16>(), prop::sample::select(TOKENS), 0u8..3), 1..6)) {
        let all = fixtures();
        prop_assume!(!all.is_empty());
        let index = usize::try_from(seed % all.len() as u64).unwrap_or(0);
        let mut text: Vec<char> = all[index].chars().collect();
        for (at, len, token, op) in edits {
            let at = usize::from(at) % (text.len() + 1);
            match op {
                0 => {
                    let end = (at + usize::from(len) % 12).min(text.len());
                    text.drain(at..end);
                }
                1 => {
                    for (i, c) in token.chars().enumerate() {
                        text.insert(at + i, c);
                    }
                }
                _ => {
                    let end = (at + usize::from(len) % 40).min(text.len());
                    let copy: Vec<char> = text[at..end].to_vec();
                    for (i, c) in copy.into_iter().enumerate() {
                        text.insert(end + i, c);
                    }
                }
            }
        }
        let source: String = text.into_iter().collect();
        exercise(&source)?;
    }
}
