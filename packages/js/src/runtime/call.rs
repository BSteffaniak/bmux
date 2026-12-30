//! Calls, construction, generators, async functions and the job queue.

use std::rc::Rc;
use std::sync::Arc;

use super::{Frame, Job, Realm, Ret, Runtime};
use crate::atoms::names;
use crate::bytecode::{FunctionCode, ThisMode};
use crate::heap::Heap;
use crate::object::{
    AsyncGenRequest, CoroutineKind, GenState, GeneratorData, NativeImpl, ObjectKind,
    ReactionHandler, SavedFrame,
};
use crate::value::{Gc, JsResult, Throw, Val, Value};

pub use super::module::Modules;

#[allow(dead_code)]
const fn _heap(_: &Heap) {}

/// How the last frame left `run` when it did not return normally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Suspend {
    None,
    Yield { raw: bool },
    Await,
}

/// A function a built-in calls many times with the same receiver (made by
/// [`Runtime::callback`], called with [`Runtime::call_callback`]). When it is a plain bytecode
/// function, its code, environment and bound `this` are looked up once, and each call writes
/// the `Val` arguments straight into the new frame's registers: no `Runtime::call` dispatch,
/// no `Value` conversions, no receiver binding per call.
pub struct Callback {
    f: Value,
    this: Value,
    target: Option<CallbackTarget>,
    /// Whether `target` is final (a lazily compiled function is resolved after its first call).
    resolved: bool,
}

struct CallbackTarget {
    callee: Gc,
    code: Rc<FunctionCode>,
    env: Option<Gc>,
    this: Val,
    realm: u32,
}

/// Pushes a frame onto `$rt.frames` by writing each field into its slot. Building a `Frame`
/// value and moving it in made the compiler assemble the frame on the stack with narrow
/// stores and copy it with wide loads, which stalled on store forwarding (most of a call's
/// frame-push cycles). The field list must be complete: an unreachable struct literal with
/// the same fields checks that at compile time.
macro_rules! push_frame {
    ($rt:expr, Frame { $($field:ident: $value:expr),* $(,)? }) => {{
        #[allow(unreachable_code, clippy::diverging_sub_expression)]
        if false {
            let _ = Frame { $($field: unreachable!()),* };
        }
        let frames = &mut $rt.frames;
        frames.reserve(1);
        let len = frames.len();
        // SAFETY: `reserve(1)` made room for one more frame; every field of the slot at `len`
        // is written (the struct literal above names them all) before the length covers it.
        unsafe {
            let slot = frames.as_mut_ptr().add(len);
            $(std::ptr::addr_of_mut!((*slot).$field).write($value);)*
            frames.set_len(len + 1);
        }
    }};
}

/// Built-ins that may nest on a stack of unknown size; a known one is used up to its reserve.
const UNCHECKED_NATIVES: u32 = 400;

/// The number of nested built-ins, and the realm that called one by its number.
type NativeCount = (u32, (u32, u32));

impl Runtime {
    /// Calls a function value.
    ///
    /// # Errors
    ///
    /// * The value is not callable, or the function throws.
    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    pub fn call(&mut self, f: &Value, this: &Value, args: &[Value]) -> JsResult<Value> {
        let _running = crate::probe::phase(crate::probe::Phase::Run);
        let Value::Object(g) = f else {
            return self.throw_not_callable(f);
        };
        let g = *g;
        match &self.heap.obj(g).kind {
            ObjectKind::Function(c) => {
                if c.code().is_class_constructor {
                    // The error is made in the callee's context (its realm).
                    let realm = Realm(c.realm);
                    return self.with_realm(realm, |rt| rt.throw_needs_new(g));
                }
                let held = self.hold_args(args.len())?;
                let r = self
                    .push_closure_frame(g, this.clone(), args, Value::Undefined, Ret::Native, false)
                    .and_then(|()| self.run_rooted());
                self.release_args(held);
                r
            }
            ObjectKind::Native(n) => {
                let (imp, realm) = (n.imp.clone(), n.realm);
                self.call_native(&imp, (g, realm), this, args, None)
            }
            ObjectKind::Bound(_) => {
                let (target, bthis, all) = self.unbind(g, args);
                self.check_stack()?;
                let held = self.hold_args(all.len())?;
                let r = self.call(&target, &bthis, &all);
                self.release_args(held);
                r
            }
            ObjectKind::Proxy(p) => {
                let p = *p;
                self.check_stack()?;
                let (Some(t), Some(h)) = (p.target, p.handler) else {
                    return self.type_error("proxy has been revoked");
                };
                if !p.callable {
                    return self.throw_not_callable(f);
                }
                let trap = self.get(h, names::APPLY.into())?;
                if trap.is_nullish() {
                    return self.call(&Value::Object(t), this, args);
                }
                let arr = Value::Object(self.new_array(args.to_vec()));
                self.call(
                    &trap,
                    &Value::Object(h),
                    &[Value::Object(t), this.clone(), arr],
                )
            }
            _ => self.throw_not_callable(f),
        }
    }

    /// What a call of the bound function `g` with `args` calls: the target of the chain of
    /// bound functions from `g` on, its `this`, and the arguments bound along the chain with
    /// `args` after them. One list for the chain: a level at a time copies the arguments of
    /// all levels before it again.
    fn unbind(&self, g: Gc, args: &[Value]) -> (Value, Value, Vec<Value>) {
        let mut chain = Vec::new();
        let mut this = Value::Undefined;
        let mut at = g;
        while let ObjectKind::Bound(b) = &self.heap.obj(at).kind {
            chain.push(&b.args);
            this = b.this.clone();
            at = b.target;
        }
        let count = chain.iter().map(|bound| bound.len()).sum::<usize>() + args.len();
        let mut all = Vec::with_capacity(count);
        for bound in chain.into_iter().rev() {
            all.extend_from_slice(bound);
        }
        all.extend_from_slice(args);
        (Value::Object(at), this, all)
    }

    pub(crate) fn call_native(
        &mut self,
        imp: &NativeImpl,
        (callee, realm): (Gc, u32),
        this: &Value,
        args: &[Value],
        new_target: Option<&Value>,
    ) -> JsResult<Value> {
        if self.native_depth > 24 && self.no_room_for_native() {
            return self.range_error("Maximum call stack size exceeded");
        }
        let held = self.hold_args(args.len())?;
        let mark = self.scratch.len();
        let saved = self.in_native;
        self.set_in_native(true);
        self.native_depth += 1;
        self.scratch.push(Value::Object(callee));
        // Arguments may come from Rust locals rather than registers: root them for the call.
        self.scratch.push(this.clone());
        // Every cell: strings and `BigInt`s are heap cells too.
        self.scratch
            .extend(args.iter().filter(|a| a.as_cell().is_some()).cloned());
        if let Some(nt) = new_target {
            self.scratch.push(nt.clone());
        }
        let saved_native = self.current_native.replace(callee);
        // A built-in runs in its own realm.
        let saved_realm = self.realm;
        let saved_caller = if realm == saved_realm {
            None
        } else {
            self.switch_realm(realm);
            // The host can ask which realm called (HTML's incumbent realm, `postMessage`).
            Some(std::mem::replace(
                &mut self.native_caller,
                (self.native_depth, saved_realm),
            ))
        };
        let r = match imp {
            NativeImpl::Builtin(f) => f(self, this, args, new_target),
            NativeImpl::Host(f) => f(self, this, args),
            NativeImpl::Id(h) => (h.call)(self, h.key, h.datum, this, args),
            NativeImpl::HostCtor(f) => f(self, this, args, new_target),
        };
        if let Some(caller) = saved_caller {
            self.native_caller = caller;
        }
        if self.realm != saved_realm {
            self.switch_realm(saved_realm);
        }
        self.current_native = saved_native;
        self.native_depth -= 1;
        self.set_in_native(saved);
        self.scratch.truncate(mark);
        self.release_args(held);
        if let Ok(v) = &r {
            // Keep the result alive for an enclosing native caller, or for the instruction
            // under way.
            if saved {
                self.scratch.push(v.clone());
            } else if let Some(cell) = v.as_cell() {
                self.heap.pin(cell);
            }
        }
        r
    }

