//! What `import` names.

use std::path::{Path, PathBuf};

use switchy_url::Url;

use crate::exports::{Found, invalid_specifier};
use crate::package::NODE_MODULES;
use crate::{By, Code, Error, FileKind, Files, Resolved, Resolver, builtin, names};

/// What is tried for a package without `main` and `exports`, and with the end of `main`.
const INDEXES: [&str; 3] = ["index.js", "index.json", "index.node"];

impl<F: Files> Resolver<F> {
    /// What `specifier` names in an `import` of the module `referrer`.
    ///
    /// # Errors
    ///
    /// * It names nothing, or a package on the way there cannot be used.
    pub fn import(&self, specifier: &str, referrer: &Url) -> Result<Resolved, Error> {
        self.import_by(specifier, referrer, By::Import)
    }

    /// [`Self::import`] with other conditions for the `exports` of packages than usual.
    ///
    /// # Errors
    ///
    /// * As [`Self::import`].
    pub fn import_with(
        &self,
        specifier: &str,
        referrer: &Url,
        conditions: &[String],
    ) -> Result<Resolved, Error> {
        self.import_by(specifier, referrer, By::Conditions(conditions))
    }

    fn import_by(&self, specifier: &str, referrer: &Url, by: By<'_>) -> Result<Resolved, Error> {
        let from = names::url_to_path(referrer)
            .map_err(|message| Error::new(Code::UnsupportedUrl, message))?;
        let found = if is_path(specifier) {
            let url = referrer.join(specifier);
            Found::Url(url.map_err(|_| invalid_specifier(specifier, "is no path", &from))?)
        } else if specifier.starts_with('#') {
            self.imported(specifier, &from, by)?
        } else if let Ok(url) = Url::parse(specifier) {
            Found::Url(url)
        } else {
            self.package_import(specifier, &from, by)?
        };
        let url = match found {
            Found::Builtin(name) => return Ok(Resolved::Builtin(name)),
            Found::Url(url) if url.protocol() == "node:" => {
                return builtin_with_scheme(url.pathname()).map_err(|error| Error {
                    url: Some(Box::new(url)),
                    ..error
                });
            }
            Found::Url(url) => url,
        };
        self.imported_file(url, &from)
    }

    /// The real file at `url`.
    fn imported_file(&self, mut url: Url, from: &Path) -> Result<Resolved, Error> {
        let fail = |code, message: String, url: Url| Error {
            url: Some(Box::new(url)),
            ..Error::new(code, format!("{message} imported from {}", from.display()))
        };
        if has_encoded_slash(&url) {
            let why = "must not include encoded \"/\" or \"\\\" characters";
            return Err(invalid_specifier(url.pathname(), why, from));
        }
        let path = match names::url_to_path(&url) {
            Ok(path) => path,
            Err(message) => return Err(fail(Code::UnsupportedUrl, message, url)),
        };
        let kind = self.files.kind(&path);
        if url.pathname().ends_with('/') || kind == Some(FileKind::Directory) {
            let message = format!(
                "Directory import '{}' is not supported resolving ES modules",
                path.display()
            );
            return Err(fail(Code::DirectoryImport, message, url));
        }
        let real = kind.and_then(|_| self.files.real_path(&path).ok());
        let real = real.and_then(|real| Some((names::path_to_url(&real)?, real)));
        let Some((real_url, real)) = real else {
            let message = format!("Cannot find module '{}'", path.display());
            return Err(fail(Code::ModuleNotFound, message, url));
        };
        names::set_file(&mut url, &real_url);
        Ok(Resolved::File { url, path: real })
    }

    /// What a specifier that starts with the name of a package names.
    pub(crate) fn package_import(
        &self,
        specifier: &str,
        from: &Path,
        by: By<'_>,
    ) -> Result<Found, Error> {
        if builtin::is_builtin(specifier) {
            return Ok(Found::Builtin(specifier.to_string()));
        }
        let Some((name, subpath)) = package_name(specifier) else {
            return Err(invalid_specifier(
                specifier,
                "is not a valid package name",
                from,
            ));
        };
        let subpath = format!(".{subpath}");
        if let Some(package) = self.package_of(from)?
            && let Some(exports) = &package.exports
            && package.name.as_deref() == Some(name)
        {
            return self
                .exported(&package, exports, &subpath, from, by)
                .map(Found::Url);
        }
        let not_found = || {
            let message = format!(
                "Cannot find package '{name}' imported from {}",
                from.display()
            );
            Error::new(Code::ModuleNotFound, message)
        };
        let places = from.ancestors().skip(1);
        let directory = places
            .map(|directory| directory.join(NODE_MODULES).join(name))
            .find(|directory| self.is_directory(directory))
            .ok_or_else(not_found)?;
        let package = self.package(&directory)?;
        if let Some(package) = &package
            && let Some(exports) = &package.exports
        {
            return self
                .exported(package, exports, &subpath, from, by)
                .map(Found::Url);
        }
        if subpath == "." {
            let main = package.as_ref().and_then(|package| package.main.as_deref());
            return self
                .main_file(&directory, main)
                .and_then(|file| names::path_to_url(&file))
                .map(Found::Url)
                .ok_or_else(not_found);
        }
        names::path_to_url(&directory.join("package.json"))
            .and_then(|base| base.join(&subpath).ok())
            .map(Found::Url)
            .ok_or_else(not_found)
    }

    /// What a package without `exports` is.
    fn main_file(&self, directory: &Path, main: Option<&str>) -> Option<PathBuf> {
        let main = main.map(|main| directory.join(main));
        let by_main = main.iter().flat_map(|main| {
            let ends = ["", ".js", ".json", ".node"].map(|end| names::with_end(main, end));
            ends.into_iter()
                .chain(INDEXES.map(|index| main.join(index)))
        });
        by_main
            .chain(INDEXES.map(|index| directory.join(index)))
            .map(|file| names::normalized(&file))
            .find(|file| self.is_file(file))
    }
}

pub fn builtin_with_scheme(name: &str) -> Result<Resolved, Error> {
    if builtin::is_builtin_with_scheme(name) {
        return Ok(Resolved::Builtin(name.to_string()));
    }
    let message = format!("No such built-in module: node:{name}");
    Err(Error::new(Code::UnknownBuiltin, message))
}

pub fn has_encoded_slash(url: &Url) -> bool {
    url.pathname()
        .as_bytes()
        .windows(3)
        .any(|bytes| bytes.eq_ignore_ascii_case(b"%2f") || bytes.eq_ignore_ascii_case(b"%5c"))
}

fn is_path(specifier: &str) -> bool {
    specifier.starts_with('/')
        || specifier.starts_with("./")
        || specifier.starts_with("../")
        || matches!(specifier, "." | "..")
}

/// The name of the package in `specifier` and what follows, if it can be one.
fn package_name(specifier: &str) -> Option<(&str, &str)> {
    let slash = |from: usize| specifier[from..].find('/').map(|at| from + at);
    let end = if specifier.starts_with('@') {
        let scope = slash(0)?;
        if matches!(specifier[scope + 1..].split('/').next(), Some("." | "..")) {
            return None;
        }
        slash(scope + 1)
    } else {
        slash(0)
    };
    let (name, rest) = specifier.split_at(end.unwrap_or(specifier.len()));
    let valid = !name.is_empty() && !name.starts_with('.') && !name.contains(['%', '\\']);
    valid.then_some((name, rest))
}
