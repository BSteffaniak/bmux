//! `exports` and `imports` of `package.json`.

use std::path::Path;

use switchy_url::Url;

use crate::json::Json;
use crate::package::{NODE_MODULES, Package};
use crate::{By, Code, Error, Files, Resolver, names};

/// Bytes a target may have once its `*`s are replaced. Every `*` repeats the match, so a small
/// file could ask for a huge name.
const MAX_TARGET_BYTES: usize = 64 << 10;

/// What a target leads to.
pub enum Found {
    Url(Url),
    Builtin(String),
}

/// What a value in `exports` or `imports` says.
enum Target {
    Found(Found),
    /// `null`: this is not to be had.
    Refused,
    /// No condition holds.
    Nothing,
}

/// What is looked up, for all targets it may have.
#[derive(Clone, Copy)]
struct Lookup<'a> {
    package: &'a Package,
    /// The key it was found by.
    key: &'a str,
    /// What the `*` of the key stands for.
    matched: Option<&'a str>,
    /// In `imports`, whose targets may be other packages.
    internal: bool,
    from: &'a Path,
    by: By<'a>,
}

impl<F: Files> Resolver<F> {
    fn holds(&self, condition: &str, by: By<'_>) -> bool {
        let is_in = |all: &[String]| all.iter().any(|one| one == condition);
        match condition {
            "default" => true,
            _ if let By::Conditions(all) = by => is_in(all),
            "node" | "module-sync" => true,
            "import" if by == By::Import => true,
            "require" if by == By::Require => true,
            _ => is_in(&self.more),
        }
    }

    /// The file `package` offers as `subpath` (`.` or `./...`).
    pub(crate) fn exported(
        &self,
        package: &Package,
        exports: &Json,
        subpath: &str,
        from: &Path,
        by: By<'_>,
    ) -> Result<Url, Error> {
        let not_exported = || {
            let file = package.file();
            let what = if subpath == "." {
                format!("No \"exports\" main defined in {}", file.display())
            } else {
                let file = file.display();
                format!("Package subpath '{subpath}' is not defined by \"exports\" in {file}")
            };
            let message = format!("{what} imported from {}", from.display());
            Error::new(Code::NotExported, message)
        };
        let lookup = |key, matched| Lookup {
            package,
            key,
            matched,
            internal: false,
            from,
            by,
        };
        let target = if has_subpaths(package, exports)? {
            match entry(exports, subpath) {
                Some((key, target, matched)) => self.target(target, &lookup(key, matched))?,
                None => Target::Nothing,
            }
        } else if subpath == "." {
            self.target(exports, &lookup(subpath, None))?
        } else {
            Target::Nothing
        };
        match target {
            Target::Found(Found::Url(url)) => Ok(url),
            _ => Err(not_exported()),
        }
    }

    /// What the package of `from` calls `name`, which starts with `#`.
    pub(crate) fn imported(&self, name: &str, from: &Path, by: By<'_>) -> Result<Found, Error> {
        if name == "#" || name.ends_with('/') {
            return Err(invalid_specifier(
                name,
                "is not a valid internal imports specifier name",
                from,
            ));
        }
        let package = self.package_of(from)?;
        if let Some(package) = &package
            && let Some(imports) = &package.imports
            && let Some((key, target, matched)) = entry(imports, name)
        {
            let lookup = Lookup {
                package,
                key,
                matched,
                internal: true,
                from,
                by,
            };
            if let Target::Found(found) = self.target(target, &lookup)? {
                return Ok(found);
            }
        }
        let place = package.map_or_else(String::new, |package| {
            format!(" in package {}", package.file().display())
        });
        let message = format!(
            "Package import specifier \"{name}\" is not defined{place} imported from {}",
            from.display()
        );
        Err(Error::new(Code::ImportNotDefined, message))
    }

    /// Nests no deeper than JSON may.
    fn target(&self, target: &Json, lookup: &Lookup<'_>) -> Result<Target, Error> {
        match target {
            Json::String(target) => self.target_string(target, lookup).map(Target::Found),
            Json::Array(targets) => {
                let mut last = Ok(if targets.is_empty() {
                    Target::Refused
                } else {
                    Target::Nothing
                });
                for target in targets {
                    match self.target(target, lookup) {
                        Err(error) if error.code == Code::InvalidTarget => last = Err(error),
                        Ok(Target::Nothing) => {}
                        Ok(Target::Refused) => last = Ok(Target::Refused),
                        found => return found,
                    }
                }
                last
            }
            Json::Object(entries) => {
                if entries.iter().any(|(key, _)| is_index(key)) {
                    let message = format!(
                        "Invalid package config {}: \"exports\" cannot contain numeric property keys",
                        lookup.package.file().display()
                    );
                    return Err(Error::new(Code::InvalidPackage, message));
                }
                for (condition, target) in entries {
                    if self.holds(condition, lookup.by) {
                        match self.target(target, lookup)? {
                            Target::Nothing => {}
                            found => return Ok(found),
                        }
                    }
                }
                Ok(Target::Nothing)
            }
            Json::Null => Ok(Target::Refused),
            Json::Bool(_) | Json::Number(_) => {
                Err(invalid_target("a value that is no path", lookup))
            }
        }
    }

