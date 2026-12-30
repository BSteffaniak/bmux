//! Script, eval and dynamic function entry points, and the test262 host hooks.

use std::rc::Rc;
use std::sync::Arc;

use super::{Frame, JsError, Ret, Runtime};
use crate::atoms::names;
use crate::bytecode::{FunctionCode, Placement, ScopeDesc};
use crate::compiler::{Compiler, EvalEnv};
use crate::parser::{ParseOptions, parse, parse_function_body, parse_with_private_names};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, Throw, Val, Value};

/// The flavor of function created by a `Function`-like constructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicKind {
    /// `Function`
    Normal,
    /// `GeneratorFunction`
    Generator,
    /// `AsyncFunction`
    Async,
    /// `AsyncGeneratorFunction`
    AsyncGenerator,
}

/// What a string compilation the host is asked about is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileKind {
    /// `eval(x)` called directly.
    DirectEval,
    /// `eval` called any other way.
    IndirectEval,
    /// A function constructor (`Function`, `GeneratorFunction`, ...).
    Function(DynamicKind),
}

/// A string compilation the host's [`CompileHook`] decides on.
#[derive(Debug)]
pub struct CompileRequest<'a> {
    /// What compiles.
    pub kind: CompileKind,
    /// For `eval`: its argument, whatever its type. For a function constructor:
    /// `undefined` (see `source`).
    pub code: &'a Value,
    /// For a function constructor: the assembled source text. Empty for `eval`.
    pub source: &'a str,
    /// For a function constructor: its arguments as passed (parameters, then the body).
    pub args: &'a [Value],
    /// The realm compiling (the `eval` or function constructor's realm), whose hook this is.
    pub realm: super::Realm,
}

