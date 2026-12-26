//! Elements (JSX) in `.tsx` and `.jsx` files: which settings count, how they are imported, and
//! where errors are.
#![allow(clippy::disallowed_methods)] // The files of tests.

mod support;

use std::path::{MAIN_SEPARATOR, PathBuf};

use bmux_js_host::{Access, NativeSystem, Permissions, System as _};
use support::{Run, relative, run, run_restricted};

/// Says what it was called with.
const REACT: &str = "
    const show = (name) => (type, props, ...rest) =>
        name + JSON.stringify([type?.name ?? type, props, ...rest]);
    exports.createElement = show('createElement');
    exports.jsx = show('jsx');
    exports.jsxs = show('jsxs');
    exports.jsxDEV = (type, props, key, many, place) => show('jsxDEV')(type, props, place);
    exports.Fragment = 'fragment';";

/// Files in a directory that goes with this value, which has two such packages.
struct Tree(PathBuf);

impl Tree {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let name = format!("bmux-js-elements-{name}-{}", std::process::id());
        let root = bmux_test_tmp::root().join(name);
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        for package in ["react", "other"] {
            for file in ["index", "jsx-runtime", "jsx-dev-runtime"] {
                write(&format!("node_modules/{package}/{file}.js"), REACT);
            }
        }
        for (path, text) in files {
            write(path, text);
        }
        // As programs see it: the directory for tests may be a link, or have a short name.
        Self(NativeSystem::new().canonicalize(&root).unwrap())
    }

    /// Paths are printed without the directory.
    fn shown(&self, mut run: Run) -> Run {
        let root = format!("{}{MAIN_SEPARATOR}", self.0.display());
        run.out = relative(&run.out, &root).replace("file://", "");
        run.err = relative(&run.err, &root).replace("file://", "");
        run
    }

    fn run(&self, name: &str) -> Run {
        self.shown(run(&self.0.join(name), &[]))
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_tsconfig_says_what_elements_call() {
    let print = "console.log(<a b/>);";
    let react = "import React from 'react'; console.log(<a b/>);";
    let settings = |options: &str| format!("{{\"compilerOptions\": {{{options}}}}} // by hand");
    let classic = "createElement[\"a\",{\"b\":true}]\n";
    let automatic = "jsx[\"a\",{\"b\":true}]\n";
    for (index, (options, source, expected)) in [
        ("", react, classic),
        ("\"jsx\": \"react\"", react, classic),
        ("\"jsx\": \"react-jsx\"", print, automatic),
        ("\"jsx\": \"React-JSX\"", print, automatic),
        ("\"jsxImportSource\": \"other\"", print, automatic),
        (
            "\"jsx\": \"react-jsxdev\"",
            print,
            "jsxDEV[\"a\",{\"b\":true},{\"fileName\":\"main.tsx\",\"lineNumber\":1,\"columnNumber\":13}]\n",
        ),
        (
            "\"jsxFactory\": \"h.f\"",
            "const h = {f: (...a) => a.length}; console.log(<a b/>);",
            "2\n",
        ),
        ("\"jsx\": \"react-jsx\"", "/** @jsxRuntime classic */ import React from 'react'; console.log(<a b/>);", classic),
        ("", "/** @jsxImportSource other */ console.log(<a b/>);", automatic),
        ("", "/** @jsx h */ const h = (a, b) => b; console.log(<a b/>);", "{ b: true }\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let tree = Tree::new(
            &format!("settings-{index}"),
            &[("tsconfig.json", &settings(options)), ("main.tsx", source)],
        );
        let run = tree.run("main.tsx");
        // The name of the file is whole, so with escapes on Windows.
        let out = run.out.replace("\\\\", "\\");
        assert_eq!((out.as_str(), run.err.as_str()), (expected, ""), "{options} {source}");
    }
    for (options, why) in [
        (
            "\"jsx\": \"preserve\"",
            "\"jsx\": \"preserve\" in tsconfig.json leaves JSX as it is, which cannot be run: use \"react-jsx\" or \"react\"",
        ),
        ("\"jsx\": \"react-native\"", "leaves JSX as it is"),
        (
            "\"jsx\": \"no\"",
            "\"jsx\": \"no\" in tsconfig.json is no value for it",
        ),
        ("\"jsx\"", "Invalid settings tsconfig.json: ':' is missing"),
    ] {
        let tree = Tree::new(
            "refused",
            &[
                ("tsconfig.json", &settings(options)),
                ("main.tsx", print),
                (
                    "other.mjs",
                    "try { await import('./main.tsx'); } catch (e) { console.log(e.code, e.message); }",
                ),
                ("plain.ts", "console.log(1 as number)"),
            ],
        );
        let run = tree.run("main.tsx");
        assert!(
            run.err.starts_with("Cannot run 'main.tsx': "),
            "{}",
            run.err
        );
        assert!(run.err.contains(why), "{}", run.err);
        let run = tree.run("other.mjs");
        assert!(
            run.out.starts_with("ERR_INVALID_TSCONFIG "),
            "{}{}",
            run.out,
            run.err
        );
        assert!(run.out.contains(why), "{}", run.out);
        // Nothing else needs the file.
        assert_eq!(tree.run("plain.ts").out, "1\n");
    }
}

#[test]
fn elements_work_in_every_kind_of_module() {
    let settings = (
        "tsconfig.json",
        r#"{"compilerOptions": {"jsx": "react-jsx"}}"#,
    );
    let printed = "jsx[\"a\",{\"b\":1}]\n";
    for (index, (kind, name, source)) in [
        (
            "{}",
            "main.tsx",
            "console.log(<a b={1 as number}/>, typeof require);",
        ),
        ("{}", "main.jsx", "console.log(<a b={1}/>, typeof module);"),
        (
            "{}",
            "main.tsx",
            "import { c } from './c'; console.log(<a b={c}/>, typeof require);",
        ),
        (
            "{}",
            "main.jsx",
            "import { c } from './c'; console.log(<a b={c}/>, typeof require);",
        ),
        (
            "{}",
            "main.jsx",
            "const { c } = require('./c.jsx'); console.log(<a b={c}/>, typeof require);",
        ),
        // Only a module has this, and it has no import that says so.
        (
            "{}",
            "main.tsx",
            "await 1; console.log(<a b={1}/>, typeof require);",
        ),
        (
            "{\"type\": \"module\"}",
            "main.tsx",
            "console.log(<a b={1}/>, typeof require);",
        ),
        (
            "{\"type\": \"module\"}",
            "main.jsx",
            "console.log(<a b={1}/>, typeof require);",
        ),
        (
            "{\"type\": \"commonjs\"}",
            "main.tsx",
            "console.log(<a b={1}/>, typeof require);",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let tree = Tree::new(
            &format!("kinds-{index}"),
            &[
                settings,
                ("package.json", kind),
                (
                    "c.jsx",
                    if source.contains("require('") {
                        "exports.c = 1;"
                    } else {
                        "export const c = 1; <a/>;"
                    },
                ),
                (name, source),
            ],
        );
        let run = tree.run(name);
        assert_eq!(run.err, "", "{kind} {source}");
        let is_module =
            source.contains("import") || source.contains("await") || kind.contains("\"module");
        let what = match (is_module, source.contains("typeof module")) {
            (true, _) => "undefined",
            (_, true) => "object",
            _ => "function",
        };
        assert_eq!(
            run.out,
            printed.replace('\n', &format!(" {what}\n")),
            "{kind} {source}"
        );
    }
}

#[test]
fn imports_find_files_with_elements() {
    let tree = Tree::new(
        "names",
        &[
            (
                "main.tsx",
                "import './a'; import './b.js'; import './c.jsx'; import './d'; import './e'; import './f.jsx';",
            ),
            ("a.tsx", "console.log('a.tsx');"),
            ("a.js", "console.log('a.js');"),
            ("b.tsx", "console.log('b.tsx');"),
            ("c.tsx", "console.log('c.tsx');"),
            ("d/index.jsx", "import '../g';"),
            ("e.jsx", "console.log('e.jsx');"),
            ("f.jsx", "console.log('f.jsx');"),
            ("f.tsx", "console.log('f.tsx');"),
            ("g.ts", "console.log('g.ts');"),
            ("strict.mjs", "import './a.tsx'; import './e';"),
        ],
    );
    let run = tree.run("main.tsx");
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("a.tsx\nb.tsx\nc.tsx\ng.ts\ne.jsx\nf.jsx\n", "")
    );
    let run = tree.run("strict.mjs");
    assert!(run.err.contains("Cannot find module 'e'"), "{}", run.err);
}

#[test]
fn packages_can_have_jsx_but_no_tsx_and_no_settings() {
    let element = "import React from 'react'; export default <a/>;";
    let tree = Tree::new(
        "packages",
        &[
            (
                "tsconfig.json",
                r#"{"compilerOptions": {"jsx": "react-jsx"}}"#,
            ),
            ("node_modules/a/a.jsx", element),
            (
                "node_modules/a/tsconfig.json",
                r#"{"compilerOptions": {"jsx": "preserve"}}"#,
            ),
            ("node_modules/a/b.tsx", element),
            ("main.mjs", "import a from 'a/a.jsx'; console.log(a);"),
            ("typed.mjs", "import a from 'a/b.tsx'; console.log(a);"),
        ],
    );
    let run = tree.run("main.mjs");
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("createElement[\"a\",null]\n", "")
    );
    let run = tree.run("typed.mjs");
    assert!(
        run.err.contains("Packages cannot have TypeScript files"),
        "{}",
        run.err
    );
}