    fn target_string(&self, target: &str, lookup: &Lookup<'_>) -> Result<Found, Error> {
        let invalid = || invalid_target(&format!("\"{target}\""), lookup);
        let matched = lookup.matched.unwrap_or("*");
        // With every `*` replaced: that of a target without a match stands for itself.
        let replaced = |text: &str| {
            let stars = text.matches('*').count();
            let bytes = text
                .len()
                .saturating_add(stars.saturating_mul(matched.len()));
            (bytes <= MAX_TARGET_BYTES)
                .then(|| text.replace('*', matched))
                .ok_or_else(invalid)
        };
        let Some(inside) = target.strip_prefix("./") else {
            let names_package = lookup.internal
                && !target.starts_with("../")
                && !target.starts_with('/')
                && Url::parse(target).is_err();
            if !names_package {
                return Err(invalid());
            }
            return self.package_import(&replaced(target)?, &lookup.package.file(), lookup.by);
        };
        if leaves(inside) {
            return Err(invalid());
        }
        let base = names::path_to_url(&lookup.package.file()).ok_or_else(invalid)?;
        let url = base.join(target).map_err(|_| invalid())?;
        if lookup.matched.is_some_and(leaves) {
            let request = lookup.key.replacen('*', matched, 1);
            let why = format!(
                "is not a valid match in pattern \"{}\" for the \"{}\" resolution of {}",
                lookup.key,
                if lookup.internal {
                    "imports"
                } else {
                    "exports"
                },
                lookup.package.file().display()
            );
            return Err(invalid_specifier(&request, &why, lookup.from));
        }
        let url = Url::parse(&replaced(url.href())?).map_err(|_| invalid())?;
        // URLs drop tabs and line ends, which can hide a `..` from the looks above.
        let root = base.join(".").map_err(|_| invalid())?;
        match url.pathname().strip_prefix(root.pathname()) {
            Some(inside) if !leaves(inside) => Ok(Found::Url(url)),
            _ => Err(invalid()),
        }
    }
}

/// Whether the keys of `exports` are subpaths, not conditions.
fn has_subpaths(package: &Package, exports: &Json) -> Result<bool, Error> {
    let Json::Object(entries) = exports else {
        return Ok(false);
    };
    let subpaths = entries
        .iter()
        .filter(|(key, _)| key.starts_with('.'))
        .count();
    if subpaths != 0 && subpaths != entries.len() {
        let message = format!(
            "Invalid package config {}: \"exports\" cannot contain some keys starting with '.' \
             and some not",
            package.file().display()
        );
        return Err(Error::new(Code::InvalidPackage, message));
    }
    Ok(subpaths != 0 || entries.is_empty())
}

/// The entry for `name`: its key, target and what the `*` in the key stands for.
fn entry<'a>(entries: &'a Json, name: &'a str) -> Option<(&'a str, &'a Json, Option<&'a str>)> {
    let Json::Object(all) = entries else {
        return None;
    };
    if !name.contains('*')
        && !name.ends_with('/')
        && let Some(target) = entries.get(name)
    {
        return Some((name, target, None));
    }
    // The longest start wins, then the longest key.
    let mut best = None;
    let mut best_length = (0, 0);
    for (key, target) in all {
        let Some((start, end)) = key.split_once('*') else {
            continue;
        };
        let length = (start.len() + 1, key.len());
        if length > best_length
            && name.len() >= key.len()
            && !end.contains('*')
            && name.starts_with(start)
            && name.ends_with(end)
        {
            let matched = &name[start.len()..name.len() - end.len()];
            best = Some((key.as_str(), target, Some(matched)));
            best_length = length;
        }
    }
    best
}

/// Whether JavaScript would take `key` for an index, and so change its place.
fn is_index(key: &str) -> bool {
    key.parse::<u32>()
        .is_ok_and(|n| n != u32::MAX && n.to_string() == key)
}

/// Whether a segment of `path` leads elsewhere: up, or to the packages inside.
fn leaves(path: &str) -> bool {
    path.split(['/', '\\']).any(|segment| {
        let segment = switchy_url::percent::decode(segment.as_bytes());
        matches!(&*segment, b"." | b"..") || segment.eq_ignore_ascii_case(NODE_MODULES.as_bytes())
    })
}

pub fn invalid_specifier(specifier: &str, why: &str, from: &Path) -> Error {
    let message = format!(
        "Invalid module \"{specifier}\" {why} imported from {}",
        from.display()
    );
    Error::new(Code::InvalidSpecifier, message)
}

fn invalid_target(target: &str, lookup: &Lookup<'_>) -> Error {
    let message = format!(
        "Invalid \"{}\" target {target} defined for '{}' in the package config {} imported from \
         {}; targets must be paths inside the package that start with \"./\"",
        if lookup.internal {
            "imports"
        } else {
            "exports"
        },
        lookup.key,
        lookup.package.file().display(),
        lookup.from.display()
    );
    Error::new(Code::InvalidTarget, message)
}
