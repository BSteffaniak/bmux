//! Finding and reading what modules import, and their `import.meta`.

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use bmux_js::module::{ModuleFailure, ModuleHost};
use bmux_js::value::Throw;
use bmux_js::{Gc, JsResult, Realm, Runtime, Value};
use bmux_js_resolve::{
    Code as ErrorCode, Error, FileKind, Files, Format, Kind, Resolved, is_in_node_modules,
    path_to_url, set_file, shown, url_to_path,
};
use switchy_url::Url;

use crate::access::Denied;
use crate::builtins;
use crate::builtins::buffer::from_base64;
use crate::commonjs::{REQUIRED, quoted};
use crate::host::State;
use crate::machine::{Failure, Machine};
use crate::typescript::{self, Code, Unread};

/// The source of a JSON module: the `import.meta` hook parses its text.
const JSON_MODULE: &str = "export default import.meta.json;";

/// Stands before a module that is written in its own name.
pub const DATA: &str = "data:";

/// Stands before the names of Node's modules.
pub const BUILTIN: &str = "node:";

/// Stands after such a name for a module without its costly exports (see [`builtins::costly`]).
const CHEAP: &str = "?cheap";

/// The file system as the resolver sees it: what may not be read is not there.
pub struct ModuleFiles {
    machine: Rc<Machine>,
    /// What was looked for but may not be read, since the last search began.
    missed: RefCell<Vec<Missed>>,
}

/// A path that may not be read.
struct Missed {
    path: PathBuf,
    /// Something that may be read is a link to it.
    is_linked: bool,
}

impl ModuleFiles {
    pub const fn new(machine: Rc<Machine>) -> Self {
        Self {
            machine,
            missed: RefCell::new(Vec::new()),
        }
    }

    fn miss(&self, path: &Path, is_linked: bool) {
        let path = path.to_path_buf();
        self.missed.borrow_mut().push(Missed { path, is_linked });
    }

    /// What `find` finds for `specifier`. If that is nothing because files may not be read, the
    /// error says so.
    fn search(
        &self,
        specifier: &str,
        find: impl FnOnce() -> Result<Resolved, Error>,
    ) -> Result<Resolved, Error> {
        self.missed.borrow_mut().clear();
        let result = find();
        let missed = self.missed.take();
        result.map_err(|error| self.explained(error, specifier, &missed))
    }

    fn explained(&self, mut error: Error, specifier: &str, missed: &[Missed]) -> Error {
        if missed.is_empty()
            || !matches!(
                error.code,
                ErrorCode::ModuleNotFound | ErrorCode::RequiredNotFound
            )
        {
            return error;
        }
        // Packages are looked for in every directory above, most of which are not the program's
        // concern. Files that a specifier names are.
        let names_a_file = specifier.starts_with(['.', '#'])
            || specifier.contains(':')
            || Path::new(specifier).is_absolute();
        // A search for the `package.json` that counts goes up beyond the project.
        let is_manifest = |path: &Path| path.ends_with("package.json");
        let names_a_manifest = is_manifest(Path::new(specifier));
        let matters = |missed: &&Missed| {
            missed.is_linked
                || (names_a_manifest || !is_manifest(&missed.path))
                    && (names_a_file || self.machine.is_in_project(&missed.path))
        };
        if let Some(missed) = missed.iter().find(matters) {
            error.code = ErrorCode::AccessDenied;
            error.message = self.machine.unread_module(&missed.path).to_string();
        } else if let Some(missed) = missed.iter().find(|m| m.path.ends_with("node_modules")) {
            let denied = self.machine.unread_module(&missed.path);
            error.message.push_str(" (not looked for everywhere: ");
            error.message.push_str(&denied.to_string());
            error.message.push(')');
        }
        error
    }
}

impl Files for ModuleFiles {
    fn kind(&self, path: &Path) -> Option<FileKind> {
        match self.machine.kind(path) {
            Ok(kind) => kind,
            Err(_) if self.machine.is_own_manifest(path) => Some(FileKind::File),
            Err(_) => {
                self.miss(path, false);
                None
            }
        }
    }

