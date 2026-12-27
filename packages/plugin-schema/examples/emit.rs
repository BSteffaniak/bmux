//! Print what the compiler generates from a BPDL file.
//!
//! ```text
//! cargo run -p bmux_plugin_schema --example emit -- [WHAT] [--import FILE]... FILE
//! ```
//!
//! `WHAT` is one of
//!
//! - `--rust` (default): the Rust bindings;
//! - `--wit`: the WIT lowering of the canonical IR;
//! - `--python INTERFACE`: the Python module of one interface, for a process
//!   plugin that calls or serves it (`docs/plugin-author-api.md`);
//! - `--manifest VERSION PROGRAM [ARGUMENT]... --`: the `plugin.toml` of a
//!   process plugin that is started with that program.
//!
//! `--import` supplies the schema of a package that `FILE` imports, directly
//! or not.

use bmux_plugin_schema::ir::{self, Package, PackageSet};
use bmux_plugin_schema::manifest::{ProcessEntry, Release, generate_process};

fn package(path: &str) -> Package {
    ir::lower(&bmux_plugin_schema::compile(&read(path)).expect("compile"))
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

enum What {
    Rust,
    Wit,
    Python(String),
    Manifest(Release, ProcessEntry),
}

fn main() {
    const USAGE: &str = "usage: emit [--rust | --wit | --python INTERFACE | --manifest VERSION PROGRAM [ARGUMENT]... --] [--import FILE]... FILE";
    let mut what = What::Rust;
    let mut set = PackageSet::new();
    let mut file = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut next = || args.next().expect(USAGE);
        match arg.as_str() {
            "--rust" => what = What::Rust,
            "--wit" => what = What::Wit,
            "--python" => what = What::Python(next()),
            "--manifest" => {
                let version = next();
                let entry = next();
                let args = std::iter::from_fn(|| Some(next()).filter(|arg| arg != "--")).collect();
                what = What::Manifest(Release { version }, ProcessEntry { entry, args });
            }
            "--import" => set.insert(package(&next())),
            _ => file = Some(arg),
        }
    }
    let file = file.expect(USAGE);
    let generated = match what {
        What::Rust => {
            let schema = bmux_plugin_schema::compile(&read(&file)).expect("compile");
            bmux_plugin_schema::codegen_rust::emit(&schema)
        }
        What::Wit => bmux_plugin_schema::wit::emit(&set, &package(&file)).expect("lower to WIT"),
        What::Python(name) => {
            let package = package(&file);
            let interface = package
                .find_interface(&name, None)
                .unwrap_or_else(|| panic!("{file} declares no interface `{name}`"));
            bmux_plugin_schema::codegen_python::emit(&set, &package, interface)
                .expect("lower to Python")
        }
        What::Manifest(release, process) => {
            generate_process(&set, &package(&file), &release, &process).expect("manifest")
        }
    };
    print!("{generated}");
}
