//! WPT `html/canvas/element` 2D tests, translated to Rust.
//!
//! `canvas-2d.txt` holds a curated subset of the generated WPT tests: the inline test script
//! of every `html/canvas/element/<category>/*.html` file that checks pixel values with
//! `_assertPixel` / `_assertPixelApprox`, with its canvas size and image resources. Each
//! script runs through a small JavaScript subset interpreter (`js.rs`) whose host objects
//! map every canvas API call onto `bmux_canvas` and the testharness / canvas-tests helpers
//! onto Rust checks (`host.rs`).
//!
//! `expected-pass.txt` lists the tests that pass. The test fails when one of them stops
//! passing; newly passing tests are reported (refresh the list with `UPDATE_WPT=1`).
//! Refresh `canvas-2d.txt` from a WPT checkout with
//! `WPT_CANVAS_ELEMENT=<wpt>/html/canvas/element cargo test -p bmux_canvas --test wpt -- --ignored`.

mod host;
mod js;

use std::collections::{BTreeMap, BTreeSet};

use js::{Flow, Interp, Parser, Res, tokenize};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/wpt");

/// The `html/canvas/element` directories the curated subset is drawn from.
const CATEGORIES: [&str; 12] = [
    "compositing",
    "drawing-images-to-the-canvas",
    "drawing-rectangles-to-the-canvas",
    "fill-and-stroke-styles",
    "filters",
    "line-styles",
    "path-objects",
    "pixel-manipulation",
    "shadows",
    "text",
    "the-canvas-state",
    "transformations",
];

struct Case {
    category: String,
    name: String,
    width: u32,
    height: u32,
    images: Vec<(String, String)>,
    code: String,
}

fn load_cases() -> Vec<Case> {
    let text = std::fs::read_to_string(format!("{DIR}/canvas-2d.txt")).expect("canvas-2d.txt");
    let mut cases: Vec<Case> = Vec::new();
    for line in text.lines() {
        if let Some(header) = line.strip_prefix("== ") {
            let f: Vec<&str> = header.split(' ').collect();
            cases.push(Case {
                category: f[0].to_owned(),
                name: f[1].to_owned(),
                width: f[2].parse().expect("width"),
                height: f[3].parse().expect("height"),
                images: f[4..]
                    .iter()
                    .filter_map(|kv| kv.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect(),
                code: String::new(),
            });
        } else if let Some(case) = cases.last_mut() {
            case.code.push_str(line);
            case.code.push('\n');
        }
    }
    cases
}

/// Cut a directive at its terminating `;` (outside quotes), dropping trailing comments.
fn directive_text(text: &str) -> &str {
    let mut quote = None;
    for (i, c) in text.char_indices() {
        match (quote, c) {
            (None, '\'' | '"') => quote = Some(c),
            (Some(q), _) if c == q => quote = None,
            (None, ';') => return text[..i].trim(),
            (None, '/') if text[i..].starts_with("//") => return text[..i].trim(),
            _ => {}
        }
    }
    text.trim()
}

fn eval_source(interp: &mut Interp, source: &str) -> Res<js::Value> {
    let tokens = tokenize(source).map_err(|e| Flow::Unsupported(format!("tokenize: {e}")))?;
    let mut parser = Parser::new(tokens);
    let expr = parser
        .expression()
        .map_err(|e| Flow::Unsupported(format!("parse: {e}")))?;
    interp.eval(&expr)
}

fn parse_numbers(text: &str) -> Option<Vec<f64>> {
    text.split(',')
        .map(|v| v.trim().parse::<f64>().ok())
        .collect()
}

fn assert_pixel(interp: &mut Interp, spec: &str) -> Res<()> {
    let (approx, (left, right)) = if let Some(parts) = spec.split_once("==~") {
        (true, parts)
    } else if let Some(parts) = spec.split_once("==") {
        (false, parts)
    } else {
        return Err(Flow::Unsupported(format!("pixel assertion {spec}")));
    };
    let (color, tolerance) = match right.split_once("+/-") {
        Some((c, t)) => (c, t.trim().parse::<f64>().ok()),
        None => (right, None),
    };
    let tolerance = tolerance.unwrap_or(if approx { 2.0 } else { 0.0 });
    let (Some(at), Some(expected)) = (parse_numbers(left), parse_numbers(color)) else {
        return Err(Flow::Unsupported(format!("pixel assertion {spec}")));
    };
    if at.len() != 2 || expected.len() != 4 {
        return Err(Flow::Unsupported(format!("pixel assertion {spec}")));
    }
    interp.asserts += 1;
    let actual = host::pixel(&interp.host, at[0] as u32, at[1] as u32);
    let ok = actual
        .iter()
        .zip(&expected)
        .all(|(a, e)| (f64::from(*a) - e).abs() <= tolerance);
    if ok {
        Ok(())
    } else {
        Err(Flow::Fail(format!(
            "pixel {left} is {actual:?}, expected {color}"
        )))
    }
}

/// Expand `@nonfinite f(<a b>, <c d>)` into every call with at least one non-first option.
fn nonfinite(interp: &mut Interp, text: &str) -> Res<()> {
    let mut parts: Vec<Vec<String>> = Vec::new();
    let mut literal = String::new();
    let mut template: Vec<Result<String, usize>> = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            template.push(Ok(std::mem::take(&mut literal)));
            let mut group = String::new();
            for d in chars.by_ref() {
                if d == '>' {
                    break;
                }
                group.push(d);
            }
            parts.push(group.split_whitespace().map(str::to_owned).collect());
            template.push(Err(parts.len() - 1));
        } else {
            literal.push(c);
        }
    }
    template.push(Ok(literal));
    let total: usize = parts.iter().map(Vec::len).product();
    for index in 0..total {
        let mut rest = index;
        let choice: Vec<usize> = parts
            .iter()
            .map(|p| {
                let c = rest % p.len();
                rest /= p.len();
                c
            })
            .collect();
        if choice.iter().all(|c| *c == 0) {
            continue;
        }
        let source: String = template
            .iter()
            .map(|t| match t {
                Ok(s) => s.clone(),
                Err(i) => parts[*i][choice[*i]].clone(),
            })
            .collect();
        eval_source(interp, &source)?;
    }
    Ok(())
}