    /// Whether a built-in inside others must not be called for lack of stack. (What a level
    /// takes varies with the built-in and the build.)
    #[cold]
    #[inline(never)]
    fn no_room_for_native(&self) -> bool {
        crate::stack::is_low() || self.native_depth > UNCHECKED_NATIVES && !crate::stack::is_known()
    }

    /// Starts counting nested built-ins anew when they are many and the stack is known, so its
    /// size, which every call that nests looks at from here on, is their only bound. Returns
    /// what [`Self::end_native_recount`] needs. (Here rather than where the interpreter calls
    /// built-ins, whose speed a look at the stack would cost.)
    #[cold]
    #[inline(never)]
    pub(crate) fn recount_natives(&mut self) -> Option<NativeCount> {
        if self.native_depth <= UNCHECKED_NATIVES / 2 || !crate::stack::is_known() {
            return None;
        }
        // The caller's realm is noted by depth.
        let realm = self.native_caller.1;
        let caller = std::mem::replace(&mut self.native_caller, (0, realm));
        // Still past where the stack is looked at.
        Some((std::mem::replace(&mut self.native_depth, 25), caller))
    }

    #[cold]
    #[inline(never)]
    pub(crate) const fn end_native_recount(&mut self, (depth, caller): NativeCount) {
        self.native_depth = depth;
        self.native_caller = caller;
    }

    /// Calls native `imp` (the function object `callee`, in the current realm) from the
    /// interpreter, with the arguments in `start .. start + argc` of the value stack. The
    /// caller's registers root the callee, `this` and the arguments, and the interpreter is
    /// not inside native code, so nothing is rooted or kept for the call.
    #[inline]
    pub(crate) fn call_native_from_stack(
        &mut self,
        imp: &NativeImpl,
        callee: Gc,
        this: &Value,
        start: usize,
        argc: usize,
    ) -> JsResult<Value> {
        debug_assert!(!self.in_native);
        if self.native_depth > UNCHECKED_NATIVES {
            return self.range_error("Maximum call stack size exceeded");
        }
        self.drop_pins();
        self.set_in_native(true);
        self.native_depth += 1;
        let saved_native = self.current_native.replace(callee);
        let mark = self.scratch.len();
        let r = if argc <= 4 {
            let mut buf: [Value; 4] = [const { Value::Undefined }; 4];
            for (slot, v) in buf.iter_mut().zip(&self.stack[start..start + argc]) {
                *slot = v.get();
            }
            Self::invoke_native(imp, self, this, &buf[..argc])
        } else if argc <= 8 {
            let mut buf: [Value; 8] = [const { Value::Undefined }; 8];
            for (slot, v) in buf.iter_mut().zip(&self.stack[start..start + argc]) {
                *slot = v.get();
            }
            Self::invoke_native(imp, self, this, &buf[..argc])
        } else {
            let list: Vec<Value> = self.stack[start..start + argc]
                .iter()
                .map(Val::get)
                .collect();
            Self::invoke_native(imp, self, this, &list)
        };
        self.current_native = saved_native;
        self.native_depth -= 1;
        self.set_in_native(false);
        self.scratch.truncate(mark);
        r
    }

    /// For a call of `callee` with `this` and the arguments in `start .. start + argc` of the
    /// value stack: when it forwards to a bytecode function (not a class constructor) the
    /// interpreter can run in place, that target, its `this` and its arguments (a range of
    /// the value stack, or a list). `Function.prototype.call` takes its `this` and arguments
    /// from the call's; `Function.prototype.apply` from its first argument and the
    /// array-like second (`CreateListFromArrayLike`, which may run getters and throw); a
    /// bound function without bound arguments its bound `this` and the call's arguments.
    #[allow(clippy::type_complexity)] // A one-off tuple of the forwarded call's parts.
    pub(crate) fn forwarded_call(
        &mut self,
        callee: Gc,
        this: &Val,
        start: usize,
        argc: usize,
    ) -> JsResult<Option<(Gc, Val, usize, usize, Option<Vec<Value>>)>> {
        let bytecode = |rt: &Self, g: Gc| matches!(&rt.heap.obj(g).kind, ObjectKind::Function(c) if !c.code().is_class_constructor);
        match &self.heap.obj(callee).kind {
            ObjectKind::Native(n) => {
                let NativeImpl::Builtin(f) = n.imp else {
                    return Ok(None);
                };
                if n.realm != self.realm {
                    return Ok(None);
                }
                let Some(target) = this.as_object().filter(|&t| bytecode(self, t)) else {
                    return Ok(None);
                };
                let this_arg = if argc > 0 {
                    self.stack[start].clone()
                } else {
                    Val::UNDEFINED
                };
                if std::ptr::fn_addr_eq(f, crate::builtins::function::CALL) {
                    let skip = usize::from(argc > 0);
                    Ok(Some((target, this_arg, start + skip, argc - skip, None)))
                } else if std::ptr::fn_addr_eq(f, crate::builtins::function::APPLY) {
                    let array = if argc > 1 {
                        self.stack[start + 1].get()
                    } else {
                        Value::Undefined
                    };
                    let list = if array.is_nullish() {
                        Vec::new()
                    } else {
                        self.list_from_array_like(&array)?
                    };
                    Ok(Some((target, this_arg, start, 0, Some(list))))
                } else {
                    Ok(None)
                }
            }
            ObjectKind::Bound(b) if b.args.is_empty() && bytecode(self, b.target) => Ok(Some((
                b.target,
                Val::from(b.this.clone()),
                start,
                argc,
                None,
            ))),
            _ => Ok(None),
        }
    }

    /// Calls `imp` as a function (no `new.target`).
    #[inline]
    fn invoke_native(
        imp: &NativeImpl,
        rt: &mut Self,
        this: &Value,
        args: &[Value],
    ) -> JsResult<Value> {
        match imp {
            NativeImpl::Builtin(f) => f(rt, this, args, None),
            NativeImpl::Host(f) => f(rt, this, args),
            NativeImpl::Id(h) => (h.call)(rt, h.key, h.datum, this, args),
            NativeImpl::HostCtor(f) => f(rt, this, args, None),
        }
    }

    /// Runs the pushed frame; native callers get the result rooted in the scratch list, and an
    /// instruction (which converts its operands) until the next one: it may be the only
    /// reference while they go on to run more script.
    fn run_rooted(&mut self) -> JsResult<Value> {
        let r = self.run(None);
        if let Ok(v) = &r
            && let Some(cell) = v.as_cell()
        {
            if self.in_native {
                self.scratch.push(v.clone());
            } else {
                self.heap.pin(cell);
            }
        }
        r
    }

    /// [`Runtime::run_rooted`] with the result as a `Val`.
    fn run_rooted_val(&mut self) -> JsResult<Val> {
        let r = self.run_val(None);
        if let Ok(v) = &r
            && let Some(cell) = v.as_cell()
        {
            if self.in_native {
                self.scratch.push(v.get());
            } else {
                self.heap.pin(cell);
            }
        }
        r
    }

