//! Lock files: which package goes into which folder.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::error::{Result, wrong};
use crate::files::read_text;

/// The largest lock file read.
const MOST_BYTES: u64 = 64 << 20;
/// The most packages one lists.
const MOST_PACKAGES: usize = 50_000;

/// Lock files that decide, the first that is there.
pub const FILES: [&str; 2] = ["npm-shrinkwrap.json", "package-lock.json"];

type Names = BTreeMap<String, String>;

/// One text, or a list of them.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Texts {
    One(String),
    Many(Vec<String>),
}

impl Texts {
    pub fn as_slice(&self) -> &[String] {
        match self {
            Self::One(text) => std::slice::from_ref(text),
            Self::Many(texts) => texts,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PeerMeta {
    pub optional: bool,
}

/// What an entry of `packages`, or a `package.json`, says.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools, reason = "the format of lock files")]
pub struct Package {
    pub name: Option<String>,
    pub version: Option<String>,
    pub resolved: Option<String>,
    pub integrity: Option<String>,
    pub link: bool,
    pub in_bundle: bool,
    pub dev: bool,
    pub optional: bool,
    pub dev_optional: bool,
    pub peer: bool,
    pub extraneous: bool,
    pub os: Option<Texts>,
    pub cpu: Option<Texts>,
    pub libc: Option<Texts>,
    pub bin: Option<Value>,
    pub workspaces: Option<Value>,
    /// Of a project's `package.json` only: scripts that it would like to run.
    pub allow_scripts: Option<Value>,
    pub dependencies: Names,
    pub dev_dependencies: Names,
    pub optional_dependencies: Names,
    pub peer_dependencies: Names,
    pub peer_dependencies_meta: BTreeMap<String, PeerMeta>,
}

/// A lock file.
#[derive(Debug)]
pub struct Lock {
    /// Its name.
    pub file: &'static str,
    /// By folder; `""` is the project.
    pub packages: BTreeMap<String, Package>,
    /// All of it as it was read, for the list that is kept in `node_modules`.
    pub raw: serde_json::Map<String, Value>,
}

/// The lock file of `project`.
///
/// # Errors
///
/// * There is none, or it is of another tool, version or form.
pub fn read(project: &Path) -> Result<Lock> {
    let mut found = None;
    for file in FILES {
        if let Some(text) = read_text(&project.join(file), MOST_BYTES)? {
            found = Some((file, text));
            break;
        }
    }
    let Some((file, text)) = found else {
        let others = [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lock", "bun"),
            ("bun.lockb", "bun"),
        ];
        let other = others.iter().find(|(file, _)| project.join(file).exists());
        return wrong(match other {
            Some((file, tool)) => format!(
                "This project has the lock file of {tool} ({file}); bmux js install reads \
                 package-lock.json only. Use `{tool} install`"
            ),
            None => "There is no package-lock.json here. `npm install` makes one".to_string(),
        });
    };
    parse(file, &text)
}

fn parse(file: &'static str, text: &str) -> Result<Lock> {
    let raw: serde_json::Map<String, Value> = match serde_json::from_str(text) {
        Ok(raw) => raw,
        Err(error) => return wrong(format!("Cannot read {file}: {error}")),
    };
    match raw.get("lockfileVersion").and_then(Value::as_u64) {
        Some(2 | 3) => {}
        None | Some(1) => {
            return wrong(format!(
                "{file} is of an old version. Run `npm install` once to renew it"
            ));
        }
        Some(version) => {
            return wrong(format!(
                "{file} is of version {version}, which is not known"
            ));
        }
    }
    let entries = match raw.get("packages") {
        Some(Value::Object(entries)) if entries.contains_key("") => entries,
        _ => return wrong(format!("{file} has no list of packages")),
    };
    if entries.len() > MOST_PACKAGES {
        return wrong(format!("{file} has more than {MOST_PACKAGES} packages"));
    }
    let mut packages = BTreeMap::new();
    for (folder, entry) in entries {
        match Package::deserialize(entry) {
            Ok(package) => packages.insert(folder.clone(), package),
            Err(error) => return wrong(format!("{file}: '{folder}': {error}")),
        };
    }
    Ok(Lock {
        file,
        packages,
        raw,
    })
}

/// The `package.json` in `folder`.
///
/// # Errors
///
/// * There is none, or it cannot be read.
pub fn read_package(folder: &Path) -> Result<Package> {
    let path = folder.join("package.json");
    let Some(text) = read_text(&path, MOST_BYTES)? else {
        return wrong(format!("There is no {}", path.display()));
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text)
        .or_else(|error| wrong(format!("Cannot read {}: {error}", path.display())))
}

/// The first difference between the dependencies a `package.json` asks for and what the lock file
/// has of it.
pub fn difference(asked: &Package, locked: &Package) -> Option<String> {
    // npm keeps names that are in both lists in the optional one only.
    let without_optional = |package: &Package| -> Names {
        let mut names = package.dependencies.clone();
        names.retain(|name, _| !package.optional_dependencies.contains_key(name));
        names
    };
    let lists = [
        (
            "dependencies",
            without_optional(asked),
            without_optional(locked),
        ),
        (
            "devDependencies",
            asked.dev_dependencies.clone(),
            locked.dev_dependencies.clone(),
        ),
        (
            "optionalDependencies",
            asked.optional_dependencies.clone(),
            locked.optional_dependencies.clone(),
        ),
        (
            "peerDependencies",
            asked.peer_dependencies.clone(),
            locked.peer_dependencies.clone(),
        ),
    ];
    for (list, asked, locked) in lists {
        let names: BTreeSet<&String> = asked.keys().chain(locked.keys()).collect();
        for name in names {
            let (asked, locked) = (asked.get(name), locked.get(name));
            if asked != locked {
                let shown = |range: Option<&String>| {
                    range.map_or_else(|| "nothing".to_string(), |range| format!("'{range}'"))
                };
                return Some(format!(
                    "{list} of '{name}': package.json has {}, the lock file {}",
                    shown(asked),
                    shown(locked)
                ));
            }
        }
    }
    let folders = |package: &Package| -> BTreeSet<String> {
        let list = match &package.workspaces {
            Some(Value::Object(object)) => object.get("packages"),
            other => other.as_ref(),
        };
        let list = list.and_then(Value::as_array).into_iter().flatten();
        list.filter_map(|folder| folder.as_str().map(str::to_string))
            .collect()
    };
    (folders(asked) != folders(locked)).then(|| "the list of workspaces".to_string())
}

#[cfg(test)]
mod tests {
    use super::{Package, difference, parse};

    fn package(text: &str) -> Package {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn only_lock_files_that_name_folders_are_read() {
        let error = |text: &str| parse("package-lock.json", text).unwrap_err().to_string();
        assert!(error(r#"{"lockfileVersion": 1, "dependencies": {}}"#).contains("npm install"));
        assert!(error("{}").contains("old version"));
        assert!(error(r#"{"lockfileVersion": 4}"#).contains("version 4"));
        assert!(error(r#"{"lockfileVersion": 3}"#).contains("no list"));
        assert!(error(r#"{"lockfileVersion": 3, "packages": {}}"#).contains("no list"));
        let text = r#"{"lockfileVersion": 3, "packages": {"": {}, "node_modules/a": {"dev": 5}}}"#;
        assert!(error(text).contains("'node_modules/a'"));
        assert!(error("{").starts_with("Cannot read package-lock.json: "));
        let text = r#"{"lockfileVersion": 2, "packages": {"": {}, "node_modules/a": {
            "os": "linux", "cpu": ["x64", "!arm"], "bin": {"a": "b.js"}, "engines": ["x"], "license": 1}}}"#;
        let lock = parse("package-lock.json", text).unwrap();
        let entry = &lock.packages["node_modules/a"];
        assert_eq!(entry.os.as_ref().unwrap().as_slice(), ["linux"]);
        assert_eq!(entry.cpu.as_ref().unwrap().as_slice().len(), 2);
    }

    #[test]
    fn the_first_difference_is_named() {
        let locked = package(
            r#"{"dependencies": {"a": "^1", "b": "2"}, "optionalDependencies": {"c": "3"}}"#,
        );
        assert_eq!(difference(&locked, &locked), None);
        let doubled = r#"{"dependencies": {"a": "^1", "b": "2", "c": "3"}, "optionalDependencies": {"c": "3"}}"#;
        assert_eq!(difference(&package(doubled), &locked), None);
        for (text, what) in [
            (
                r#"{"dependencies": {"a": "^2", "b": "2"}}"#,
                "dependencies of 'a': package.json has '^2', the lock file '^1'",
            ),
            (
                r#"{"dependencies": {"a": "^1"}}"#,
                "dependencies of 'b': package.json has nothing",
            ),
            (
                r#"{"dependencies": {"a": "^1", "b": "2"}}"#,
                "optionalDependencies of 'c'",
            ),
        ] {
            let found = difference(&package(text), &locked).unwrap();
            assert!(found.starts_with(what), "{found}");
        }
        let workspaces = |text| package(&format!(r#"{{"workspaces": {text}}}"#));
        let list = workspaces(r#"["a", "b"]"#);
        assert_eq!(
            difference(&workspaces(r#"{"packages": ["b", "a"]}"#), &list),
            None
        );
        assert!(difference(&workspaces(r#"["a"]"#), &list).is_some());
    }
}
