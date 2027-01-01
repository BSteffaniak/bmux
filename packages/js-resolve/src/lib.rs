#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Finds the files that `import` and `require` name, by Node's rules: paths, packages in
//! `node_modules`, and the `exports`, `imports`, `main` and `type` of `package.json`.
//!
//! The rules follow Node's `lib/internal/modules` (`esm/resolve.js`, `esm/get_format.js`,
//! `cjs/loader.js`, `package_json_reader.js`; MIT licensed, © Node.js contributors).
//!
//! A [`Resolver`] sees the file system only through [`Files`], and runs nothing.

mod builtin;
mod commonjs;
mod error;
mod exports;
mod import;
mod json;
mod names;
mod package;
mod require;
mod tsconfig;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use switchy_url::Url;

pub use builtin::{NAMES, WITH_SCHEME};
pub use commonjs::{Exports, commonjs_exports};
pub use error::{Code, Error};
pub use json::{Json, parse as parse_json};
pub use names::{path_to_url, set_file, shown, url_to_path};
pub use tsconfig::CompilerSettings;

use package::Package;

/// What a path leads to, with symbolic links followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// A directory.
    Directory,
    /// Anything else that exists.
    File,
}

/// The file system as a [`Resolver`] sees it.
pub trait Files {
    /// What `path` leads to; `None` if that is nothing, or nothing that can be reached.
    fn kind(&self, path: &Path) -> Option<FileKind>;

    /// The start of a file: all of it, or its first `limit` bytes.
    ///
    /// # Errors
    ///
    /// * The file cannot be read.
    fn read(&self, path: &Path, limit: usize) -> io::Result<Vec<u8>>;

    /// The absolute path of an existing file, without symbolic links.
    ///
    /// # Errors
    ///
    /// * The file does not exist or cannot be reached.
    fn real_path(&self, path: &Path) -> io::Result<PathBuf>;
}

/// What a specifier names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// One of Node's own modules, without `node:`.
    Builtin(String),
    /// A file.
    File {
        /// The module's name: the URL of `path`, with the query and fragment of the specifier.
        url: Url,
        /// The file, without symbolic links.
        path: PathBuf,
    },
}

/// How a file is run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An ES module.
    Module,
    /// A `CommonJS` module.
    CommonJs,
}

/// What a file holds, as its name and the `type` of its package say. Without a kind, neither
/// says, and it depends on what the file contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `.js`, `.jsx`, `.mjs`, `.cjs`, or a name without an extension.
    JavaScript(Option<Kind>),
    /// `.ts`, `.tsx`, `.mts` or `.cts`.
    TypeScript(Option<Kind>),
    /// `.json`.
    Json,
    /// `.wasm`.
    WebAssembly,
    /// `.node`: native code.
    Addon,
    /// Another extension.
    Unknown,
}

/// Who asks: they choose other files of packages, and `require` tries extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By<'a> {
    Import,
    Require,
    /// Someone for whom these conditions hold.
    Conditions(&'a [String]),
}

/// Finds modules, and keeps the `package.json` files it read.
#[derive(Debug)]
pub struct Resolver<F> {
    files: F,
    /// The conditions that hold besides the usual ones.
    more: Vec<String>,
    packages: RefCell<BTreeMap<PathBuf, Rc<Package>>>,
}

impl<F: Files> Resolver<F> {
    /// A resolver that has read nothing yet.
    #[must_use]
    pub const fn new(files: F) -> Self {
        Self {
            files,
            more: Vec::new(),
            packages: RefCell::new(BTreeMap::new()),
        }
    }

    /// The same, but these conditions hold, too, in the `exports` and `imports` of packages
    /// (Node's `--conditions`).
    #[must_use]
    pub fn with_conditions(mut self, conditions: Vec<String>) -> Self {
        self.more = conditions;
        self
    }

    /// The file system it sees.
    pub const fn files(&self) -> &F {
        &self.files
    }

    /// What the file at `path` holds.
    ///
    /// # Errors
    ///
    /// * The `package.json` that would say so cannot be used.
    pub fn format(&self, path: &Path) -> Result<Format, Error> {
        let by_package = || {
            let package = self.package_of(path)?;
            Ok(package.and_then(|package| package.kind))
        };
        let Some(extension) = path.extension() else {
            return by_package().map(Format::JavaScript);
        };
        Ok(match extension.to_str().unwrap_or_default() {
            "js" | "jsx" => Format::JavaScript(by_package()?),
            "mjs" => Format::JavaScript(Some(Kind::Module)),
            "cjs" => Format::JavaScript(Some(Kind::CommonJs)),
            "ts" | "tsx" => Format::TypeScript(by_package()?),
            "mts" => Format::TypeScript(Some(Kind::Module)),
            "cts" => Format::TypeScript(Some(Kind::CommonJs)),
            "json" => Format::Json,
            "wasm" => Format::WebAssembly,
            "node" => Format::Addon,
            _ => Format::Unknown,
        })
    }

    fn is_file(&self, path: &Path) -> bool {
        self.files.kind(path) == Some(FileKind::File)
    }

    fn is_directory(&self, path: &Path) -> bool {
        self.files.kind(path) == Some(FileKind::Directory)
    }
}

/// Whether `path` is in a `node_modules` directory: code of somebody else's.
#[must_use]
pub fn is_in_node_modules(path: &Path) -> bool {
    path.components()
        .any(|part| part.as_os_str() == package::NODE_MODULES)
}