    fn read(&self, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
        match self.machine.read_start(path, limit) {
            Ok(bytes) => Ok(bytes),
            Err(Failure::System(error)) => Err(error),
            Err(Failure::Denied(denied)) => self
                .machine
                .own_manifest(path, limit)
                .unwrap_or_else(|| Err(refused(&denied.to_string()))),
        }
    }

    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.machine.canonicalize(path).map_err(|why| match why {
            Failure::System(error) => error,
            Failure::Denied(denied) => {
                self.miss(path, true);
                refused(&denied.to_string())
            }
        })
    }
}

fn refused(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, why)
}

/// What the engine asks for modules.
pub struct Modules(pub Rc<State>);

impl ModuleHost for Modules {
    fn resolve(
        &mut self,
        realm: Realm,
        specifier: &str,
        referrer: &str,
    ) -> Result<String, ModuleFailure> {
        if referrer.starts_with(REQUIRED) {
            return Ok(specifier.to_string());
        }
        if let Some(failure) = builtins::contexts::import_failure(realm, referrer) {
            return Err(failure);
        }
        if specifier.starts_with(DATA) {
            let url = Url::parse(specifier).ok();
            return Ok(url.map_or_else(|| specifier.to_string(), Url::into_string));
        }
        let found = match self.0.resolve(specifier, referrer, None) {
            // One that hooks loaded before.
            Err(_) if self.0.virtual_names.borrow().contains(specifier) => {
                return Ok(specifier.to_string());
            }
            found => found.map_err(failure)?,
        };
        match found {
            Resolved::File { url, .. } => Ok(url.into_string()),
            Resolved::Builtin(name) => match builtins::names(&name) {
                Some(_) => Ok(format!("{BUILTIN}{name}")),
                None => Err(builtins::missing(&name)),
            },
        }
    }

    fn narrow(&mut self, name: String, names: &[String]) -> String {
        let Some(module) = name.strip_prefix(BUILTIN) else {
            return name;
        };
        let costly = builtins::costly(module);
        if costly.is_empty() {
            return name;
        }
        let known = builtins::names(module).unwrap_or_default();
        let is_cheap = |wanted: &String| {
            let mut known = known.split_ascii_whitespace();
            wanted == "default"
                || !costly.contains(&wanted.as_str())
                    && known.any(|name| name.trim_end_matches("()") == wanted)
        };
        // An error for what is not there names the module as it is.
        if !names.iter().all(is_cheap) {
            return name;
        }
        format!("{name}{CHEAP}")
    }

    fn check(
        &mut self,
        name: &str,
        attributes: &[(Rc<str>, Rc<str>)],
        _: &str,
    ) -> Result<(), ModuleFailure> {
        let is_json = match name.strip_prefix(DATA) {
            Some(rest) => rest
                .split([';', ','])
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json")),
            None => {
                !name.starts_with(BUILTIN)
                    && self.0.resolver.format(Path::new(&shown(name))).ok() == Some(Format::Json)
            }
        };
        check_attributes(name, attributes, is_json)
    }

    fn fetch(&mut self, _: Realm, name: &str, referrer: &str) -> Result<String, ModuleFailure> {
        self.0.fetch(name, referrer)
    }
}

/// Whether the module `url` may be imported with `attributes`.
pub fn check_attributes(
    url: &str,
    attributes: &[(Rc<str>, Rc<str>)],
    is_json: bool,
) -> Result<(), ModuleFailure> {
    let fail = |message, code| {
        Err(ModuleFailure {
            class: "TypeError",
            message,
            code: Some(code),
        })
    };
    let is_type = |key: &str| key == "type";
    let mut others = attributes.iter().filter(|(key, _)| !is_type(key));
    let mut unknown = attributes
        .iter()
        .filter(|(key, value)| is_type(key) && **value != *"json");
    if let Some((key, value)) = others.next().or_else(|| unknown.next()) {
        return fail(
            format!("Import attribute \"{key}\" with value \"{value}\" is not supported in {url}"),
            "ERR_IMPORT_ATTRIBUTE_UNSUPPORTED",
        );
    }
    if !is_json && !attributes.is_empty() {
        return fail(
            format!("Module \"{url}\" is not of type \"json\""),
            "ERR_IMPORT_ATTRIBUTE_TYPE_INCOMPATIBLE",
        );
    }
    Ok(())
}

