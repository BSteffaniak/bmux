//! `package.json`: which one belongs to a file, and what it says.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::json::{self, Json};
use crate::{Code, Error, Files, Kind, Resolver};

pub const NODE_MODULES: &str = "node_modules";

/// Bytes a `package.json` may have. The largest on npm have some hundred thousand.
const MAX_BYTES: usize = 4 << 20;

/// What a `package.json` says about its modules.
#[derive(Debug)]
pub struct Package {
    pub directory: PathBuf,
    pub name: Option<String>,
    pub main: Option<String>,
    pub kind: Option<Kind>,
    /// A string, array or object: anything else counts as nothing.
    pub exports: Option<Json>,
    /// An object.
    pub imports: Option<Json>,
    /// Its `tsconfig`: the settings that other packages extend by its name.
    pub settings: Option<String>,
}

impl Package {
    /// The `package.json` itself.
    pub fn file(&self) -> PathBuf {
        self.directory.join("package.json")
    }
}

impl<F: Files> Resolver<F> {
    /// The package that `directory` is, if it has a `package.json`.
    pub(crate) fn package(&self, directory: &Path) -> Result<Option<Rc<Package>>, Error> {
        if let Some(package) = self.packages.borrow().get(directory) {
            return Ok(Some(Rc::clone(package)));
        }
        let file = directory.join("package.json");
        if !self.is_file(&file) {
            return Ok(None);
        }
        let unreadable = |why: String| {
            let message = format!("Cannot read package config {}: {why}", file.display());
            Error::new(Code::UnreadablePackage, message)
        };
        let bytes = self
            .files
            .read(&file, MAX_BYTES + 1)
            .map_err(|error| unreadable(error.to_string()))?;
        if bytes.len() > MAX_BYTES {
            return Err(unreadable(format!(
                "it is larger than {} MB",
                MAX_BYTES >> 20
            )));
        }
        let text = String::from_utf8_lossy(&bytes);
        let package = parse(directory, text.strip_prefix('\u{feff}').unwrap_or(&text));
        let package = Rc::new(package.map_err(|why| {
            let message = format!("Invalid package config {}: {why}", file.display());
            Error::new(Code::InvalidPackage, message)
        })?);
        self.packages
            .borrow_mut()
            .insert(directory.to_path_buf(), Rc::clone(&package));
        Ok(Some(package))
    }

    /// The package that `file` is part of: the nearest `package.json` above it, but not one
    /// beyond a `node_modules`, which belongs to somebody else.
    pub(crate) fn package_of(&self, file: &Path) -> Result<Option<Rc<Package>>, Error> {
        for directory in file.ancestors().skip(1) {
            if directory.ends_with(NODE_MODULES) {
                break;
            }
            if let Some(package) = self.package(directory)? {
                return Ok(Some(package));
            }
        }
        Ok(None)
    }
}

fn parse(directory: &Path, text: &str) -> Result<Package, String> {
    let Json::Object(entries) = json::parse(text)? else {
        return Err("it is no object".to_string());
    };
    let mut package = Package {
        directory: directory.to_path_buf(),
        name: None,
        main: None,
        kind: None,
        exports: None,
        imports: None,
        settings: None,
    };
    for (key, value) in entries {
        match (key.as_str(), value) {
            ("name", Json::String(name)) => package.name = Some(name),
            ("type", Json::String(kind)) => {
                package.kind = match kind.as_str() {
                    "module" => Some(Kind::Module),
                    "commonjs" => Some(Kind::CommonJs),
                    _ => None,
                }
            }
            ("name" | "type", _) => return Err(format!("\"{key}\" is no string")),
            ("tsconfig", Json::String(file)) => package.settings = Some(file),
            ("main", Json::String(main)) => package.main = Some(main),
            ("exports", value @ (Json::String(_) | Json::Array(_) | Json::Object(_))) => {
                package.exports = Some(value);
            }
            ("imports", value @ Json::Object(_)) => package.imports = Some(value),
            _ => {}
        }
    }
    Ok(package)
}
