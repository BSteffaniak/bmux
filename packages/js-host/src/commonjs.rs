//! `CommonJS` modules: what `commonjs.js` needs, and how `import` sees their exports.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use bmux_js::host::{HostProperty, Rooted};
use bmux_js::lexer::SyntaxError;
use bmux_js::module::{ModuleFailure, RunNow};
use bmux_js::parser::{ParseOptions, parse, parse_function_body};
use bmux_js::value::Throw;
use bmux_js::{JsError, JsResult, Runtime, Value};
use bmux_js_resolve::{
    Format, Kind, Resolved, commonjs_exports, is_in_node_modules, path_to_url, shown,
};

use crate::host::{MARK, State, position, syntax_report, without_mark};
use crate::modules::{exception, failure, unread};
use crate::typescript::{self, Code};
use switchy_url::Url;

const LOADER: &str = include_str!("commonjs.js");
/// The name of the loader, which stack traces leave out.
const LOADER_NAME: &str = "bmux:commonjs";

/// The parameters of a `CommonJS` module, which is the body of a function.
const PARAMETERS: [&str; 5] = ["exports", "require", "module", "__filename", "__dirname"];

/// A main file without any of these words cannot tell that `require` and `module` are missing.
const USES_LOADER: [&str; 7] = [
    "require",
    "module",
    "mainModule",
    "exports",
    "arguments",
    "eval",
    "\\u",
];

/// Stands before the URL of an ES module in the name of the module that `require` of it returns
/// if it has a default export.
pub const REQUIRED: &str = "bmux:required/";

/// How the code of a file is run.
pub struct Program {
    pub code: Rc<Code>,
    pub kind: Kind,
}

/// A file that `import` names and that is a `CommonJS` module.
pub struct Imported {
    path: PathBuf,
    names: Vec<String>,
}

fn parses_as_body(source: &str) -> Result<(), SyntaxError> {
    let arena = bmux_js::arena::Arena::default();
    parse_function_body(source, &arena, &PARAMETERS).map(|_| ())
}

fn parses_as_module(source: &str) -> bool {
    let options = ParseOptions {
        module: true,
        lazy: true,
        ..ParseOptions::default()
    };
    parse(source, &bmux_js::arena::Arena::default(), options).is_ok()
}

/// What a program is that says so nowhere: a `CommonJS` module unless only an ES module can
/// contain what it does.
pub fn kind_of(code: &Code) -> Kind {
    let source = code.javascript();
    if code.is_typescript_module() || parses_as_body(source).is_err() && parses_as_module(source) {
        Kind::Module
    } else {
        Kind::CommonJs
    }
}

/// The function that a `CommonJS` module is.
pub fn compile(rt: &mut Runtime, code: &Code, path: &str) -> Result<Value, JsError> {
    rt.compile_function(code.javascript(), &PARAMETERS, path)
}

impl State {
    /// Reads a JavaScript or TypeScript file that `import` or `require` names.
    pub fn program(&self, path: &Path, referrer: &str) -> Result<Program, ModuleFailure> {
        let file = || format!("'{}' imported from {}", path.display(), shown(referrer));
        let fail = |code, message| ModuleFailure {
            class: "Error",
            message,
            code,
        };
        let format = self.resolver.format(path).map_err(failure)?;
        if matches!(format, Format::TypeScript(_)) && is_in_node_modules(path) {
            let message = format!("Packages cannot have TypeScript files: {}", file());
            let code = Some("ERR_UNSUPPORTED_NODE_MODULES_TYPE_STRIPPING");
            return Err(fail(code, message));
        }
        let source = self
            .read_module(path)
            .map_err(|why| unread(&why, &file()))?;
        let has_mark = source.starts_with(MARK);
        let source = without_mark(&source);
        let (code, said) = match format {
            Format::TypeScript(kind) | Format::JavaScript(kind)
                if typescript::has_elements(path) =>
            {
                let read = self.read_elements(path, source, kind);
                let (code, kind) = read.map_err(|why| self.unread_failure(why, path, source))?;
                (code, Some(kind))
            }
            Format::TypeScript(kind) => (self.typescript_module(path, source)?, kind),
            Format::JavaScript(kind) => (Code::plain(source.to_string()).marked(has_mark), kind),
            _ => (Code::plain(source.to_string()), None),
        };
        Ok(Program {
            kind: said.unwrap_or_else(|| kind_of(&code)),
            code: Rc::new(code),
        })
    }

