//! `bmux shaders list` and `check`: the bterm beside bmux does it.

use bmux_error::{Result, err};
use switchy_process::Command;

use crate::shader_packs;

pub(super) fn run_list(as_json: bool) -> Result<u8> {
    run("list", as_json.then_some("--json"), &[])
}

pub(super) fn run_check(names: &[String], as_json: bool) -> Result<u8> {
    run("check", as_json.then_some("--json"), names)
}

pub(super) fn run_bench(
    shader: &str,
    presets: &[String],
    sizes: &[String],
    passes: bool,
    lighter: bool,
) -> Result<u8> {
    let options = sizes
        .iter()
        .flat_map(|size| ["--size", size])
        .chain(passes.then_some("--passes"))
        .chain(lighter.then_some("--lighter"));
    let mut names = vec![shader.to_owned()];
    names.extend_from_slice(presets);
    run("bench", options, &names)
}

fn run<'a>(
    command: &str,
    options: impl IntoIterator<Item = &'a str>,
    names: &[String],
) -> Result<u8> {
    let bterm = shader_packs::bterm().map_err(|error| err!("{error}"))?;
    let status = Command::new(&bterm)
        .args([shader_packs::DIRECTORY, command])
        .args(options)
        .arg("--")
        .args(names)
        .status()
        .map_err(|error| err!("{}: {error}", bterm.display()))?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1))
}
