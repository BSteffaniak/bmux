//! Holds the scan for the exports of `CommonJS` modules to Node's answers in `exports.txt`.

use bmux_js_resolve::{Exports, commonjs_exports};

#[test]
fn finds_the_names_that_node_finds() {
    let mut lines = include_str!("exports.txt").lines().peekable();
    let mut wrong = Vec::new();
    let mut asked = 0;
    while let Some(line) = lines.next() {
        let Some(answer) = lines.next_if(|next| next.starts_with("  =>")) else {
            continue;
        };
        let mut wanted = Exports::default();
        for name in answer["  =>".len()..].split_whitespace() {
            match name.strip_prefix('*') {
                Some(from) => wanted.from.push(from.to_string()),
                None => drop(wanted.names.insert(name.to_string())),
            }
        }
        asked += 1;
        let found = commonjs_exports(&line.replace("\\n", "\n"));
        if found != wanted {
            wrong.push(format!("{line}\n  Node {wanted:?}\n  here {found:?}"));
        }
    }
    assert!(asked > 200, "{asked} cases");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn takes_time_in_proportion_to_the_source() {
    for part in [
        "module.exports={a,",
        "exports.a=",
        "exports[/*",
        "`${",
        "/*a*/",
        "((((",
        "var x=require('a');",
        "Object.keys(x).forEach(function(k){",
        "a/b/",
        "\\",
        "é",
    ] {
        // A second for each would not do for files of this size, let alone minutes.
        let _ = commonjs_exports(&part.repeat((4 << 20) / part.len()));
    }
}

#[test]
fn any_text_can_be_scanned() {
    // Every prefix and suffix of the cases: forms that end anywhere.
    for line in include_str!("exports.txt").lines() {
        for (at, _) in line.char_indices() {
            let _ = commonjs_exports(&line[at..]);
            let _ = commonjs_exports(&line[..at]);
        }
    }
    let _ =
        commonjs_exports("exports.é = '\\u{110000}'; exports['\\u12'] = 1; exports['\\ud800']=1");
}