    /// Constructs with `new`.
    ///
    /// # Errors
    ///
    /// * The value is not a constructor, or the constructor throws.
    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    pub fn construct(
        &mut self,
        f: &Value,
        args: &[Value],
        new_target: Option<&Value>,
    ) -> JsResult<Value> {
        let nt = new_target.cloned().unwrap_or_else(|| f.clone());
        let Value::Object(g) = f else {
            return self.throw_not_constructor(f);
        };
        let g = *g;
        if !self.is_constructor(f) {
            return self.throw_not_constructor(f);
        }
        match &self.heap.obj(g).kind {
            ObjectKind::Function(_) => {
                // Its instance (made now if no call made it yet) tracks its instances' slack.
                let Some(code) = self.closure_instance(g) else {
                    return self.type_error("not a constructor");
                };
                let derived = code.is_derived();
                let slots = self.instance_slots(&nt, code.slack.slots.get());
                let this = if derived {
                    Value::Empty
                } else {
                    let op = self.intrinsics.object_prototype;
                    let proto = self.proto_from_ctor(Some(&nt), op)?;
                    Value::Object(self.new_instance(proto, slots))
                };
                let held = self.hold_args(args.len())?;
                let r = self
                    .push_closure_frame(g, this, args, nt, Ret::Native, true)
                    .and_then(|()| self.run_rooted());
                self.release_args(held);
                r
            }
            ObjectKind::Native(n) => {
                let (imp, realm) = (n.imp.clone(), n.realm);
                self.call_native(&imp, (g, realm), &Value::Undefined, args, Some(&nt))
            }
            ObjectKind::Bound(_) => {
                // A `new.target` in the chain becomes its target, and so on to the innermost.
                let mut nt = nt;
                let mut at = g;
                while let ObjectKind::Bound(b) = &self.heap.obj(at).kind {
                    if nt.as_object() == Some(at) {
                        nt = Value::Object(b.target);
                    }
                    at = b.target;
                }
                let (target, _, all) = self.unbind(g, args);
                self.check_stack()?;
                let held = self.hold_args(all.len())?;
                let r = self.construct(&target, &all, Some(&nt));
                self.release_args(held);
                r
            }
            ObjectKind::Proxy(p) => {
                let p = *p;
                self.check_stack()?;
                let (Some(t), Some(h)) = (p.target, p.handler) else {
                    return self.type_error("proxy has been revoked");
                };
                let trap = self.get(h, names::CONSTRUCT.into())?;
                if trap.is_nullish() {
                    return self.construct(&Value::Object(t), args, Some(&nt));
                }
                let arr = Value::Object(self.new_array(args.to_vec()));
                let r = self.call(&trap, &Value::Object(h), &[Value::Object(t), arr, nt])?;
                if !r.is_object() {
                    return self.type_error("proxy construct trap returned a non-object");
                }
                Ok(r)
            }
            _ => self.type_error("not a constructor"),
        }
    }

    /// A closure's function instance, made now (and kept by the closure) when no call made it
    /// yet; `None` when `callee` is not a bytecode function.
    pub(crate) fn closure_instance(&mut self, callee: Gc) -> Option<Rc<FunctionCode>> {
        let ObjectKind::Function(c) = &self.heap.obj(callee).kind else {
            return None;
        };
        if let Some(code) = c.instance() {
            return Some(Rc::clone(code));
        }
        let (parent, i) = c.nested()?;
        let code = parent.nested(i)?;
        if let ObjectKind::Function(c) = &mut self.heap.obj_mut(callee).kind {
            c.set_instance(Rc::clone(&code));
        }
        Some(code)
    }

    /// A closure's compiled code and environment, compiling a lazily compiled function on its
    /// first call.
    pub(crate) fn closure_code(
        &mut self,
        callee: Gc,
    ) -> JsResult<(Rc<FunctionCode>, Option<Gc>, u32)> {
        let (env, realm) = match &self.heap.obj(callee).kind {
            ObjectKind::Function(c) => {
                if let Some(code) = c.ready() {
                    return Ok((Rc::clone(code), c.env, c.realm));
                }
                (c.env, c.realm)
            }
            _ => return self.type_error("not a bytecode function"),
        };
        let Some(code) = self.closure_instance(callee) else {
            return self.type_error("not a bytecode function");
        };
        // Compiled by a call of another closure of the function (the closure has it ready now).
        let Some(lazy) = code.lazy.as_ref().filter(|_| code.is_placeholder()) else {
            return Ok((code, env, realm));
        };
        let (body, checked) = if lazy.cached.is_some() {
            // A body left in the code-cache bytes: decoded by the first runtime that runs it,
            // and verified (once per process for bytes a code cache shares between runtimes).
            match lazy.decode() {
                Some((c, checked)) => (Arc::clone(c), Some(Arc::clone(checked))),
                None => return self.syntax_error("function source is unavailable"),
            }
        } else {
            // Not in its bytes: from an earlier run of the script, from later bytes another runtime
            // offered, else compiled.
            if let Some((body, _)) = lazy.decoded.get() {
                (Arc::clone(body), None)
            } else if let Some((body, checked)) = self.pick_up(&code) {
                (body, Some(checked))
            } else {
                let body = self.compile_lazy(&code, lazy)?;
                if code.script.instances.is_some() {
                    let _ = lazy.decoded.set((Arc::clone(&body), None));
                }
                (body, None)
            }
        };
        // Damaged placeholder data (from a code cache) can name a span that parses as a
        // placeholder again: such code never runs.
        if body.lazy.is_some() {
            return self.syntax_error("function source is unavailable");
        }
        // So can placeholder data naming outer bindings: code compiled from a code cache's
        // placeholder is verified against the environments its closure really has (a decoded
        // body was verified, and what it needs found, by `decode`).
        let met = checked.as_ref().map_or_else(
            || !code.script.from_cache || self.meets_scopes(&body, env),
            |checked| self.meets_needs(checked.needs(), env),
        );
        if !met {
            return self.syntax_error("function source is unavailable");
        }
        // Every closure of the function runs the body from now on.
        code.take_body(body);
        if code.script.instances.is_some() {
            self.note_instances();
        }
        if let ObjectKind::Function(c) = &mut self.heap.obj_mut(callee).kind {
            c.set_instance(Rc::clone(&code));
        }
        Ok((code, env, realm))
    }

    fn compile_lazy(
        &mut self,
        code: &FunctionCode,
        lazy: &crate::bytecode::LazyCode,
    ) -> JsResult<Arc<crate::bytecode::Code>> {
        let _compiling = crate::probe::phase(crate::probe::Phase::LazyCompile);
        let Some(source) = code.source().cloned() else {
            return self.syntax_error("function source is unavailable");
        };
        // Placeholder offsets from a code cache are checked against the source first.
        let on_char = |at: u32| source.is_char_boundary(at as usize);
        if !on_char(lazy.offset) || !on_char(code.span.0) || !on_char(code.span.1) {
            return self.syntax_error("function source is unavailable");
        }
        let header = crate::parser::LazyHeader {
            name: lazy.binding_name.clone(),
            kind: code.kind,
            is_async: code.is_async,
            is_generator: code.is_generator,
            span: crate::lexer::Span::new(code.span.0, code.span.1),
            offset: lazy.offset,
            ctx: lazy.ctx,
            outer_static_block: lazy.outer_static_block,
        };
        let arena = self.take_arena();
        // Taken once (a compiled function frees it): the arena's skip buffer starts with it.
        arena.set_skip(lazy.skip.take());
        let compiled = crate::parser::reparse_function(&source, &arena, &header).and_then(|f| {
            let func = arena.alloc(f);
            let mut c = crate::compiler::Compiler::in_script(
                &mut self.atoms,
                &arena,
                &source,
                source.clone(),
                code.script.clone(),
            )
            .counted(self.coverage.as_deref_mut());
            c.compile_lazy(func, code, lazy)
        });
        self.put_arena(arena);
        self.lazy_compiled_sources
            .insert(std::sync::Arc::as_ptr(&source).cast::<u8>() as usize);
        self.compiled_since_offer += (code.span.1 - code.span.0) as usize;
        match compiled {
            Ok(c) => {
                self.note_code(&c);
                Ok(c)
            }
            Err(e) => self.compile_error(&e),
        }
    }

