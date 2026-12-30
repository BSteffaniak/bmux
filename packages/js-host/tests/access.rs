//! What restricted programs may do, on real files.
#![allow(clippy::disallowed_methods)] // The files of tests.
#![cfg(unix)]

mod support;

use std::os::unix::fs::symlink;
use std::path::PathBuf;

use bmux_js_host::{Access, Permissions, Place};
use support::{Run, run_restricted};

/// A directory that goes with this value: `p` is the project, `out` is beside it.
struct Tree(PathBuf);

impl Tree {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let name = format!("bmux-js-access-{name}-{}", std::process::id());
        let root = bmux_test_tmp::root().join(name);
        std::fs::create_dir_all(root.join("p")).unwrap();
        let tree = Self(root.canonicalize().unwrap());
        for (path, text) in files {
            let path = tree.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        tree
    }

    /// Runs `p/main.js`, which may read `read`. Paths are printed as if the tree were at `/T`.
    fn run(&self, code: &str, read: &[&str]) -> Run {
        let main = self.0.join("p/main.js");
        std::fs::write(&main, code).unwrap();
        let place = |path: &&str| Place::Under(self.0.join(path));
        let access = Access::Restricted(Permissions {
            read: read.iter().map(place).collect(),
            ..Permissions::default()
        });
        self.shown(run_restricted(&main, access))
    }

    fn shown(&self, mut run: Run) -> Run {
        let root = self.0.display().to_string();
        run.out = run.out.replace(&root, "/T");
        run.err = run.err.replace(&root, "/T");
        run
    }

