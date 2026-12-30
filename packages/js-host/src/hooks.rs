//! `registerHooks`: scripts that say where modules are and what is in them. The chain of them is
//! `internal/module-hooks.js`; it is asked here only while there are any.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use bmux_js::host::Rooted;
use bmux_js::module::{ModuleFailure, ModuleHooks};
use bmux_js::value::Throw;
use bmux_js::{Gc, JsResult, Runtime, Value};
use bmux_js_resolve::{Error, Format, Kind, Resolved, is_in_node_modules, path_to_url, shown};
use switchy_url::Url;

use crate::builtins;
use crate::commonjs::{Program, REQUIRED, kind_of};
use crate::host::{State, without_mark};
use crate::machine::Failure;
use crate::modules::{BUILTIN, DATA, check_attributes, exception, failure, read_data, unread};
use crate::startup::Preload;
use crate::typescript::{self, Code};

/// What the engine asks instead of the host while there are hooks.
struct Hooks {
    state: Rc<State>,
    /// The functions. They go on for a module whose hooks end while it is being found.
    asked: Rooted,
}

impl ModuleHooks for Hooks {
    fn resolve(
        &self,
        rt: &mut Runtime,
        specifier: &str,
        attributes: &[(Rc<str>, Rc<str>)],
        referrer: &str,
    ) -> JsResult<(String, String)> {
        if referrer.starts_with(REQUIRED) {
            return Ok((specifier.to_string(), String::new()));
        }
        if let Some(why) = builtins::contexts::import_failure(rt.current_realm(), referrer) {
            return Err(exception(rt, &why));
        }
        let mut words = vec![specifier.to_string(), self.state.address(referrer)];
        words.extend(
            attributes
                .iter()
                .flat_map(|(key, value)| [key.to_string(), value.to_string()]),
        );
        let list = strings(rt, &words[2..]);
        let name = rt.string_value(&words[0]);
        let from = rt.string_value(&words[1]);
        let found = hooked(rt, &self.asked, "resolve", &[name, from, list])?;
        let mut found = texts(rt, &found)?.into_iter();
        let mut next = || found.next().flatten().unwrap_or_default();
        Ok((next(), next()))
    }

    fn fetch(&self, rt: &mut Runtime, name: &str, referrer: &str) -> JsResult<String> {
        let url = rt.string_value(name);
        let loaded = hooked(rt, &self.asked, "load", &[url])?;
        let mut loaded = texts(rt, &loaded)?.into_iter().flatten();
        let mut next = || loaded.next().unwrap_or_default();
        let (format, text) = (next(), next());
        self.state
            .hooked_module(name, &format, &text, referrer)
            .map_err(|why| exception(rt, &why))
    }
}

/// Calls a function that `internal/module-hooks.js` has for the host.
fn hooked(rt: &mut Runtime, hooks: &Rooted, function: &str, args: &[Value]) -> JsResult<Value> {
    let roots = rt.root_table();
    let args: Vec<Rooted> = args.iter().map(|arg| roots.root(arg.clone())).collect();
    let key = rt.key(function);
    let function = rt.get_v(&hooks.value(), key)?;
    let args: Vec<Value> = args.iter().map(Rooted::value).collect();
    rt.call(&function, &hooks.value(), &args)
}

impl State {
    /// What a referrer is called in hooks: its URL.
    fn address(&self, referrer: &str) -> String {
        if Url::parse(referrer).is_ok() && !Path::new(referrer).is_absolute() {
            return referrer.to_string();
        }
        let url = path_to_url(&self.directory.join(referrer));
        url.map_or_else(|| referrer.to_string(), Url::into_string)
    }

    /// The code that hooks gave for a file, and what kind of module that is.
    fn given(&self, path: &Path, format: &str, text: &str) -> Result<Program, ModuleFailure> {
        let text = without_mark(text);
        let said = match format {
            "module" | "module-typescript" => Some(Kind::Module),
            "commonjs" | "commonjs-typescript" => Some(Kind::CommonJs),
            _ => None,
        };
        let failure = |why| self.unread_failure(why, path, text);
        let (code, kind) = if typescript::has_elements(path) {
            self.read_elements(path, text, said).map_err(failure)?
        } else {
            let code = if format.ends_with("typescript") {
                self.read_typescript(path, text).map_err(failure)?
            } else {
                Code::plain(text.to_string())
            };
            let kind = said.unwrap_or_else(|| kind_of(&code));
            (code, kind)
        };
        let code = Rc::new(code);
        Ok(Program { code, kind })
    }