/// The host's `HostGetCodeForEval` and `HostEnsureCanCompileStrings`, in one call.
///
/// For `eval`, `Ok(Some)` is the code to evaluate (a string argument, or the code an object such as a Trusted
/// Types `TrustedScript` stands for) and `Ok(None)` makes `eval` return its argument
/// unevaluated; for a function constructor the value is ignored. An error refuses the
/// compilation and is thrown (an `EvalError`, say).
pub type CompileHook = Rc<dyn Fn(&mut Runtime, &CompileRequest<'_>) -> JsResult<Option<JsStr>>>;

/// What [`Runtime::eval_input`] left.
#[derive(Debug, Clone)]
pub enum InputValue {
    /// The script ran to its end: its completion value.
    Done(Value),
    /// The script contains a top-level `await`: the promise of its completion value.
    Awaiting(Value),
}

/// A compiled classic script of one runtime ([`Runtime::compile_kept_script`]).
///
/// Functions are compiled when they are first called; then their code stays here for later runs.
/// It is gone with the last clone of this and the last function that a run has made.
#[derive(Clone, Debug)]
pub struct CompiledScript {
    code: Arc<crate::bytecode::Code>,
    /// The runtime that compiled it: the code names its atoms. (What this holds is one of the
    /// things a runtime has for itself.)
    runtime: Rc<std::cell::Cell<Option<std::time::Instant>>>,
}

impl CompiledScript {
    pub(super) fn script(&self) -> &crate::bytecode::Script {
        &self.code.script
    }
}

impl Runtime {
    /// The code `eval` evaluates for `argument` (its string, or what the host's hook makes
    /// of it), or `None` when `eval` returns it as it is.
    pub(crate) fn code_for_eval(
        &mut self,
        argument: &Value,
        kind: CompileKind,
    ) -> JsResult<Option<JsStr>> {
        let Some(hook) = self.compile_hook.clone() else {
            return Ok(match argument {
                Value::String(s) => Some(*s),
                _ => None,
            });
        };
        hook(
            self,
            &CompileRequest {
                kind,
                code: argument,
                source: "",
                args: &[],
                realm: self.current_realm(),
            },
        )
    }

    fn compile_script(
        &mut self,
        source: &str,
        name: &str,
    ) -> Result<Rc<FunctionCode>, crate::lexer::SyntaxError> {
        self.compile_script_shared(&std::sync::Arc::from(source), name, false)
    }

    /// [`Runtime::compile_script`] of a source the code keeps (no copy).
    fn compile_script_shared(
        &mut self,
        source: &std::sync::Arc<str>,
        name: &str,
        top_level_await: bool,
    ) -> Result<Rc<FunctionCode>, crate::lexer::SyntaxError> {
        let script = crate::bytecode::Script::of(Arc::clone(source), Arc::from(name), None);
        self.compile_program_of(source, script, top_level_await)
    }

    fn compile_program_of(
        &mut self,
        source: &Arc<str>,
        script: crate::bytecode::Script,
        top_level_await: bool,
    ) -> Result<Rc<FunctionCode>, crate::lexer::SyntaxError> {
        let arena = self.take_arena();
        let r = parse(
            source,
            &arena,
            ParseOptions {
                lazy: true,
                top_level_await,
                ..ParseOptions::default()
            },
        )
        .and_then(|program| {
            let source_kept = Arc::clone(source);
            let mut c = Compiler::in_script(
                &mut self.atoms,
                &arena,
                source,
                source_kept,
                Arc::new(script),
            )
            .counted_new(self.coverage.as_deref_mut());
            c.compile_program(&program).map(FunctionCode::new)
        });
        self.put_arena(arena);
        if let Ok(code) = &r {
            self.note_code(code);
        }
        r
    }

    fn push_code_frame(
        &mut self,
        code: Rc<FunctionCode>,
        env: Option<Gc>,
        this: Value,
        ret: Ret,
    ) -> JsResult<()> {
        if self.frames.len() >= self.max_call_depth {
            return self.range_error("Maximum call stack size exceeded");
        }
        let base = self.stack.len();
        self.stack
            .resize(base + code.num_regs() as usize, Val::UNDEFINED);
        self.frames.push(Frame {
            code,
            pc: 0,
            base,
            env,
            env_depth: 0,
            this: Val::from(this),
            callee: None,
            new_target: Val::UNDEFINED,
            argc: 0,
            ret,
            coroutine: None,
            async_promise: None,
            construct: false,
            realm: self.realm,
        });
        self.check_code_realm();
        Ok(())
    }

    /// Runs a classic script and returns its completion value. With a script code cache
    /// ([`Runtime::set_script_code_cache`]) that accepts the source, compiled code is taken
    /// from or offered to the cache (and offered again when the runtime is dropped if functions
    /// in it were compiled lazily since).
    ///
    /// # Errors
    ///
    /// * The script has a syntax error, throws, or exceeds a limit.
    pub fn eval_script(&mut self, source: &str, name: &str) -> Result<Value, JsError> {
        self.enter_host_call();
        let compiling = crate::probe::phase(crate::probe::Phase::Compile);
        let code = match self
            .script_code_cache
            .clone()
            .filter(|c| c.accepts(source) && !self.counts(name))
        {
            Some(cache) => {
                // The code keeps the cache's copy of the source, or shares its own with it.
                let cached = cache.lookup_shared(source).and_then(|(bytes, shared)| {
                    let code =
                        crate::code_cache::deserialize_shared(&bytes, &mut self.atoms, &shared)?;
                    // The cache keeps the tree for later loads of the same bytes.
                    let kept = crate::code_cache::KeptCode::of_script(&bytes, &code);
                    cache.keep_code(&shared, &bytes, kept);
                    Some(code)
                });
                let code = if let Some(code) = cached {
                    self.note_code(&code);
                    code
                } else {
                    let shared = std::sync::Arc::<str>::from(source);
                    let code = self
                        .compile_script_shared(&shared, name, false)
                        .map_err(Self::compile_failure)?;
                    if let Some(bytes) = crate::code_cache::serialize_shared(&code, &self.atoms) {
                        cache.store_blob(&shared, bytes);
                    }
                    code
                };
                self.cached_code.push(super::CachedCode {
                    cache,
                    code: Some(code.clone()),
                    module: 0,
                });
                code
            }
            None => self
                .compile_script(source, name)
                .map_err(Self::compile_failure)?,
        };
        drop(compiling);
        let _running = crate::probe::phase(crate::probe::Phase::Run);
        let this = Value::Object(self.intrinsics.global);
        let r = self
            .push_code_frame(code, None, this, Ret::Native)
            .and_then(|()| self.run(None));
        match r {
            Ok(v) => {
                self.scratch.push(v.clone());
                Ok(v)
            }
            Err(t) => Err(self.js_error_from(t)),
        }
    }

    /// Runs a script the way a prompt runs each input: `let`, `const` and `class` names of
    /// earlier scripts may be declared again, and with `top_level_await` an `await` is allowed
    /// outside functions (where the name `await` is not).
    ///
    /// # Errors
    ///
    /// * The script has a syntax error, throws before its first `await`, or exceeds a limit.
    pub fn eval_input(
        &mut self,
        source: &str,
        name: &str,
        top_level_await: bool,
    ) -> Result<InputValue, JsError> {
        self.enter_host_call();
        let code = self
            .compile_script_shared(&std::sync::Arc::from(source), name, top_level_await)
            .map_err(Self::compile_failure)?;
        let promise = code.is_async.then(|| self.new_promise_object());
        let this = Value::Object(self.intrinsics.global);
        self.redeclare = true;
        let result = self
            .push_code_frame(code, None, this, Ret::Native)
            .and_then(|()| {
                if let Some(frame) = self.frames.last_mut() {
                    frame.async_promise = promise;
                }
                self.run(None)
            });
        self.redeclare = false;
        let value = result.map_err(|t| self.js_error_from(t))?;
        let Some(promise) = promise else {
            self.scratch.push(value.clone());
            return Ok(InputValue::Done(value));
        };
        // The host reports the error itself: the promise counts as handled.
        self.perform_then_internal(
            promise,
            crate::object::ReactionHandler::Callable(None),
            crate::object::ReactionHandler::Callable(None),
        );
        self.scratch.push(Value::Object(promise));
        Ok(InputValue::Awaiting(Value::Object(promise)))
    }

    /// Whether `source` is a script, without running it (`top_level_await` as for
    /// [`Self::eval_input`]).
    ///
    /// # Errors
    ///
    /// * Its syntax error (see [`crate::lexer::SyntaxError::is_unfinished`]).
    pub fn check_input(
        &mut self,
        source: &str,
        top_level_await: bool,
    ) -> Result<(), crate::lexer::SyntaxError> {
        let arena = self.take_arena();
        let result = parse(
            source,
            &arena,
            ParseOptions {
                top_level_await,
                ..ParseOptions::default()
            },
        )
        .map(|_| ());
        self.put_arena(arena);
        result
    }

    /// Forgets the queued jobs: for a host that gives up on what they belong to.
    pub fn clear_jobs(&mut self) {
        self.jobs.clear();
    }

    /// Compiles a classic script to bytes that [`Runtime::eval_script_bytes`] (in this or any
    /// other runtime) evaluates without parsing or compiling again.
    ///
    /// # Errors
    ///
    /// * The script has a syntax error.
    pub fn compile_script_bytes(&mut self, source: &str, name: &str) -> Result<Vec<u8>, JsError> {
        let code = self
            .compile_script(source, name)
            .map_err(Self::compile_failure)?;
        Ok(crate::code_cache::serialize(&code, &self.atoms))
    }

    /// Evaluates a classic script like [`Runtime::eval_script`], also returning its compiled
    /// code as bytes for [`Runtime::eval_script_bytes`] (`None` on a syntax error).
    pub fn eval_script_keeping_bytes(
        &mut self,
        source: &str,
        name: &str,
    ) -> (Result<Value, JsError>, Option<Vec<u8>>) {
        self.enter_host_call();
        let code = match self.compile_script(source, name) {
            Ok(code) => code,
            Err(e) => return (Err(Self::compile_failure(e)), None),
        };
        let bytes = crate::code_cache::serialize(&code, &self.atoms);
        let this = Value::Object(self.intrinsics.global);
        let r = self
            .push_code_frame(code, None, this, Ret::Native)
            .and_then(|()| self.run(None));
        let r = match r {
            Ok(v) => {
                self.scratch.push(v.clone());
                Ok(v)
            }
            Err(t) => Err(self.js_error_from(t)),
        };
        (r, Some(bytes))
    }

    /// Evaluates a classic script from [`Runtime::compile_script_bytes`]; `source` must be the
    /// text the bytes were compiled from. `None` when the bytes are malformed or from another
    /// format version (compile the source instead).
    pub fn eval_script_bytes(
        &mut self,
        bytes: &[u8],
        source: &str,
    ) -> Option<Result<Value, JsError>> {
        let code = crate::code_cache::deserialize(bytes, &mut self.atoms, source)?;
        self.note_code(&code);
        self.enter_host_call();
        let this = Value::Object(self.intrinsics.global);
        let r = self
            .push_code_frame(code, None, this, Ret::Native)
            .and_then(|()| self.run(None));
        Some(match r {
            Ok(v) => {
                self.scratch.push(v.clone());
                Ok(v)
            }
            Err(t) => Err(self.js_error_from(t)),
        })
    }

    /// Compiles a classic script that [`Runtime::run_compiled_script`] runs any number of times.
    /// Its text is from `placement`.
    ///
    /// The runtime keeps the last ones, and gives them out again for the same text, name and
    /// placement: as long as they take at most a sixteenth of the heap's bound (and 64 MiB), and
    /// the heap has room.
    ///
    /// # Errors
    ///
    /// * The script has a syntax error.
    pub fn compile_kept_script(
        &mut self,
        source: &Arc<str>,
        name: &str,
        placement: Option<Arc<Placement>>,
    ) -> Result<CompiledScript, JsError> {
        self.enter_host_call();
        self.bound_kept_scripts();
        if let Some(script) = self.kept_scripts.get(source, name, placement.as_deref()) {
            return Ok(script);
        }
        let _compiling = crate::probe::phase(crate::probe::Phase::Compile);
        let mut script =
            crate::bytecode::Script::of(Arc::clone(source), Arc::from(name), placement);
        script.instances = Some(Arc::clone(&self.instances));
        let code = self
            .compile_program_of(source, script, false)
            .map_err(Self::compile_failure)?;
        let script = CompiledScript {
            code: code.shared(),
            runtime: Rc::clone(&self.deadline),
        };
        self.kept_scripts.keep(&script);
        Ok(script)
    }

    /// Runs a script in the current realm and returns its completion value. Each run has its own
    /// instance of the code, so realms share nothing but what was compiled.
    ///
    /// # Errors
    ///
    /// * The script throws, or exceeds a limit.
    ///
    /// # Panics
    ///
    /// * Another runtime compiled the script.
    pub fn run_compiled_script(&mut self, script: &CompiledScript) -> Result<Value, JsError> {
        assert!(
            Rc::ptr_eq(&script.runtime, &self.deadline),
            "the script is another runtime's"
        );
        self.enter_host_call();
        let this = Value::Object(self.intrinsics.global);
        let r = self
            .push_code_frame(
                FunctionCode::new(Arc::clone(&script.code)),
                None,
                this,
                Ret::Native,
            )
            .and_then(|()| self.run(None));
        match r {
            Ok(v) => {
                self.scratch.push(v.clone());
                Ok(v)
            }
            Err(t) => Err(self.js_error_from(t)),
        }
    }

    /// Compiles `source` as the body of a function with these parameters (distinct names), and
    /// returns the function. Unlike with `Function`, the text is no code from a string to the
    /// host's hook, and stack traces name `name` and the lines and columns of `source`.
    ///
    /// # Errors
    ///
    /// * The source has a syntax error.
    pub fn compile_function(
        &mut self,
        source: &str,
        parameters: &[&str],
        name: &str,
    ) -> Result<Value, JsError> {
        self.compile_placed_function(source, parameters, name, None)
    }

    /// [`Runtime::compile_function`] of a body that is from `placement`.
    ///
    /// # Errors
    ///
    /// * The source has a syntax error.
    pub fn compile_placed_function(
        &mut self,
        source: &str,
        parameters: &[&str],
        name: &str,
        placement: Option<Arc<Placement>>,
    ) -> Result<Value, JsError> {
        self.enter_host_call();
        let _compiling = crate::probe::phase(crate::probe::Phase::Compile);
        let arena = self.take_arena();
        let compiled = parse_function_body(source, &arena, parameters).and_then(|function| {
            Compiler::placed(
                &mut self.atoms,
                &arena,
                source,
                Arc::from(source),
                Arc::from(name),
                placement,
            )
            .counted_new(self.coverage.as_deref_mut())
            .compile_function(arena.alloc(function), None)
            .map(FunctionCode::new)
        });
        self.put_arena(arena);
        let code = compiled.map_err(Self::compile_failure)?;
        self.note_code(&code);
        let function = Value::Object(self.make_closure(code, None, None));
        self.scratch.push(function.clone());
        Ok(function)
    }

    /// Calls a function from the host.
    ///
    /// # Errors
    ///
    /// * The function throws or a limit is exceeded.
    pub fn call_function(
        &mut self,
        f: &Value,
        this: &Value,
        args: &[Value],
    ) -> Result<Value, JsError> {
        self.enter_host_call();
        self.scratch.push(f.clone());
        self.scratch.push(this.clone());
        self.scratch.extend(args.iter().cloned());
        match self.call(f, this, args) {
            Ok(v) => {
                self.scratch.push(v.clone());
                Ok(v)
            }
            Err(t) => Err(self.js_error_from(t)),
        }
    }

    /// Drains the job queue (promise reactions and host callbacks).
    ///
    /// # Errors
    ///
    /// * A step or heap limit is exceeded.
    pub fn run_jobs(&mut self) -> Result<(), JsError> {
        self.run_jobs_raw().map_err(|t| self.js_error_from(t))
    }

    /// Exceptions thrown by jobs since the last call.
    pub fn take_job_errors(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.job_errors)
    }

    /// Queues a host callback job, for the async context of now.
    pub fn enqueue_callback(&mut self, f: Value, args: Vec<Value>) {
        let context = self.async_context;
        self.enqueue_job(super::Job::Callback(f, args, context));
    }

    /// `PerformEval` for indirect eval.
    pub(crate) fn indirect_eval(&mut self, s: JsStr) -> JsResult<Value> {
        let src = s.to_rust_string(&self.heap);
        let placement = self.derived_placement();
        let arena = self.take_arena();
        let compiled = parse(
            &src,
            &arena,
            ParseOptions {
                lazy: true,
                ..ParseOptions::default()
            },
        )
        .and_then(|program| {
            let mut c = Compiler::placed(
                &mut self.atoms,
                &arena,
                &src,
                std::sync::Arc::from(src.as_str()),
                std::sync::Arc::from("eval"),
                placement,
            );
            c.compile_eval(&program, &[], false, false)
                .map(FunctionCode::new)
        });
        self.put_arena(arena);
        let code = match compiled {
            Ok(c) => c,
            Err(e) => return self.compile_error(&e),
        };
        self.note_code(&code);
        let this = Value::Object(self.intrinsics.global);
        self.push_code_frame(code, None, this, Ret::Native)?;
        self.run(None)
    }

    /// Direct eval: compiles against the caller's scope and pushes a frame returning into the
    /// caller's register `dst`. Returns whether a frame was pushed.
    #[allow(clippy::similar_names)] // Names mirror the intrinsics they hold.
    pub(crate) fn push_direct_eval(
        &mut self,
        s: JsStr,
        desc: &ScopeDesc,
        dst: u16,
    ) -> JsResult<bool> {
        let arena = self.take_arena();
        let r = self.push_direct_eval_in(&arena, s, desc, dst);
        self.put_arena(arena);
        r
    }

    #[allow(clippy::similar_names)] // Names mirror the intrinsics they hold.
    fn push_direct_eval_in(
        &mut self,
        arena: &crate::arena::Arena,
        s: JsStr,
        desc: &ScopeDesc,
        dst: u16,
    ) -> JsResult<bool> {
        let src = s.to_rust_string(&self.heap);
        let caller = self.frames.last().expect("frame");
        let options = ParseOptions {
            strict: desc.strict,
            allow_new_target: desc.new_target,
            allow_super_property: desc.super_property,
            allow_super_call: desc.super_call,
            in_class_field: desc.class_field,
            private_names_visible: !desc.private_names.is_empty(),
            lazy: true,
            ..ParseOptions::default()
        };
        let program = match parse_with_private_names(&src, arena, options, &desc.private_names) {
            Ok(p) => p,
            Err(e) => return self.compile_error(&e),
        };
        // Sloppy eval code in a parameter list may not declare `arguments` (its variables
        // would land in the parameter scope).
        if desc.in_params
            && !program.strict
            && (crate::compiler::var_declared_names(program.body)
                .iter()
                .any(|n| &**n == "arguments"))
        {
            return self.syntax_error("eval code in parameters may not declare 'arguments'");
        }
        // Nor redeclare a parameter (or another binding of the parameter scope).
        if (desc.in_params || desc.in_arrow_params) && !program.strict {
            let vars = crate::compiler::var_declared_names(program.body);
            let mut env = self.frames.last().and_then(|f| f.env);
            while let Some(e) = env {
                let (names, var_scope, parent) = {
                    let en = self.heap.env(e);
                    (en.names().cloned(), en.var_scope, en.parent)
                };
                if let Some(names) = names {
                    for v in &vars {
                        let a = self.atoms.intern_str(v);
                        if names.contains(&a) {
                            return self.syntax_error(&format!(
                                "eval code in parameters may not redeclare '{v}'"
                            ));
                        }
                    }
                }
                if var_scope {
                    break;
                }
                env = parent;
            }
        }
        // Describe the caller's environment chain for name resolution.
        let mut outer = Vec::new();
        let mut env = caller.env;
        while let Some(e) = env {
            let en = self.heap.env(e);
            let names = en.names().cloned();
            outer.push(EvalEnv {
                names: names.unwrap_or_else(|| Arc::from(Vec::new())),
                is_with: en.with_object.is_some(),
            });
            env = en.parent;
        }
        let (env, this, callee, new_target) = (
            caller.env,
            caller.this.clone(),
            caller.callee,
            caller.new_target.clone(),
        );
        let (source, name) = (Arc::from(src.as_str()), Arc::from("eval"));
        let placement = self.derived_placement();
        let mut c = Compiler::placed(&mut self.atoms, arena, &src, source, name, placement);
        let compiled = c.compile_eval(&program, &outer, true, desc.this_in_env);
        drop(c);
        let code = match compiled {
            Ok(c) => FunctionCode::new(c),
            Err(e) => return self.compile_error(&e),
        };
        self.note_code(&code);
        if self.frames.len() >= self.max_call_depth {
            return self.range_error("Maximum call stack size exceeded");
        }
        let base = self.stack.len();
        self.stack
            .resize(base + code.num_regs() as usize, Val::UNDEFINED);
        self.frames.push(Frame {
            code,
            pc: 0,
            base,
            env,
            env_depth: 0,
            this,
            callee,
            new_target,
            argc: 0,
            ret: Ret::Reg(dst),
            coroutine: None,
            async_promise: None,
            construct: false,
            realm: self.realm,
        });
        self.check_code_realm();
        Ok(true)
    }

    /// `CreateDynamicFunction`.
    pub(crate) fn create_dynamic_function(
        &mut self,
        args: &[Value],
        nt: Option<&Value>,
        kind: DynamicKind,
    ) -> JsResult<Value> {
        let arena = self.take_arena();
        let r = self.create_dynamic_function_in(&arena, args, nt, kind);
        self.put_arena(arena);
        r
    }

    fn create_dynamic_function_in(
        &mut self,
        arena: &crate::arena::Arena,
        args: &[Value],
        nt: Option<&Value>,
        kind: DynamicKind,
    ) -> JsResult<Value> {
        let (prefix, default_proto) = match kind {
            DynamicKind::Normal => ("function", self.intrinsics.function_prototype),
            DynamicKind::Generator => ("function*", self.intrinsics.generator_function_prototype),
            DynamicKind::Async => ("async function", self.intrinsics.async_function_prototype),
            DynamicKind::AsyncGenerator => (
                "async function*",
                self.intrinsics.async_generator_function_prototype,
            ),
        };
        let mut params = Vec::new();
        let body = if args.is_empty() {
            JsStr::empty(&self.heap)
        } else {
            for a in &args[..args.len() - 1] {
                let s = self.to_string(a)?;
                params.push(source_text(s.units(&self.heap)));
            }
            self.to_string(&args[args.len() - 1])?
        };
        let p = params.join(",");
        let body = source_text(body.units(&self.heap));
        let source = format!("{prefix} anonymous({p}\n) {{\n{body}\n}}");
        if let Some(hook) = self.compile_hook.clone() {
            hook(
                self,
                &CompileRequest {
                    kind: CompileKind::Function(kind),
                    code: &Value::Undefined,
                    source: &source,
                    args,
                    realm: self.current_realm(),
                },
            )?;
        }
        // Parameters and body must each parse on their own (the parameters here, the body below).
        let check_params = format!("({prefix} anonymous({p}\n) {{}})");
        match parse(&check_params, arena, ParseOptions::default()) {
            Ok(prog) if prog.body.len() == 1 => {}
            Err(e) if e.too_deep => return self.compile_error(&e),
            _ => return self.syntax_error("invalid function parameters"),
        }
        // The body must parse on its own as a function body. With the parameters checked above,
        // it does exactly when the wrapped source below is one function expression that spans the
        // whole wrapper: then its body runs from the `{` written after the parameters to the `}`
        // written after the body, which is the body text alone (text that closed the function
        // early would leave something after it, or another expression around it). So the body is
        // parsed once.
        let wrapped = format!("({source})");
        let program = match parse(
            &wrapped,
            arena,
            ParseOptions {
                lazy: true,
                ..ParseOptions::default()
            },
        ) {
            Ok(p) => p,
            Err(e) => return self.compile_error(&e),
        };
        let whole =
            crate::lexer::Span::new(1, u32::try_from(wrapped.len() - 1).unwrap_or(u32::MAX));
        let single = program.body.len() == 1;
        let func = match program.body.first() {
            Some(crate::ast::Stmt::Expr(e, _)) if single => match e.unparen() {
                crate::ast::Expr::Function(f) if f.span == whole => *f,
                _ => return self.syntax_error("invalid function body"),
            },
            _ => return self.syntax_error("invalid function body"),
        };
        let placement = self.derived_placement();
        let mut c = Compiler::placed(
            &mut self.atoms,
            arena,
            &wrapped,
            std::sync::Arc::from(wrapped.as_str()),
            std::sync::Arc::from("anonymous"),
            placement,
        );
        let compiled = c
            .compile_function(func, Some(crate::string::ConstStr::from("anonymous")))
            .map(FunctionCode::new);
        drop(c);
        let code = match compiled {
            Ok(c) => c,
            Err(e) => return self.compile_error(&e),
        };
        self.note_code(&code);
        let nt = nt
            .cloned()
            .or_else(|| self.current_callee().map(Value::Object));
        let proto = self.proto_from_ctor(nt.as_ref(), default_proto)?;
        let f = self.make_closure(code, None, None);
        self.heap.set_proto(f, Some(proto), &self.shapes);
        Ok(Value::Object(f))
    }

    /// The function object of the currently running native function.
    pub(crate) const fn current_callee(&self) -> Option<Gc> {
        self.current_native
    }

    /// A `URIError` completion.
    pub(crate) fn uri_error<T>(&mut self, msg: &str) -> JsResult<T> {
        let p = self.intrinsics.uri_error_prototype;
        Err(Throw::Value(self.make_error(p, msg)))
    }

    /// Installs `print` and `$262` for the test262 harness.
    pub fn install_test262_host(&mut self) {
        let host = self.test262_host();
        self.set_global("$262", Value::Object(host));
    }

    /// Defines `print` on the current realm's global and returns its `$262` object.
    fn test262_host(&mut self) -> Gc {
        let g = self.intrinsics.global;
        self.define_function(g, "print", 1, |rt, _, args| {
            let parts: Vec<String> = args.iter().map(|a| rt.display_value(a)).collect();
            rt.print_output.push(parts.join(" "));
            Ok(Value::Undefined)
        });
        let host = self.new_object();
        self.define_function(host, "evalScript", 1, |rt, _, args| {
            let s = rt.to_string(&args.first().cloned().unwrap_or_default())?;
            let src = s.to_rust_string(&rt.heap);
            let code = match rt.compile_script(&src, "evalScript") {
                Ok(c) => c,
                Err(e) => return rt.syntax_error(&e.message),
            };
            let this = Value::Object(rt.intrinsics.global);
            rt.push_code_frame(code, None, this, Ret::Native)?;
            rt.run(None)
        });
        self.define_function(host, "createRealm", 0, |rt, _, _| {
            let realm = rt.create_realm();
            let host = rt.with_realm(realm, |rt| {
                let host = rt.test262_host();
                rt.set_global("$262", Value::Object(host));
                host
            });
            Ok(Value::Object(host))
        });
        self.define_function(host, "gc", 0, |rt, _, _| {
            rt.gc();
            Ok(Value::Undefined)
        });
        self.define_function(host, "detachArrayBuffer", 1, |rt, _, args| {
            match args.first() {
                Some(Value::Object(b)) => rt.detach_buffer(*b)?,
                _ => return rt.type_error("detachArrayBuffer requires an ArrayBuffer"),
            }
            Ok(Value::Null)
        });
        let gk = self.atoms.key_str("global");
        self.define_value(host, gk, Value::Object(g), crate::shape::WEC);
        let agent = self.new_object();
        let ak = self.atoms.key_str("agent");
        self.define_value(host, ak, Value::Object(agent), crate::shape::WEC);
        let _ = names::LENGTH;
        host
    }
}

/// Code units as source text (lone surrogates become U+FFFD), converting ASCII text (most
/// sources) a byte at a time.
fn source_text(units: &[u16]) -> String {
    if units.iter().all(|&u| u < 0x80) {
        let bytes: Vec<u8> = units
            .iter()
            .map(|&u| u8::try_from(u).unwrap_or(0))
            .collect();
        return String::from_utf8(bytes).unwrap_or_default();
    }
    String::from_utf16_lossy(units)
}