    /// What `p/main.js` prints; it has to end well.
    fn out(&self, code: &str, read: &[&str]) -> String {
        let run = self.run(code, read);
        assert_eq!(run.err, "", "{code}");
        run.out
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SHOW: &str = "const show = (f) => { try { console.log(f()); } \
    catch (e) { console.log(e.code, e.permission, e.resource); console.log(e.message); } };\n";

#[test]
fn scripts_get_nodes_error_that_says_what_opens_it() {
    let tree = Tree::new("errors", &[("p/.env", "A=1"), ("out/.env", "B=2")]);
    let code = format!(
        "{SHOW}show(() => process.loadEnvFile('.env'));
        show(() => process.loadEnvFile('../out/.env'));
        show(() => process.chdir('../out'));
        show(() => process.kill(process.ppid, 0));
        show(() => require('os').setPriority(5));
        show(() => typeof require('os').getPriority());
        show(() => process.kill(process.pid, 0));"
    );
    let rest = "ERR_ACCESS_DENIED FileSystemRead /T/out/.env\n\
        '/T/out/.env' may not be read in this restricted run. \
        To open it: --allow-fs-read=/T/out/.env\n\
        ERR_ACCESS_DENIED FileSystemRead /T/out\n\
        '/T/out' may not be read in this restricted run. To open it: --allow-fs-read=/T/out\n\
        ERR_ACCESS_DENIED ChildProcess undefined\n\
        Other processes may not be started or changed in this restricted run. \
        To open it: --allow-child-process\n\
        ERR_ACCESS_DENIED ChildProcess undefined\n\
        Other processes may not be started or changed in this restricted run. \
        To open it: --allow-child-process\n\
        number\ntrue\n";
    let own = "ERR_ACCESS_DENIED FileSystemRead /T/p/.env\n\
        '/T/p/.env' may not be read in this restricted run. To open it: --allow-fs-read=/T/p\n";
    assert_eq!(tree.out(&code, &[]), format!("{own}{rest}"));
    assert_eq!(tree.out(&code, &["p"]), format!("undefined\n{rest}"));
}

#[test]
fn process_permission_answers_as_in_node() {
    let tree = Tree::new("permission", &[("p/a", ""), ("out/b", "")]);
    symlink(tree.0.join("out/b"), tree.0.join("p/link")).unwrap();
    let code = "const { permission } = process;
        const d = Object.getOwnPropertyDescriptor(process, 'permission');
        console.log(Object.keys(permission), permission.has.length, d.writable, d.enumerable, d.configurable);
        const has = (...args) => permission.has(...args);
        console.log(has('fs.read'), has('fs.read', __filename), has('fs.read', 'a'), has('fs.read', __dirname));
        console.log(has('fs.read', __dirname + '/link'), has('fs.write', __filename), has('fs', __filename));
        console.log(has('net'), has('child'), has('worker'), has('nonsense'), has('fs.read', ''));
        for (const args of [[], [1], ['fs.read', 1]])
            try { has(...args); } catch (e) { console.log(e.code, e.message); }";
    assert_eq!(
        tree.out(code, &["p"]),
        "[ 'has' ] 2 false true false\nfalse true true true\nfalse false false\n\
         false false false false false\n\
         ERR_INVALID_ARG_TYPE The \"scope\" argument must be of type string. Received undefined\n\
         ERR_INVALID_ARG_TYPE The \"scope\" argument must be of type string. \
         Received type number (1)\n\
         ERR_INVALID_ARG_TYPE The \"reference\" argument must be of type string. \
         Received type number (1)\n"
    );
    let main = tree.0.join("p/main.js");
    let code = "console.log(process.permission, 'permission' in process);";
    std::fs::write(&main, code).unwrap();
    let open = run_restricted(&main, Access::Open);
    assert_eq!(open.out, "undefined false\n");
}

const PACKAGES: &[(&str, &str)] = &[
    (
        "p/package.json",
        r##"{"type": "commonjs", "imports": {"#in": "./in.js"}}"##,
    ),
    ("p/in.js", "module.exports = 'in';"),
    ("p/esm.mjs", "export default 'esm';"),
    ("p/node_modules/dep/package.json", r#"{"main": "m.js"}"#),
    ("p/node_modules/dep/m.js", "module.exports = 'dep';"),
    ("out/m.js", "module.exports = 'out';"),
    ("out/pkg/package.json", "{}"),
    ("out/pkg/index.js", "module.exports = 'pkg';"),
];

const REQUIRE: &str = "for (const name of NAMES) {
    try { console.log(name, require(name)); } catch (e) { console.log(name, e.code, e.message.split('\\n')[0]); }
}";

fn require(names: &str) -> String {
    REQUIRE.replace("NAMES", names)
}

#[test]
fn modules_need_read_access() {
    let tree = Tree::new("modules", PACKAGES);
    symlink(tree.0.join("out/pkg"), tree.0.join("p/node_modules/linked")).unwrap();
    symlink(tree.0.join("out/m.js"), tree.0.join("p/linked.js")).unwrap();

    let own = require("['./in', '#in', 'dep', './package.json', 'node:path/posix'].slice(0, 4)");
    let denied = tree.out(&own, &[]);
    assert_eq!(denied.lines().count(), 4, "{denied}");
    for line in denied.lines() {
        assert!(line.contains(" ERR_ACCESS_DENIED "), "{line}");
        // The whole project, not a file of it.
        assert!(line.ends_with("--allow-fs-read=/T/p"), "{line}");
    }
    assert_eq!(
        tree.out(&own, &["p"]),
        "./in in\n#in in\ndep dep\n./package.json { type: 'commonjs', imports: { '#in': './in.js' } }\n"
    );

    // Out of the project, also through links.
    let out = require("['../out/m.js', './linked.js', 'linked']");
    let denied = tree.out(&out, &["p"]);
    for (line, opening) in
        denied
            .lines()
            .zip(["/T/out", "/T/p/linked.js", "/T/p/node_modules/linked"])
    {
        assert!(line.contains(" ERR_ACCESS_DENIED "), "{line}");
        assert!(
            line.ends_with(&format!("--allow-fs-read={opening}")),
            "{line}"
        );
    }
    assert_eq!(denied.lines().count(), 3, "{denied}");
    assert_eq!(
        tree.out(&out, &["p", "out"]),
        "../out/m.js out\n./linked.js out\nlinked pkg\n"
    );
}

#[test]
fn what_is_missing_is_missing_in_a_restricted_run_too() {
    let tree = Tree::new("missing", PACKAGES);
    let code = require("['none', './none']");
    let run = tree.out(&code, &["p"]);
    let mut lines = run.lines();
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("none MODULE_NOT_FOUND Cannot find module 'none'")
    );
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("./none MODULE_NOT_FOUND Cannot find module './none'")
    );
    // No package.json in the project: one is looked for in directories that are closed.
    std::fs::remove_file(tree.0.join("p/package.json")).unwrap();
    let run = tree.out(&require("['./none', './in']"), &["p"]);
    assert!(run.starts_with("./none MODULE_NOT_FOUND"), "{run}");
    assert!(run.ends_with("./in in\n"), "{run}");
    let import = "import('./none.js').catch((e) => console.log(e.code)); import('./in.js').then((m) => console.log(m.default))";
    assert_eq!(tree.out(import, &["p"]), "ERR_MODULE_NOT_FOUND\nin\n");
    let everywhere = Access::Restricted(Permissions {
        read: vec![Place::Everywhere],
        ..Permissions::default()
    });
    let main = tree.0.join("p/main.js");
    let run = tree.shown(run_restricted(&main, everywhere));
    assert!(!run.out.contains("not looked for"), "{}", run.out);
}

