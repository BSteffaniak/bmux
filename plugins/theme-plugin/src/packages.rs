//! Themes among the files of installed packages: `themes/NAME.toml`, laid out as the user's own.
//!
//! One is always `PLUGIN-ID/NAME`, which no file of the user's nor a theme of bmux can be called:
//! installing something never changes what a name means. A package runs no program code, so its
//! themes name no scripts but bmux's own, and set up nothing but borders and shaders.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use bmux_color::Rgb;
use bmux_plugin::InstalledResources;
use bmux_plugin_sdk::HostConnectionInfo;
use bmux_toml::{Table, Value};
use switchy_fs::sync as fs;
use switchy_log::warn;

use crate::control_contract::appearance_origins_v1::Package;

use super::{ThemeCatalogEntry, ThemeConfig, config_paths_from_connection, shaders};

const THEMES: &str = "themes";
const SHADERS: &str = "shaders";
const DECORATION: &str = "bmux.decoration";

/// Letters of a package's name that are shown.
const LONGEST_NAME: usize = 48;

/// More than any theme needs.
const MOST_BYTES: u64 = 256 * 1024;

/// Every theme there is, those of installed packages included.
pub fn catalog(connection: &HostConnectionInfo) -> Vec<ThemeCatalogEntry> {
    let mut catalog = super::load_theme_catalog(&connection.config_dir_candidate_paths());
    for package in installed(connection) {
        let shaders = shaders_in(&package.directory);
        for name in names_in(&package.directory) {
            let id = format!("{}/{name}", package.plugin_id);
            match theme_file(&package, &name, &shaders).map(|(_, theme)| theme) {
                Ok(theme) => catalog.push(ThemeCatalogEntry {
                    theme: ThemeConfig {
                        name: id.clone(),
                        ..theme
                    },
                    name: id,
                }),
                Err(error) => warn!(theme = %id, %error, "a package's theme is left out"),
            }
        }
    }
    catalog.sort_by(|a, b| a.name.cmp(&b.name));
    catalog
}

/// The names of all themes in installed packages.
pub fn names(connection: &HostConnectionInfo) -> BTreeSet<String> {
    let of = |package: InstalledResources| {
        let names = names_in(&package.directory).into_iter();
        names.map(move |name| format!("{}/{name}", package.plugin_id))
    };
    installed(connection).into_iter().flat_map(of).collect()
}

/// The text of the package's theme called `id`, naming its shaders in full: a copy of it finds
/// them, too.
pub fn text(connection: &HostConnectionInfo, id: &str) -> Option<Result<String, String>> {
    let (plugin, name) = id.split_once('/')?;
    let package = installed(connection)
        .into_iter()
        .find(|package| package.plugin_id == plugin)?;
    // Names come from clients; only what is listed is read.
    names_in(&package.directory).contains(name).then(|| {
        let (table, _) = theme_file(&package, name, &shaders_in(&package.directory))?;
        bmux_toml::to_string(&table).map_err(|error| error.to_string())
    })
}

/// The installed packages, with names that people can tell apart.
pub fn origins(connection: &HostConnectionInfo) -> Vec<Package> {
    let packages = installed(connection).into_iter();
    distinct(
        packages
            .map(|package| Package {
                name: readable(&package.declaration),
                id: package.plugin_id,
            })
            .collect(),
    )
}

