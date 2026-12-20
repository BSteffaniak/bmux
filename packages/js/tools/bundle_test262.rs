//! Rebuilds `tests/test262.bundle.gz` from a test262 checkout at the pinned commit.
//!
//! ```sh
//! git clone https://github.com/tc39/test262 /tmp/test262
//! git -C /tmp/test262 checkout 3bdf15a6e251c469fea90cc613486b84272785a7
//! BMUX_JS_TEST262_DIR=/tmp/test262 cargo test -p bmux_js --test bundle_test262 -- --ignored
//! ```
//!
//! The bundle holds the harness and a curated subset of `test/`: features beyond ES2024 (or
//! needing host hooks such as `$262.createRealm`) are dropped, and procedurally generated tests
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
    "regexp-modifiers",
    "explicit-resource-management",
    "set-methods",
    "import-attributes",
    "Array.fromAsync",
    "await-dictionary",
    "upsert",
    "decorators",
    "json-parse-with-source",
    "RegExp.escape",
    "tail-call-optimization",
    "Temporal",
    "iterator-helpers",
    "uint8array-base64",
    "Float16Array",
    "promise-try",
    "regexp-duplicate-named-groups",
    "json-modules",
    "Atomics",
    "SharedArrayBuffer",
    "ShadowRealm",
    "Math.sumPrecise",
    "Error.isError",
    "iterator-sequencing",
    "cross-realm",
    "immutable-arraybuffer",
    "error-stack-accessor",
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
    "Atomics.pause",
];

/// Directories taken from the checkout.
const VENDORED_DIRS: &[&str] = &[
    "test/built-ins/Array",
    "test/built-ins/BigInt",
    "test/built-ins/Boolean",
    "test/built-ins/Date",
    "test/built-ins/Error",
    "test/built-ins/Function",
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
    "test/built-ins/String",
    "test/built-ins/Symbol",
    "test/built-ins/WeakMap",
    "test/built-ins/WeakSet",
    "test/language",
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
    let mut generated = Vec::new();
    let mut tests = Vec::new();
    for dir in VENDORED_DIRS {
        let mut files = Vec::new();
        collect(&from.join(dir), &mut files);
        for f in files {
            let src = std::fs::read_to_string(&f).unwrap_or_default();
            if features(&src)
                .iter()
                .any(|x| EXCLUDED_FEATURES.contains(&x.as_str()))
            {
                continue;
            }
            if src.contains("procedurally generated") && !is_fixture(&f) {
                generated.push(f.clone());
            }
            tests.push(f);
        }
    }
    generated.sort();
    let dropped: std::collections::BTreeSet<&PathBuf> = generated
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 4 != 0)
        .map(|(_, f)| f)
        .collect();
    // Tests in execution order: the sorted traversal of the whole `test/` tree.
    let mut all = Vec::new();
    collect(&from.join("test"), &mut all);
    let selected: std::collections::BTreeSet<&PathBuf> =
        tests.iter().filter(|f| !dropped.contains(f)).collect();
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
    let gz = bmux_deflate::compress(
        bmux_deflate::Format::Gzip,
        bmux_deflate::Level::Balanced,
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
