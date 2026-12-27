//! What `tsconfig.json` says about elements (JSX) and decorators.

use std::path::{Path, PathBuf};

use crate::json::{self, Json};
use crate::package::NODE_MODULES;
use crate::{Code, Error, FileKind, Files, Resolved, Resolver};

/// The names a directory's settings can have. The second is for projects in JavaScript.
const NAMES: [&str; 2] = ["tsconfig.json", "jsconfig.json"];

/// Bytes such a file may have.
const MAX_BYTES: usize = 1 << 20;

/// Files that may be read for one: more would be one that extends itself, or be far from any
/// real project.
const MAX_FILES: usize = 100;

/// The `compilerOptions` for elements and decorators, as they are written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompilerSettings {
    /// The file they are in or that extends the one they are in, if there is one.
    pub file: Option<PathBuf>,
    /// `jsx`
    pub jsx: Option<String>,
    /// `jsxFactory`
    pub factory: Option<String>,
    /// `jsxFragmentFactory`
    pub fragment: Option<String>,
    /// `jsxImportSource`
    pub import_source: Option<String>,
    /// `experimentalDecorators`
    pub experimental_decorators: Option<bool>,
    /// `emitDecoratorMetadata`
    pub decorator_metadata: Option<bool>,
    /// `useDefineForClassFields`
    pub define_fields: Option<bool>,
    /// `target`
    pub target: Option<String>,
    /// `module`
    pub module: Option<String>,
    /// `strict`
    pub strict: Option<bool>,
    /// `strictNullChecks`
    pub strict_null_checks: Option<bool>,
}

/// Where the value of an option goes.
enum Place<'a> {
    Text(&'a mut Option<String>),
    Flag(&'a mut Option<bool>),
}

impl CompilerSettings {
    fn option(&mut self, name: &str) -> Option<Place<'_>> {
        Some(match name {
            "jsx" => Place::Text(&mut self.jsx),
            "jsxFactory" => Place::Text(&mut self.factory),
            "jsxFragmentFactory" => Place::Text(&mut self.fragment),
            "jsxImportSource" => Place::Text(&mut self.import_source),
            "target" => Place::Text(&mut self.target),
            "module" => Place::Text(&mut self.module),
            "experimentalDecorators" => Place::Flag(&mut self.experimental_decorators),
            "emitDecoratorMetadata" => Place::Flag(&mut self.decorator_metadata),
            "useDefineForClassFields" => Place::Flag(&mut self.define_fields),
            "strict" => Place::Flag(&mut self.strict),
            "strictNullChecks" => Place::Flag(&mut self.strict_null_checks),
            _ => return None,
        })
    }

    /// Whether `undefined` and `null` are types of their own.
    #[must_use]
    pub fn has_strict_nulls(&self) -> bool {
        self.strict_null_checks.or(self.strict).unwrap_or(false)
    }

    /// Whether fields of classes are defined, as in JavaScript, and not set. As for TypeScript 5
    /// that depends on `target` if `useDefineForClassFields` does not say so, and without one on
    /// `module`. Where there are no settings at all, they are.
    ///
    /// # Errors
    ///
    /// * `target` is no version of JavaScript.
    pub fn defines_fields(&self) -> Result<bool, Error> {
        let Some(file) = &self.file else {
            return Ok(true);
        };
        if let Some(says) = self.define_fields {
            return Ok(says);
        }
        // (For TypeScript, `es3` is as good as none.)
        let target = self.target.as_ref().map(|name| name.to_ascii_lowercase());
        if let Some(target) = target.filter(|name| name != "es3") {
            if target == "esnext" {
                return Ok(true);
            }
            let version = target
                .strip_prefix("es")
                .and_then(|v| v.parse::<u32>().ok());
            return version
                .map(|version| version >= 2022)
                .ok_or_else(|| invalid(file, &format!("\"target\": \"{target}\" is no version")));
        }
        let module = self.module.as_ref().map(|name| name.to_ascii_lowercase());
        let modules = ["node16", "node18", "node20", "nodenext"];
        Ok(module.is_some_and(|module| modules.contains(&module.as_str())))
    }
}

fn invalid(file: &Path, why: &str) -> Error {
    let message = format!("Invalid settings {}: {why}", file.display());
    Error::new(Code::InvalidSettings, message)
}