/// What a package calls itself, on one line and not too long.
fn readable(declaration: &str) -> String {
    let table: Table = bmux_toml::from_str(declaration).unwrap_or_default();
    let name = table.get("name").and_then(Value::as_str).unwrap_or("");
    let words: Vec<&str> = name
        .split(|letter: char| letter.is_whitespace() || letter.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    words.join(" ").chars().take(LONGEST_NAME).collect()
}

/// Puts the id where there is no name, and behind one that several have.
fn distinct(mut packages: Vec<Package>) -> Vec<Package> {
    let mut times: BTreeMap<String, usize> = BTreeMap::new();
    for package in &packages {
        *times.entry(package.name.to_lowercase()).or_default() += 1;
    }
    for package in &mut packages {
        if package.name.is_empty() {
            package.name.clone_from(&package.id);
        } else if times[&package.name.to_lowercase()] > 1 {
            package.name = format!("{} ({})", package.name, package.id);
        }
    }
    packages
}

fn installed(connection: &HostConnectionInfo) -> Vec<InstalledResources> {
    if connection.data_dir.is_empty() {
        return Vec::new();
    }
    bmux_plugin::installed_resources(
        &config_paths_from_connection(connection).installed_plugins_dir(),
    )
}

fn files_in(directory: &Path) -> impl Iterator<Item = String> {
    let entries = fs::read_dir_sorted(directory).into_iter().flatten();
    entries.filter_map(|entry| entry.file_name().into_string().ok())
}

fn names_in(package: &Path) -> BTreeSet<String> {
    files_in(&package.join(THEMES))
        .filter_map(|file| theme_name(&file).map(str::to_owned))
        .collect()
}

/// The name of the theme in a file of the folder `themes`, if there is one in it.
fn theme_name(file: &str) -> Option<&str> {
    file.strip_suffix(".toml")
        .filter(|name| !name.is_empty() && !name.starts_with('.') && !name.contains('/'))
}

fn shaders_in(package: &Path) -> BTreeSet<String> {
    files_in(&package.join(SHADERS))
        .filter_map(|file| {
            let is_folder = fs::metadata(package.join(SHADERS).join(&file))
                .is_ok_and(|metadata| metadata.is_dir());
            shader_name(&file, is_folder).map(str::to_owned)
        })
        .collect()
}

/// The name of the shader that something in the folder `shaders` is.
fn shader_name(file: &str, is_folder: bool) -> Option<&str> {
    if is_folder {
        return Some(file);
    }
    let (name, kind) = file.rsplit_once('.')?;
    matches!(kind, "wgsl" | "glsl" | "frag" | "fs").then_some(name)
}

fn theme_file(
    package: &InstalledResources,
    name: &str,
    shaders: &BTreeSet<String>,
) -> Result<(Table, ThemeConfig), String> {
    let path = package.directory.join(THEMES).join(format!("{name}.toml"));
    let size = fs::metadata(&path)
        .map_err(|error| error.to_string())?
        .len();
    if size > MOST_BYTES {
        return Err("it is too large".to_owned());
    }
    let text = fs::read_to_string(&path).map_err(|error| error.to_string())?;
    read(&text, &package.plugin_id, shaders)
}

/// Reads a theme of the package `plugin`, which has these `shaders`: `crt` is the package's own
/// if it has one of that name.
fn read(
    text: &str,
    plugin: &str,
    shaders: &BTreeSet<String>,
) -> Result<(Table, ThemeConfig), String> {
    let mut table: Table = bmux_toml::from_str(text).map_err(|error| error.to_string())?;
    let theme: ThemeConfig = bmux_toml::from_str(text).map_err(|error| error.to_string())?;
    check(&theme)?;
    for shader in stack(&mut table) {
        if let Value::String(name) = shader
            && shaders.contains(name.as_str())
        {
            *name = format!("{plugin}/{name}");
        }
    }
    let theme = bmux_toml::from_value(Value::Table(table.clone())).map_err(|e| e.to_string())?;
    Ok((table, theme))
}

/// What the entries of a theme's shader stack call their shaders.
fn stack(table: &mut Table) -> impl Iterator<Item = &mut Value> {
    table
        .get_mut("plugins")
        .and_then(|plugins| plugins.get_mut(shaders::EXTENSION))
        .and_then(|extension| extension.get_mut("stack"))
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get_mut("shader"))
}