    /// Whether `code` verifies and the environment chain from `env` has every environment
    /// and slot it reaches outside itself.
    fn meets_scopes(&self, code: &crate::bytecode::Code, env: Option<Gc>) -> bool {
        if crate::bytecode::verify::verify(code).is_err() {
            return false;
        }
        let Ok(needs) = crate::bytecode::verify::scope_needs(code) else {
            return false;
        };
        self.meets_needs(&needs, env)
    }

    /// Whether the environment chain from `env` has every environment and slot `needs` names
    /// (see [`crate::bytecode::verify::EnvNeeds`]).
    fn meets_needs(&self, needs: &[u32], env: Option<Gc>) -> bool {
        env_meets_needs(&self.heap, needs, env)
    }

    /// Pushes a bytecode frame. `this` is the raw receiver.
    pub(crate) fn push_closure_frame(
        &mut self,
        callee: Gc,
        this: Value,
        args: &[Value],
        new_target: Value,
        ret: Ret,
        construct: bool,
    ) -> JsResult<()> {
        let ready = match &self.heap.obj(callee).kind {
            ObjectKind::Function(c) => c.ready().map(|code| (Rc::clone(code), c.env, c.realm)),
            _ => None,
        };
        let (code, env, realm) = match ready {
            Some(ready) => ready,
            None => self.closure_code(callee)?,
        };
        if self.frames.len() >= self.max_call_depth {
            return self.range_error("Maximum call stack size exceeded");
        }
        if realm != self.realm {
            // The frame's sloppy `this` and async promise come from the callee's realm.
            let saved = self.realm;
            self.switch_realm(realm);
            let r = self.push_closure_frame(callee, this, args, new_target, ret, construct);
            self.switch_realm(saved);
            return r;
        }
        let this = match (code.this_mode(), &this) {
            (ThisMode::Lexical, _) => Val::UNDEFINED,
            (ThisMode::Strict, _) | (ThisMode::Sloppy, Value::Object(_)) => Val::from(this),
            (ThisMode::Sloppy, Value::Undefined | Value::Null) => {
                Val::object(self.intrinsics.global)
            }
            _ => Val::from(self.bind_this(&code, this)),
        };
        let saved = if code.needs_args() {
            self.stack.extend(args.iter().map(Val::from));
            args.len()
        } else {
            0
        };
        let base = self.stack.len();
        let regs = code.num_regs() as usize;
        let n = args.len().min(code.param_regs() as usize).min(regs);
        self.stack.reserve(regs);
        // SAFETY: `reserve` made room for `regs` more values, the first `n` are written from
        // the arguments and the rest with `undefined` before the length covers them (`Val`
        // has no drop glue).
        unsafe {
            let p = self.stack.as_mut_ptr().add(base);
            for (i, a) in args[..n].iter().enumerate() {
                p.add(i).write(Val::from(a));
            }
            for i in n..regs {
                p.add(i).write(Val::UNDEFINED);
            }
            self.stack.set_len(base + regs);
        }
        let async_promise = if code.is_async() && !code.is_generator() {
            Some(self.new_promise_object())
        } else {
            None
        };
        push_frame!(
            self,
            Frame {
                code: code,
                pc: 0,
                base: base,
                env: env,
                env_depth: 0,
                this: this,
                callee: Some(callee),
                new_target: Val::from(new_target),
                argc: u32::try_from(saved).unwrap_or(u32::MAX),
                ret: ret,
                coroutine: None,
                async_promise: async_promise,
                construct: construct,
                realm: realm,
            }
        );
        self.check_code_realm();
        Ok(())
    }

    /// Pops the top frame with its part of the value stack (its saved arguments and registers).
    /// The frame is read and dropped where it lies: moving it out first copied the whole frame
    /// with wide loads just after the push wrote it field by field.
    #[inline]
    pub(crate) fn pop_frame(&mut self) {
        let Some(top) = self.frames.len().checked_sub(1) else {
            return;
        };
        let start = self.frames[top].stack_start();
        // SAFETY: the slot at `top` holds a frame; the length no longer covers it when it is
        // dropped, so it is dropped exactly once.
        unsafe {
            self.frames.set_len(top);
            std::ptr::drop_in_place(self.frames.as_mut_ptr().add(top));
        }
        self.stack.truncate(start);
    }

    /// `push_closure_frame` with the arguments taken from the caller's registers
    /// `start .. start + argc` of the value stack (no argument vector is allocated: a callee
    /// that needs its actual arguments gets a copy of them on the stack below its registers).
    pub(crate) fn push_closure_frame_from_stack(
        &mut self,
        callee: Gc,
        this: Val,
        start: usize,
        argc: usize,
        ret: Ret,
    ) -> JsResult<()> {
        let ready = match &self.heap.obj(callee).kind {
            ObjectKind::Function(c) => c.ready().map(|code| (Rc::clone(code), c.env, c.realm)),
            _ => None,
        };
        let (code, env, realm) = match ready {
            Some(ready) => ready,
            None => self.closure_code(callee)?,
        };
        if self.frames.len() >= self.max_call_depth {
            return self.range_error("Maximum call stack size exceeded");
        }
        if realm != self.realm {
            // The frame's sloppy `this` and async promise come from the callee's realm.
            let saved = self.realm;
            self.switch_realm(realm);
            let list: Vec<Value> = self.stack[start..start + argc]
                .iter()
                .map(Val::get)
                .collect();
            let r = self.push_closure_frame(
                callee,
                this.into_value(),
                &list,
                Value::Undefined,
                ret,
                false,
            );
            self.switch_realm(saved);
            return r;
        }
        let this = match code.this_mode() {
            ThisMode::Lexical => Val::UNDEFINED,
            ThisMode::Strict => this,
            ThisMode::Sloppy if this.as_object().is_some() => this,
            ThisMode::Sloppy if this.is_nullish() => Val::object(self.intrinsics.global),
            ThisMode::Sloppy => Val::from(self.bind_this(&code, this.into_value())),
        };
        let (from, saved) = if code.needs_args() {
            let at = self.stack.len();
            self.stack.extend_from_within(start..start + argc);
            (at, argc)
        } else {
            (start, 0)
        };
        let base = self.stack.len();
        let regs = code.num_regs() as usize;
        let n = argc.min(code.param_regs() as usize).min(regs);
        assert!(from + n <= base, "arguments lie in the caller's registers");
        self.stack.reserve(regs);
        // SAFETY: `reserve` made room for `regs` more values past `base`; the first `n` are
        // copied from the arguments (below `base`, so the ranges do not overlap) and the rest
        // written with `undefined` before the length covers them (`Val` has no drop glue).
        unsafe {
            let p = self.stack.as_mut_ptr();
            // A plain loop: argument counts are small, and `copy_nonoverlapping` became a
            // `memcpy` call.
            for i in 0..n {
                p.add(base + i).write(p.add(from + i).read());
            }
            for i in n..regs {
                p.add(base + i).write(Val::UNDEFINED);
            }
            self.stack.set_len(base + regs);
        }
        let async_promise = if code.is_async() && !code.is_generator() {
            Some(self.new_promise_object())
        } else {
            None
        };
        push_frame!(
            self,
            Frame {
                code: code,
                pc: 0,
                base: base,
                env: env,
                env_depth: 0,
                this: this,
                callee: Some(callee),
                new_target: Val::UNDEFINED,
                argc: u32::try_from(saved).unwrap_or(u32::MAX),
                ret: ret,
                coroutine: None,
                async_promise: async_promise,
                construct: false,
                realm: realm,
            }
        );
        self.check_code_realm();
        Ok(())
    }

