//! Which shaders there are: the built-in ones, the user's directory and those that plugins
//! bring along.

use std::path::{Path, PathBuf};

use crate::{Limits, ShaderError, ShaderPackage, builtin, file_name_is_shader};

/// Whose a shader is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    BuiltIn,
    /// In the user's shader directory.
    User,
    /// Shipped by the plugin of this id.
    Plugin(String),
    /// Named by its path.
    Path,
}

impl std::fmt::Display for Source {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BuiltIn => formatter.write_str("built-in"),
            Self::User => formatter.write_str("user"),
            Self::Plugin(id) => write!(formatter, "plugin {id}"),
            Self::Path => formatter.write_str("path"),
        }
    }
}

/// A shader that was found, not yet read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    /// The name that a stack uses for it.
    pub name: String,
    pub source: Source,
    /// Its file or directory; built-in ones have none.
    pub path: Option<PathBuf>,
}

impl Located {
    /// Reads, checks and translates it.
    ///
    /// # Errors
    ///
    /// Lists everything found wrong with it.
    pub fn load(&self) -> Result<ShaderPackage, ShaderError> {
        self.path.as_ref().map_or_else(
            || {
                builtin::load(&self.name).unwrap_or_else(|| {
                    Err(ShaderError::Read(
                        self.name.clone(),
                        "there is no such built-in shader".into(),
                    ))
                })
            },
            |path| ShaderPackage::load(path, &Limits::default()),
        )
    }
}

/// Where shaders are looked for. A user's shader hides a plugin's, and that a built-in one of
/// the same name.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    user: Option<PathBuf>,
    plugins: Vec<(String, PathBuf)>,
    home: Option<PathBuf>,
}

impl Catalog {
    /// `user` is the user's shader directory, which need not exist, and `home` what `~` in a
    /// path stands for.
    #[must_use]
    pub const fn new(user: Option<PathBuf>, home: Option<PathBuf>) -> Self {
        Self {
            user,
            plugins: Vec::new(),
            home,
        }
    }

    /// Adds the shaders that a plugin ships in `directory`.
    pub fn add_plugin(&mut self, id: impl Into<String>, directory: PathBuf) {
        self.plugins.push((id.into(), directory));
    }

    /// Adds what the plugins in `root` ship: each directory in it that has a `plugin.toml` and
    /// a directory `shaders`.
    pub fn add_plugins_in(&mut self, root: &Path) {
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        let mut packs: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let shaders = path.join("shaders");
                if !shaders.is_dir() {
                    return None;
                }
                let manifest = std::fs::read_to_string(path.join("plugin.toml")).ok()?;
                let manifest: bmux_toml::Table = bmux_toml::from_str(&manifest).ok()?;
                Some((manifest.get("id")?.as_str()?.to_owned(), shaders))
            })
            .collect();
        // The order of a directory is the file system's own.
        packs.sort();
        self.plugins.append(&mut packs);
    }

    /// The directories to watch for changes.
    pub fn directories(&self) -> impl Iterator<Item = &Path> {
        self.user
            .iter()
            .chain(self.plugins.iter().map(|(_, path)| path))
            .map(PathBuf::as_path)
    }

    /// Every shader, by name; hidden ones are left out.
    #[must_use]
    pub fn list(&self) -> Vec<Located> {
        let mut found = Vec::new();
        if let Some(user) = &self.user {
            scan(user, &Source::User, &mut found);
        }
        for (id, directory) in &self.plugins {
            scan(directory, &Source::Plugin(id.clone()), &mut found);
        }
        found.extend(builtin::names().map(|name| Located {
            name: name.to_owned(),
            source: Source::BuiltIn,
            path: None,
        }));
        // Stable: of two with one name, the first found stays.
        found.sort_by(|left, right| left.name.cmp(&right.name));
        found.dedup_by(|later, first| later.name == first.name);
        found
    }

    /// Finds the shader that `name` stands for: a listed name, or a path (with a `/`, `~` or
    /// leading `.`).
    #[must_use]
    pub fn find(&self, name: &str) -> Option<Located> {
        if name.contains(['/', '\\']) || name.starts_with(['~', '.']) {
            let path = match (name.strip_prefix("~/"), &self.home) {
                (Some(rest), Some(home)) => home.join(rest),
                // Relative to the shader directory, whatever directory the window has.
                _ => self
                    .user
                    .as_ref()
                    .map_or_else(|| PathBuf::from(name), |user| user.join(name)),
            };
            return path.exists().then(|| Located {
                name: name.to_owned(),
                source: Source::Path,
                path: Some(path),
            });
        }
        let stem = if file_name_is_shader(name) {
            Path::new(name).file_stem()?.to_str()?
        } else {
            name
        };
        self.list().into_iter().find(|one| one.name == stem)
    }

    /// Finds and loads a shader.
    ///
    /// # Errors
    ///
    /// Says that there is none of this name, or what is wrong with it.
    pub fn load(&self, name: &str) -> Result<ShaderPackage, ShaderError> {
        self.find(name)
            .ok_or_else(|| ShaderError::Read(name.to_owned(), "there is no such shader".into()))?
            .load()
    }
}