impl<F: Files> Resolver<F> {
    /// The settings for files in `directory`: those of the nearest `tsconfig.json` or
    /// `jsconfig.json`, but not of one beyond a `node_modules`. Nothing is kept.
    ///
    /// # Errors
    ///
    /// * That file or one it extends cannot be read, or is no such file.
    pub fn compiler_settings(&self, directory: &Path) -> Result<CompilerSettings, Error> {
        let mut settings = CompilerSettings::default();
        let directories = directory.ancestors();
        let file = directories
            .take_while(|directory| !directory.ends_with(NODE_MODULES))
            .flat_map(|directory| NAMES.map(|name| directory.join(name)))
            .find(|file| self.is_file(file));
        if let Some(file) = file {
            self.read_settings(&file, &mut settings, &mut 0)?;
            settings.file = Some(file);
        }
        Ok(settings)
    }

    /// Puts what `file` says over `settings`, after what the files it extends say.
    fn read_settings(
        &self,
        file: &Path,
        settings: &mut CompilerSettings,
        count: &mut usize,
    ) -> Result<(), Error> {
        *count += 1;
        if *count > MAX_FILES {
            return Err(invalid(file, "it extends itself, or too many files"));
        }
        let bytes = self.files.read(file, MAX_BYTES + 1).map_err(|error| {
            let message = format!("Cannot read settings {}: {error}", file.display());
            Error::new(Code::InvalidSettings, message)
        })?;
        if bytes.len() > MAX_BYTES {
            let why = format!("it is larger than {} MB", MAX_BYTES >> 20);
            return Err(invalid(file, &why));
        }
        let text = String::from_utf8_lossy(&bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let json = json::parse_settings(text).map_err(|why| invalid(file, &why))?;
        let extended = match json.get("extends") {
            Some(Json::String(name)) => std::slice::from_ref(name).iter().collect(),
            Some(Json::Array(names)) => {
                let names = names.iter().map(|name| match name {
                    Json::String(name) => Some(name),
                    _ => None,
                });
                let names: Option<Vec<_>> = names.collect();
                names.ok_or_else(|| invalid(file, "\"extends\" has more than strings"))?
            }
            _ => Vec::new(),
        };
        for name in extended {
            let Some(other) = self.extended_file(name, file) else {
                return Err(invalid(
                    file,
                    &format!("it extends '{name}', which is not there"),
                ));
            };
            self.read_settings(&other, settings, count)?;
        }
        if let Some(Json::Object(options)) = json.get("compilerOptions") {
            for (key, value) in options {
                let kind = match (settings.option(key), value) {
                    (Some(Place::Text(option)), Json::String(value)) => {
                        *option = Some(value.clone());
                        continue;
                    }
                    (Some(Place::Flag(option)), Json::Bool(value)) => {
                        *option = Some(*value);
                        continue;
                    }
                    (Some(Place::Text(option)), Json::Null) => {
                        *option = None;
                        continue;
                    }
                    (Some(Place::Flag(option)), Json::Null) => {
                        *option = None;
                        continue;
                    }
                    (None, _) => continue,
                    (Some(Place::Text(_)), _) => "string",
                    (Some(Place::Flag(_)), _) => "boolean",
                };
                return Err(invalid(file, &format!("\"{key}\" is no {kind}")));
            }
        }
        Ok(())
    }

    /// The file that `file` extends as `name`: a path, or a file of a package.
    fn extended_file(&self, name: &str, file: &Path) -> Option<PathBuf> {
        // Links to packages lead to where their own packages are.
        let real = self.files.real_path(file);
        let file = real.as_deref().unwrap_or(file);
        let beside = file.parent()?;
        let with_end = |path: &Path| {
            let mut end = path.as_os_str().to_owned();
            end.push(".json");
            let candidates = [path.to_path_buf(), PathBuf::from(end)];
            candidates.into_iter().find(|path| self.is_file(path))
        };
        if name.starts_with("./") || name.starts_with("../") || Path::new(name).is_absolute() {
            return with_end(&beside.join(name));
        }
        let in_packages = beside.ancestors().find_map(|directory| {
            let path = directory.join(NODE_MODULES).join(name);
            if self.files.kind(&path) == Some(FileKind::Directory) {
                let manifest = self.package(&path).ok().flatten();
                let main = manifest.and_then(|package| package.settings.clone());
                return with_end(&path.join(main.as_deref().unwrap_or(NAMES[0])));
            }
            with_end(&path)
        });
        in_packages.or_else(|| match self.require(name, file) {
            Ok(Resolved::File { path, .. }) => Some(path),
            _ => None,
        })
    }
}