    /// The actual arguments of frame `fi` (saved on the stack when its code needs them).
    pub(crate) fn frame_args(&self, fi: usize) -> &[Val] {
        let f = &self.frames[fi];
        &self.stack[f.stack_start()..f.base]
    }

    /// Calls `f` with the arguments in `start .. start + argc` of the value stack, without
    /// allocating an argument vector for up to eight arguments.
    pub(crate) fn call_with_stack_args(
        &mut self,
        f: &Value,
        this: &Value,
        start: usize,
        argc: usize,
    ) -> JsResult<Value> {
        if argc <= 8 {
            let mut buf: [Value; 8] = Default::default();
            for (slot, v) in buf.iter_mut().zip(&self.stack[start..start + argc]) {
                *slot = v.get();
            }
            return self.call(f, this, &buf[..argc]);
        }
        let list: Vec<Value> = self.stack[start..start + argc]
            .iter()
            .map(Val::get)
            .collect();
        self.call(f, this, &list)
    }

    /// A callback that a built-in calls once per element (array iteration methods, a sort
    /// comparator), resolved for repeated calls: see [`Callback`].
    pub(crate) fn callback(&self, f: &Value, this: &Value) -> Callback {
        let mut cb = Callback {
            f: f.clone(),
            this: this.clone(),
            target: None,
            resolved: false,
        };
        self.resolve_callback(&mut cb);
        cb
    }

    /// Sets `cb.target` when its function is a compiled, synchronous bytecode function of the
    /// current realm (not a class constructor) whose `this` binding needs no conversion.
    fn resolve_callback(&self, cb: &mut Callback) {
        let Value::Object(g) = cb.f else {
            cb.resolved = true;
            return;
        };
        let ObjectKind::Function(c) = &self.heap.obj(g).kind else {
            cb.resolved = true;
            return;
        };
        let made = c.closure_code().made().cloned();
        let code = match made {
            Some(code) if !code.is_placeholder() => code,
            // Compiled on its first call (a syntax error belongs to that call).
            _ => return,
        };
        cb.resolved = true;
        if code.is_class_constructor() || code.is_async() || c.realm != self.realm {
            return;
        }
        let this = match (code.this_mode(), &cb.this) {
            (ThisMode::Lexical, _) => Val::UNDEFINED,
            (ThisMode::Strict, t) | (ThisMode::Sloppy, t @ Value::Object(_)) => Val::from(t),
            (ThisMode::Sloppy, Value::Undefined | Value::Null) => {
                Val::object(self.intrinsics.global)
            }
            // A primitive receiver is boxed afresh for every call.
            _ => return,
        };
        cb.target = Some(CallbackTarget {
            callee: g,
            env: c.env,
            realm: c.realm,
            code,
            this,
        });
    }

    /// Calls `cb` with `args`. A resolved bytecode callback gets its frame pushed straight
    /// from the arguments; anything else goes through [`Runtime::call`].
    ///
    /// The caller roots the arguments (they come from the object being iterated, or are
    /// numbers) and `cb`'s function and receiver (the built-in's own arguments).
    pub(crate) fn call_callback(&mut self, cb: &mut Callback, args: &[Val]) -> JsResult<Val> {
        let Some(t) = &cb.target else {
            return self.call_callback_slow(cb, args);
        };
        if t.realm != self.realm {
            return self.call_callback_slow(cb, args);
        }
        if self.frames.len() >= self.max_call_depth {
            return self.range_error("Maximum call stack size exceeded");
        }
        let code = t.code.clone();
        let saved = if code.needs_args() {
            self.stack.extend_from_slice(args);
            args.len()
        } else {
            0
        };
        let base = self.stack.len();
        let regs = code.num_regs() as usize;
        let n = args.len().min(code.param_regs() as usize).min(regs);
        self.stack.reserve(regs);
        // SAFETY: `reserve` made room for `regs` more values, the first `n` are written from
        // the arguments and the rest with `undefined` before the length covers them (`Val`
        // has no drop glue).
        unsafe {
            let p = self.stack.as_mut_ptr().add(base);
            for (i, a) in args[..n].iter().enumerate() {
                p.add(i).write(a.clone());
            }
            for i in n..regs {
                p.add(i).write(Val::UNDEFINED);
            }
            self.stack.set_len(base + regs);
        }
        push_frame!(
            self,
            Frame {
                code: code,
                pc: 0,
                base: base,
                env: t.env,
                env_depth: 0,
                this: t.this.clone(),
                callee: Some(t.callee),
                new_target: Val::UNDEFINED,
                argc: u32::try_from(saved).unwrap_or(u32::MAX),
                ret: Ret::Native,
                coroutine: None,
                async_promise: None,
                construct: false,
                realm: t.realm,
            }
        );
        self.check_code_realm();
        self.run_rooted_val()
    }

    #[cold]
    #[inline(never)]
    fn call_callback_slow(&mut self, cb: &mut Callback, args: &[Val]) -> JsResult<Val> {
        // Built-ins pass at most four arguments: no list is allocated.
        let mut buf: [Value; 4] = [const { Value::Undefined }; 4];
        let r = if args.len() <= buf.len() {
            for (slot, a) in buf.iter_mut().zip(args) {
                *slot = a.get();
            }
            self.call(&cb.f, &cb.this, &buf[..args.len()])
        } else {
            let list: Vec<Value> = args.iter().map(Val::get).collect();
            self.call(&cb.f, &cb.this, &list)
        };
        if !cb.resolved {
            // The first call compiled it.
            self.resolve_callback(cb);
        }
        r.map(Val::from)
    }

    pub(crate) fn bind_this(&mut self, code: &FunctionCode, this: Value) -> Value {
        match code.this_mode {
            ThisMode::Lexical => Value::Undefined,
            ThisMode::Strict => this,
            ThisMode::Sloppy => match this {
                Value::Undefined | Value::Null => Value::Object(self.intrinsics.global),
                Value::Object(_) | Value::Empty => this,
                other => self
                    .to_object(&other)
                    .map_or(Value::Undefined, Value::Object),
            },
        }
    }

    // ----- generators -----

    /// Saves the top frame into a coroutine object (popping it).
    pub(crate) fn save_top_frame(&mut self, resume_reg: u16) -> SavedFrame {
        let f = self.frames.pop().expect("frame");
        let regs = self.stack.split_off(f.stack_start());
        SavedFrame {
            code: f.code,
            pc: f.pc,
            regs,
            env: f.env,
            env_depth: f.env_depth,
            this: f.this,
            callee: f.callee,
            new_target: f.new_target,
            argc: f.argc,
            resume_reg,
            realm: f.realm,
        }
    }