    /// The source of a module that exports what the `CommonJS` module `path` exports, which it
    /// runs. `name` is its name, `code` what is in the file.
    pub fn commonjs_as_module(
        &self,
        name: &str,
        path: PathBuf,
        code: &Rc<Code>,
        referrer: &str,
    ) -> Result<String, ModuleFailure> {
        if self.running.borrow().contains(&path) {
            return Err(ModuleFailure {
                class: "Error",
                message: in_cycle("import CommonJS Module", &path.to_string_lossy(), referrer),
                code: Some(CYCLE),
            });
        }
        let names = self.commonjs_names(&path, code);
        self.read.borrow_mut().insert(path.clone(), Rc::clone(code));
        let mut source = "const v=import.meta.exports;const v0=v[0],v1=v[1]".to_string();
        let mut list = "v0 as default,v1 as \"module.exports\"".to_string();
        for (at, name) in names.iter().enumerate() {
            let at = at + 2;
            let _ = write!(source, ",v{at}=v[{at}]");
            let _ = write!(list, ",v{at} as {}", quoted(name));
        }
        let _ = write!(source, ";export{{{list}}};");
        let imported = Imported { path, names };
        self.imported
            .borrow_mut()
            .insert(name.to_string(), imported);
        Ok(source)
    }

    /// The names that `import` finds in a `CommonJS` module and in those it exports again.
    fn commonjs_names(&self, path: &Path, code: &Code) -> Vec<String> {
        let mut names = BTreeSet::new();
        let mut seen = BTreeSet::from([path.to_path_buf()]);
        let mut open = vec![(path.to_path_buf(), commonjs_exports(code.javascript()))];
        while let Some((from, exports)) = open.pop() {
            names.extend(exports.names);
            for name in &exports.from {
                // What cannot be found or read says so when the module runs.
                let Ok(Resolved::File { path, .. }) = self.resolver.require(name, &from) else {
                    continue;
                };
                let format = self.resolver.format(&path);
                if !matches!(format, Ok(Format::JavaScript(kind)) if kind != Some(Kind::Module))
                    || !seen.insert(path.clone())
                {
                    continue;
                }
                if let Ok(source) = self.machine.read(&path) {
                    open.push((path, commonjs_exports(&source)));
                }
            }
        }
        names.remove("default");
        names.remove("module.exports");
        names.into_iter().collect()
    }

    /// Runs the `CommonJS` module that the module `name` stands for, if it stands for one, and
    /// returns the values it exports.
    pub fn import_commonjs(
        self: &Rc<Self>,
        rt: &mut Runtime,
        name: &str,
    ) -> JsResult<Option<Value>> {
        let Some(Imported { path, names }) = self.imported.borrow_mut().remove(name) else {
            return Ok(None);
        };
        // Errors come from the file, not from the module that stands for it.
        rt.hide_in_stacks(name);
        let names = names.iter().map(|name| rt.string_value(name)).collect();
        let names = Value::Object(rt.new_array(names));
        let file = path;
        let path = rt.string_value(&file.to_string_lossy());
        let values = self.loader(rt, "importValues", &[path, names]);
        // It ran before if this is still there; if it is required anew, it is read anew.
        self.read.borrow_mut().remove(&file);
        values.map(Some)
    }

