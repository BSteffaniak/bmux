//! Rebuilds `tests/test262.bundle.gz` from a test262 checkout at the pinned commit.
//!
//! ```sh
//! git clone https://github.com/tc39/test262 /tmp/test262
//! git -C /tmp/test262 checkout 3bdf15a6e251c469fea90cc613486b84272785a7
//! BMUX_JS_TEST262_DIR=/tmp/test262 cargo test -p bmux_js --test bundle_test262 -- --ignored
//! ```
//!
//! The bundle holds the harness and a curated subset of `test/`: features beyond ES2024 (or
//! needing host hooks the runner lacks, such as other agents) are dropped, and procedurally generated tests
//! are sampled one in four by sorted path. Entries are stored in the order the runner executes
//! them as `u32 path length, path, u32 data length, data` (little endian), gzip-compressed.

use std::path::{Path, PathBuf};

/// The test262 commit the bundle is built from.
const PINNED_COMMIT: &str = "3bdf15a6e251c469fea90cc613486b84272785a7";

/// Features outside ES2024 (or needing host hooks the runner does not provide).
const EXCLUDED_FEATURES: &[&str] = &[
    "import-defer",
    "source-phase-imports",
    "source-phase-imports-module-source",
    "import-attributes",
    "await-dictionary",
    "upsert",
    "decorators",
    "json-parse-with-source",
    "tail-call-optimization",
    "Temporal",
    "json-modules",
    "ShadowRealm",
    "iterator-sequencing",
    "immutable-arraybuffer",
    "IsHTMLDDA",
    "legacy-regexp",
    "canonical-tz",
    "Intl",
    "iterator-chunking",
    "joint-iteration",
    "nonextensible-applies-to-private",
    "import-text",
    "import-bytes",
    "host-gc-required",
    "Atomics.waitAsync",
    "iterator-includes",
    "Iterator.prototype.join",
    "Intl.DurationFormat",
    "Intl.DisplayNames",
    "Intl.DisplayNames-v2",
    "Intl.Locale",
    "Intl.Locale-info",
    "Intl.Era-monthcode",
];

/// Directories and features added after the first bundle. Generated tests are sampled in
/// groups, the original subset and each later addition separately, so extending the bundle
/// never reshuffles which generated tests an existing group keeps.
const ADDED_LATER: &[(&str, &[&str], &[&str])] = &[
    (
        "typed arrays and shared memory",
        &[
            "test/built-ins/ArrayBuffer",
            "test/built-ins/Atomics",
            "test/built-ins/DataView",
            "test/built-ins/SharedArrayBuffer",
            "test/built-ins/TypedArray",
            "test/built-ins/TypedArrayConstructors",
        ],
        &["Atomics", "SharedArrayBuffer"],
    ),
    ("error stacks", &[], &["error-stack-accessor"]),
    (
        "ES2025 and later",
        &["test/built-ins/Iterator", "test/built-ins/Uint8Array"],
        &[
            "regexp-modifiers",
            "set-methods",
            "Array.fromAsync",
            "RegExp.escape",
            "iterator-helpers",
            "uint8array-base64",
            "Float16Array",
            "promise-try",
            "regexp-duplicate-named-groups",
            "Math.sumPrecise",
            "Error.isError",
            "Atomics.pause",
        ],
    ),
    ("Intl", &["test/intl402"], &[]),
    ("multiple realms", &[], &["cross-realm"]),
    (
        "explicit resource management",
        &[
            "test/built-ins/AsyncDisposableStack",
            "test/built-ins/AsyncIteratorPrototype",
            "test/built-ins/DisposableStack",
            "test/built-ins/SuppressedError",
            "test/staging/explicit-resource-management",
        ],
        &["explicit-resource-management"],
    ),
];

/// The sampling group of a test: 0 for the original subset, else 1 + its `ADDED_LATER` index.
fn group(dir: &str, feats: &[String]) -> usize {
    ADDED_LATER
        .iter()
        .position(|(_, dirs, features)| {
            dirs.contains(&dir) || feats.iter().any(|f| features.contains(&f.as_str()))
        })
        .map_or(0, |i| i + 1)
}

/// Directories taken from the checkout.
const VENDORED_DIRS: &[&str] = &[
    "test/built-ins/Array",
    "test/built-ins/ArrayBuffer",
    "test/built-ins/AsyncDisposableStack",
    "test/built-ins/AsyncIteratorPrototype",
    "test/built-ins/Atomics",
    "test/built-ins/BigInt",
    "test/built-ins/Boolean",
    "test/built-ins/DataView",
    "test/built-ins/Date",
    "test/built-ins/DisposableStack",
    "test/built-ins/Error",
    "test/built-ins/Function",
    "test/built-ins/Iterator",
    "test/built-ins/JSON",
    "test/built-ins/Map",
    "test/built-ins/Math",
    "test/built-ins/NativeErrors",
    "test/built-ins/Number",
    "test/built-ins/Object",
    "test/built-ins/Promise",
    "test/built-ins/Proxy",
    "test/built-ins/Reflect",
    "test/built-ins/RegExp",
    "test/built-ins/Set",
    "test/built-ins/SharedArrayBuffer",
    "test/built-ins/String",
    "test/built-ins/SuppressedError",
    "test/built-ins/Symbol",
    "test/built-ins/TypedArray",
    "test/built-ins/TypedArrayConstructors",
    "test/built-ins/Uint8Array",
    "test/built-ins/WeakMap",
    "test/built-ins/WeakSet",
    "test/intl402",
    "test/language",
    "test/staging/explicit-resource-management",
];