    fn restore_frame(&mut self, saved: SavedFrame, coroutine: Gc, promise: Option<Gc>) {
        let base = self.stack.len() + saved.argc as usize;
        self.stack.extend(saved.regs);
        self.frames.push(Frame {
            code: saved.code,
            pc: saved.pc,
            base,
            env: saved.env,
            env_depth: saved.env_depth,
            this: saved.this,
            callee: saved.callee,
            new_target: saved.new_target,
            argc: saved.argc,
            ret: Ret::Native,
            coroutine: Some(coroutine),
            async_promise: promise,
            construct: false,
            realm: saved.realm,
        });
        self.check_code_realm();
    }

    /// [`FunctionCode::check_realm`] of the frame that was just pushed.
    #[inline]
    pub(super) fn check_code_realm(&self) {
        if cfg!(debug_assertions)
            && let Some(frame) = self.frames.last()
        {
            frame.code.check_realm(frame.realm);
        }
    }

    fn gen_data(&mut self, g: Gc) -> Option<&mut GeneratorData> {
        match &mut self.heap.obj_mut(g).kind {
            ObjectKind::Generator(d) => Some(d),
            _ => None,
        }
    }

    /// Resumes a sync generator: mode 0 next, 1 throw, 2 return. Returns the iterator result.
    pub(crate) fn generator_resume(
        &mut self,
        genobj: Gc,
        value: Value,
        mode: u8,
    ) -> JsResult<Value> {
        let Some(d) = self.gen_data(genobj) else {
            return self.type_error("not a generator");
        };
        match d.state {
            GenState::Executing => return self.type_error("generator is already running"),
            GenState::Completed => {
                return match mode {
                    1 => Err(Throw::Value(value)),
                    2 => Ok(self.iter_result(value, true)),
                    _ => Ok(self.iter_result(Value::Undefined, true)),
                };
            }
            GenState::SuspendedStart if mode != 0 => {
                d.state = GenState::Completed;
                d.frame = None;
                return match mode {
                    1 => Err(Throw::Value(value)),
                    _ => Ok(self.iter_result(value, true)),
                };
            }
            _ => {}
        }
        let started = matches!(d.state, GenState::SuspendedYield);
        d.state = GenState::Executing;
        let saved = d.frame.take().expect("suspended frame");
        let resume_reg = saved.resume_reg as usize;
        self.restore_frame(*saved, genobj, None);
        if started {
            let base = self.frames.last().map_or(0, |f| f.base);
            self.stack[base + resume_reg] = Val::from(value);
            self.stack[base + resume_reg + 1] = Val::from(Value::from(i32::from(mode)));
        }
        self.suspend = Suspend::None;
        let r = self.run(None);
        match (r, self.suspend) {
            (Ok(v), Suspend::Yield { raw }) => {
                self.suspend = Suspend::None;
                if let Some(d) = self.gen_data(genobj) {
                    d.state = GenState::SuspendedYield;
                }
                if raw {
                    Ok(v)
                } else {
                    Ok(self.iter_result(v, false))
                }
            }
            (Ok(v), _) => {
                if let Some(d) = self.gen_data(genobj) {
                    d.state = GenState::Completed;
                }
                Ok(self.iter_result(v, true))
            }
            (Err(e), _) => {
                if let Some(d) = self.gen_data(genobj) {
                    d.state = GenState::Completed;
                    d.frame = None;
                }
                Err(e)
            }
        }
    }

    /// Creates the generator object for the top frame at `GeneratorStart` and pops the frame.
    /// Returns the object and where the original call result goes.
    pub(crate) fn generator_start(&mut self) -> JsResult<(Value, Ret)> {
        let frame = self.frames.last().expect("frame");
        let callee = frame.callee;
        let is_async = frame.code.is_async;
        let ret = frame.ret;
        let default = if is_async {
            self.intrinsics.async_generator_prototype
        } else {
            self.intrinsics.generator_prototype
        };
        let proto = match callee {
            Some(c) => match self.get(c, names::PROTOTYPE.into())? {
                Value::Object(p) => p,
                _ => default,
            },
            None => default,
        };
        let mut saved = self.save_top_frame(0);
        saved.pc += 0;
        let g = self.heap.alloc_payload(
            Some(proto),
            GeneratorData {
                state: GenState::SuspendedStart,
                frame: Some(Box::new(saved)),
                promise: None,
                queue: Vec::new(),
                kind: if is_async {
                    CoroutineKind::AsyncGenerator
                } else {
                    CoroutineKind::Generator
                },
            },
            ObjectKind::Generator,
            0,
        );
        Ok((Value::Object(g), ret))
    }

    // ----- async functions -----

    /// Suspends the top frame at an `await` of `value`; returns the frame's result promise
    /// (if it is an async function) and the frame's return target.
    pub(crate) fn await_suspend(
        &mut self,
        value: Value,
        resume_reg: u16,
    ) -> JsResult<(Option<Value>, Ret)> {
        let promise_ctor = Value::Object(self.intrinsics.promise);
        let p = self.promise_resolve(&promise_ctor, value)?;
        let frame = self.frames.last().expect("frame");
        let ret = frame.ret;
        let existing = frame.coroutine;
        let async_promise = frame.async_promise;
        let saved = self.save_top_frame(resume_reg);
        let co = if let Some(co) = existing {
            if let Some(d) = self.gen_data(co) {
                d.frame = Some(Box::new(saved));
            }
            co
        } else {
            self.heap.alloc_payload(
                None,
                GeneratorData {
                    state: GenState::SuspendedYield,
                    frame: Some(Box::new(saved)),
                    promise: async_promise,
                    queue: Vec::new(),
                    kind: CoroutineKind::Async,
                },
                ObjectKind::Generator,
                0,
            )
        };
        let Value::Object(pg) = p else {
            return self.type_error("await: promise expected");
        };
        self.perform_then_internal(
            pg,
            ReactionHandler::Resume {
                coroutine: co,
                throw: false,
            },
            ReactionHandler::Resume {
                coroutine: co,
                throw: true,
            },
        );
        self.suspend = Suspend::Await;
        Ok((async_promise.map(Value::Object), ret))
    }

    /// Resumes a coroutine after an awaited promise settles.
    pub(crate) fn resume_coroutine(&mut self, co: Gc, value: Value, throw: bool) -> JsResult<()> {
        let Some(d) = self.gen_data(co) else {
            return Ok(());
        };
        let kind = d.kind;
        let promise = d.promise;
        let Some(saved) = d.frame.take() else {
            return Ok(());
        };
        let resume_reg = saved.resume_reg as usize;
        self.restore_frame(
            *saved,
            co,
            if kind == CoroutineKind::Async {
                promise
            } else {
                None
            },
        );
        let initial = if throw {
            Some(value)
        } else {
            let base = self.frames.last().map_or(0, |f| f.base);
            self.stack[base + resume_reg] = Val::from(value);
            None
        };
        self.suspend = Suspend::None;
        let r = self.run(initial);
        if kind == CoroutineKind::AsyncGenerator {
            self.async_gen_after_run(co, r)?;
        } else {
            self.suspend = Suspend::None;
            r?;
        }
        Ok(())
    }

    // ----- async generators -----

    /// `AsyncGeneratorEnqueue` + resume: returns the request's promise.
    pub(crate) fn async_gen_enqueue(
        &mut self,
        genobj: Gc,
        kind: u8,
        value: Value,
    ) -> JsResult<Value> {
        let promise = self.new_promise_object();
        let Some(d) = self.gen_data(genobj) else {
            let err = self.make_error(
                self.intrinsics.type_error_prototype,
                "not an async generator",
            );
            self.reject_promise(promise, err);
            return Ok(Value::Object(promise));
        };
        d.queue.push(AsyncGenRequest {
            kind,
            value,
            promise,
        });
        let busy = matches!(d.state, GenState::Executing);
        if !busy && !self.async_gen_awaiting_return(genobj) {
            self.async_gen_resume_next(genobj)?;
        }
        Ok(Value::Object(promise))
    }