    /// Runs the main file, whose code is `function`.
    pub fn run_main(
        self: &Rc<Self>,
        rt: &mut Runtime,
        code: &Code,
        function: Value,
        path: &str,
    ) -> JsResult<()> {
        let name = rt.string_value(path);
        if USES_LOADER
            .iter()
            .any(|word| code.javascript().contains(word))
        {
            return self.loader(rt, "runMain", &[name, function]).map(|_| ());
        }
        // Most small scripts: starting them takes no longer than it would without CommonJS.
        let roots = rt.root_table();
        let function = roots.root(function);
        let exports = roots.root(Value::Object(rt.new_object()));
        *self.plain_main.borrow_mut() = Some((path.to_string(), exports.clone()));
        let nothing = Value::Undefined;
        let directory = Path::new(path).parent().unwrap_or_else(|| Path::new(path));
        let name = roots.root(rt.string_value(path));
        let directory = rt.string_value(&directory.to_string_lossy());
        let args = [
            exports.value(),
            nothing.clone(),
            nothing,
            name.value(),
            directory,
        ];
        rt.call(&function.value(), &exports.value(), &args)
            .map(|_| ())
    }

    /// Calls a function of `commonjs.js`, which runs first if nothing needed it before.
    pub fn loader(
        self: &Rc<Self>,
        rt: &mut Runtime,
        function: &str,
        args: &[Value],
    ) -> JsResult<Value> {
        let roots = rt.root_table();
        let args: Vec<Rooted> = args.iter().map(|arg| roots.root(arg.clone())).collect();
        let loader = self.commonjs.borrow().clone();
        let loader = if let Some(loader) = loader {
            loader
        } else {
            let loader = install(rt, self)?;
            *self.commonjs.borrow_mut() = Some(loader.clone());
            let main = self.plain_main.borrow_mut().take();
            if let Some((path, exports)) = main {
                let path = rt.string_value(&path);
                self.loader(rt, "adoptMain", &[path, exports.value()])?;
            }
            loader
        };
        let key = rt.key(function);
        let function = rt.get_v(&loader.value(), key)?;
        let args: Vec<Value> = args.iter().map(Rooted::value).collect();
        rt.call(&function, &Value::Undefined, &args)
    }

    /// The function that a `CommonJS` module is.
    pub fn commonjs_function(
        &self,
        rt: &mut Runtime,
        code: &Rc<Code>,
        path: &str,
    ) -> JsResult<Value> {
        self.compile_next(path, code);
        compile(rt, code, path).map_err(|error| self.thrown(rt, error))
    }

    /// Notes that `code` is compiled now, as `name`.
    pub fn compile_next(&self, name: &str, code: &Rc<Code>) {
        let mut origins = self.origins.borrow_mut();
        if code.has_generated_code() {
            origins.insert(name.to_string(), Rc::clone(code));
        } else {
            origins.remove(name);
        }
        self.counting.compiles(name, code.is_ours());
        self.find_source_map(name, code);
        *self.compiling.borrow_mut() = (name.to_string(), Rc::clone(code));
    }

    /// What a script gets for the failure of a module it needs at once. For syntax errors, that
    /// says where they are.
    pub fn thrown(&self, rt: &mut Runtime, error: JsError) -> Throw {
        match error {
            JsError::Thrown { value, .. } => Throw::Value(value),
            JsError::Terminated(why) => Throw::Terminate(why),
            JsError::Syntax(error) => {
                let (name, code) = self.compiling.borrow().clone();
                let failure =
                    self.syntax_failure(&code.error_in_source(error), &name, code.source());
                exception(rt, &failure)
            }
        }
    }

    /// The error for a file that cannot be parsed, whose report is kept for when nothing
    /// catches it.
    pub fn syntax_failure(&self, error: &SyntaxError, name: &str, source: &str) -> ModuleFailure {
        let (line, column) = position(error, source);
        let file = shown(name);
        let message = format!("{file}:{line}:{column}: {}", error.message);
        let report = syntax_report(error, &file, source);
        *self.unreadable.borrow_mut() = (message.clone(), report);
        ModuleFailure {
            class: if error.too_deep {
                "RangeError"
            } else {
                "SyntaxError"
            },
            message,
            code: None,
        }
    }
}

const CYCLE: &str = "ERR_REQUIRE_CYCLE_MODULE";

fn in_cycle(what: &str, module: &str, from: &str) -> String {
    format!("Cannot {what} {module} in a cycle. (from {})", shown(from))
}