    /// The JavaScript of the module `name`, of which hooks said what is in it.
    fn hooked_module(
        &self,
        name: &str,
        format: &str,
        text: &str,
        referrer: &str,
    ) -> Result<String, ModuleFailure> {
        if format == "builtin" {
            let module = name.strip_prefix(BUILTIN);
            if module.and_then(builtins::names).is_none() {
                return Err(no_builtin(name));
            }
            return self.fetch(name, referrer);
        }
        self.note_virtual(name);
        if format == "json" {
            let text = without_mark(text).to_string();
            return Ok(self.json_module(name, text));
        }
        let path = PathBuf::from(shown(name));
        let program = self.given(&path, format, text)?;
        if program.kind == Kind::Module {
            self.compile_next(name, &program.code);
            return Ok(program.code.javascript().to_string());
        }
        let source = self.commonjs_as_module(name, path, &program.code, referrer)?;
        self.compile_next(name, &Rc::new(Code::plain(source.clone())));
        Ok(source)
    }

    /// Keeps the name of a module that is in no file, by which it can be imported again.
    fn note_virtual(&self, name: &str) {
        if !name.starts_with("file:") && !Path::new(name).is_absolute() {
            self.virtual_names.borrow_mut().insert(name.to_string());
        }
    }

    /// The main file by the hooks, if there are any: its path, URL, code and kind. No code for
    /// what is no script.
    pub fn hooked_main(
        &self,
        rt: &mut Runtime,
        hooks: &Rooted,
        path: &Path,
        url: &str,
    ) -> JsResult<(String, String, Option<Program>)> {
        let said = match self.resolver.format(path) {
            Ok(Format::JavaScript(kind) | Format::TypeScript(kind)) => kind,
            _ => None,
        };
        let preload = self.threads.preload.borrow();
        let imports = preload.iter().any(|one| matches!(one, Preload::Import(_)));
        drop(preload);
        let args = [
            rt.string_value(&path.to_string_lossy()),
            rt.string_value(url),
            Value::Bool(imports || said == Some(Kind::Module)),
        ];
        let found = hooked(rt, hooks, "main", &args)?;
        let mut found = texts(rt, &found)?.into_iter();
        let mut next = || found.next().flatten().unwrap_or_default();
        let (path, url, format, text) = (next(), next(), next(), next());
        if format == "builtin" {
            return Ok((path, url, None));
        }
        if format == "json" {
            self.parse_json_file(rt, without_mark(&text), &path)?;
            return Ok((path, url, None));
        }
        self.note_virtual(&url);
        let program = self
            .given(Path::new(&path), &format, &text)
            .map_err(|why| exception(rt, &why))?;
        Ok((path, url, Some(program)))
    }

    /// What `import.meta.resolve(specifier)` is in the module `referrer`, by the hooks.
    pub fn hooked_place(
        &self,
        rt: &mut Runtime,
        hooks: &Rooted,
        specifier: &str,
        referrer: &str,
    ) -> JsResult<Value> {
        let name = rt.root_table().root(rt.string_value(specifier));
        let from = rt.string_value(&self.address(referrer));
        hooked(rt, hooks, "where", &[name.value(), from])
    }