#[test]
fn errors_are_where_the_source_has_them() {
    let thrown = "\
type A = { b: number };
const f = (a: A) => <i j={1} k=\"l\">m {n()} {a.b}</i>;
function n(): never { return <o>{<p key={q()}/>} <r/></o>; }
const q = () => { throw new Error('here'); };
try { f({ b: 1 }); } catch (e) { console.log(e.stack.split('\\n').slice(0, 5).join('\\n')); }
console.log(<i
  j=\"\n\"
  >{
    q()}</i>);
";
    for jsx in ["react", "react-jsx", "react-jsxdev"] {
        let settings = format!(r#"{{"compilerOptions": {{"jsx": "{jsx}"}}}}"#);
        let files = [
            ("tsconfig.json", settings.as_str()),
            ("main.tsx", thrown),
            (
                "module.tsx",
                &format!("import React from 'react'; {thrown}"),
            ),
            (
                "broken.tsx",
                "const a = <b>\n  <c d={1} e=\"&amp;\"/> {1 = 2}\n</b>;",
            ),
            ("types.jsx", "const a = <b c={1}/>;\nlet d: number;"),
            ("open.jsx", "const a = (\n  <b>);"),
            ("imports.mjs", "import './types.jsx';"),
        ];
        let tree = Tree::new(&format!("places-{jsx}"), &files);
        let run = tree.run("main.tsx");
        if jsx == "react" {
            let out = "ReferenceError: React is not defined\n    at f (main.tsx:2:21)\n    at main.tsx:5:7\n";
            assert_eq!(run.out, out);
        } else {
            assert_eq!(
                run.out,
                "Error: here\n    at q (main.tsx:4:25)\n    at n (main.tsx:3:42)\n    at f (main.tsx:2:39)\n    at main.tsx:5:7\n",
            );
            assert!(
                run.err
                    .contains("Error: here\n    at q (main.tsx:4:25)\n    at main.tsx:10:5\n"),
                "{}",
                run.err
            );
        }
        let run = tree.run("module.tsx");
        assert_eq!(
            run.out,
            "Error: here\n    at q (module.tsx:4:25)\n    at n (module.tsx:3:42)\n    at f (module.tsx:2:39)\n    at module.tsx:5:7\n",
            "{jsx}: {}",
            run.err
        );
        assert!(
            run.err
                .contains("Error: here\n    at q (module.tsx:4:25)\n    at module.tsx:10:5\n"),
            "{}",
            run.err
        );
        for (name, report) in [
            (
                "broken.tsx",
                "broken.tsx:2:25\n  <c d={1} e=\"&amp;\"/> {1 = 2}\n                        ^\nUncaught SyntaxError: ",
            ),
            (
                "types.jsx",
                "types.jsx:2:6\nlet d: number;\n     ^\nUncaught SyntaxError: types and other TypeScript need a .ts or .tsx file\n",
            ),
            (
                "open.jsx",
                "open.jsx:2:3\n  <b>);\n  ^\nUncaught SyntaxError: <b> has no </b>\n",
            ),
            ("imports.mjs", "types.jsx:2:6\n"),
        ] {
            let run = tree.run(name);
            assert_eq!((run.code, run.out.as_str()), (1, ""), "{name}");
            assert!(run.err.starts_with(report), "{name}:\n{}", run.err);
        }
    }
}

#[test]
fn call_sites_are_where_the_source_has_them() {
    let tree = Tree::new(
        "sites",
        &[
            ("tsconfig.json", r#"{"compilerOptions": {"jsx": "react-jsx"}}"#),
            (
                "main.tsx",
                "Error.prepareStackTrace = (_, sites) => sites[0].getLineNumber() + ':' + sites[0].getColumnNumber();
enum A { b }  console.log(<a b={A.b} c={new Error().stack}/>);",
            ),
        ],
    );
    let run = tree.run("main.tsx");
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("jsx[\"a\",{\"b\":0,\"c\":\"2:41\"}]\n", "")
    );
}

#[test]
fn a_restricted_program_has_the_settings_of_its_project() {
    let tree = Tree::new(
        "restricted",
        &[
            ("package.json", "{}"),
            ("tsconfig.json", r#"{"compilerOptions": {"jsxFactory": "h"}}"#),
            (
                "main.tsx",
                "const h = (a) => a; console.log(<a/>);
try { require('fs').readFileSync(__dirname + '/tsconfig.json'); } catch (e) { console.log(e.code); }",
            ),
        ],
    );
    let access = Access::Restricted(Permissions::default());
    let run = tree.shown(run_restricted(&tree.0.join("main.tsx"), access));
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("a\nERR_ACCESS_DENIED\n", "")
    );
}