/// `name` as a string of JavaScript.
pub fn quoted(name: &str) -> String {
    let mut text = String::with_capacity(name.len() + 2);
    text.push('"');
    for c in name.chars() {
        match c {
            '"' | '\\' => text.extend(['\\', c]),
            '\n' | '\r' | '\u{2028}' | '\u{2029}' => {
                let _ = write!(text, "\\u{{{:x}}}", u32::from(c));
            }
            _ => text.push(c),
        }
    }
    text.push('"');
    text
}

fn text(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<String> {
    let text = rt.to_string(&args.get(at).cloned().unwrap_or_default())?;
    Ok(rt.string_text(text))
}

fn error(rt: &mut Runtime, class: &'static str, code: &'static str, message: String) -> Throw {
    let failure = ModuleFailure {
        class,
        message,
        code: Some(code),
    };
    exception(rt, &failure)
}

/// Runs `commonjs.js`; returns its functions.
fn install(rt: &mut Runtime, state: &Rc<State>) -> JsResult<Rooted> {
    let roots = rt.root_table();
    rt.hide_in_stacks(LOADER_NAME);
    let natives = roots.root(Value::Object(rt.new_object()));
    define_names(rt, state, &natives);
    define_code(rt, state, &natives);
    if let Value::Object(object) = natives.value() {
        crate::hooks::define_given(rt, state, object);
    }
    let loader = match rt.eval_script(LOADER, LOADER_NAME) {
        Ok(loader) => roots.root(loader),
        Err(error) => return Err(state.thrown(rt, error)),
    };
    let process = rt.get_global("process")?;
    let functions = rt.call(
        &loader.value(),
        &Value::Undefined,
        &[natives.value(), process],
    )?;
    Ok(roots.root(functions))
}

/// The functions about the names of files.
fn define_names(rt: &mut Runtime, state: &Rc<State>, natives: &Rooted) {
    let Value::Object(object) = natives.value() else {
        return;
    };
    let resolver = Rc::clone(state);
    rt.define_function(object, "resolve", 2, move |rt, _, args| {
        let (name, from) = (text(rt, args, 0)?, text(rt, args, 1)?);
        // The working directory is where code that is in no file requires from.
        let from = resolver
            .directory
            .join(if from.is_empty() { "[eval]" } else { &from });
        // A path beside a module that is in no file leads nowhere.
        if name.starts_with('.')
            && resolver
                .virtual_names
                .borrow()
                .contains(&text(rt, args, 1)?)
        {
            let message = format!("Cannot find module '{name}'");
            return Err(error(rt, "Error", "MODULE_NOT_FOUND", message));
        }
        let conditions = match args.get(2) {
            None | Some(Value::Undefined) => None,
            Some(list) => Some(crate::hooks::texts(rt, list)?),
        };
        let conditions: Option<Vec<String>> =
            conditions.map(|list| list.into_iter().flatten().collect());
        match resolver.resolve_required(&name, &from, conditions.as_deref()) {
            Ok(Resolved::Builtin(_)) => Ok(rt.string_value(&name)),
            Ok(Resolved::File { path, .. }) => Ok(rt.string_value(&path.to_string_lossy())),
            Err(error) => Err(exception(rt, &failure(error))),
        }
    });
    rt.define_function(object, "directories", 1, |rt, _, args| {
        let file = PathBuf::from(text(rt, args, 0)?);
        // Without a drive, a path of Windows is not whole.
        #[cfg(windows)]
        let file = std::path::absolute(&file).unwrap_or(file);
        let list = file
            .ancestors()
            .skip(1)
            .filter(|directory| !directory.ends_with("node_modules"))
            .map(|directory| rt.string_value(&directory.join("node_modules").to_string_lossy()))
            .collect();
        Ok(Value::Object(rt.new_array(list)))
    });
    rt.define_function(object, "directory", 1, |rt, _, args| {
        let file = PathBuf::from(text(rt, args, 0)?);
        let directory = file.parent().unwrap_or(&file).to_string_lossy();
        let directory = if directory.is_empty() {
            "."
        } else {
            &directory
        };
        Ok(rt.string_value(directory))
    });
    let resolver = Rc::clone(state);
    rt.define_function(object, "isBuiltin", 1, move |rt, _, args| {
        let name = text(rt, args, 0)?;
        let found = resolver.resolver.require(&name, &resolver.directory);
        Ok(Value::Bool(
            !Path::new(&name).is_absolute() && matches!(found, Ok(Resolved::Builtin(_))),
        ))
    });
    let builtins = Rc::clone(state);
    rt.define_function(object, "builtin", 1, move |rt, _, args| {
        let name = text(rt, args, 0)?;
        builtins.builtin(rt, name.strip_prefix("node:").unwrap_or(&name))
    });
    rt.define_function(object, "failure", 3, |rt, _, args| {
        let class = match text(rt, args, 0)?.as_str() {
            "TypeError" => "TypeError",
            _ => "Error",
        };
        let message = text(rt, args, 2)?;
        let error = rt.new_error(class, &message);
        if let Value::Object(object) = error {
            let key = rt.key("code");
            rt.create_data_property(object, key, args.get(1).cloned().unwrap_or_default())?;
        }
        Ok(error)
    });
}

/// The functions that read and run files.
fn define_code(rt: &mut Runtime, state: &Rc<State>, natives: &Rooted) {
    let Value::Object(object) = natives.value() else {
        return;
    };
    let programs = Rc::clone(state);
    rt.define_function(object, "compile", 1, move |rt, _, args| {
        let name = text(rt, args, 0)?;
        let path = PathBuf::from(&name);
        let read = programs.read.borrow_mut().remove(&path);
        let program = read.map_or_else(
            || {
                let program = programs.program(&path, &name);
                if let Ok(program) = &program {
                    programs.counting.marks(&name, program.code.has_mark());
                }
                program
            },
            |code| {
                Ok(Program {
                    code,
                    kind: Kind::CommonJs,
                })
            },
        );
        match program {
            Ok(program) if program.kind == Kind::CommonJs => {
                programs.commonjs_function(rt, &program.code, &name)
            }
            Ok(_) => Ok(Value::Undefined),
            Err(failure) => Err(exception(rt, &failure)),
        }
    });
    let compiler = Rc::clone(state);
    rt.define_function(object, "compileText", 2, move |rt, _, args| {
        let (code, name) = (text(rt, args, 0)?, text(rt, args, 1)?);
        compiler.commonjs_function(rt, &Rc::new(Code::plain(code)), &name)
    });
    let reader = Rc::clone(state);
    rt.define_function(object, "json", 1, move |rt, _, args| {
        let name = text(rt, args, 0)?;
        let source = reader
            .read_module(Path::new(&name))
            .map_err(|why| exception(rt, &unread(&why, &format!("'{name}'"))))?;
        reader.parse_json_file(rt, &source, &name)
    });
    // `(filename, function, exports, require, module, dirname)`.
    let runner = Rc::clone(state);
    rt.define_function(object, "run", 6, move |rt, _, args| {
        let arg = |at: usize| args.get(at).cloned().unwrap_or_default();
        let path = PathBuf::from(text(rt, args, 0)?);
        let first = runner.running.borrow_mut().insert(path.clone());
        let result = rt.call(&arg(1), &arg(2), &[arg(2), arg(3), arg(4), arg(0), arg(5)]);
        if first {
            runner.running.borrow_mut().remove(&path);
        }
        if matches!(result, Err(Throw::Terminate(_))) {
            runner.interrupted.borrow_mut().insert(path);
        }
        result
    });
    let interrupted = Rc::clone(state);
    rt.define_function(object, "wasInterrupted", 1, move |rt, _, args| {
        let path = PathBuf::from(text(rt, args, 0)?);
        Ok(Value::Bool(
            interrupted.interrupted.borrow_mut().remove(&path),
        ))
    });
    let modules = Rc::clone(state);
    rt.define_function(object, "runModule", 2, move |rt, _, args| {
        let name = text(rt, args, 0)?;
        let mut word = |at: usize| match args.get(at) {
            Some(Value::Undefined) | None => Ok(None),
            Some(_) => text(rt, args, at).map(Some),
        };
        let (from, url) = (word(1)?, word(2)?);
        modules.run_module(rt, &name, from.as_deref(), url)
    });
}

impl State {
    /// Runs the ES module in the file `path` for a `require` in `from`; returns its namespace.
    /// Without `from`, returns the namespace of the module that says of itself that it is one,
    /// which compilers look for before they take the default export for the whole module.
    /// `url` is that of the file, if hooks say another.
    fn run_module(
        &self,
        rt: &mut Runtime,
        path: &str,
        from: Option<&str>,
        url: Option<String>,
    ) -> JsResult<Value> {
        let url = url.or_else(|| path_to_url(Path::new(path)).map(Url::into_string));
        let url = url.unwrap_or_else(|| path.to_string());
        let name = if from.is_some() {
            url
        } else {
            format!("{REQUIRED}{url}")
        };
        let from = from.unwrap_or(path);
        match rt.run_module_now(&name, from) {
            Ok(RunNow::Done(namespace)) => Ok(namespace),
            Ok(RunNow::Waits(module)) => {
                let message = format!(
                    "require() cannot be used on an ES module that waits (top-level await), or \
                     imports one that does. Use import() instead.\n  From {}\n  Requiring {}\n  \
                     Waiting {}",
                    shown(from),
                    shown(path),
                    shown(&module),
                );
                Err(error(rt, "Error", "ERR_REQUIRE_ASYNC_MODULE", message))
            }
            Ok(RunNow::Running { module, importer }) => {
                let module = shown(&module);
                let what = match (
                    &importer,
                    self.running.borrow().contains(Path::new(&*module)),
                ) {
                    (None, _) => "require() ES Module",
                    (Some(_), true) => "import CommonJS Module",
                    (Some(_), false) => "import Module",
                };
                let message = in_cycle(what, &module, importer.as_deref().unwrap_or(from));
                Err(error(rt, "Error", CYCLE, message))
            }
            Err(error) => Err(self.thrown(rt, error)),
        }
    }
}

/// Gives code that is in no file what modules have as parameters: `require` and the rest as
/// globals, made when one of them is first used.
pub fn define_globals(rt: &mut Runtime, state: &Rc<State>) -> JsResult<()> {
    let global = Value::Object(rt.global_object());
    for name in PARAMETERS {
        let values = Rc::clone(state);
        let get = rt.create_function(name, 0, move |rt, _, _| {
            let made = values.evaluated.borrow().clone();
            let made = if let Some(made) = made {
                made
            } else {
                let name = if values.threads.worker.is_some() {
                    "[worker eval]"
                } else {
                    "[eval]"
                };
                let file = values.directory.join(name);
                let file = rt.string_value(&file.to_string_lossy());
                let made = values.loader(rt, "evaluated", &[file])?;
                let made = rt.root_table().root(made);
                *values.evaluated.borrow_mut() = Some(made.clone());
                made
            };
            let key = rt.key(name);
            rt.get_v(&made.value(), key)
        });
        let get = rt.root_table().root(get);
        let set = rt.create_function(name, 1, move |rt, _, args| {
            let global = Value::Object(rt.global_object());
            let property = HostProperty {
                value: args.first().cloned(),
                writable: true,
                enumerable: true,
                configurable: true,
                ..HostProperty::default()
            };
            rt.define_host_property(&global, name, property)?;
            Ok(Value::Undefined)
        });
        let property = HostProperty {
            get: Some(get.value()),
            set: Some(set),
            configurable: true,
            ..HostProperty::default()
        };
        rt.define_host_property(&global, name, property)?;
    }
    Ok(())
}

/// Takes them back, for ES modules, which have none.
pub fn remove_globals(rt: &mut Runtime) -> JsResult<()> {
    let global = rt.global_object();
    for name in PARAMETERS {
        let key = rt.key(name);
        rt.delete(global, key)?;
    }
    Ok(())
}
