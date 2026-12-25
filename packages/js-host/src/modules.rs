//! Finding and reading what modules import, and their `import.meta`.

use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use bmux_js::arena::Arena;
use bmux_js::module::{ModuleFailure, ModuleHost};
use bmux_js::parser::{ParseOptions, parse};
use bmux_js::value::Throw;
use bmux_js::{Gc, JsResult, Realm, Runtime, Value};
use bmux_js_resolve::{
    Code as ErrorCode, Error, FileKind, Files, Format, Kind, Resolved, is_in_node_modules,
    path_to_url, shown, url_to_path,
};
use switchy_url::Url;

use crate::host::{State, position, syntax_report, without_mark};
use crate::system::System;
use crate::typescript::{self, Code};

/// The source of a JSON module: the `import.meta` hook parses its text.
const JSON_MODULE: &str = "export default import.meta.json;";

/// The file system as the resolver sees it.
pub struct SystemFiles(pub Rc<dyn System>);

impl Files for SystemFiles {
    fn kind(&self, path: &Path) -> Option<FileKind> {
        self.0.kind(path)
    }

    fn read(&self, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
        self.0.read_start(path, limit)
    }

    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.0.canonicalize(path)
    }
}

/// What the engine asks for modules.
pub struct Modules(pub Rc<State>);

impl ModuleHost for Modules {
    fn resolve(
        &mut self,
        _: Realm,
        specifier: &str,
        referrer: &str,
    ) -> Result<String, ModuleFailure> {
        match self.0.resolve(specifier, referrer).map_err(failure)? {
            Resolved::File { url, .. } => Ok(url.into_string()),
            Resolved::Builtin(name) => Err(ModuleFailure {
                class: "Error",
                message: format!("Node's '{name}' module is not available"),
                code: Some(ErrorCode::UnknownBuiltin.as_str()),
            }),
        }
    }

    fn fetch(&mut self, _: Realm, name: &str, referrer: &str) -> Result<String, ModuleFailure> {
        self.0.fetch(name, referrer)
    }
}

fn failure(error: Error) -> ModuleFailure {
    ModuleFailure {
        class: if error.code.is_type_error() {
            "TypeError"
        } else {
            "Error"
        },
        message: error.message,
        code: Some(error.code.as_str()),
    }
}

/// The exception for `failure`.
fn exception(rt: &mut Runtime, failure: &ModuleFailure) -> Throw {
    let error = rt.new_error(failure.class, &failure.message);
    if let (Some(code), Value::Object(object)) = (failure.code, &error) {
        let key = rt.key("code");
        let code = rt.string_value(code);
        if let Err(throw) = rt.create_data_property(*object, key, code) {
            return throw;
        }
    }
    Throw::Value(error)
}

/// Whether `source` could be a `CommonJS` module: the body of a function.
fn is_function_body(source: &str) -> bool {
    let options = ParseOptions {
        function_body: true,
        lazy: true,
        ..ParseOptions::default()
    };
    parse(source, &Arena::default(), options).is_ok()
}

impl State {
    /// What `specifier` names in the module or script `referrer`.
    fn resolve(&self, specifier: &str, referrer: &str) -> Result<Resolved, Error> {
        // Code that is in no file imports from the working directory.
        let in_no_file = referrer.starts_with('[');
        let path = self.directory.join(referrer);
        let base = if in_no_file || Path::new(referrer).is_absolute() {
            path_to_url(&path)
        } else {
            Url::parse(referrer).ok()
        };
        let base = base.ok_or_else(|| Error {
            code: ErrorCode::ModuleNotFound,
            message: format!("Cannot resolve '{specifier}' from '{referrer}'"),
            url: None,
        })?;
        let found = self.resolver.import(specifier, &base);
        if let Err(error) = &found
            && matches!(
                error.code,
                ErrorCode::ModuleNotFound | ErrorCode::DirectoryImport
            )
            && let Some(url) = &error.url
            && (in_no_file || typescript::is_typescript(Path::new(base.pathname())))
            && let Some(other) = self.file_typescript_means(url)
        {
            return Ok(other);
        }
        found
    }

    /// The file that TypeScript may mean by `url`, which is none.
    fn file_typescript_means(&self, url: &Url) -> Option<Resolved> {
        let path = url_to_path(url).ok()?;
        typescript::other_files(&path).iter().find_map(|file| {
            if self.system.kind(file) != Some(FileKind::File) {
                return None;
            }
            let path = self.system.canonicalize(file).ok()?;
            if typescript::is_typescript(&path) && is_in_node_modules(&path) {
                return None;
            }
            let mut url = url.clone();
            url.set_pathname(path_to_url(&path)?.pathname());
            Some(Resolved::File { url, path })
        })
    }

