//! `bterm shaders`: which shaders there are, and what is wrong with one. No window and no GPU.
//! `bmux shaders` asks here, so that bmux needs nothing that understands shaders.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use bmux_cli::shader_packs::{self, Checked, DIRECTORY, Files};
use bmux_config::ConfigPaths;
use bmux_error::{Context as _, Result, err};
use bmux_gpu::{ContextOptions, GpuContext};
use bmux_render_shaders::{
    AnimationMode, Catalog, Diagnostic, Limits, Located, Origin, Severity, ShaderError,
    ShaderPackage, TargetKind, builtin, file_name_is_shader,
};
use bmux_shader_graph::bench;
use serde_json::{Value, json};

bmux_cli_args::subcommands! {
#[derive(Debug)]
pub enum ShadersCommand {
    /// List the shaders there are, and whether they work
    List {
        /// Print the listing as JSON
        json: bool [.long()],
    } [],
    /// Read, check and translate shaders without a window; fails when one of them is broken
    Check {
        /// Shader files, directories with a shader.toml, or names of installed shaders
        shaders: Vec<String> [.required(true)],
        /// Print the findings as JSON
        json: bool [.long()],
    } [],
    /// Measure how long the GPU takes for a shader, still, while typing and while scrolling
    Bench {
        /// A shader file, a directory with a shader.toml, or the name of an installed shader
        shader: String [],
        /// Presets to measure; every one, when left out
        presets: Vec<String> [],
        /// Size of the window in pixels, such as 3840x2160; may be given more than once
        size: Vec<String> [.long().value_name("WIDTHxHEIGHT")],
        /// Also print the time of each pass
        passes: bool [.long()],
        /// As it is drawn after "Make it lighter"
        lighter: bool [.long()],
    } [],
    /// Check the files of a package, which bmux writes to standard input
    CheckFiles [.hide(true)],
}
}