/// Refuses what a package without program code cannot bring.
fn check(theme: &ThemeConfig) -> Result<(), String> {
    if !theme.settings.is_empty() {
        return Err("a package's theme cannot have `settings`".to_owned());
    }
    for (plugin, extension) in &theme.plugins {
        match plugin.as_str() {
            DECORATION => check_scripts(extension)?,
            shaders::EXTENSION => {
                shaders::read(extension)?;
            }
            _ => return Err(format!("a package's theme cannot set up {plugin}")),
        }
    }
    theme.modes.values().try_for_each(check)
}

fn check_scripts(value: &Value) -> Result<(), String> {
    match value {
        Value::Table(table) => table.iter().try_for_each(|(key, value)| match value {
            Value::String(script) if key == "script" && script.contains(['/', '\\', '.']) => {
                Err(format!(
                    "`script = \"{script}\"` is a file: a package's theme can only name bmux's own scripts"
                ))
            }
            _ => check_scripts(value),
        }),
        Value::Array(values) => values.iter().try_for_each(check_scripts),
        _ => Ok(()),
    }
}

/// Every color that a theme names outside of its plugins' parts, with where it is.
fn colors(theme: &ThemeConfig) -> Vec<(&'static str, &String)> {
    let named = [
        ("foreground", &theme.foreground),
        ("background", &theme.background),
        ("cursor", &theme.cursor),
        ("selection_background", &theme.selection_background),
        ("border.active", &theme.border.active),
        ("border.inactive", &theme.border.inactive),
        ("status.background", &theme.status.background),
        ("status.foreground", &theme.status.foreground),
        ("status.active_window", &theme.status.active_window),
        ("status.mode_indicator", &theme.status.mode_indicator),
    ];
    let named = named
        .into_iter()
        .filter_map(|(place, color)| Some((place, color.as_ref()?)));
    let palette = theme.palette.iter().map(|color| ("palette", color));
    named.chain(palette).collect()
}