#[test]
fn reports_tell_no_more_than_the_run_may_learn() {
    let tree = Tree::new("report", &[]);
    let main = tree.0.join("p/main.js");
    let code = format!(
        "{SHOW}process.env.SECRET = 'xyz';
        const {{ report }} = process, all = report.getReport();
        console.log(all.environmentVariables, typeof all.header.networkInterfaces, typeof all.sharedObjects);
        console.log(JSON.stringify(all).includes('xyz'), typeof all.header.glibcVersionRuntime === (process.platform === 'linux' ? 'string' : 'undefined'));
        show(() => report.writeReport('r.json'));
        report.excludeEnv = false;
        console.log(report.getReport().environmentVariables);"
    );
    let denied = "false true\nERR_ACCESS_DENIED FileSystemWrite /T/p/r.json\n\
        '/T/p/r.json' may not be changed in this restricted run. To open it: --allow-fs-write=/T/p\n\
        undefined\n";
    assert_eq!(
        tree.out(&code, &["p"]),
        format!("undefined undefined undefined\n{denied}")
    );
    // Each permission opens its part.
    let some = Access::Restricted(Permissions {
        read: vec![Place::Everywhere],
        network: true,
        ..Permissions::default()
    });
    let run = tree.shown(run_restricted(&main, some));
    let objects = if cfg!(target_os = "linux") {
        "object"
    } else {
        "undefined"
    };
    assert_eq!(run.out, format!("undefined object {objects}\n{denied}"));
    std::fs::write(
        &main,
        "console.log(typeof process.report.getReport().environmentVariables);",
    )
    .unwrap();
    assert_eq!(run_restricted(&main, Access::Open).out, "object\n");
}

#[test]
fn imports_need_read_access() {
    let tree = Tree::new("imports", PACKAGES);
    let code = "for (const name of ['./esm.mjs', '../out/m.js', 'dep'])
        import(name).then((m) => console.log(m.default), (e) => console.log(e.code, e.message));";
    let denied = tree.out(code, &[]);
    assert_eq!(denied.matches("ERR_ACCESS_DENIED").count(), 3, "{denied}");
    assert_eq!(
        denied.matches("--allow-fs-read=/T/p\n").count(),
        2,
        "{denied}"
    );
    let some = tree.out(code, &["p"]);
    assert!(some.contains("esm\n") && some.contains("dep\n"), "{some}");
    assert!(some.contains("--allow-fs-read=/T/out\n"), "{some}");

    // The program is still an ES module or not as its package.json says.
    let module = "import './esm.mjs';";
    std::fs::write(tree.0.join("p/package.json"), r#"{"type": "module"}"#).unwrap();
    let run = tree.run(module, &[]);
    assert!(run.err.contains("may not be read"), "{}", run.err);
    assert_eq!(
        tree.out("console.log(typeof require, import.meta.main)", &[]),
        "undefined true\n"
    );
}