/// Recursively lists `.js` files, siblings sorted (the runner's execution order).
fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().is_some_and(|e| e == "js") {
            out.push(p);
        }
    }
}

fn features(src: &str) -> Vec<String> {
    let Some(start) = src.find("/*---") else {
        return Vec::new();
    };
    let yaml = &src[start..src[start..].find("---*/").map_or(src.len(), |e| start + e)];
    let mut out = Vec::new();
    let mut in_list = false;
    for line in yaml.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("features:") {
            let rest = rest.trim();
            if rest.is_empty() {
                in_list = true;
            } else {
                out.extend(
                    rest.trim_matches(['[', ']'])
                        .split(',')
                        .map(|f| f.trim().to_string()),
                );
            }
        } else if in_list {
            match t.strip_prefix("- ") {
                Some(item) => out.push(item.trim().to_string()),
                None => in_list = false,
            }
        }
    }
    out
}

fn is_fixture(p: &Path) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains("_FIXTURE"))
}

fn push_entry(out: &mut Vec<u8>, name: &str, data: &[u8]) {
    for chunk in [name.as_bytes(), data] {
        out.extend_from_slice(
            &u32::try_from(chunk.len())
                .expect("entry size")
                .to_le_bytes(),
        );
        out.extend_from_slice(chunk);
    }
}

#[test]
#[ignore = "rebuilds tests/test262.bundle.gz from BMUX_JS_TEST262_DIR"]
fn bundle_test262() {
    let from =
        PathBuf::from(std::env::var("BMUX_JS_TEST262_DIR").expect("set BMUX_JS_TEST262_DIR"));
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(&from)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git rev-parse");
    let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
    assert_eq!(
        head, PINNED_COMMIT,
        "check out the pinned test262 commit first"
    );
    let mut harness = Vec::new();
    collect(&from.join("harness"), &mut harness);
    let mut keep: Vec<PathBuf> = harness;
    let mut generated: Vec<Vec<PathBuf>> = vec![Vec::new(); ADDED_LATER.len() + 1];
    let mut tests = Vec::new();
    for dir in VENDORED_DIRS {
        let mut files = Vec::new();
        collect(&from.join(dir), &mut files);
        for f in files {
            let src = std::fs::read_to_string(&f).unwrap_or_default();
            let feats = features(&src);
            if feats
                .iter()
                .any(|x| EXCLUDED_FEATURES.contains(&x.as_str()))
            {
                continue;
            }
            // Shared memory runs single-threaded: tests that need other agents, or that
            // require the main agent to refuse blocking, do not apply.
            if src.contains("$262.agent") || src.contains("CanBlockIsFalse") {
                continue;
            }
            if src.contains("procedurally generated") && !is_fixture(&f) {
                generated[group(dir, &feats)].push(f.clone());
            }
            tests.push(f);
        }
    }
    let mut dropped = std::collections::BTreeSet::new();
    for g in &mut generated {
        g.sort();
        dropped.extend(
            g.iter()
                .enumerate()
                .filter(|(i, _)| i % 4 != 0)
                .map(|(_, f)| f.clone()),
        );
    }
    // Tests in execution order: the sorted traversal of the whole `test/` tree.
    let mut all = Vec::new();
    collect(&from.join("test"), &mut all);
    let selected: std::collections::BTreeSet<&PathBuf> =
        tests.iter().filter(|f| !dropped.contains(*f)).collect();
    keep.extend(all.iter().filter(|f| selected.contains(f)).cloned());
    let mut raw = Vec::new();
    for f in &keep {
        let rel = f
            .strip_prefix(&from)
            .expect("inside checkout")
            .to_string_lossy()
            .replace('\\', "/");
        push_entry(&mut raw, &rel, &std::fs::read(f).expect("read test"));
    }
    let gz = switchy_deflate::compress(
        switchy_deflate::Format::Gzip,
        switchy_deflate::Level::Balanced,
        &raw,
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    std::fs::write(root.join("test262.bundle.gz"), gz).expect("write bundle");
    std::fs::copy(from.join("LICENSE"), root.join("test262-LICENSE")).expect("license");
    println!(
        "bundled {} files ({} bytes uncompressed)",
        keep.len(),
        raw.len()
    );
}
