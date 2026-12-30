//! What `require` names.

use std::path::{Path, PathBuf};

use switchy_url::Url;

use crate::exports::{Found, invalid_specifier};
use crate::import::{builtin_with_scheme, has_encoded_slash};
use crate::package::NODE_MODULES;
use crate::{By, Code, Error, Files, Resolved, Resolver, builtin, names};

/// What `require` tries after a name, in this order.
const EXTENSIONS: [&str; 3] = [".js", ".json", ".node"];

impl<F: Files> Resolver<F> {
    /// What `specifier` names in a `require` of the file `from`, an absolute path.
    ///
    /// # Errors
    ///
    /// * It names nothing, or a package on the way there cannot be used.
    pub fn require(&self, specifier: &str, from: &Path) -> Result<Resolved, Error> {
        self.require_by(specifier, from, By::Require)
    }

    /// [`Self::require`] with other conditions for the `exports` of packages than usual.
    ///
    /// # Errors
    ///
    /// * As [`Self::require`].
    pub fn require_with(
        &self,
        specifier: &str,
        from: &Path,
        conditions: &[String],
    ) -> Result<Resolved, Error> {
        self.require_by(specifier, from, By::Conditions(conditions))
    }

    fn require_by(&self, specifier: &str, from: &Path, by: By<'_>) -> Result<Resolved, Error> {
        if let Some(name) = specifier.strip_prefix("node:") {
            return builtin_with_scheme(name);
        }
        if builtin::is_builtin(specifier) {
            return Ok(Resolved::Builtin(specifier.to_string()));
        }
        let file = if is_path(specifier) {
            let beside = from.parent().unwrap_or(from);
            self.path(&beside.join(specifier), specifier)?
        } else {
            match self.package_require(specifier, from, by)? {
                Some(Found::Builtin(name)) => return Ok(Resolved::Builtin(name)),
                Some(Found::Url(url)) => Some(self.exported_file(&url, from)?),
                None => self.in_node_modules(specifier, from, by)?,
            }
        };
        file.and_then(|file| {
            let path = self.files.real_path(&file).ok()?;
            let url = names::path_to_url(&path)?;
            Some(Resolved::File { url, path })
        })
        .ok_or_else(|| not_found(specifier, from))
    }

    /// What the package of `from` itself says about `specifier`: in `imports`, or in `exports`
    /// if this is its own name.
    fn package_require(
        &self,
        specifier: &str,
        from: &Path,
        by: By<'_>,
    ) -> Result<Option<Found>, Error> {
        let Some(package) = self.package_of(from)? else {
            return Ok(None);
        };
        if specifier.starts_with('#') && package.imports.is_some() {
            return self
                .imported(specifier, from, by)
                .map(Some)
                .map_err(required);
        }
        if let (Some(exports), Some(name)) = (&package.exports, &package.name)
            && let Some(rest) = specifier.strip_prefix(name.as_str())
            && (rest.is_empty() || rest.starts_with('/'))
        {
            return self
                .exported(&package, exports, &format!(".{rest}"), from, by)
                .map(|url| Some(Found::Url(url)));
        }
        Ok(None)
    }

    fn in_node_modules(
        &self,
        specifier: &str,
        from: &Path,
        by: By<'_>,
    ) -> Result<Option<PathBuf>, Error> {
        let name = package_name(specifier);
        for directory in from.ancestors().skip(1) {
            let modules = directory.join(NODE_MODULES);
            if directory.ends_with(NODE_MODULES) || !self.is_directory(&modules) {
                continue;
            }
            if let Some((name, rest)) = name
                && let Some(package) = self.package(&modules.join(name))?
                && let Some(exports) = &package.exports
            {
                let subpath = format!(".{rest}");
                let url = self.exported(&package, exports, &subpath, from, by)?;
                return self.exported_file(&url, from).map(Some);
            }
            if let Some(file) = self.path(&modules.join(specifier), specifier)? {
                return Ok(Some(file));
            }
        }
        Ok(None)
    }

    /// The file at `url`, which has to be named in full.
    fn exported_file(&self, url: &Url, from: &Path) -> Result<PathBuf, Error> {
        if has_encoded_slash(url) {
            let why = "must not include encoded \"/\" or \"\\\" characters";
            return Err(invalid_specifier(url.pathname(), why, from));
        }
        names::url_to_path(url)
            .ok()
            .filter(|file| !url.pathname().ends_with('/') && self.is_file(file))
            .ok_or_else(|| not_found(&names::shown(url.href()), from))
    }

    /// The file that `path`, made from `specifier`, leads to: itself, with an extension, or in
    /// the directory it is.
    fn path(&self, path: &Path, specifier: &str) -> Result<Option<PathBuf>, Error> {
        let path = names::normalized(path);
        let is_slash = |c: char| c == '/' || cfg!(windows) && c == '\\';
        let last = specifier.rsplit(is_slash).next().unwrap_or_default();
        if !matches!(last, "" | "." | "..") {
            if self.is_file(&path) {
                return Ok(Some(path));
            }
            if let Some(file) = self.with_extension(&path) {
                return Ok(Some(file));
            }
        }
        if !self.is_directory(&path) {
            return Ok(None);
        }
        let package = self.package(&path)?;
        let main = package.and_then(|package| package.main.clone());
        let main = main.filter(|main| !main.is_empty());
        let by_main = main.as_ref().and_then(|main| {
            let main = names::normalized(&path.join(main));
            if self.is_file(&main) {
                return Some(main);
            }
            self.with_extension(&main)
                .or_else(|| self.with_extension(&main.join("index")))
        });
        let file = by_main.or_else(|| self.with_extension(&path.join("index")));
        match (file, main) {
            (None, Some(main)) => {
                let message = format!(
                    "Cannot find module '{}': the \"main\" of {} is not there",
                    path.join(main).display(),
                    path.join("package.json").display()
                );
                Err(Error::new(Code::RequiredNotFound, message))
            }
            (file, _) => Ok(file),
        }
    }

    fn with_extension(&self, path: &Path) -> Option<PathBuf> {
        let mut files = EXTENSIONS.iter().map(|end| names::with_end(path, end));
        files.find(|file| self.is_file(file))
    }
}

fn is_path(specifier: &str) -> bool {
    Path::new(specifier).is_absolute()
        || specifier.starts_with("./")
        || specifier.starts_with("../")
        || matches!(specifier, "." | "..")
        || cfg!(windows) && (specifier.starts_with(r".\") || specifier.starts_with(r"..\"))
}

/// The name of the package in `specifier` and what follows, if it can be one.
fn package_name(specifier: &str) -> Option<(&str, &str)> {
    let slash = |from: usize| {
        let at = specifier[from..].find('/');
        at.map_or(specifier.len(), |at| from + at)
    };
    let start = if specifier.starts_with('@') {
        slash(0) + 1
    } else {
        0
    };
    if start >= specifier.len() || specifier[start..].starts_with(['.', '/']) {
        return None;
    }
    let (name, rest) = specifier.split_at(slash(start));
    (!name.contains(['%', '\\'])).then_some((name, rest))
}

fn not_found(specifier: &str, from: &Path) -> Error {
    let message = format!(
        "Cannot find module '{specifier}' required by {}",
        from.display()
    );
    Error::new(Code::RequiredNotFound, message)
}

/// An error on the way of `import` rules, which `imports` takes for `require` too.
fn required(error: Error) -> Error {
    match error.code {
        Code::ModuleNotFound => Error {
            code: Code::RequiredNotFound,
            ..error
        },
        _ => error,
    }
}