/// Why `error` ends an import.
pub fn failure(error: Error) -> ModuleFailure {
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

/// Why the module `file`, as errors call it, cannot be loaded.
pub fn unread(why: &Failure, file: &str) -> ModuleFailure {
    ModuleFailure {
        class: "Error",
        message: format!("Cannot read module {file}: {why}"),
        code: match why {
            Failure::Denied(_) => Some(ErrorCode::AccessDenied.as_str()),
            Failure::System(_) => None,
        },
    }
}

/// The exception for something a restricted script may not do, as Node's.
pub fn denied(rt: &mut Runtime, denied: &Denied) -> Throw {
    let error = rt.new_error("Error", &denied.to_string());
    let error = rt.root_table().root(error);
    let resource = denied.path.as_ref().map(|path| path.to_string_lossy());
    for (name, value) in [
        ("code", Some(ErrorCode::AccessDenied.as_str())),
        ("permission", Some(denied.need.name())),
        ("resource", resource.as_deref()),
    ] {
        if let (Some(value), Value::Object(object)) = (value, error.value()) {
            let key = rt.key(name);
            let value = rt.string_value(value);
            if let Err(throw) = rt.create_data_property(object, key, value) {
                return throw;
            }
        }
    }
    Throw::Value(error.value())
}

/// The exception for `failure`.
pub fn exception(rt: &mut Runtime, failure: &ModuleFailure) -> Throw {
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

impl State {
    /// What `specifier` names in the module or script `referrer`, in packages by `conditions` if
    /// they are not the usual ones.
    pub fn resolve(
        &self,
        specifier: &str,
        referrer: &str,
        conditions: Option<&[String]>,
    ) -> Result<Resolved, Error> {
        let files = self.resolver.files();
        files.search(specifier, || self.find(specifier, referrer, conditions))
    }

    /// What `require(specifier)` names in the file `from`, with `conditions` as for
    /// [`Self::resolve`].
    pub fn resolve_required(
        &self,
        specifier: &str,
        from: &Path,
        conditions: Option<&[String]>,
    ) -> Result<Resolved, Error> {
        let files = self.resolver.files();
        files.search(specifier, || {
            conditions.map_or_else(
                || self.resolver.require(specifier, from),
                |conditions| self.resolver.require_with(specifier, from, conditions),
            )
        })
    }

    /// The module of Node that `specifier` names, or that there is none with that name.
    fn find_builtin(&self, specifier: &str) -> Option<Result<Resolved, Error>> {
        match self.resolver.require(specifier, &self.directory) {
            Ok(found @ Resolved::Builtin(_)) => Some(Ok(found)),
            Err(error) if error.code == ErrorCode::UnknownBuiltin => Some(Err(error)),
            _ => None,
        }
    }

    fn find(
        &self,
        specifier: &str,
        referrer: &str,
        conditions: Option<&[String]>,
    ) -> Result<Resolved, Error> {
        // A module in a URL is nowhere: it knows Node's modules and whole URLs.
        let in_url = referrer.starts_with(DATA) || self.virtual_names.borrow().contains(referrer);
        if in_url {
            if let Some(found) = self.find_builtin(specifier) {
                return found;
            }
            if !specifier.starts_with("file:") {
                return Err(Error {
                    code: ErrorCode::UnsupportedResolveRequest,
                    message: format!(
                        "Failed to resolve module specifier \"{specifier}\" from \"{referrer}\": \
                         Invalid relative URL or base scheme is not hierarchical."
                    ),
                    url: None,
                });
            }
        }
        // Code that is in no file imports from the working directory.
        let in_no_file = referrer.starts_with('[') || in_url;
        let path = self.directory.join(referrer);
        let base = if in_no_file || Path::new(referrer).is_absolute() {
            path_to_url(&path)
        } else {
            Url::parse(referrer).ok()
        };
        // Node's modules are the same from everywhere, also where there is no working directory.
        let is_other = |base: &Url| base.protocol() != "file:";
        if base.as_ref().is_none_or(is_other)
            && let Some(found) = self.find_builtin(specifier)
        {
            return found;
        }
        let base = base.ok_or_else(|| Error {
            code: ErrorCode::ModuleNotFound,
            message: format!("Cannot resolve '{specifier}' from '{referrer}'"),
            url: None,
        })?;
        let found = conditions.map_or_else(
            || self.resolver.import(specifier, &base),
            |conditions| self.resolver.import_with(specifier, &base, conditions),
        );
        if let Err(error) = &found
            && matches!(
                error.code,
                ErrorCode::ModuleNotFound | ErrorCode::DirectoryImport
            )
            && let Some(url) = &error.url
            && (in_no_file || typescript::is_compiled(Path::new(base.pathname())))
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
            if self.resolver.files().kind(file) != Some(FileKind::File) {
                return None;
            }
            let path = self.machine.canonicalize(file).ok()?;
            if typescript::is_typescript(&path) && is_in_node_modules(&path) {
                return None;
            }
            let mut url = url.clone();
            set_file(&mut url, &path_to_url(&path)?);
            Some(Resolved::File { url, path })
        })
    }

    /// The JavaScript of a module that `referrer` imports.
    pub fn fetch(&self, name: &str, referrer: &str) -> Result<String, ModuleFailure> {
        // A `require` by hooks brought it.
        let given = self.given_modules.borrow_mut().remove(name);
        if let Some(code) = given {
            self.compile_next(name, &code);
            return Ok(code.javascript().to_string());
        }
        if let Some(url) = name.strip_prefix(REQUIRED) {
            let url = quoted(url);
            return Ok(format!(
                "export*from{url};export{{default}}from{url};export const __esModule=true;"
            ));
        }
        if let Some(name) = name.strip_prefix(BUILTIN) {
            let (name, without) = name
                .strip_suffix(CHEAP)
                .map_or((name, &[][..]), |name| (name, builtins::costly(name)));
            let names = builtins::names(name).unwrap_or_default();
            if name == "vm" && self.threads.like.vm_modules {
                let names = format!("{names} {}", builtins::contexts::MODULES);
                return Ok(builtins::as_module(&names, without));
            }
            return Ok(builtins::as_module(names, without));
        }
        if let Some(rest) = name.strip_prefix(DATA) {
            return self.fetch_data(name, rest);
        }
        let path = PathBuf::from(shown(name));
        let file = format!("'{}' imported from {}", path.display(), shown(referrer));
        let fail = |code, message| ModuleFailure {
            class: "Error",
            message,
            code,
        };
        let format = self.resolver.format(&path).map_err(failure)?;
        let source = match format {
            Format::WebAssembly | Format::Addon | Format::Unknown => {
                let message = "Files with this extension cannot be imported";
                let code = Some("ERR_UNKNOWN_FILE_EXTENSION");
                return Err(fail(code, format!("{message}: {file}")));
            }
            Format::Json => {
                let source = self.read_module(&path).map_err(|why| unread(&why, &file))?;
                return Ok(self.json_module(name, source));
            }
            Format::JavaScript(_) | Format::TypeScript(_) => {
                let program = self.program(&path, referrer)?;
                if program.kind == Kind::Module {
                    let javascript = program.code.javascript().to_string();
                    self.compile_next(name, &program.code);
                    return Ok(javascript);
                }
                self.commonjs_as_module(name, path, &program.code, referrer)?
            }
        };
        let code = Rc::new(Code::plain(source.clone()));
        self.compile_next(name, &code);
        Ok(source)
    }

    /// The JavaScript of the module `name`, a `data:` URL with `rest` after that.
    fn fetch_data(&self, name: &str, rest: &str) -> Result<String, ModuleFailure> {
        let (text, is_json) = read_data(name, rest)?;
        if is_json {
            return Ok(self.json_module(name, text));
        }
        let code = Rc::new(Code::plain(text.clone()));
        self.compile_next(name, &code);
        Ok(text)
    }

    /// The JavaScript of the module `name`, which is the JSON `text`.
    pub fn json_module(&self, name: &str, text: String) -> String {
        self.json.borrow_mut().insert(name.to_string(), text);
        let code = Rc::new(Code::plain(JSON_MODULE.to_string()));
        self.compile_next(name, &code);
        JSON_MODULE.to_string()
    }

    pub fn typescript_module(&self, path: &Path, source: &str) -> Result<Code, ModuleFailure> {
        self.read_typescript(path, source)
            .map_err(|why| self.unread_failure(why, path, source))
    }

    pub fn unread_failure(&self, why: Unread, path: &Path, source: &str) -> ModuleFailure {
        match why {
            Unread::Settings(message) => ModuleFailure {
                class: "Error",
                message,
                code: Some("ERR_INVALID_TSCONFIG"),
            },
            Unread::Syntax(error) => self.syntax_failure(&error, &path.to_string_lossy(), source),
        }
    }
}