    /// Without `format`: the format of the module `url` for an `import`, with its source. `None`
    /// if there is no such file.
    fn read_import(
        &self,
        url: &str,
        format: Option<String>,
    ) -> Result<Option<(Option<String>, String)>, ModuleFailure> {
        if let Some(name) = url.strip_prefix(BUILTIN) {
            return match builtins::names(name) {
                Some(_) => Ok(Some((None, "builtin".to_string()))),
                None => Err(no_builtin(url)),
            };
        }
        if let Some(rest) = url.strip_prefix(DATA) {
            let (text, is_json) = read_data(url, rest)?;
            let kind = if is_json { "json" } else { "module" };
            return Ok(Some((
                Some(text),
                format.unwrap_or_else(|| kind.to_string()),
            )));
        }
        let parsed = Url::parse(url).ok();
        if let Some(parsed) = parsed.filter(|url| url.protocol() != "file:") {
            let message = format!(
                "Only URLs with a scheme in: file and data are supported by the default ESM \
                 loader. Received protocol '{}'",
                parsed.protocol()
            );
            return Err(ModuleFailure {
                class: "Error",
                message,
                code: Some("ERR_UNSUPPORTED_ESM_URL_SCHEME"),
            });
        }
        let path = PathBuf::from(shown(url));
        let own = self.resolver.format(&path).map_err(failure)?;
        no_typescript_package(own, &path)?;
        if format.is_none() && matches!(own, Format::WebAssembly | Format::Addon | Format::Unknown)
        {
            let extension = path.extension().unwrap_or_default().to_string_lossy();
            return Err(ModuleFailure {
                class: "TypeError",
                message: format!(
                    "Unknown file extension \".{extension}\" for {}",
                    path.display()
                ),
                code: Some("ERR_UNKNOWN_FILE_EXTENSION"),
            });
        }
        let Some(text) = self.read_given(&path)? else {
            return Ok(None);
        };
        let format = match (format, own) {
            (Some(format), _) => format,
            (None, Format::Json) => "json".to_string(),
            (None, own) => {
                let typed = matches!(own, Format::TypeScript(_));
                let said = named(own, false);
                let kind = match said {
                    Some(said) => return Ok(Some((Some(text), said.to_string()))),
                    None => {
                        self.given(&path, if typed { "typescript" } else { "" }, &text)?
                            .kind
                    }
                };
                let kind = if typed {
                    Format::TypeScript(Some(kind))
                } else {
                    Format::JavaScript(Some(kind))
                };
                named(kind, false).unwrap_or_default().to_string()
            }
        };
        Ok(Some((Some(text), format)))
    }

    /// The text of a file, or `None` if it cannot be read, but not for want of a permission.
    fn read_given(&self, path: &Path) -> Result<Option<String>, ModuleFailure> {
        match self.read_module(path) {
            Ok(text) => Ok(Some(text)),
            Err(Failure::System(_)) => Ok(None),
            Err(why) => Err(unread(&why, &format!("'{}'", path.display()))),
        }
    }
}

fn no_builtin(name: &str) -> ModuleFailure {
    ModuleFailure {
        class: "Error",
        message: format!("No such built-in module: {name}"),
        code: Some("ERR_UNKNOWN_BUILTIN_MODULE"),
    }
}

/// What Node calls `format`, if it does not depend on what is in the file.
const fn named(format: Format, by_require: bool) -> Option<&'static str> {
    match format {
        Format::JavaScript(Some(Kind::Module)) => Some("module"),
        Format::JavaScript(Some(Kind::CommonJs)) => Some("commonjs"),
        Format::TypeScript(Some(Kind::Module)) => Some("module-typescript"),
        Format::TypeScript(Some(Kind::CommonJs)) => Some("commonjs-typescript"),
        Format::TypeScript(None) if by_require => Some("typescript"),
        Format::Json => Some("json"),
        Format::WebAssembly => Some("wasm"),
        Format::Addon => Some("addon"),
        _ => None,
    }
}

