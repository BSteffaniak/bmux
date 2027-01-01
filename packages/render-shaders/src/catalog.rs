//! Which shaders there are: the built-in ones, the user's directory and those that plugins
//! bring along.

use std::collections::BTreeSet;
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
    /// The name that means this shader whatever is installed later: the full one of a plugin's.
    #[must_use]
    pub fn lasting_name(&self) -> String {
        match &self.source {
            Source::Plugin(id) if !self.name.contains('/') => full_name(id, &self.name),
            _ => self.name.clone(),
        }
    }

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

/// Tells which shaders the plugins installed in a directory ship: each plugin's id and the
/// directory they are in. Asked again for every listing, so it says what is active then.
pub type ReadInstalled = fn(&Path) -> Vec<(String, PathBuf)>;

/// Plugins that ship shaders.
#[derive(Debug, Clone)]
enum Plugins {
    /// One, with its shaders in this directory.
    One(String, PathBuf),
    /// Those installed in a directory, which may change at any time.
    Installed(PathBuf, ReadInstalled),
}

/// Where shaders are looked for.
///
/// A name means the user's own shader, else the built-in one, else that of the first plugin by id.
/// Every plugin's shader also has a full name, `PLUGIN-ID/NAME`,
/// so installing something never changes what a name means that is the user's or built in.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    user: Option<PathBuf>,
    plugins: Vec<Plugins>,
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
        self.plugins.push(Plugins::One(id.into(), directory));
    }

    /// Adds what the plugins installed in `root` ship, as `read` tells it. `root` need not
    /// exist yet.
    pub fn add_installed(&mut self, root: PathBuf, read: ReadInstalled) {
        self.plugins.push(Plugins::Installed(root, read));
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
        let packs = packs.into_iter().map(|(id, path)| Plugins::One(id, path));
        self.plugins.extend(packs);
    }

    /// The directories to watch for changes, with all below them.
    pub fn directories(&self) -> impl Iterator<Item = &Path> {
        let plugins = self.plugins.iter().filter_map(|plugins| match plugins {
            Plugins::One(_, path) => Some(path),
            Plugins::Installed(..) => None,
        });
        self.user.iter().chain(plugins).map(PathBuf::as_path)
    }

    /// The directories that plugins are installed in. Something is installed, activated or
    /// removed when an entry of one changes, or of a directory in it; nothing further below
    /// tells more.
    pub fn install_roots(&self) -> impl Iterator<Item = &Path> {
        self.plugins.iter().filter_map(|plugins| match plugins {
            Plugins::One(..) => None,
            Plugins::Installed(root, _) => Some(root.as_path()),
        })
    }

    /// The shader directories of the plugins that are installed now, with their ids.
    #[must_use]
    pub fn installed(&self) -> Vec<(String, PathBuf)> {
        let read = |plugins: &Plugins| match plugins {
            Plugins::One(..) => Vec::new(),
            Plugins::Installed(root, read) => read(root),
        };
        self.plugins.iter().flat_map(read).collect()
    }

    /// Every plugin that ships shaders now, with their directory, by id. Of one plugin in two
    /// places, the place added first is first.
    fn plugins(&self) -> Vec<(String, PathBuf)> {
        let mut plugins = Vec::new();
        for one in &self.plugins {
            match one {
                Plugins::One(id, directory) => plugins.push((id.clone(), directory.clone())),
                Plugins::Installed(root, read) => plugins.extend(read(root)),
            }
        }
        plugins.sort_by(|left, right| left.0.cmp(&right.0));
        plugins
    }

    /// Every shader, by name. A plugin's whose own name is taken has its full one,
    /// `PLUGIN-ID/NAME`; a built-in one that the user's hides is left out.
    #[must_use]
    pub fn list(&self) -> Vec<Located> {
        let mut found = Vec::new();
        if let Some(user) = &self.user {
            scan(user, &Source::User, &mut found);
        }
        found.extend(builtin::names().map(|name| Located {
            name: name.to_owned(),
            source: Source::BuiltIn,
            path: None,
        }));
        // Of two with one name, the first found stays.
        let mut taken = BTreeSet::new();
        found.retain(|one| taken.insert(one.name.clone()));
        for (id, directory) in self.plugins() {
            let mut shaders = Vec::new();
            scan(&directory, &Source::Plugin(id.clone()), &mut shaders);
            for mut shader in shaders {
                let full = full_name(&id, &shader.name);
                if !taken.insert(full.clone()) {
                    continue;
                }
                if !taken.insert(shader.name.clone()) {
                    shader.name = full;
                }
                found.push(shader);
            }
        }
        found.sort_by(|left, right| left.name.cmp(&right.name));
        found
    }

    /// Finds the shader that `name` stands for: a listed name, the full name of a plugin's,
    /// `PLUGIN-ID/NAME`, or a path (with a `/`, `~` or leading `.`). What is there as a path
    /// is taken for one.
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
            if path.exists() {
                return Some(Located {
                    name: name.to_owned(),
                    source: Source::Path,
                    path: Some(path),
                });
            }
            let (id, shader) = name.split_once('/')?;
            return self.find_in(id, shader);
        }
        let stem = without_extension(name)?;
        self.list().into_iter().find(|one| one.name == stem)
    }

    /// The shader `name` of the plugin `id`, under its full name.
    fn find_in(&self, id: &str, name: &str) -> Option<Located> {
        let stem = without_extension(name)?;
        let mut found = Vec::new();
        for (_, directory) in self.plugins().iter().filter(|(one, _)| one == id) {
            scan(directory, &Source::Plugin(id.to_owned()), &mut found);
        }
        let mut shader = found.into_iter().find(|one| one.name == stem)?;
        shader.name = full_name(id, stem);
        Some(shader)
    }

    /// Finds and loads a shader.
    ///
    /// # Errors
    ///
    /// Says that there is none of this name, or what is wrong with it.
    pub fn load(&self, name: &str) -> Result<ShaderPackage, ShaderError> {
        self.find(name)
            .ok_or_else(|| ShaderError::missing(name))?
            .load()
    }
}