    fn async_gen_awaiting_return(&self, genobj: Gc) -> bool {
        self.async_return_pending.contains(&genobj)
    }

    pub(crate) fn async_gen_resume_next(&mut self, genobj: Gc) -> JsResult<()> {
        loop {
            if self.async_gen_awaiting_return(genobj) {
                return Ok(());
            }
            let Some(d) = self.gen_data(genobj) else {
                return Ok(());
            };
            if matches!(d.state, GenState::Executing) {
                return Ok(());
            }
            let Some(req) = d.queue.first().cloned() else {
                return Ok(());
            };
            if req.kind != 0 {
                if matches!(d.state, GenState::SuspendedStart) {
                    d.state = GenState::Completed;
                    d.frame = None;
                }
                if matches!(d.state, GenState::Completed) {
                    if req.kind == 2 {
                        self.async_return_pending.push(genobj);
                        let promise_ctor = Value::Object(self.intrinsics.promise);
                        match self.promise_resolve(&promise_ctor, req.value) {
                            Ok(Value::Object(p)) => {
                                let on_ok = self.native_fn_with(
                                    "",
                                    1,
                                    NativeImpl::Builtin(async_gen_return_fulfilled),
                                    false,
                                    vec![Value::Object(genobj)],
                                );
                                let on_err = self.native_fn_with(
                                    "",
                                    1,
                                    NativeImpl::Builtin(async_gen_return_rejected),
                                    false,
                                    vec![Value::Object(genobj)],
                                );
                                self.perform_then_internal(
                                    p,
                                    ReactionHandler::Callable(Some(Value::Object(on_ok))),
                                    ReactionHandler::Callable(Some(Value::Object(on_err))),
                                );
                            }
                            Ok(_) => {}
                            Err(Throw::Value(e)) => {
                                self.async_return_pending.retain(|g| *g != genobj);
                                self.async_gen_complete_step(genobj, Err(e), true);
                                continue;
                            }
                            Err(t) => return Err(t),
                        }
                        return Ok(());
                    }
                    self.async_gen_complete_step(genobj, Err(req.value), true);
                    continue;
                }
            } else if matches!(d.state, GenState::Completed) {
                self.async_gen_complete_step(genobj, Ok(Value::Undefined), true);
                continue;
            }
            // Resume the generator body.
            let started = matches!(d.state, GenState::SuspendedYield);
            d.state = GenState::Executing;
            let saved = d.frame.take().expect("suspended frame");
            let resume_reg = saved.resume_reg as usize;
            self.restore_frame(*saved, genobj, None);
            if started {
                let base = self.frames.last().map_or(0, |f| f.base);
                self.stack[base + resume_reg] = Val::from(req.value.clone());
                self.stack[base + resume_reg + 1] = Val::from(Value::from(i32::from(req.kind)));
            }
            self.suspend = Suspend::None;
            let r = self.run(None);
            return self.async_gen_after_run(genobj, r);
        }
    }

    /// Settles the first queued request.
    pub(crate) fn async_gen_complete_step(
        &mut self,
        genobj: Gc,
        result: Result<Value, Value>,
        done: bool,
    ) {
        let req = match self.gen_data(genobj) {
            Some(d) if !d.queue.is_empty() => d.queue.remove(0),
            _ => return,
        };
        match result {
            Ok(v) => {
                let r = self.iter_result(v, done);
                self.resolve_promise_value(req.promise, r);
            }
            Err(e) => self.reject_promise(req.promise, e),
        }
    }

    fn async_gen_after_run(&mut self, genobj: Gc, r: JsResult<Value>) -> JsResult<()> {
        let suspend = std::mem::replace(&mut self.suspend, Suspend::None);
        match (r, suspend) {
            (Ok(_), Suspend::Await) => Ok(()),
            (Ok(v), Suspend::Yield { .. }) => {
                if let Some(d) = self.gen_data(genobj) {
                    d.state = GenState::SuspendedYield;
                }
                self.async_gen_complete_step(genobj, Ok(v), false);
                self.async_gen_resume_next(genobj)
            }
            (Ok(v), Suspend::None) => {
                if let Some(d) = self.gen_data(genobj) {
                    d.state = GenState::Completed;
                    d.frame = None;
                }
                self.async_gen_complete_step(genobj, Ok(v), true);
                self.async_gen_resume_next(genobj)
            }
            (Err(Throw::Value(e)), _) => {
                if let Some(d) = self.gen_data(genobj) {
                    d.state = GenState::Completed;
                    d.frame = None;
                }
                self.async_gen_complete_step(genobj, Err(e), true);
                self.async_gen_resume_next(genobj)
            }
            (Err(t), _) => Err(t),
        }
    }

    // ----- jobs -----

    pub(crate) fn enqueue_job(&mut self, job: Job) {
        self.jobs.push_back(job);
    }

    /// Runs queued jobs until the queue is empty.
    ///
    /// # Errors
    ///
    /// * A termination (step / heap limit). Exceptions in jobs are reported to the host via
    ///   the unhandled-error list and do not stop the queue.
    pub fn run_jobs_raw(&mut self) -> JsResult<()> {
        let _running = crate::probe::phase(crate::probe::Phase::Run);
        while let Some(job) = self.jobs.pop_front() {
            let r = self.run_job(job);
            match r {
                Ok(()) => {}
                Err(Throw::Value(v)) => self.job_errors.push(v),
                Err(t) => return Err(t),
            }
            self.maybe_gc()?;
        }
        Ok(())
    }

    /// Runs one queued job; returns whether there was one.
    pub(crate) fn run_one_job(&mut self) -> JsResult<bool> {
        let Some(job) = self.jobs.pop_front() else {
            return Ok(false);
        };
        match self.run_job(job) {
            Ok(()) => {}
            Err(Throw::Value(v)) => self.job_errors.push(v),
            Err(t) => return Err(t),
        }
        Ok(true)
    }

    fn run_job(&mut self, job: Job) -> JsResult<()> {
        /// Jobs between two checks for an interrupt.
        const CHECK_EVERY: u8 = 64;
        // Jobs that queue the next one can go on forever, each too short for the checks of the
        // dispatch loop.
        self.unchecked_jobs += 1;
        if self.unchecked_jobs == CHECK_EVERY {
            self.unchecked_jobs = 0;
            self.check_interrupt()?;
        }
        // A dequeued job is no longer a root: keep its values alive while it runs.
        let mark = self.scratch.len();
        match &job {
            Job::Reaction {
                handler,
                argument,
                capability,
                ..
            } => {
                self.scratch.push(argument.clone());
                match handler {
                    ReactionHandler::Callable(Some(v)) => self.scratch.push(v.clone()),
                    ReactionHandler::Callable(None) => {}
                    ReactionHandler::Resume { coroutine, .. } => {
                        self.scratch.push(Value::Object(*coroutine));
                    }
                }
                if let Some((a, b, c)) = capability {
                    self.scratch.extend([a.clone(), b.clone(), c.clone()]);
                }
            }
            Job::ResolveThenable {
                promise,
                thenable,
                then,
                ..
            } => {
                self.scratch
                    .extend([Value::Object(*promise), thenable.clone(), then.clone()]);
            }
            Job::Callback(f, args, _) => {
                self.scratch.push(f.clone());
                self.scratch.extend(args.iter().cloned());
            }
        }
        // (While a job runs, its context is a root as the current one.) What is current now is
        // that of code further out, if any.
        let outer = std::mem::replace(&mut self.async_context, job.context());
        if let Some(outer) = outer {
            self.scratch.push(Value::Object(outer));
        }
        let r = self.run_job_inner(job);
        self.async_context = outer;
        self.scratch.truncate(mark);
        r
    }

