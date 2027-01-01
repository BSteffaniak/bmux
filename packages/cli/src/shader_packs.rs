//! Shaders among the files that plugins bring: in a directory `shaders`, laid out as the user's
//! own. A plugin that is nothing else is a shader pack.
//!
//! Themes beside them are the theme plugin's; both are checked here before they are published.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use bmux_render_shaders::{
    Limits, Origin, ShaderError, ShaderPackage, builtin, file_name_is_shader,
};

const DIRECTORY: &str = "shaders";

/// The shader directories of the plugins installed in `root` (`ConfigPaths::installed_plugins_dir`),
/// each with its plugin's id. Only of the versions active now, so ask again after a change.
#[must_use]
pub fn installed(root: &Path) -> Vec<(String, PathBuf)> {
    bmux_plugin::installed_resources(root)
        .into_iter()
        .map(|files| (files.plugin_id, files.directory.join(DIRECTORY)))
        .filter(|(_, shaders)| switchy_fs::exists(shaders))
        .collect()
}

/// Looks at `files`, which are to be published, and returns what their publisher should know.
/// Files of kinds unknown here pass.
///
/// # Errors
///
/// Says what is wrong with them.
#[cfg_attr(
    not(any(test, feature = "bundled-plugin-marketplace")),
    expect(dead_code, reason = "the marketplace publishes them")
)]
pub(crate) fn check(files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<String>, String> {
    let shaders = check_shaders(files);
    #[cfg(feature = "bundled-plugin-theme")]
    let shaders = {
        let is_built_in = |shader: &str| builtin::names().any(|name| name == shader);
        match (
            shaders,
            bmux_theme_plugin::check_package(files, &is_built_in),
        ) {
            (Ok(notes), Ok(())) => Ok(notes),
            (Err(one), Err(other)) => Err(format!("{one}\n{other}")),
            (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        }
    };
    shaders
}

/// Loads every shader as a window will.
///
/// # Errors
///
/// Says what is wrong with each broken one, or that `shaders` has none.
fn check_shaders(files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<String>, String> {
    let prefix = format!("{DIRECTORY}/");
    let here: BTreeMap<&str, &Vec<u8>> = files
        .iter()
        .filter_map(|(path, bytes)| Some((path.strip_prefix(&prefix)?, bytes)))
        .collect();
    if here.is_empty() {
        // Files of another kind.
        return Ok(Vec::new());
    }
    let limits = Limits::default();
    let mut names = BTreeSet::new();
    let mut problems = Vec::new();
    let mut note = |name: &str, loaded: Result<ShaderPackage, ShaderError>| {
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
    if problems.is_empty() {
        let id = plugin_id(files).unwrap_or_else(|| "PLUGIN-ID".to_owned());
        let taken = builtin::names().filter(|name| names.contains(name));
        Ok(taken
            .map(|name| {
                format!(
                    "bmux has a shader `{name}` built in, which is what `{name}` means; \
                     this one is used as `{id}/{name}`"
                )
            })
            .collect())
    } else {
        Err(problems.join("\n"))
    }
}

fn plugin_id(files: &BTreeMap<String, Vec<u8>>) -> Option<String> {
    let text = std::str::from_utf8(files.get("plugin.toml")?).ok()?;
    let declaration: bmux_toml::Table = bmux_toml::from_str(text).ok()?;
    Some(declaration.get("id")?.as_str()?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "void mainImage(out vec4 color, in vec2 at) { color = vec4(0.5); }";

    fn checked(files: &[(&str, &str)]) -> Result<Vec<String>, String> {
        let files = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), text.as_bytes().to_vec()))
            .collect();
        check(&files)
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
        assert_eq!(checked(&both), Ok(Vec::new()));
        // Not shaders at all.
        assert_eq!(checked(&[("themes/a.toml", "")]), Ok(Vec::new()));
        // It works, but not under this name alone.
        let notes = checked(&[
            ("plugin.toml", "id = \"example.pack\""),
            ("shaders/crt.glsl", GOOD),
            ("shaders/one.glsl", GOOD),
        ])
        .unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("example.pack/crt"), "{notes:?}");

        let refused = |files: &[(&str, &str)], why: &[&str]| {
            let error = checked(files).unwrap_err();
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