    /// The JavaScript of a module that `referrer` imports.
    fn fetch(&self, name: &str, referrer: &str) -> Result<String, ModuleFailure> {
        let path = PathBuf::from(shown(name));
        let file = format!("'{}' imported from {}", path.display(), shown(referrer));
        let fail = |code, message| ModuleFailure {
            class: "Error",
            message,
            code,
        };
        let commonjs = || fail(None, format!("CommonJS modules cannot be imported: {file}"));
        let format = self.resolver.format(&path).map_err(failure)?;
        match format {
            Format::JavaScript(Some(Kind::CommonJs)) | Format::TypeScript(Some(Kind::CommonJs)) => {
                return Err(commonjs());
            }
            Format::TypeScript(_) if is_in_node_modules(&path) => {
                let message = format!("Packages cannot have TypeScript files: {file}");
                let code = Some("ERR_UNSUPPORTED_NODE_MODULES_TYPE_STRIPPING");
                return Err(fail(code, message));
            }
            Format::WebAssembly | Format::Addon | Format::Unknown => {
                let message = if typescript::has_elements(&path) {
                    "JSX is not supported"
                } else {
                    "Files with this extension cannot be imported"
                };
                let code = Some("ERR_UNKNOWN_FILE_EXTENSION");
                return Err(fail(code, format!("{message}: {file}")));
            }
            Format::JavaScript(_) | Format::TypeScript(_) | Format::Json => {}
        }
        let source = self
            .system
            .read(&path)
            .map_err(|error| fail(None, format!("Cannot read module {file}: {error}")))?;
        let code = match format {
            Format::Json => {
                self.json.borrow_mut().insert(name.to_string(), source);
                Code::plain(JSON_MODULE.to_string())
            }
            Format::TypeScript(_) => self.typescript_module(&path, without_mark(&source))?,
            // Files of the program itself are modules when a module imports them.
            Format::JavaScript(None)
                if is_in_node_modules(&path) && is_function_body(without_mark(&source)) =>
            {
                return Err(commonjs());
            }
            _ => Code::plain(without_mark(&source).to_string()),
        };
        let javascript = code.javascript().to_string();
        *self.compiling.borrow_mut() = (name.to_string(), Rc::new(code));
        Ok(javascript)
    }

    fn typescript_module(&self, path: &Path, source: &str) -> Result<Code, ModuleFailure> {
        Code::typescript(source.to_string(), false).map_err(|error| {
            let (line, column) = position(&error, source);
            let file = path.display();
            let message = format!("{file}:{line}:{column}: {}", error.message);
            let report = syntax_report(&error, &file.to_string(), source);
            *self.unreadable.borrow_mut() = (message.clone(), report);
            ModuleFailure {
                class: "SyntaxError",
                message,
                code: None,
            }
        })
    }
}

/// Adds `dirname`, `filename`, `main` and `resolve` to a module's `import.meta`.
pub fn import_meta(state: &Rc<State>, rt: &mut Runtime, meta: Gc, name: &str) -> JsResult<()> {
    let set = |rt: &mut Runtime, key: &str, value: Value| {
        let key = rt.key(key);
        rt.create_data_property(meta, key, value).map(|_| ())
    };
    let json = state.json.borrow_mut().remove(name);
    if let Some(text) = json {
        let value = match state.parse_json(rt, &text) {
            Ok(value) => value,
            Err(Throw::Value(error)) => {
                let message = rt.display_value(&error);
                let message = message.strip_prefix("SyntaxError: ").unwrap_or(&message);
                let message = format!("{}: {message}", shown(name));
                return Err(Throw::Value(rt.new_error("SyntaxError", &message)));
            }
            Err(stop) => return Err(stop),
        };
        return set(rt, "json", value);
    }
    let file = PathBuf::from(shown(name));
    if file.is_absolute() {
        let directory = file.parent().unwrap_or(&file).to_string_lossy();
        let directory = rt.string_value(&directory);
        set(rt, "dirname", directory)?;
        let file = rt.string_value(&file.to_string_lossy());
        set(rt, "filename", file)?;
    }
    let main = *state.main.borrow() == name;
    set(rt, "main", Value::Bool(main))?;
    let referrer = name.to_string();
    let state = Rc::clone(state);
    let resolve = rt.create_function("resolve", 1, move |rt, _, args| {
        let specifier = rt.to_string(&args.first().cloned().unwrap_or_default())?;
        let specifier = rt.string_text(specifier);
        let url = match state.resolve(&specifier, &referrer) {
            Ok(Resolved::File { url, .. }) => url.into_string(),
            Ok(Resolved::Builtin(name)) => format!("node:{name}"),
            // It need not be there.
            Err(Error { url: Some(url), .. }) => url.into_string(),
            Err(error) => return Err(exception(rt, &failure(error))),
        };
        Ok(rt.string_value(&url))
    });
    set(rt, "resolve", resolve)
}
