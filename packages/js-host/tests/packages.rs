//! What of packages does not run here, which Node's answers (`corpus/packages`) cannot show.

mod support;

use std::path::PathBuf;

use support::{Run, run};

/// Files in a directory that goes with this value.
struct Tree(PathBuf);

impl Tree {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let name = format!("bmux-js-host-{name}-{}", std::process::id());
        let root = bmux_test_tmp::root().join(name);
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        Self(root)
    }

    /// Runs a file. Its paths are printed without the directory.
    fn run(&self, name: &str) -> Run {
        let mut run = run(&self.0.join(name), &[]);
        let root = format!("{}/", self.0.display());
        run.err = run.err.replace(&root, "");
        run
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn what_packages_cannot_have_is_named() {
    let tree = Tree::new(
        "refused",
        &[
            (
                "node_modules/unsaid/index.js",
                "module.exports = 1; return;",
            ),
            ("node_modules/said/package.json", r#"{"type": "commonjs"}"#),
            ("node_modules/said/index.js", "export default 1;"),
            ("node_modules/types/package.json", r#"{"main": "index.ts"}"#),
            ("node_modules/types/index.ts", "export default 1;"),
            ("node_modules/native/index.node", ""),
            ("node_modules/broken/package.json", "{\n\"main\": }"),
        ],
    );
    let node_modules = |path: &str| format!("'node_modules/{path}' imported from main.mjs");
    for (name, message, code) in [
        (
            "unsaid",
            format!(
                "CommonJS modules cannot be imported: {}",
                node_modules("unsaid/index.js")
            ),
            "",
        ),
        (
            "said",
            format!(
                "CommonJS modules cannot be imported: {}",
                node_modules("said/index.js")
            ),
            "",
        ),
        (
            "types",
            format!(
                "Packages cannot have TypeScript files: {}",
                node_modules("types/index.ts")
            ),
            "ERR_UNSUPPORTED_NODE_MODULES_TYPE_STRIPPING",
        ),
        (
            "native",
            format!(
                "Files with this extension cannot be imported: {}",
                node_modules("native/index.node")
            ),
            "ERR_UNKNOWN_FILE_EXTENSION",
        ),
        (
            "gone",
            "Cannot find package 'gone' imported from main.mjs".to_string(),
            "ERR_MODULE_NOT_FOUND",
        ),
        (
            "broken",
            "Invalid package config node_modules/broken/package.json: a value is missing at line \
             2, column 9"
                .to_string(),
            "ERR_INVALID_PACKAGE_CONFIG",
        ),
    ] {
        std::fs::write(tree.0.join("main.mjs"), format!("import '{name}';")).unwrap();
        let run = tree.run("main.mjs");
        assert_eq!((run.code, run.out.as_str()), (1, ""), "{name}");
        assert!(
            run.err.starts_with(&format!("Uncaught [Error: {message}]")),
            "{name}: {}",
            run.err
        );
        assert!(run.err.contains(code), "{name}: {}", run.err);
    }
    let run = tree.run("node_modules/types/index.ts");
    assert!(
        run.err.ends_with("packages cannot have TypeScript files\n"),
        "{}",
        run.err
    );
}

#[test]
fn a_broken_package_json_of_the_program_is_reported() {
    let tree = Tree::new("own", &[("package.json", "{]"), ("a.js", "1")]);
    let run = tree.run("a.js");
    assert_eq!(run.code, 1);
    assert!(
        run.err
            .contains("Invalid package config package.json: a key in double quotes is missing"),
        "{}",
        run.err
    );
}

#[test]
#[cfg(unix)]
fn a_linked_package_of_a_workspace_may_be_typescript() {
    let tree = Tree::new(
        "workspace",
        &[
            ("packages/a/package.json", r#"{"exports": "./src/a.ts"}"#),
            (
                "packages/a/src/a.ts",
                "import { b } from './b'; export const a: string = b;",
            ),
            ("packages/a/src/b.ts", "export const b: string = 'typed';"),
            (
                "app/main.ts",
                "import { a } from '@w/a'; import old from 'old/part'; console.log(a, old);",
            ),
            ("app/node_modules/old/package.json", r#"{"type": "module"}"#),
            ("app/node_modules/old/part.ts", "not this"),
            ("app/node_modules/old/part.js", "export default 'compiled';"),
        ],
    );
    std::fs::create_dir(tree.0.join("app/node_modules/@w")).unwrap();
    std::os::unix::fs::symlink("../../../packages/a", tree.0.join("app/node_modules/@w/a"))
        .unwrap();
    let run = tree.run("app/main.ts");
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("typed compiled\n", "")
    );
}