/// What is in the module `name`, a `data:` URL with `rest` after that, and whether it is JSON.
pub fn read_data(name: &str, rest: &str) -> Result<(String, bool), ModuleFailure> {
    let (about, body) = rest.split_once(',').ok_or_else(|| ModuleFailure {
        class: "TypeError",
        message: format!("Invalid URL: {name}"),
        code: Some("ERR_INVALID_URL"),
    })?;
    let body = body.split_once('#').map_or(body, |(body, _)| body);
    let mut bytes = switchy_url::percent::decode(body.as_bytes()).into_owned();
    let mut about = about
        .split(';')
        .map(|part| part.trim().to_ascii_lowercase());
    let kind = about.next().unwrap_or_default();
    if about.next_back().is_some_and(|last| last == "base64") {
        let units = bytes.iter().map(|byte| u16::from(*byte));
        bytes = from_base64(units, usize::MAX);
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    match kind.as_str() {
        "text/javascript" | "application/javascript" => Ok((text, false)),
        "application/json" => Ok((text, true)),
        other => Err(ModuleFailure {
            class: "RangeError",
            message: format!("Unknown module format: {other} for URL {name}"),
            code: Some("ERR_UNKNOWN_MODULE_FORMAT"),
        }),
    }
}

/// Adds `dirname`, `filename`, `main` and `resolve` to a module's `import.meta`.
pub fn import_meta(state: &Rc<State>, rt: &mut Runtime, meta: Gc, name: &str) -> JsResult<()> {
    let set = |rt: &mut Runtime, key: &str, value: Value| {
        let key = rt.key(key);
        rt.create_data_property(meta, key, value).map(|_| ())
    };
    if name.starts_with(builtins::contexts::OWN) {
        return builtins::contexts::meta_of_own(state, rt, meta, name);
    }
    if let Some(module) = name.strip_prefix(BUILTIN) {
        rt.hide_in_stacks(name);
        let name = module.strip_suffix(CHEAP).unwrap_or(module);
        let exports = state.builtin(rt, name)?;
        return set(rt, "builtin", exports);
    }
    let json = state.json.borrow_mut().remove(name);
    if let Some(text) = json {
        let value = state.parse_json_file(rt, &text, &shown(name))?;
        return set(rt, "json", value);
    }
    if let Some(values) = state.import_commonjs(rt, name)? {
        return set(rt, "exports", values);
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
        let hooks = state.module_hooks.borrow().clone();
        if let Some(hooks) = hooks {
            return state.hooked_place(rt, &hooks, &specifier, &referrer);
        }
        let url = match state.resolve(&specifier, &referrer, None) {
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