fn text(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Option<String>> {
    match args.get(at) {
        None | Some(Value::Undefined) => Ok(None),
        Some(value) => {
            let text = rt.to_string(value)?;
            Ok(Some(rt.string_text(text)))
        }
    }
}

/// Node erases no types of files in `node_modules`.
fn no_typescript_package(format: Format, path: &Path) -> Result<(), ModuleFailure> {
    if !matches!(format, Format::TypeScript(_)) || !is_in_node_modules(path) {
        return Ok(());
    }
    Err(ModuleFailure {
        class: "Error",
        message: format!(
            "Packages cannot have TypeScript files: '{}'",
            path.display()
        ),
        code: Some("ERR_UNSUPPORTED_NODE_MODULES_TYPE_STRIPPING"),
    })
}

/// The strings in an array; `None` for what is `undefined`.
pub fn texts(rt: &mut Runtime, list: &Value) -> JsResult<Vec<Option<String>>> {
    let list = rt.root_table().root(list.clone());
    let key = rt.key("length");
    let length = rt.get_v(&list.value(), key)?;
    let length = rt.to_number(&length)?;
    let mut all = Vec::new();
    let count = (0..u32::MAX).take_while(|at| f64::from(*at) < length);
    for at in count {
        let key = rt.key(&at.to_string());
        let one = rt.get_v(&list.value(), key)?;
        all.push(text(rt, &[one], 0)?);
    }
    Ok(all)
}

fn strings(rt: &mut Runtime, all: &[String]) -> Value {
    let all = all.iter().map(|one| rt.string_value(one)).collect();
    Value::Object(rt.new_array(all))
}

/// An array of texts, with `undefined` (or `null` for the first) for what is not there.
fn pair(rt: &mut Runtime, first: Option<&str>, second: Option<&str>) -> Value {
    let first = first.map_or(Value::Null, |text| rt.string_value(text));
    let second = second.map_or(Value::Undefined, |text| rt.string_value(text));
    Value::Object(rt.new_array(vec![first, second]))
}

/// The error for what cannot be found, with the URL it would have.
fn not_found(rt: &mut Runtime, error: Error) -> Throw {
    let url = error.url.as_ref().map(|url| url.href().to_string());
    let throw = exception(rt, &failure(error));
    if let (Some(url), Throw::Value(Value::Object(object))) = (url, &throw) {
        let key = rt.key("url");
        let url = rt.string_value(&url);
        if let Err(throw) = rt.create_data_property(*object, key, url) {
            return throw;
        }
    }
    throw
}

/// The functions of `internal/module-hooks.js`.
pub fn define(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    let own = Rc::clone(state);
    rt.define_function(natives, "setModuleHooks", 1, move |rt, _, args| {
        let hooks = args
            .first()
            .filter(|hooks| !matches!(hooks, Value::Undefined));
        let hooks = hooks.map(|hooks| rt.root_table().root(hooks.clone()));
        let engine = hooks.as_ref().map(|asked| -> Rc<dyn ModuleHooks> {
            Rc::new(Hooks {
                state: Rc::clone(&own),
                asked: asked.clone(),
            })
        });
        rt.set_module_hooks(engine);
        let given = hooks.as_ref().map(Rooted::value).unwrap_or_default();
        *own.module_hooks.borrow_mut() = hooks;
        own.loader(rt, "setHooks", &[given])
    });
    // `(name, parentURL, conditions)`: `[url, format]`.
    let own = Rc::clone(state);
    rt.define_function(natives, "resolveImport", 3, move |rt, _, args| {
        let name = text(rt, args, 0)?.unwrap_or_default();
        let from = text(rt, args, 1)?.unwrap_or_default();
        let conditions = match args.get(2) {
            None | Some(Value::Undefined) => None,
            Some(list) => Some(texts(rt, list)?.into_iter().flatten().collect::<Vec<_>>()),
        };
        if let Some(url) = other_url(&name) {
            return Ok(pair(rt, Some(&url), None));
        }
        match own.resolve(&name, &from, conditions.as_deref()) {
            Ok(Resolved::File { url, path }) => {
                let format = own.resolver.format(&path).ok();
                let format = format.and_then(|format| named(format, false));
                Ok(pair(rt, Some(url.href()), format))
            }
            Ok(Resolved::Builtin(module)) => {
                let format = (!name.starts_with(BUILTIN)).then_some("builtin");
                Ok(pair(rt, Some(&format!("{BUILTIN}{module}")), format))
            }
            Err(error) => Err(not_found(rt, error)),
        }
    });
    // `(url, format)`: `[source, format]`, or `undefined` if there is no such file.
    let own = Rc::clone(state);
    rt.define_function(natives, "readImport", 2, move |rt, _, args| {
        let url = text(rt, args, 0)?.unwrap_or_default();
        let format = text(rt, args, 1)?;
        match own.read_import(&url, format) {
            Ok(None) => Ok(Value::Undefined),
            Ok(Some((source, format))) => Ok(pair(rt, source.as_deref(), Some(&format))),
            Err(why) => Err(exception(rt, &why)),
        }
    });
    // `(url, isJson, [key, value, ...])`: throws if the module cannot have these attributes.
    rt.define_function(natives, "checkAttributes", 3, |rt, _, args| {
        let url = text(rt, args, 0)?.unwrap_or_default();
        let is_json = matches!(args.get(1), Some(Value::Bool(true)));
        let words = texts(rt, &args.get(2).cloned().unwrap_or_default())?;
        let words: Vec<Rc<str>> = words.into_iter().flatten().map(Rc::from).collect();
        let (pairs, _) = words.as_chunks::<2>();
        let pairs: Vec<_> = pairs
            .iter()
            .map(|[name, value]| (Rc::clone(name), Rc::clone(value)))
            .collect();
        match check_attributes(&url, &pairs, is_json) {
            Ok(()) => Ok(Value::Undefined),
            Err(why) => Err(exception(rt, &why)),
        }
    });
    define_required(rt, state, natives);
}

/// The functions for `require`.
fn define_required(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    define_place(rt, state, natives);
    // `(filename)`: what kind of module it is, as far as its name says that.
    let own = Rc::clone(state);
    rt.define_function(natives, "formatOf", 1, move |rt, _, args| {
        let name = text(rt, args, 0)?.unwrap_or_default();
        let format = match name.strip_prefix(BUILTIN) {
            Some(module) => builtins::names(module).map(|_| "builtin"),
            None if !Path::new(&name).is_absolute() => None,
            None => own
                .resolver
                .format(Path::new(&name))
                .ok()
                .and_then(|format| named(format, true)),
        };
        Ok(format.map_or(Value::Undefined, |format| rt.string_value(format)))
    });
    // `(filename)`: `[source]`, or `undefined` if there is no such file.
    let own = Rc::clone(state);
    rt.define_function(natives, "readRequired", 1, move |rt, _, args| {
        let path = PathBuf::from(text(rt, args, 0)?.unwrap_or_default());
        if !path.is_absolute() {
            return Ok(Value::Undefined);
        }
        let format = own.resolver.format(&path).unwrap_or(Format::Unknown);
        let read = no_typescript_package(format, &path);
        match read.and_then(|()| own.read_given(&path)) {
            Ok(None) => Ok(Value::Undefined),
            Ok(Some(source)) => Ok(pair(rt, Some(&source), None)),
            Err(why) => Err(exception(rt, &why)),
        }
    });
}

fn define_place(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    // `(filename)`: `[url, format]` of a path or of a module of Node.
    let own = Rc::clone(state);
    rt.define_function(natives, "placeOf", 1, move |rt, _, args| {
        let name = text(rt, args, 0)?.unwrap_or_default();
        let path = Path::new(&name);
        if name.starts_with(BUILTIN) {
            return Ok(pair(rt, Some(&name), Some("builtin")));
        }
        if !path.is_absolute()
            && matches!(
                own.resolver.require(&name, &own.directory),
                Ok(Resolved::Builtin(_))
            )
        {
            return Ok(pair(rt, Some(&format!("{BUILTIN}{name}")), None));
        }
        let url = path.is_absolute().then(|| path_to_url(path)).flatten();
        Ok(pair(rt, Some(&url.map_or(name, Url::into_string)), None))
    });
}

/// The functions that `commonjs.js` has for what hooks gave.
pub fn define_given(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    define_place(rt, state, natives);
    // The path that a `file:` URL names.
    rt.define_function(natives, "urlToPath", 1, |rt, _, args| {
        let url = text(rt, args, 0)?.unwrap_or_default();
        let path = Some(shown(&url)).filter(|path| *path != url);
        Ok(path.map_or(Value::Undefined, |path| rt.string_value(&path)))
    });
    // `(filename, url, format, text)`: a function, or `undefined` for an ES module, which
    // `runModule` of the URL finds then.
    let own = Rc::clone(state);
    rt.define_function(natives, "compileGiven", 4, move |rt, _, args| {
        let mut word = |at| -> JsResult<String> { Ok(text(rt, args, at)?.unwrap_or_default()) };
        let (name, url, format, source) = (word(0)?, word(1)?, word(2)?, word(3)?);
        own.note_virtual(&name);
        match own.given(Path::new(&name), &format, &source) {
            Ok(program) if program.kind == Kind::CommonJs => {
                own.commonjs_function(rt, &program.code, &name)
            }
            Ok(program) => {
                own.note_virtual(&url);
                own.given_modules.borrow_mut().insert(url, program.code);
                Ok(Value::Undefined)
            }
            Err(why) => Err(exception(rt, &why)),
        }
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "givenJson", 2, move |rt, _, args| {
        let name = text(rt, args, 0)?.unwrap_or_default();
        let source = text(rt, args, 1)?.unwrap_or_default();
        own.note_virtual(&name);
        own.parse_json_file(rt, without_mark(&source), &name)
    });
}

/// `specifier` if it is a URL of which only hooks know what is there.
pub fn other_url(specifier: &str) -> Option<String> {
    if Path::new(specifier).is_absolute() {
        return None;
    }
    let url = Url::parse(specifier).ok()?;
    let known = url.protocol() == "file:" || url.protocol() == BUILTIN;
    (!known).then(|| url.into_string())
}
