//! `bmux shaders`: which shaders there are, and what is wrong with one. No window and no GPU.

use std::path::Path;

use bmux_config::ConfigPaths;
use bmux_error::Result;
use bmux_render_shaders::{
    AnimationMode, Catalog, Diagnostic, Limits, Located, Severity, ShaderError, ShaderPackage,
    TargetKind,
};
use serde_json::{Value, json};

fn catalog() -> Catalog {
    let paths = ConfigPaths::default();
    let mut catalog = Catalog::new(
        Some(paths.shaders_dir()),
        switchy::fs::directories::home_dir(),
    );
    // Without a configuration that can be read, the other shaders are still there.
    if let Ok(config) = bmux_config::BmuxConfig::load() {
        for root in super::plugin_runtime::resolve_plugin_search_paths(&config, &paths) {
            catalog.add_plugins_in(&root);
        }
    }
    catalog.add_installed(
        paths.installed_plugins_dir(),
        crate::shader_packs::installed,
    );
    catalog
}

/// Each shader, with what loading it gave.
type Loaded = (Located, std::result::Result<ShaderPackage, ShaderError>);

pub(super) fn run_list(as_json: bool) -> Result<u8> {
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
        switchy_process::println!("{}", serde_json::to_string_pretty(&list)?);
    } else {
        switchy_process::print!("{}", list_text(&shaders));
    }
    Ok(0)
}

pub(super) fn run_check(names: &[String], as_json: bool) -> Result<u8> {
    let catalog = catalog();
    let checked: Vec<_> = names
        .iter()
        .map(|name| {
            // A path is relative to where the command runs, unlike one in the configuration.
            let path = Path::new(name);
            let package = if switchy_fs::exists(path) {
                ShaderPackage::load(path, &Limits::default())
            } else {
                catalog.load(name)
            };
            (name, package)
        })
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
        switchy_process::println!("{}", serde_json::to_string_pretty(&list)?);
    } else {
        for (name, package) in &checked {
            switchy_process::print!("{}", check_text(name, package));
        }
    }
    Ok(u8::from(
        checked.iter().any(|(_, package)| package.is_err()),
    ))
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
        assert_eq!(run_check(&[name], true).unwrap(), 1);
        assert_eq!(run_check(&["crt".into()], false).unwrap(), 0);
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
}