fn scan(directory: &Path, source: &Source, found: &mut Vec<Located>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut here: Vec<Located> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            let shader = if path.is_dir() {
                path.join("shader.toml").is_file().then_some(name)
            } else {
                file_name_is_shader(name)
                    .then(|| path.file_stem()?.to_str())
                    .flatten()
            }?;
            Some(Located {
                name: shader.to_owned(),
                source: source.clone(),
                path: Some(path.clone()),
            })
        })
        .collect();
    // The order of a directory is the file system's own.
    here.sort_by(|left, right| left.path.cmp(&right.path));
    found.append(&mut here);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_users_shaders_hide_the_others() {
        let root = bmux_test_tmp::FixtureDir::create("shader-catalog").unwrap();
        let (user, plugin) = (root.path().join("user"), root.path().join("plugin"));
        std::fs::create_dir_all(user.join("own")).unwrap();
        std::fs::create_dir_all(user.join("not-a-shader")).unwrap();
        std::fs::create_dir_all(&plugin).unwrap();
        for file in [
            user.join("own/shader.toml"),
            user.join("crt.glsl"),
            user.join("notes.txt"),
            plugin.join("own.glsl"),
            plugin.join("retro.wgsl"),
        ] {
            std::fs::write(file, "").unwrap();
        }
        let mut catalog = Catalog::new(Some(user.clone()), Some(root.path().to_owned()));
        catalog.add_plugin("example.retro", plugin.clone());
        let of = |name: &str| catalog.find(name).map(|one| (one.source, one.path));
        assert_eq!(of("crt"), Some((Source::User, Some(user.join("crt.glsl")))));
        assert_eq!(of("crt.glsl"), of("crt"));
        assert_eq!(of("own"), Some((Source::User, Some(user.join("own")))));
        assert_eq!(
            of("retro"),
            Some((
                Source::Plugin("example.retro".into()),
                Some(plugin.join("retro.wgsl"))
            ))
        );
        assert_eq!(of("vignette"), Some((Source::BuiltIn, None)));
        assert_eq!(
            of("~/user/crt.glsl"),
            Some((Source::Path, Some(user.join("crt.glsl"))))
        );
        assert_eq!(of("./own"), Some((Source::Path, Some(user.join("./own")))));
        assert_eq!(of("notes"), None);
        assert_eq!(of("/nowhere/at.all"), None);
        assert_eq!(
            catalog.list().len(),
            builtin::names().count() + 2,
            "crt is hidden"
        );
        assert!(catalog.load("vignette").is_ok());
        assert!(catalog.load("nothing").is_err());
    }

    #[test]
    fn plugins_ship_shaders_beside_their_manifest() {
        let root = bmux_test_tmp::FixtureDir::create("shader-packs").unwrap();
        for pack in ["retro", "no-manifest"] {
            let shaders = root.path().join(pack).join("shaders");
            std::fs::create_dir_all(&shaders).unwrap();
            std::fs::write(shaders.join(format!("{pack}.wgsl")), "").unwrap();
        }
        let manifest = "id = \"example.retro\"\nname = \"Retro\"\n";
        std::fs::write(root.path().join("retro/plugin.toml"), manifest).unwrap();
        let mut catalog = Catalog::default();
        catalog.add_plugins_in(root.path());
        catalog.add_plugins_in(&root.path().join("nowhere"));
        let found = catalog.find("retro").unwrap();
        assert_eq!(found.source, Source::Plugin("example.retro".into()));
        assert_eq!(catalog.find("no-manifest"), None);
    }
}