/// Checks the themes among the files of a package that is to be published. `is_built_in` tells
/// whether bmux has a shader of that name.
///
/// # Errors
///
/// Says all that is wrong with them.
pub fn check_package(
    files: &BTreeMap<String, Vec<u8>>,
    is_built_in: &dyn Fn(&str) -> bool,
) -> Result<(), String> {
    #[derive(Default, serde::Deserialize)]
    #[serde(default)]
    struct Declaration {
        id: String,
        dependencies: Vec<Dependency>,
    }
    #[derive(serde::Deserialize)]
    struct Dependency {
        plugin_id: String,
    }
    let folder = format!("{THEMES}/");
    let themes: Vec<(&str, &Vec<u8>)> = files
        .iter()
        .filter_map(|(path, bytes)| Some((path.strip_prefix(&folder)?, bytes)))
        .collect();
    if themes.is_empty() {
        return Ok(());
    }
    // What is wrong with the declaration itself is told by who publishes it.
    let declaration: Declaration = files
        .get(bmux_plugin::DEFAULT_PLUGIN_MANIFEST_FILE)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|text| bmux_toml::from_str(text).ok())
        .unwrap_or_default();
    let own: BTreeSet<String> = files
        .keys()
        .filter_map(|path| path.strip_prefix(SHADERS)?.strip_prefix('/'))
        .filter_map(|path| {
            let (file, is_folder) = path
                .split_once('/')
                .map_or((path, false), |(folder, _)| (folder, true));
            shader_name(file, is_folder).map(str::to_owned)
        })
        .collect();
    let is_known = |shader: &str| match shader.split_once('/') {
        None => is_built_in(shader),
        Some((plugin, name)) if plugin == declaration.id => own.contains(name),
        Some((plugin, _)) => declaration
            .dependencies
            .iter()
            .any(|dependency| dependency.plugin_id == plugin),
    };
    let mut problems = Vec::new();
    let mut any = false;
    for (file, bytes) in themes {
        let Some(name) = theme_name(file) else {
            continue;
        };
        any = true;
        let mut wrong = |what: String| problems.push(format!("{folder}{name}.toml: {what}"));
        if bytes.len() as u64 > MOST_BYTES {
            wrong("it is too large".to_owned());
            continue;
        }
        let read = std::str::from_utf8(bytes)
            .map_err(|_| "it is not text".to_owned())
            .and_then(|text| read(text, &declaration.id, &own));
        let (mut table, theme) = match read {
            Ok(read) => read,
            Err(error) => {
                wrong(error);
                continue;
            }
        };
        for (place, color) in std::iter::once(&theme)
            .chain(theme.modes.values())
            .flat_map(colors)
        {
            if let Err(error) = Rgb::from_hex(color) {
                wrong(format!("{place} = \"{color}\": {error}"));
            }
        }
        for shader in stack(&mut table) {
            let shader = shader.as_str().unwrap_or_default();
            if !is_known(shader) {
                wrong(format!(
                    "the shader `{shader}` is neither in this package, nor bmux's own, nor of a \
                     plugin that plugin.toml lists under `dependencies`"
                ));
            }
        }
    }
    if !any {
        problems.push(format!("{folder} has no theme"));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUSK: &str = r##"
        description = "Evening"
        background = "#201018"
        [[plugins."bmux.shaders".stack]]
        shader = "dusk"
        [[plugins."bmux.shaders".stack]]
        shader = "vignette"
    "##;

    fn checked(files: &[(&str, &str)]) -> Result<(), String> {
        let files = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), text.as_bytes().to_vec()))
            .collect();
        check_package(&files, &|name| name == "vignette")
    }

    #[test]
    fn a_package_with_themes_is_checked_before_it_is_published() {
        let declaration = ("plugin.toml", "id = \"example.pack\"");
        let theme = ("themes/evening.toml", DUSK);
        assert_eq!(checked(&[("shaders/dusk.wgsl", "")]), Ok(()));
        for shader in ["shaders/dusk.wgsl", "shaders/dusk/shader.toml"] {
            assert_eq!(checked(&[declaration, (shader, ""), theme]), Ok(()));
        }
        let refused = |files: &[(&str, &str)], why: &[&str]| {
            let error = checked(files).unwrap_err();
            assert!(why.iter().all(|why| error.contains(why)), "{error}");
        };
        refused(&[declaration, theme], &["themes/evening.toml", "`dusk`"]);
        refused(&[("themes/README.md", "")], &["has no theme"]);
        // All that is wrong is told, not just the first.
        refused(
            &[
                ("themes/a.toml", "background = 7"),
                ("themes/b.toml", "background = \"red-ish\""),
                (
                    "themes/c.toml",
                    "[plugins.\"bmux.decoration\".focused]\nscript = \"../x.lua\"",
                ),
                ("themes/d.toml", "[plugins.\"bmux.tabs\"]\nx = 1"),
                (
                    "themes/e.toml",
                    "[[plugins.\"bmux.shaders\".stack]]\nshadr = \"crt\"",
                ),
            ],
            &["a.toml", "red-ish", "../x.lua", "bmux.tabs", "shadr"],
        );
        // Another plugin's shader needs that plugin.
        let other = (
            "themes/a.toml",
            "[[plugins.\"bmux.shaders\".stack]]\nshader = \"other.pack/rain\"",
        );
        refused(&[declaration, other], &["other.pack/rain", "dependencies"]);
        let needs = "id = \"example.pack\"\n[[dependencies]]\nplugin_id = \"other.pack\"\n";
        assert_eq!(checked(&[("plugin.toml", needs), other]), Ok(()));
    }

    #[test]
    fn packages_are_told_apart_by_name() {
        let package = |id: &str, declaration: &str| Package {
            id: id.to_owned(),
            name: readable(declaration),
        };
        let shown = distinct(vec![
            package("a.dusk", "name = \"Dusk\""),
            package("b.dusk", "name = \" dusk\\n \""),
            package("c.pack", "name = \"Two\\u001b[1m  words\""),
            package("d.pack", "version = \"1\""),
            package("e.pack", "no toml"),
        ]);
        let names: Vec<&str> = shown.iter().map(|one| one.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Dusk (a.dusk)",
                "dusk (b.dusk)",
                "Two [1m words",
                "d.pack",
                "e.pack"
            ]
        );
    }

    #[test]
    fn a_packages_shader_is_meant_by_its_own_themes() {
        let own = BTreeSet::from(["dusk".to_owned()]);
        let (table, theme) = read(DUSK, "example.pack", &own).unwrap();
        let names = |theme: &ThemeConfig| -> Vec<String> {
            let stack = shaders::of_theme(&theme.plugins).stack;
            stack.into_iter().map(|one| one.shader).collect()
        };
        assert_eq!(names(&theme), ["example.pack/dusk", "vignette"]);
        // Its text, copied to the user's themes, means the same.
        let copy: ThemeConfig =
            bmux_toml::from_str(&bmux_toml::to_string(&table).unwrap()).unwrap();
        assert_eq!(names(&copy), names(&theme));
        assert_eq!(copy.description.as_deref(), Some("Evening"));
    }

    #[test]
    fn themes_come_and_go_with_their_package() {
        let root = crate::tests::temp_theme_dir("packages");
        let directory = |name: &str| root.join(name).to_string_lossy().into_owned();
        let connection = HostConnectionInfo {
            config_dir: directory("config"),
            config_dir_candidates: Vec::new(),
            runtime_dir: directory("runtime"),
            data_dir: directory("data"),
            state_dir: directory("state"),
        };
        let installed = config_paths_from_connection(&connection).installed_plugins_dir();
        let package = installed.join("example.pack");
        let files = package.join("resources").join("a".repeat(64));
        for folder in [THEMES, SHADERS] {
            fs::create_dir_all(files.join(folder)).unwrap();
        }
        let write = |path: &str, text: &str| fs::write(files.join(path), text).unwrap();
        write(
            "plugin.toml",
            "id = \"example.pack\"\nversion = \"1.0.0\"\n",
        );
        write("shaders/dusk.wgsl", "");
        write("themes/evening.toml", DUSK);
        write("themes/hacker.toml", DUSK);
        write("themes/broken.toml", "background = 7");

        let themes = catalog(&connection);
        let ids: Vec<_> = themes.iter().map(|one| one.name.as_str()).collect();
        assert!(ids.is_sorted());
        let theirs: Vec<_> = ids.iter().filter(|id| id.contains('/')).collect();
        assert_eq!(theirs, [&"example.pack/evening", &"example.pack/hacker"]);
        // Neither the user's nor bmux's names mean another theme than before.
        let hacker = crate::theme_by_name(&themes, "hacker").unwrap();
        assert_eq!(hacker.name, "hacker");
        let evening = crate::theme_by_name(&themes, "evening").unwrap();
        assert_eq!(evening.name, "example.pack/evening");
        assert!(crate::theme_by_name(&themes, "example.pack/evening").is_some());

        let copied = text(&connection, "example.pack/evening").unwrap().unwrap();
        assert!(copied.contains("example.pack/dusk"), "{copied}");
        for none in [
            "example.pack/../plugin",
            "example.pack/none",
            "other/evening",
        ] {
            assert_eq!(text(&connection, none), None);
        }
        fs::remove_dir_all(package).unwrap();
        assert!(
            catalog(&connection)
                .iter()
                .all(|one| !one.name.contains('/'))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn every_theme_of_bmux_could_be_a_packages_but_those_with_settings() {
        for (name, text) in super::super::presets::GALLERY {
            let read = read(text, "example.pack", &BTreeSet::new());
            assert!(read.is_ok(), "{name}: {:?}", read.err());
        }
    }
}