/// Run one WPT directive.
pub fn directive(interp: &mut Interp, text: &str) -> Res<()> {
    let text = directive_text(text);
    if let Some(spec) = text.strip_prefix("assert pixel ") {
        return assert_pixel(interp, spec);
    }
    if let Some(rest) = text.strip_prefix("assert throws ") {
        let (name, source) = rest.split_once(' ').unwrap_or((rest, ""));
        interp.asserts += 1;
        return match eval_source(interp, source) {
            Err(Flow::Throw(thrown)) if thrown == name => Ok(()),
            Err(Flow::Unsupported(u)) => Err(Flow::Unsupported(u)),
            Err(other) => Err(Flow::Fail(format!(
                "{source}: expected {name}, got {other:?}"
            ))),
            Ok(_) => Err(Flow::Fail(format!("{source}: expected {name}"))),
        };
    }
    if let Some(rest) = text.strip_prefix("nonfinite ") {
        return nonfinite(interp, rest);
    }
    if let Some(source) = text.strip_prefix("assert ") {
        if source.contains("=~") {
            return Err(Flow::Unsupported("regex assertion".into()));
        }
        interp.asserts += 1;
        let value = eval_source(interp, source)?;
        return if value.truthy() {
            Ok(())
        } else {
            Err(Flow::Fail(format!("assertion failed: {source}")))
        };
    }
    Err(Flow::Unsupported(format!("directive @{text}")))
}

enum Outcome {
    Pass,
    Fail(String),
    Unsupported(String),
}

fn run_case(case: &Case) -> Outcome {
    let tokens = match tokenize(&case.code) {
        Ok(t) => t,
        Err(e) => return Outcome::Unsupported(format!("tokenize: {e}")),
    };
    let program = match Parser::new(tokens).program() {
        Ok(p) => p,
        Err(e) => return Outcome::Unsupported(format!("parse: {e}")),
    };
    let rtl = case.images.iter().any(|(k, v)| k == "dir" && v == "rtl");
    let mut interp = Interp::new(host::State::new(
        case.width,
        case.height,
        &format!("{DIR}/images"),
        case.images.clone(),
    ));
    interp.host.canvases[0].canvas.set_element_direction(rtl);
    match interp.run(&program) {
        Ok(()) if interp.asserts > 0 => Outcome::Pass,
        Ok(()) => Outcome::Unsupported("no assertions ran".into()),
        Err(Flow::Fail(why)) => Outcome::Fail(why),
        Err(Flow::Throw(name)) => Outcome::Fail(format!("uncaught {name}")),
        Err(Flow::Unsupported(why)) => Outcome::Unsupported(why),
        Err(Flow::Return(_)) => Outcome::Pass,
    }
}