/// # Errors
///
/// When something cannot be read or written. A broken shader is not an error.
pub fn run(command: &ShadersCommand) -> Result<ExitCode> {
    match command {
        ShadersCommand::List { json } => run_list(*json),
        ShadersCommand::Check { shaders, json } => run_check(shaders, *json),
        ShadersCommand::Bench {
            shader,
            presets,
            size,
            passes,
            lighter,
        } => run_bench(shader, presets, size, *passes, *lighter),
        ShadersCommand::CheckFiles => {
            let files = shader_packs::read_files(&mut std::io::stdin().lock())
                .context("read the files to check")?;
            println!("{}", serde_json::to_string(&check_files(&files))?);
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn catalog() -> Catalog {
    let paths = ConfigPaths::default();
    let home = switchy_fs::directories::home_dir();
    let mut catalog = Catalog::new(Some(paths.shaders_dir()), home);
    for root in shader_packs::plugin_roots(&paths) {
        catalog.add_plugins_in(&root);
    }
    catalog.add_installed(paths.installed_plugins_dir(), shader_packs::installed);
    catalog
}

/// Each shader, with what loading it gave.
type Loaded = (Located, std::result::Result<ShaderPackage, ShaderError>);

fn run_list(as_json: bool) -> Result<ExitCode> {
    let shaders: Vec<Loaded> = catalog()
        .list()
        .into_iter()
        .map(|shader| {
            let package = shader.load();
            (shader, package)
        })
        .collect();
    if as_json {
        let list: Vec<Value> = shaders
            .iter()
            .map(|(shader, package)| {
                let mut value = package_json(package);
                value["name"] = json!(shader.name);
                value["source"] = json!(shader.source.to_string());
                value["path"] = json!(shader.path);
                value
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
    } else {
        print!("{}", list_text(&shaders));
    }
    Ok(ExitCode::SUCCESS)
}

fn load(catalog: &Catalog, name: &str) -> std::result::Result<ShaderPackage, ShaderError> {
    // A path is relative to where the command runs, unlike one in the configuration.
    let path = Path::new(name);
    if switchy_fs::exists(path) {
        ShaderPackage::load(path, &Limits::default())
    } else {
        catalog.load(name)
    }
}

fn run_check(names: &[String], as_json: bool) -> Result<ExitCode> {
    let catalog = catalog();
    let checked: Vec<_> = names
        .iter()
        .map(|name| (name, load(&catalog, name)))
        .collect();
    if as_json {
        let list: Vec<Value> = checked
            .iter()
            .map(|(name, package)| {
                let mut value = package_json(package);
                value["shader"] = json!(name);
                value
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
    } else {
        for (name, package) in &checked {
            print!("{}", check_text(name, package));
        }
    }
    let broken = checked.iter().any(|(_, package)| package.is_err());
    Ok(ExitCode::from(u8::from(broken)))
}

/// Loads every shader among the files of a package as a window will.
fn check_files(files: &Files) -> Checked {
    let built_in = || builtin::names().map(str::to_owned).collect();
    let prefix = format!("{DIRECTORY}/");
    let here: BTreeMap<&str, &Vec<u8>> = files
        .iter()
        .filter_map(|(path, bytes)| Some((path.strip_prefix(&prefix)?, bytes)))
        .collect();
    if here.is_empty() {
        // Files of another kind.
        return Checked {
            built_in: built_in(),
            ..Checked::default()
        };
    }
    let limits = Limits::default();
    let mut names = BTreeSet::new();
    let mut problems = Vec::new();
    let mut note = |name: &str, loaded: std::result::Result<ShaderPackage, ShaderError>| {
        if let Err(error) = loaded {
            let found = error.diagnostics();
            problems.extend(
                found
                    .iter()
                    .map(|problem| format!("{prefix}{name}: {problem}")),
            );
        }
    };
    let folders: BTreeSet<&str> = here
        .keys()
        .filter_map(|path| Some(path.split_once('/')?.0))
        .collect();
    for folder in folders {
        let inside: BTreeMap<String, Vec<u8>> = here
            .iter()
            .filter_map(|(path, bytes)| {
                let name = path.strip_prefix(folder)?.strip_prefix('/')?;
                Some((name.to_owned(), (*bytes).clone()))
            })
            .collect();
        names.insert(folder);
        note(
            folder,
            ShaderPackage::from_files(&inside, Origin::Memory, &limits),
        );
    }
    let mut twice = None;
    for (file, bytes) in &here {
        if file.contains('/') || !file_name_is_shader(file) {
            continue;
        }
        let name = Path::new(file).file_stem().and_then(|stem| stem.to_str());
        if !names.insert(name.unwrap_or(file)) {
            twice = Some(format!("{prefix}{file}: another shader has its name"));
        }
        note(
            file,
            ShaderPackage::from_source(file, (*bytes).clone(), Origin::Memory, &limits),
        );
    }
    problems.extend(twice);
    if names.is_empty() {
        problems.push(format!("{prefix} has no shader"));
    }
    let id = plugin_id(files).unwrap_or_else(|| "PLUGIN-ID".to_owned());
    let taken = builtin::names().filter(|name| names.contains(name));
    let notes = taken
        .map(|name| {
            format!(
                "bmux has a shader `{name}` built in, which is what `{name}` means; \
                 this one is used as `{id}/{name}`"
            )
        })
        .collect();
    Checked {
        problems,
        notes,
        built_in: built_in(),
    }
}

fn plugin_id(files: &Files) -> Option<String> {
    let text = std::str::from_utf8(files.get("plugin.toml")?).ok()?;
    let declaration: bmux_toml::Table = bmux_toml::from_str(text).ok()?;
    Some(declaration.get("id")?.as_str()?.to_owned())
}

/// `3840x2160`
fn parse_size(text: &str) -> Result<[u32; 2]> {
    text.split_once('x')
        .and_then(|(width, height)| Some([width.parse().ok()?, height.parse().ok()?]))
        .filter(|size| size.iter().all(|side| (1..=16_384).contains(side)))
        .with_context(|| format!("--size {text}: not a size such as 3840x2160"))
}

fn run_bench(
    shader: &str,
    presets: &[String],
    sizes: &[String],
    passes: bool,
    lighter: bool,
) -> Result<ExitCode> {
    let mut sizes = sizes
        .iter()
        .map(|size| parse_size(size))
        .collect::<Result<Vec<_>>>()?;
    if sizes.is_empty() {
        sizes = vec![[1920, 1080], [3840, 2160]];
    }
    let package = Arc::new(load(&catalog(), shader).map_err(|error| err!("{error}"))?);
    let known = &package.manifest.presets;
    let looks: Vec<Option<&String>> = if !presets.is_empty() {
        presets.iter().map(Some).collect()
    } else if known.is_empty() {
        vec![None]
    } else {
        known.keys().map(Some).collect()
    };
    let request = crate::app::window_gpu(&bmux_config::BmuxConfig::load()?);
    // SAFETY: only reading files came before, and none of it left a thread running.
    unsafe { bterm_native_renderer::drivers::leave_out(&request.excluded_vendors()) };
    let context = GpuContext::create(&request, &ContextOptions::default(), None)
        .map_err(|error| err!("{error}"))?
        .context;
    println!("{}\n{}", context.info().name, bench::HEADER);
    for size in sizes {
        for look in &looks {
            let name = look.map(String::as_str);
            let (values, problems) = package.values(name, &BTreeMap::new(), false);
            bmux_error::ensure!(problems.is_empty(), "{}", problems.join("; "));
            let mut animation = package.manifest.animation;
            if let Some(preset) = look.and_then(|look| known.get(look)) {
                animation = animation.layered(preset.animation);
            }
            let mode = animation.resolve().mode;
            let measured = bench::measure(&context, &package, &values, lighter, size, mode)
                .map_err(|error| err!("{error}"))?;
            print!("{}", bench::table(name.unwrap_or(shader), &measured));
            if passes {
                println!("    {:.2?}", measured.passes);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn list_text(shaders: &[Loaded]) -> String {
    use std::fmt::Write as _;
    let width = shaders
        .iter()
        .map(|(shader, _)| shader.name.chars().count())
        .max()
        .unwrap_or(0);
    let mut text = String::new();
    for (shader, package) in shaders {
        let about = match package {
            Ok(package) => package.manifest.description.clone(),
            Err(error) => format!(
                "BROKEN: {}",
                error
                    .diagnostics()
                    .first()
                    .map_or_default(ToString::to_string)
            ),
        };
        let _ = writeln!(
            text,
            "{}",
            format!("{:width$}  [{}] {about}", shader.name, shader.source).trim_end()
        );
        if let Ok(package) = package
            && !package.manifest.presets.is_empty()
        {
            let presets: Vec<_> = package.manifest.presets.keys().cloned().collect();
            let _ = writeln!(text, "{:width$}  presets: {}", "", presets.join(", "));
        }
    }
    text
}

fn check_text(name: &str, package: &std::result::Result<ShaderPackage, ShaderError>) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    match package {
        Ok(package) => {
            let _ = writeln!(
                text,
                "{name}: ok ({} {}, {} parameters, {})",
                package.passes.len(),
                if package.passes.len() == 1 {
                    "pass"
                } else {
                    "passes"
                },
                package.manifest.parameters.len(),
                mode_name(package.manifest.animation.mode.unwrap_or_default()),
            );
            for warning in &package.warnings {
                let _ = writeln!(text, "  {warning}");
            }
        }
        Err(error) => {
            let _ = writeln!(text, "{name}: broken");
            for problem in error.diagnostics() {
                let _ = writeln!(text, "  {problem}");
            }
        }
    }
    text
}

const fn mode_name(mode: AnimationMode) -> &'static str {
    match mode {
        AnimationMode::Static => "static",
        AnimationMode::OnChange => "on-change",
        AnimationMode::Animated => "animated",
    }
}

fn package_json(package: &std::result::Result<ShaderPackage, ShaderError>) -> Value {
    let findings = |list: &[Diagnostic]| -> Vec<Value> {
        list.iter()
            .map(|one| {
                json!({
                    "severity": match one.severity {
                        Severity::Error => "error",
                        Severity::Warning => "warning",
                    },
                    "file": one.file,
                    "line": one.place.map(|(line, _)| line),
                    "column": one.place.map(|(_, column)| column),
                    "message": one.message,
                })
            })
            .collect()
    };
    match package {
        Ok(package) => {
            let manifest = &package.manifest;
            let targets: Vec<_> = manifest
                .targets
                .iter()
                .map(|target| match target {
                    TargetKind::Window => "window",
                    TargetKind::Pane => "pane",
                })
                .collect();
            let parameters: Vec<_> = manifest
                .parameters
                .iter()
                .map(|one| {
                    json!({
                        "name": one.name,
                        "label": one.label,
                        "group": one.group,
                        "type": one.kind.name(),
                        "default": one.kind.write(one.default),
                    })
                })
                .collect();
            json!({
                "ok": true,
                "description": manifest.description,
                "license": manifest.license,
                "targets": targets,
                "passes": package.passes.len(),
                "animation": mode_name(manifest.animation.mode.unwrap_or_default()),
                "parameters": parameters,
                "presets": manifest.presets.keys().collect::<Vec<_>>(),
                "findings": findings(&package.warnings),
            })
        }
        Err(error) => json!({ "ok": false, "findings": findings(&error.diagnostics()) }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_shader_is_reported_in_both_forms() {
        let root = bmux_test_tmp::FixtureDir::create("shaders-cli").unwrap();
        let path = root.path().join("bad.glsl");
        std::fs::write(
            &path,
            "void mainImage(out vec4 c, in vec2 p) {\n  c = nope;\n}\n",
        )
        .unwrap();
        let package = ShaderPackage::load(&path, &Limits::default());
        assert_eq!(
            check_text("bad", &package),
            "bad: broken\n  bad.glsl:2:7: error: Unknown variable: nope\n"
        );
        let value = package_json(&package);
        assert_eq!(value["ok"], false);
        assert_eq!(value["findings"][0]["line"], 2);
        let name = path.to_str().unwrap().to_owned();
        assert_eq!(run_check(&[name], true).unwrap(), ExitCode::FAILURE);
        let built_in = run_check(&["crt".into()], false).unwrap();
        assert_eq!(built_in, ExitCode::SUCCESS);
    }

    #[test]
    fn sizes_are_width_and_height() {
        assert_eq!(parse_size("3840x2160").unwrap(), [3840, 2160]);
        for bad in ["", "3840", "0x10", "99999x10", "ax10"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_listing_names_presets() {
        let shader = Catalog::default().find("crt").unwrap();
        let package = shader.load();
        let text = list_text(&[(shader, package)]);
        assert!(
            text.starts_with("crt  [built-in] A cathode ray tube"),
            "{text}"
        );
        assert!(text.contains("\n     presets: amber, apple2, "), "{text}");
    }

    const GOOD: &str = "void mainImage(out vec4 color, in vec2 at) { color = vec4(0.5); }";

    fn checked(files: &[(&str, &str)]) -> Checked {
        let files = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), text.as_bytes().to_vec()))
            .collect();
        check_files(&files)
    }

    #[test]
    fn every_shader_is_checked_before_it_is_published() {
        let manifest = "[shader]\nname = \"two\"\n\n[[pass]]\nsource = \"two.glsl\"\n";
        let both = [
            ("LICENSE", "MIT"),
            ("shaders/README.md", "About them"),
            ("shaders/one.glsl", GOOD),
            ("shaders/two/shader.toml", manifest),
            ("shaders/two/two.glsl", GOOD),
        ];
        let fine = Checked {
            built_in: builtin::names().map(str::to_owned).collect(),
            ..Checked::default()
        };
        assert_eq!(checked(&both), fine);
        // Not shaders at all.
        assert_eq!(checked(&[("themes/a.toml", "")]), fine);
        // It works, but not under this name alone.
        let notes = checked(&[
            ("plugin.toml", "id = \"example.pack\""),
            ("shaders/crt.glsl", GOOD),
            ("shaders/one.glsl", GOOD),
        ])
        .notes;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("example.pack/crt"), "{notes:?}");

        let refused = |files: &[(&str, &str)], why: &[&str]| {
            let error = checked(files).problems.join("\n");
            assert!(why.iter().all(|why| error.contains(why)), "{error}");
        };
        // All that is wrong is told, not just the first.
        refused(
            &[
                ("shaders/one.glsl", "nonsense"),
                ("shaders/two.wgsl", "nonsense"),
            ],
            &["shaders/one.glsl", "shaders/two.wgsl"],
        );
        refused(&[("shaders/README.md", "")], &["has no shader"]);
        refused(
            &[("shaders/two/two.glsl", GOOD)],
            &["shaders/two", "shader.toml"],
        );
        refused(
            &[("shaders/two/shader.toml", manifest)],
            &["shaders/two", "two.glsl"],
        );
        refused(
            &[("shaders/one.glsl", GOOD), ("shaders/one.wgsl", "")],
            &["another shader has its name"],
        );
    }
}