    fn run_job_inner(&mut self, job: Job) -> JsResult<()> {
        match job {
            Job::Reaction {
                handler,
                argument,
                fulfill,
                capability,
                ..
            } => self.run_reaction(handler, argument, fulfill, capability),
            Job::ResolveThenable {
                promise,
                thenable,
                then,
                ..
            } => {
                let (res, rej) = self.create_resolving_functions(promise);
                match self.call(&then, &thenable, &[res, rej.clone()]) {
                    Ok(_) => Ok(()),
                    Err(Throw::Value(e)) => self.call(&rej, &Value::Undefined, &[e]).map(|_| ()),
                    // A limit or an interrupt ends the queue as in any other job.
                    Err(t) => Err(t),
                }
            }
            Job::Callback(f, args, _) => self.call(&f, &Value::Undefined, &args).map(|_| ()),
        }
    }

    /// Code objects for `FunctionCode`s cached per call site.
    pub(crate) fn code_key(code: &Rc<FunctionCode>) -> usize {
        Rc::as_ptr(code) as usize
    }
}

/// Whether the environment chain from `env` has every environment and slot `needs` names
/// (see [`crate::bytecode::verify::EnvNeeds`]).
#[inline]
pub(super) fn env_meets_needs(heap: &Heap, needs: &[u32], env: Option<Gc>) -> bool {
    let mut e = env;
    for &n in needs {
        let Some(g) = e else {
            return false;
        };
        let env = heap.env(g);
        if env.slots.len() < n as usize {
            return false;
        }
        e = env.parent;
    }
    true
}

fn async_gen_return_fulfilled(
    rt: &mut Runtime,
    _this: &Value,
    args: &[Value],
    _nt: Option<&Value>,
) -> JsResult<Value> {
    let genobj = native_data(rt, 0);
    if let Value::Object(g) = genobj {
        rt.async_return_pending.retain(|x| *x != g);
        if let Some(d) = rt.gen_data(g) {
            d.state = GenState::Completed;
        }
        rt.async_gen_complete_step(g, Ok(args.first().cloned().unwrap_or_default()), true);
        rt.async_gen_resume_next(g)?;
    }
    Ok(Value::Undefined)
}

fn async_gen_return_rejected(
    rt: &mut Runtime,
    _this: &Value,
    args: &[Value],
    _nt: Option<&Value>,
) -> JsResult<Value> {
    let genobj = native_data(rt, 0);
    if let Value::Object(g) = genobj {
        rt.async_return_pending.retain(|x| *x != g);
        if let Some(d) = rt.gen_data(g) {
            d.state = GenState::Completed;
        }
        rt.async_gen_complete_step(g, Err(args.first().cloned().unwrap_or_default()), true);
        rt.async_gen_resume_next(g)?;
    }
    Ok(Value::Undefined)
}

/// Reads a captured value of the currently executing native function.
pub fn native_data(rt: &Runtime, i: usize) -> Value {
    rt.current_native
        .and_then(|g| match &rt.heap.obj(g).kind {
            ObjectKind::Native(n) => n.data.get(i).cloned(),
            _ => None,
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod closure_tests {
    use std::rc::Rc;

    use crate::object::ObjectKind;
    use crate::runtime::{Runtime, RuntimeOptions};
    use crate::value::{Gc, PropertyKey, Value};

    /// The closure at `index` of the array `v`.
    fn closure(rt: &mut Runtime, v: &Value, index: u32) -> Gc {
        let Value::Object(arr) = v else {
            panic!("an array: {v:?}");
        };
        match rt.get(*arr, PropertyKey::Index(index)) {
            Ok(Value::Object(g)) => g,
            other => panic!("a function: {other:?}"),
        }
    }

    /// The closure's own instance, if it has one.
    fn instance(rt: &Runtime, g: Gc) -> Option<Rc<crate::bytecode::FunctionCode>> {
        match &rt.heap.obj(g).kind {
            ObjectKind::Function(c) => c.instance().cloned(),
            _ => panic!("a closure"),
        }
    }

    #[test]
    fn closures_of_functions_no_call_ran_have_no_instance_until_called() {
        let mut rt = Runtime::new(RuntimeOptions::default());
        let v = rt
            .eval_script(
                "function make() { return function inner(x) { return x * 2; }; }
                 var made = [make(), make(), function never() { return 1; }];
                 made",
                "t.js",
            )
            .unwrap();
        let (a, b, never) = (
            closure(&mut rt, &v, 0),
            closure(&mut rt, &v, 1),
            closure(&mut rt, &v, 2),
        );
        // Named by their place in the code around them.
        assert!(instance(&rt, a).is_none());
        assert!(instance(&rt, b).is_none());
        assert!(instance(&rt, never).is_none());
        // Their properties come from that code.
        assert!(matches!(
            rt.eval_script(
                "made[2].name === 'never' && made[0].length === 1 && made[0].name === 'inner'",
                "u.js"
            ),
            Ok(Value::Bool(true))
        ));
        assert!(instance(&rt, never).is_none());
        // A call makes the instance, which took the body in place, and keeps it.
        assert!(matches!(
            rt.eval_script("made[0](21)", "v.js"),
            Ok(Value::Number(n)) if (n - 42.0).abs() < f64::EPSILON
        ));
        let first = instance(&rt, a).expect("an instance");
        assert!(!first.is_placeholder());
        assert!(first.taken_body().is_some());
        assert!(instance(&rt, b).is_none());
        // Every closure of the function shares it.
        assert!(matches!(
            rt.eval_script("made[1](1) + made[0](1)", "w.js"),
            Ok(Value::Number(n)) if (n - 4.0).abs() < f64::EPSILON
        ));
        assert!(Rc::ptr_eq(&first, &instance(&rt, b).unwrap()));
        // A closure made after the first call has the instance from the start.
        let c = rt.eval_script("[make()]", "x.js").unwrap();
        let c = closure(&mut rt, &c, 0);
        assert!(Rc::ptr_eq(&first, &instance(&rt, c).unwrap()));
        assert!(instance(&rt, never).is_none());
    }

    #[test]
    fn constructors_without_instances_track_slack_and_construct() {
        let mut rt = Runtime::new(RuntimeOptions::default());
        let v = rt
            .eval_script(
                "function make() { return function P(x) { this.x = x; this.y = 1; }; }
                 var P = make();
                 var p = new P(3), q = Reflect.construct(make(), [4]);
                 [p.x + q.x + p.y, P instanceof Function, typeof make()]",
                "t.js",
            )
            .unwrap();
        let Value::Object(arr) = v else { panic!() };
        assert!(
            matches!(rt.get(arr, PropertyKey::Index(0)), Ok(Value::Number(n)) if (n - 8.0).abs() < f64::EPSILON)
        );
        assert!(matches!(
            rt.get(arr, PropertyKey::Index(1)),
            Ok(Value::Bool(true))
        ));
        // A class constructor's closure always has its instance; calling one still throws.
        let r = rt.eval_script(
            "function k() { return class K { constructor() { this.k = 1; } }; }
             var K = k(); var threw = false; try { K(); } catch (e) { threw = e instanceof TypeError; }
             threw && new K().k === 1",
            "u.js",
        );
        assert!(matches!(r, Ok(Value::Bool(true))), "{r:?}");
    }
}