#[test]
fn wpt_canvas_2d() {
    let cases = load_cases();
    assert!(cases.len() > 300, "only {} cases", cases.len());
    let mut table: BTreeMap<String, [usize; 3]> = BTreeMap::new();
    let mut passing = BTreeSet::new();
    let mut report = String::new();
    for case in &cases {
        let row = table.entry(case.category.clone()).or_default();
        match run_case(case) {
            Outcome::Pass => {
                row[0] += 1;
                passing.insert(case.name.clone());
            }
            Outcome::Fail(why) => {
                row[1] += 1;
                report.push_str(&format!("FAIL {}: {why}\n", case.name));
            }
            Outcome::Unsupported(why) => {
                row[2] += 1;
                report.push_str(&format!("SKIP {}: {why}\n", case.name));
            }
        }
    }
    let mut summary = String::from(
        "| Category | Pass | Fail | Unsupported | Total |\n| --- | --- | --- | --- | --- |\n",
    );
    let mut totals = [0usize; 3];
    for (category, row) in &table {
        summary.push_str(&format!(
            "| {category} | {} | {} | {} | {} |\n",
            row[0],
            row[1],
            row[2],
            row.iter().sum::<usize>()
        ));
        for k in 0..3 {
            totals[k] += row[k];
        }
    }
    summary.push_str(&format!(
        "| **Total** | **{}** | **{}** | **{}** | **{}** |\n",
        totals[0],
        totals[1],
        totals[2],
        totals.iter().sum::<usize>()
    ));
    eprintln!("{summary}");
    if std::env::var_os("WPT_VERBOSE").is_some() {
        eprintln!("{report}");
    }
    let expected_path = format!("{DIR}/expected-pass.txt");
    if std::env::var_os("UPDATE_WPT").is_some() {
        let list: Vec<&str> = passing.iter().map(String::as_str).collect();
        std::fs::write(&expected_path, list.join("\n") + "\n").expect("write expected-pass.txt");
        std::fs::write(format!("{DIR}/results.md"), &summary).expect("write results.md");
        return;
    }
    let expected: BTreeSet<String> = std::fs::read_to_string(&expected_path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    let regressed: Vec<&String> = expected.difference(&passing).collect();
    let improved: Vec<&String> = passing.difference(&expected).collect();
    if !improved.is_empty() {
        eprintln!("newly passing (refresh with UPDATE_WPT=1): {improved:?}");
    }
    assert!(
        regressed.is_empty(),
        "no longer passing: {regressed:?}\n{report}"
    );
}

/// Regenerate `canvas-2d.txt` from WPT's generated `html/canvas/element` tests.
#[test]
#[ignore = "needs a WPT checkout (WPT_CANVAS_ELEMENT)"]
fn extract_wpt_tests() {
    let dir = std::env::var("WPT_CANVAS_ELEMENT").expect("WPT_CANVAS_ELEMENT");
    let mut out = String::new();
    let mut count = 0;
    for category in CATEGORIES {
        let mut files: Vec<_> = std::fs::read_dir(format!("{dir}/{category}"))
            .expect("category directory")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                name.ends_with(".html")
                    && !name.ends_with("-ref.html")
                    && !name.ends_with(".w.html")
            })
            .collect();
        files.sort();
        for path in files {
            let html = std::fs::read_to_string(&path).expect("html");
            let Some(script) = test_script(&html) else {
                continue;
            };
            if !script.contains("_assertPixel") {
                continue;
            }
            let name = path
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_owned();
            let (width, height, rtl) = canvas_size(&html);
            let images = image_tags(&html);
            out.push_str(&format!("== {category} {name} {width} {height}"));
            if rtl {
                out.push_str(" dir=rtl");
            }
            for (id, src) in images {
                out.push_str(&format!(" {id}={src}"));
            }
            out.push('\n');
            for line in script.lines() {
                let line = line.strip_prefix("  ").unwrap_or(line);
                if !line.trim().is_empty() {
                    out.push_str(line.trim_end());
                    out.push('\n');
                }
            }
            count += 1;
        }
    }
    std::fs::write(format!("{DIR}/canvas-2d.txt"), out).expect("write");
    eprintln!("extracted {count} tests");
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let needle = format!(" {name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')?;
    Some(tag[start..start + end].to_owned())
}

/// The inline script that drives the canvas.
fn test_script(html: &str) -> Option<String> {
    let mut rest = html;
    let mut found = None;
    while let Some(start) = rest.find("<script>") {
        let body = &rest[start + 8..];
        let end = body.find("</script>")?;
        let script = &body[..end];
        if script.contains("getContext") || script.contains("_addTest") {
            found = Some(script.to_owned());
        }
        rest = &body[end..];
    }
    found
}

/// The test canvas's width, height and whether it is right-to-left.
fn canvas_size(html: &str) -> (u32, u32, bool) {
    let Some(start) = html.find("<canvas id=\"c\"") else {
        return (300, 150, false);
    };
    let tag = &html[start..start + html[start..].find('>').unwrap_or(0)];
    let get = |name: &str, default: u32| {
        attribute(tag, name)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    (
        get("width", 300),
        get("height", 150),
        tag.contains("dir=\"rtl\""),
    )
}

/// `<img>` resources by id (the expected-output image excluded).
fn image_tags(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find("<img ") {
        let tag_end = rest[start..].find('>').map_or(rest.len(), |e| start + e);
        let tag = &rest[start..tag_end];
        if let (Some(id), Some(src)) = (attribute(tag, "id"), attribute(tag, "src"))
            && id != "expected"
        {
            out.push((id, src.rsplit('/').next().unwrap_or(&src).to_owned()));
        }
        rest = &rest[tag_end..];
    }
    out
}