/// What names a plugin's shader even where its own name means another one.
fn full_name(plugin: &str, shader: &str) -> String {
    format!("{plugin}/{shader}")
}

/// A shader's name, which may be given as that of its file.
fn without_extension(name: &str) -> Option<&str> {
    if file_name_is_shader(name) {
        Path::new(name).file_stem()?.to_str()
    } else {
        Some(name)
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

#[cfg(all(test, feature = "translate"))]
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
            builtin::names().count() + 3,
            "the built-in crt is hidden, and the plugin's own has its full name"
        );
        assert_eq!(
            of("example.retro/own"),
            Some((
                Source::Plugin("example.retro".into()),
                Some(plugin.join("own.glsl"))
            ))
        );
        assert!(catalog.load("vignette").is_ok());
        assert!(catalog.load("nothing").is_err());
    }

    #[test]
    fn a_plugins_shader_never_takes_a_name_from_another() {
        let root = bmux_test_tmp::FixtureDir::create("shader-full-names").unwrap();
        let user = root.path().join("user");
        std::fs::create_dir_all(&user).unwrap();
        // Added in the other order than their ids have.
        let mut catalog = Catalog::new(Some(user.clone()), None);
        for id in ["example.b", "example.a"] {
            let pack = root.path().join(id);
            std::fs::create_dir_all(&pack).unwrap();
            for file in ["crt.glsl", "both.wgsl", "My look.wgsl"] {
                std::fs::write(pack.join(file), "").unwrap();
            }
            catalog.add_plugin(id, pack);
        }
        let of = |name: &str| catalog.find(name).map(|one| (one.name, one.source));
        let plugin = |name: &str, id: &str| Some((name.to_owned(), Source::Plugin(id.to_owned())));
        assert_eq!(of("crt"), Some(("crt".into(), Source::BuiltIn)));
        assert_eq!(of("both"), plugin("both", "example.a"));
        let lasting = catalog.find("both").unwrap().lasting_name();
        assert_eq!(lasting, "example.a/both");
        assert_eq!(catalog.find("bloom").unwrap().lasting_name(), "bloom");
        for (name, id) in [
            ("example.a/crt", "example.a"),
            ("example.b/crt", "example.b"),
            ("example.a/both", "example.a"),
            ("example.b/both", "example.b"),
            ("example.b/My look", "example.b"),
        ] {
            assert_eq!(of(name), plugin(name, id));
        }
        assert_eq!(of("My look"), plugin("My look", "example.a"));
        assert_eq!(of("example.b/crt.glsl"), of("example.b/crt"));
        for none in ["example.c/crt", "example.a/nothing", "example.a/", "/crt"] {
            assert_eq!(of(none), None, "{none}");
        }
        let listed: Vec<String> = catalog
            .list()
            .into_iter()
            .filter(|one| matches!(one.source, Source::Plugin(_)))
            .map(|one| one.name)
            .collect();
        assert_eq!(
            listed,
            [
                "My look",
                "both",
                "example.a/crt",
                "example.b/My look",
                "example.b/both",
                "example.b/crt"
            ]
        );

        // The user's own come before all of them, a path that looks like a full name too.
        std::fs::write(user.join("both.glsl"), "").unwrap();
        std::fs::create_dir(user.join("example.a")).unwrap();
        std::fs::write(user.join("example.a/crt.glsl"), "").unwrap();
        assert_eq!(of("both"), Some(("both".into(), Source::User)));
        let path = "example.a/crt.glsl";
        assert_eq!(of(path), Some((path.into(), Source::Path)));
        assert_eq!(of("example.a/crt"), plugin("example.a/crt", "example.a"));
    }

    #[test]
    fn installed_plugins_are_asked_for_again_at_each_listing() {
        fn read(root: &Path) -> Vec<(String, PathBuf)> {
            let version = std::fs::read_to_string(root.join("active"));
            version.map_or_default(|version| vec![("example.pack".into(), root.join(version))])
        }
        let root = bmux_test_tmp::FixtureDir::create("shader-installed").unwrap();
        for (version, shader) in [("1", "old.wgsl"), ("2", "new.wgsl")] {
            std::fs::create_dir(root.path().join(version)).unwrap();
            std::fs::write(root.path().join(version).join(shader), "").unwrap();
        }
        let mut catalog = Catalog::default();
        catalog.add_installed(root.path().to_owned(), read);
        let has = |name: &str| catalog.find(name).is_some();
        assert!(!has("old") && !has("new"));
        std::fs::write(root.path().join("active"), "1").unwrap();
        assert!(has("old") && !has("new"));
        std::fs::write(root.path().join("active"), "2").unwrap();
        assert!(!has("old") && has("new"));
        assert_eq!(
            catalog.find("new").unwrap().source,
            Source::Plugin("example.pack".into())
        );
        assert_eq!(catalog.directories().count(), 0);
        assert_eq!(catalog.install_roots().collect::<Vec<_>>(), [root.path()]);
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
