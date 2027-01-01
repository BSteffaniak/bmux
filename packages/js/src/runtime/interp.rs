//! The bytecode interpreter loop.

use std::rc::Rc;

use super::call::Suspend;
use super::ops::PropDesc;
use super::{GlobalLex, Realm, Ret, Runtime};
use crate::atoms::{names, symbols};
use crate::bigint::{BigInt, MAX_BITS};
use crate::bytecode::{
    BinOp, Const, ErrorKind, Fold, FunctionCode, GlobalIc, IcEntry, IcKind, ImmOp, Instr, UnOp,
    decode, op,
};
use crate::heap::MAX_INLINE_SLOTS;
use crate::heap::{Env, EnvSlots};
use crate::object::{
    Closure, ClosureCode, FieldRecord, ForInData, IterKind, NativeImpl, Object, ObjectKind,
    OwnProperty, PrivateElement, Slot,
};
use crate::shape::{ACCESSOR, CONFIGURABLE, ENUMERABLE, PRIVATE, WEC, WRITABLE};
use crate::string::{ConstStr, JsStr};
use crate::value::{Atom, Gc, JsResult, PropertyKey, Termination, Throw, Val, Value};

// The dispatch loop starts on a 64-byte boundary, whatever code the linker puts before it: its
// own text section, aligned by these directives (the section takes the largest alignment in
// it, and `exec` is all it holds). Without it, an unrelated change elsewhere in the crate moved
// `exec` by 16 bytes and changed the cycles of whole workloads by 10-15% (its instructions
// unchanged). Rust has no stable function alignment attribute yet. ELF (Linux, Android) and
// Mach-O (Apple) on x86_64 and AArch64; elsewhere `exec` keeps the default alignment. So do
// Apple debug builds: Apple's linker extends the reach of calls (128 MB on AArch64) only within
// `__text`, and a debug bmux has more code than that before this section.
#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "linux", target_os = "android")
))]
std::arch::global_asm!(
    ".pushsection .text.bmux_js_exec,\"ax\",%progbits",
    ".p2align 6",
    ".popsection"
);
#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_vendor = "apple",
    not(debug_assertions)
))]
std::arch::global_asm!(
    ".section __TEXT,__bmux_js_exec,regular,pure_instructions",
    ".p2align 6",
    ".text"
);

/// What [`Runtime::exec`] does after [`Runtime::exec_slow`].
enum Flow {
    /// Continue with the same frame at its stored `pc`.
    Next,
    /// The frame stack changed: reload the top frame.
    Reload,
    /// The entry frame completed with this value.
    Done(Value),
}

/// What a cache knows of a get.
enum Known {
    /// The value, which its register has now.
    Value,
    /// The object, the function that gives the value for it, and the register for that.
    Getter(Gc, Gc, u16),
    Nothing,
}

/// Result of a dynamic name lookup.
#[derive(Clone, Copy)]
enum DynRef {
    Env(Gc, usize),
    Object(Gc),
    GlobalLex(Atom),
    Unresolvable,
}

impl Runtime {
    /// Counts a script profile sample for `code` (see `Runtime::set_script_profile`).
    #[cfg(feature = "script-profile")]
    #[cold]
    #[inline(never)]
    fn sample_script(&mut self, code: &Rc<FunctionCode>) {
        if let Some(profile) = self.script_profile.as_mut() {
            // Keyed by the code (kept alive here), named when the samples are taken.
            let key = Rc::as_ptr(code) as usize;
            profile.entry(key).or_insert_with(|| (Rc::clone(code), 0)).1 += 1;
        }
    }

    /// Runs the frame stack until the entry frame (the current top) returns.
    #[inline]
    pub(crate) fn run(&mut self, initial_throw: Option<Value>) -> JsResult<Value> {
        self.run_val(initial_throw).map(Val::into_value)
    }

    /// [`Runtime::run`] with the result as it was in the returning frame's register.
    pub(crate) fn run_val(&mut self, initial_throw: Option<Value>) -> JsResult<Val> {
        let entry = self.frames.len();
        // The pushed entry frame may run in another realm; the caller's realm is current again
        // afterwards.
        let caller_realm = self.realm;
        let saved_caller_realm = std::mem::replace(&mut self.run_caller_realm, caller_realm);
        let saved = self.in_native;
        self.set_in_native(false);
        let saved_pin_base = self.pin_base;
        self.pin_base = self.heap.pins.len();
        let mut pending = initial_throw;
        // Scripts that built-ins and conversions (`toString`, `Symbol.iterator`) call nest on
        // the native stack.
        let count = if entry > 24 || self.native_depth > 24 {
            if pending.is_none()
                && let Err(Throw::Value(e)) = self.check_stack()
            {
                pending = Some(e);
            }
            self.recount_natives()
        } else {
            None
        };
        let result = loop {
            if let Some(exc) = pending.take() {
                match self.unwind(exc, entry) {
                    Ok(Some(v)) => break Ok(Val::from(v)),
                    Ok(None) => {}
                    Err(e) => break Err(e),
                }
            }
            match self.exec(entry) {
                Ok(v) => break Ok(v),
                Err(Throw::Value(v)) => pending = Some(v),
                Err(t) => {
                    while self.frames.len() >= entry {
                        self.pop_frame();
                    }
                    break Err(t);
                }
            }
        };
        self.set_in_native(saved);
        if let Some(count) = count {
            self.end_native_recount(count);
        }
        // Cells this activation made are reachable from the heap or from its result now: keep
        // only the result (or the thrown value) pinned for the caller.
        if entry <= 1 && self.native_depth == 0 {
            // A top-level activation ended: what it made is reachable from the heap or from its
            // result, so only the result (or the thrown value) stays pinned for the host.
            self.heap.pins.truncate(self.pin_base);
            let cell = match &result {
                Ok(v) => v.as_cell(),
                Err(Throw::Value(v)) => v.as_cell(),
                Err(_) => None,
            };
            if let Some(g) = cell {
                self.heap.pins.push(g);
            }
        }
        self.pin_base = saved_pin_base;
        self.run_caller_realm = saved_caller_realm;
        if self.realm != caller_realm {
            self.switch_realm(caller_realm);
        }
        result
    }

    /// Finds a handler for `exc`, popping frames. `Ok(None)` resumes execution; `Ok(Some(v))`
    /// means the entry frame completed with `v` (an async function's promise).
    fn unwind(&mut self, exc: Value, entry: usize) -> JsResult<Option<Value>> {
        loop {
            if self.frames.len() < entry {
                return Err(Throw::Value(exc));
            }
            let fi = self.frames.len() - 1;
            let pc = u32::try_from(self.frames[fi].pc.saturating_sub(1)).unwrap_or(u32::MAX);
            let handler = self.frames[fi]
                .code
                .handlers()
                .iter()
                .find(|h| h.start <= pc && pc < h.end)
                .copied();
            if let Some(h) = handler {
                let f = &mut self.frames[fi];
                while f.env_depth > u32::from(h.env_depth) {
                    f.env = f.env.and_then(|e| self.heap.env(e).parent);
                    f.env_depth -= 1;
                }
                f.pc = h.target as usize;
                self.pending_exception = Some(exc);
                return Ok(None);
            }
            let frame = self.frames.pop().expect("frame");
            self.stack.truncate(frame.stack_start());
            if let Some(p) = frame.async_promise {
                self.reject_promise(p, exc);
                let v = Value::Object(p);
                return match frame.ret {
                    Ret::Native => Ok(Some(v)),
                    Ret::Discard => Ok(None),
                    Ret::Reg(r) => {
                        let base = self.frames.last().map_or(0, |f| f.base);
                        self.stack[base + r as usize] = Val::from(v);
                        Ok(None)
                    }
                };
            }
            if frame.ret == Ret::Native {
                return Err(Throw::Value(exc));
            }
        }
    }

    /// Delivers a frame result; returns `Some` when the entry frame finished.
    fn deliver(&mut self, ret: Ret, v: Value) -> Option<Value> {
        match ret {
            Ret::Native => Some(v),
            Ret::Discard => None,
            Ret::Reg(r) => {
                let base = self.frames.last().map_or(0, |f| f.base);
                self.stack[base + r as usize] = Val::from(v);
                None
            }
        }
    }

    fn get_env(&self, start: Option<Gc>, depth: u16) -> Gc {
        let mut e = start.expect("environment");
        for _ in 0..depth {
            e = self.heap.env(e).parent.expect("parent environment");
        }
        e
    }

    fn atom_str(&self, a: u32) -> String {
        self.atoms.debug_name(Atom(a))
    }

    #[allow(
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        clippy::float_cmp,
        unused_assignments
    )] // The dispatch loop (a decoded `Jmp` sets `next` before jumping).
    #[cfg_attr(
        all(
            any(target_arch = "x86_64", target_arch = "aarch64"),
            any(target_os = "linux", target_os = "android")
        ),
        unsafe(link_section = ".text.bmux_js_exec")
    )]
    #[cfg_attr(
        all(
            any(target_arch = "x86_64", target_arch = "aarch64"),
            target_vendor = "apple",
            not(debug_assertions)
        ),
        unsafe(link_section = "__TEXT,__bmux_js_exec,regular,pure_instructions")
    )]
    fn exec(&mut self, entry: usize) -> JsResult<Val> {
        self.sync_realm();
        // The running frame (the top one): read from the frame stack (in memory) rather than
        // kept in a local the giant loop would carry and spill.
        macro_rules! top {
            () => {
                (*{
                    let n = self.frames.len() - 1;
                    &self.frames[n]
                })
            };
        }
        macro_rules! top_mut {
            () => {
                (*{
                    let n = self.frames.len() - 1;
                    &mut self.frames[n]
                })
            };
        }
        let mut code: Rc<FunctionCode> = top!().code.clone();
        let mut base = top!().base;
        let mut next = top!().pc;
        // The current function's instruction bytes. SAFETY: `code` holds the function, so the
        // bytes live as long as `code` keeps its value, and `reload!` replaces both together;
        // a frame's code is compiled (`running_code`).
        let mut bytes: &[u8] = unsafe { &*std::ptr::from_ref::<[u8]>(code.running_code()) };
        // The current frame's first register: `self.stack`'s buffer at `base`. It is taken
        // again (`sync_regs!`) wherever the stack may have grown (a frame pushed, the slow
        // path, a native call) or the frame changed (`reload!`), so register accesses are one
        // load from it rather than the stack's buffer plus `base`.
        let mut regs: *mut Val = self.stack.as_mut_ptr().wrapping_add(base);
        macro_rules! sync_regs {
            () => {
                regs = self.stack.as_mut_ptr().wrapping_add(base);
            };
        }
        // Charges `$spent` steps at a checkpoint (see `jump!`), running the periodic checks
        // when they are due. The top frame's `pc` must be current.
        macro_rules! charge {
            ($spent:expr) => {{
                let spent: u64 = $spent;
                if spent < self.check_left {
                    self.check_left -= spent;
                } else {
                    self.checkpoint_due(spent)?;
                }
            }};
        }
        macro_rules! reload {
            () => {{
                if top!().realm != self.realm {
                    self.switch_realm(top!().realm);
                }
                code = top!().code.clone();
                // SAFETY: as above.
                bytes = unsafe { &*std::ptr::from_ref::<[u8]>(code.running_code()) };
                base = top!().base;
                next = top!().pc;
                sync_regs!();
                // A call, return or throw is a checkpoint (a return charges its frame's run).
                charge!(1);
            }};
        }
        // Register `$i` of the current frame. SAFETY (here and in `set_r!`): the code was
        // verified, so `$i` is below the function's register count, the stack holds the top
        // frame's registers (`base .. base + num_regs`) while it runs, and `regs` points at
        // the first of them (taken since the stack last grew).
        macro_rules! r {
            ($i:expr) => {
                *{
                    debug_assert!(base + ($i as usize) < self.stack.len());
                    debug_assert!(std::ptr::eq(regs, self.stack.as_ptr().wrapping_add(base)));
                    unsafe { &*regs.add($i as usize) }
                }
            };
        }
        macro_rules! set_r {
            ($i:expr, $v:expr) => {{
                let v = $v;
                debug_assert!(base + ($i as usize) < self.stack.len());
                debug_assert!(std::ptr::eq(regs, self.stack.as_ptr().wrapping_add(base)));
                *unsafe { &mut *regs.add($i as usize) } = v;
            }};
        }
        loop {
            let pc = next;
            debug_assert!(
                pc < bytes.len(),
                "pc {pc} past {} bytes of {:?} (lazy: {}, took its body: {})",
                bytes.len(),
                code.name.to_rust_string(),
                code.lazy.is_some(),
                code.taken_body().is_some()
            );
            // SAFETY: `pc` is the start of a verified instruction (see `dec!`).
            let op = unsafe { *bytes.get_unchecked(pc) };
            // The frame's stored `pc` is only brought up to date before work that may need
            // it (anything that can call, throw or suspend): the fast paths below cannot.
            // Steps and the periodic checks are charged at checkpoints (`jump!`, `reload!`),
            // not per instruction; only the script profile sees every instruction.
            #[cfg(feature = "script-profile")]
            if self.step_limited {
                if let Some(ops) = self.op_profile.as_mut() {
                    ops.record(bytes, pc);
                }
                if self.script_profile.is_some() {
                    self.profile_ticks = self.profile_ticks.wrapping_add(1);
                    if self.profile_ticks.trailing_zeros() >= 6 {
                        self.sample_script(&code);
                    }
                }
            }
            // Decodes the instruction at `pc` (whose opcode, the constant `$op`, is at `$at`,
            // after the prefix of a wide instruction) and moves `next` past it.
            macro_rules! dec {
                ($W:literal, $at:expr, $op:expr) => {{
                    // SAFETY: the code was verified when it was compiled or loaded, and `pc`
                    // is the start of one of its instructions (the entry point, a decoded
                    // instruction's end, a verified jump or handler target or a stored frame
                    // `pc`, which is always one of those), whose opcode is `$op` at `$at` and
                    // whose width is `$W`.
                    let Some((i, n)) =
                        (unsafe { Instr::decode_trusted::<$W>($op, bytes, $at, pc) })
                    else {
                        unreachable!("verified code decodes");
                    };
                    next = n;
                    i
                }};
            }
            // Jumps to `$t`. A backward jump is a checkpoint charged with the loop body it
            // closes, where the periodic checks (or a due collection) run. Every unbounded run
            // of a frame passes one (a loop's back edge) or a call or return (`reload!`).
            macro_rules! jump {
                ($t:expr) => {{
                    let t = $t as usize;
                    if t <= pc {
                        let spent = steps_between(t, pc);
                        if spent < self.check_left && !self.gc_due_fast() {
                            self.check_left -= spent;
                        } else {
                            top_mut!().pc = t;
                            self.checkpoint_due(spent)?;
                        }
                    }
                    next = t;
                }};
            }
            macro_rules! slow {
                ($instr:expr) => {{
                    top_mut!().pc = next;
                    match self.exec_slow($instr, pc, entry)? {
                        Flow::Next => {
                            next = top!().pc;
                            sync_regs!();
                            // A backward move on the slow path (a jump, a loop's next
                            // iteration, a handler) is a checkpoint too.
                            if next <= pc {
                                charge!(steps_between(next, pc));
                            }
                        }
                        Flow::Reload => reload!(),
                        Flow::Done(v) => return Ok(Val::from(v)),
                    }
                    // Makes `slow!()` diverge so it can stand in for a value.
                    #[allow(clippy::needless_continue)]
                    continue;
                }};
            }
            // A numeric binary operator: `$e` on two numbers, the slow path otherwise.
            macro_rules! num_bin {
                ($W:literal, $at:expr, $op:expr, |$x:ident, $y:ident| $e:expr) => {{
                    let i = dec!($W, $at, $op);
                    let Instr::Bin { dst, a, b, .. } = i else {
                        unreachable!()
                    };
                    if let (Some($x), Some($y)) = (r!(a).as_number(), r!(b).as_number()) {
                        set_r!(dst, $e);
                        continue;
                    }
                    slow!(i);
                }};
            }
            // `num_bin!` with the small integer immediate as the right operand.
            macro_rules! imm_bin {
                ($W:literal, $at:expr, $op:expr, |$x:ident, $y:ident| $e:expr) => {{
                    let i = dec!($W, $at, $op);
                    let Instr::BinImm { dst, a, imm, .. } = i else {
                        unreachable!()
                    };
                    if let Some($x) = r!(a).as_number() {
                        let $y = f64::from(imm);
                        set_r!(dst, $e);
                        continue;
                    }
                    slow!(i);
                }};
            }
            // A numeric unary operator.
            macro_rules! num_un {
                ($W:literal, $at:expr, $op:expr, |$n:ident| $e:expr) => {{
                    let i = dec!($W, $at, $op);
                    let Instr::Un { dst, src, .. } = i else {
                        unreachable!()
                    };
                    if let Some($n) = r!(src).as_number() {
                        set_r!(dst, $e);
                        continue;
                    }
                    slow!(i);
                }};
            }
            // A compare-and-branch on two numbers (a backward jump taken checks for a due
            // collection).
            macro_rules! jmp_cmp {
                ($W:literal, $at:expr, $op:expr, $jump_if:expr, |$x:ident, $y:ident| $c:expr) => {{
                    let i = dec!($W, $at, $op);
                    let Instr::JmpCmp { a, b, target, .. } = i else {
                        unreachable!()
                    };
                    if let (Some($x), Some($y)) = (r!(a).as_number(), r!(b).as_number()) {
                        if ($c) == $jump_if {
                            jump!(target);
                        }
                        continue;
                    }
                    slow!(i);
                }};
            }
            // The same for `==`, `!=`, `===` and `!==`, on what `$equal` answers for: whether the
            // two are equal.
            macro_rules! jmp_equal {
                ($W:literal, $at:expr, $op:expr, $jump_if:expr, |$x:ident, $y:ident| $equal:expr) => {{
                    let i = dec!($W, $at, $op);
                    let Instr::JmpCmp { a, b, target, .. } = i else {
                        unreachable!()
                    };
                    let ($x, $y) = (&r!(a), &r!(b));
                    if let Some(equal) = $equal {
                        if equal == $jump_if {
                            jump!(target);
                        }
                        continue;
                    }
                    slow!(i);
                }};
            }
            // The fast paths, for one operand width (`$o` is the opcode, at `$at`).
            macro_rules! fast_ops {
                ($W:literal, $at:expr, $o:expr) => {
                    match $o {
                    op::Checkpoint => {
                        next = $at + 1;
                        top_mut!().pc = next;
                        charge!(CHECKPOINT_STEPS);
                    }
                    op::Mov => {
                        let Instr::Mov { dst, src } = dec!($W, $at, op::Mov) else {
                            unreachable!()
                        };
                        let v = r!(src).clone();
                        set_r!(dst, v);
                    }
                    op::LoadUndef => {
                        let Instr::LoadUndef { dst } = dec!($W, $at, op::LoadUndef) else {
                            unreachable!()
                        };
                        set_r!(dst, Val::UNDEFINED);
                    }
                    op::LoadNull => {
                        let Instr::LoadNull { dst } = dec!($W, $at, op::LoadNull) else {
                            unreachable!()
                        };
                        set_r!(dst, Val::NULL);
                    }
                    op::LoadBool => {
                        let Instr::LoadBool { dst, value } = dec!($W, $at, op::LoadBool) else {
                            unreachable!()
                        };
                        set_r!(dst, Val::bool(value));
                    }
                    op::LoadInt => {
                        let Instr::LoadInt { dst, value } = dec!($W, $at, op::LoadInt) else {
                            unreachable!()
                        };
                        set_r!(dst, Val::number(f64::from(value)));
                    }
                    op::LoadEmpty => {
                        let Instr::LoadEmpty { dst } = dec!($W, $at, op::LoadEmpty) else {
                            unreachable!()
                        };
                        set_r!(dst, Val::EMPTY);
                    }
                    op::CheckTdz => {
                        let i = dec!($W, $at, op::CheckTdz);
                        let Instr::CheckTdz { src, .. } = i else {
                            unreachable!()
                        };
                        if r!(src).is_empty() {
                            slow!(i);
                        }
                    }
                    op::CheckThis => {
                        let i = dec!($W, $at, op::CheckThis);
                        let Instr::CheckThis { src } = i else {
                            unreachable!()
                        };
                        if r!(src).is_empty() {
                            slow!(i);
                        }
                    }
                    op::LoadThis => {
                        let Instr::LoadThis { dst } = dec!($W, $at, op::LoadThis) else {
                            unreachable!()
                        };
                        let v = top!().this.clone();
                        set_r!(dst, v);
                    }
                    op::GetEnv => {
                        let Instr::GetEnv { dst, depth, slot } = dec!($W, $at, op::GetEnv) else {
                            unreachable!()
                        };
                        let e = self.get_env(top!().env, depth);
                        let v = self.heap.env(e).slots[slot as usize].clone();
                        set_r!(dst, v);
                    }
                    op::SetEnv => {
                        let Instr::SetEnv { depth, slot, src } = dec!($W, $at, op::SetEnv) else {
                            unreachable!()
                        };
                        let e = self.get_env(top!().env, depth);
                        let v = r!(src).clone();
                        let env = self.heap.env_mut_storing(e, &v);
                            env.slots[slot as usize] = v;
                    }
                    BIN_ADD => num_bin!($W, $at, BIN_ADD, |x, y| Val::number(x + y)),
                    BIN_SUB => num_bin!($W, $at, BIN_SUB, |x, y| Val::number(x - y)),
                    BIN_MUL => num_bin!($W, $at, BIN_MUL, |x, y| Val::number(x * y)),
                    BIN_DIV => num_bin!($W, $at, BIN_DIV, |x, y| Val::number(x / y)),
                    BIN_MOD => num_bin!($W, $at, BIN_MOD, |x, y| Val::number(js_rem(x, y))),
                    BIN_LT => num_bin!($W, $at, BIN_LT, |x, y| Val::bool(x < y)),
                    BIN_GT => num_bin!($W, $at, BIN_GT, |x, y| Val::bool(x > y)),
                    BIN_LT_EQ => num_bin!($W, $at, BIN_LT_EQ, |x, y| Val::bool(x <= y)),
                    BIN_GT_EQ => num_bin!($W, $at, BIN_GT_EQ, |x, y| Val::bool(x >= y)),
                    BIN_EQ => num_bin!($W, $at, BIN_EQ, |x, y| Val::bool(x == y)),
                    BIN_STRICT_EQ => num_bin!($W, $at, BIN_STRICT_EQ, |x, y| Val::bool(x == y)),
                    BIN_NOT_EQ => num_bin!($W, $at, BIN_NOT_EQ, |x, y| Val::bool(x != y)),
                    BIN_STRICT_NOT_EQ => {
                        num_bin!($W, $at, BIN_STRICT_NOT_EQ, |x, y| Val::bool(x != y))
                    }
                    BIN_BIT_AND => num_bin!($W, $at, BIN_BIT_AND, |x, y| Val::number(int_bin(
                        BinOp::BitAnd,
                        x,
                        y
                    ))),
                    BIN_BIT_OR => num_bin!($W, $at, BIN_BIT_OR, |x, y| Val::number(int_bin(
                        BinOp::BitOr,
                        x,
                        y
                    ))),
                    BIN_BIT_XOR => num_bin!($W, $at, BIN_BIT_XOR, |x, y| Val::number(int_bin(
                        BinOp::BitXor,
                        x,
                        y
                    ))),
                    BIN_SHL => num_bin!($W, $at, BIN_SHL, |x, y| Val::number(int_bin(
                        BinOp::Shl,
                        x,
                        y
                    ))),
                    BIN_SHR => num_bin!($W, $at, BIN_SHR, |x, y| Val::number(int_bin(
                        BinOp::Shr,
                        x,
                        y
                    ))),
                    BIN_USHR => num_bin!($W, $at, BIN_USHR, |x, y| Val::number(int_bin(
                        BinOp::UShr,
                        x,
                        y
                    ))),
                    BI_ADD => imm_bin!($W, $at, BI_ADD, |x, y| Val::number(x + y)),
                    BI_SUB => imm_bin!($W, $at, BI_SUB, |x, y| Val::number(x - y)),
                    BI_MUL => imm_bin!($W, $at, BI_MUL, |x, y| Val::number(x * y)),
                    BI_MOD => imm_bin!($W, $at, BI_MOD, |x, y| Val::number(js_rem(x, y))),
                    BI_SHL => imm_bin!($W, $at, BI_SHL, |x, y| Val::number(int_bin(BinOp::Shl, x, y))),
                    BI_SHR => imm_bin!($W, $at, BI_SHR, |x, y| Val::number(int_bin(BinOp::Shr, x, y))),
                    BI_USHR => imm_bin!($W, $at, BI_USHR, |x, y| Val::number(int_bin(BinOp::UShr, x, y))),
                    BI_BIT_AND => imm_bin!($W, $at, BI_BIT_AND, |x, y| Val::number(int_bin(BinOp::BitAnd, x, y))),
                    BI_BIT_OR => imm_bin!($W, $at, BI_BIT_OR, |x, y| Val::number(int_bin(BinOp::BitOr, x, y))),
                    BI_BIT_XOR => imm_bin!($W, $at, BI_BIT_XOR, |x, y| Val::number(int_bin(BinOp::BitXor, x, y))),
                    BI_STRICT_EQ => imm_bin!($W, $at, BI_STRICT_EQ, |x, y| Val::bool(x == y)),
                    BI_STRICT_NOT_EQ => imm_bin!($W, $at, BI_STRICT_NOT_EQ, |x, y| Val::bool(x != y)),
                    BI_LT => imm_bin!($W, $at, BI_LT, |x, y| Val::bool(x < y)),
                    BI_GT => imm_bin!($W, $at, BI_GT, |x, y| Val::bool(x > y)),
                    BI_LT_EQ => imm_bin!($W, $at, BI_LT_EQ, |x, y| Val::bool(x <= y)),
                    BI_GT_EQ => imm_bin!($W, $at, BI_GT_EQ, |x, y| Val::bool(x >= y)),
                    UN_INC => num_un!($W, $at, UN_INC, |n| Val::number(n + 1.0)),
                    UN_DEC => num_un!($W, $at, UN_DEC, |n| Val::number(n - 1.0)),
                    UN_NEG => num_un!($W, $at, UN_NEG, |n| Val::number(-n)),
                    UN_PLUS => num_un!($W, $at, UN_PLUS, |n| Val::number(n)),
                    UN_TO_NUMERIC => num_un!($W, $at, UN_TO_NUMERIC, |n| Val::number(n)),
                    UN_BIT_NOT => num_un!($W, $at, UN_BIT_NOT, |n| Val::number(f64::from(
                        !crate::number::to_int32(n)
                    ))),
                    UN_NOT => {
                        let Instr::Un { dst, src, .. } = dec!($W, $at, UN_NOT) else {
                            unreachable!()
                        };
                        let v = Val::bool(!r!(src).truthy(&self.heap));
                        set_r!(dst, v);
                    }
                    // Conversions to a string or property key leave a string as it is (and to a
                    // property key a number too).
                    UN_TO_STRING | UN_TO_PRIM_STRING | UN_TO_PROPERTY_KEY => {
                        let i = dec!($W, $at, $o);
                        let Instr::Un { op, dst, src } = i else {
                            unreachable!()
                        };
                        if r!(src).is_string()
                            || (op == UnOp::ToPropertyKey && r!(src).as_number().is_some())
                        {
                            let v = r!(src).clone();
                            set_r!(dst, v);
                            continue;
                        }
                        slow!(i);
                    }
                    op::Jmp => {
                        let i = dec!($W, $at, op::Jmp);
                        let Instr::Jmp { target } = i else {
                            unreachable!()
                        };
                        jump!(target);
                    }
                    op::LoadConst => {
                        let i = dec!($W, $at, op::LoadConst);
                        let Instr::LoadConst { dst, idx } = i else {
                            unreachable!()
                        };
                        let v = match &code.consts[idx as usize] {
                            Const::Number(n) => Val::number(*n),
                            Const::String(s) => Val::string(self.const_string(s)),
                            _ => slow!(i),
                        };
                        set_r!(dst, v);
                    }
                    op::JmpTrue => {
                        let Instr::JmpTrue { cond, target } = dec!($W, $at, op::JmpTrue) else {
                            unreachable!()
                        };
                        if r!(cond).truthy(&self.heap) {
                            jump!(target);
                        }
                    }
                    op::JmpFalse => {
                        let Instr::JmpFalse { cond, target } = dec!($W, $at, op::JmpFalse) else {
                            unreachable!()
                        };
                        if !r!(cond).truthy(&self.heap) {
                            jump!(target);
                        }
                    }
                    JMP_LT => jmp_cmp!($W, $at, JMP_LT, false, |x, y| x < y),
                    JMP_LT_IF => jmp_cmp!($W, $at, JMP_LT_IF, true, |x, y| x < y),
                    JMP_GT => jmp_cmp!($W, $at, JMP_GT, false, |x, y| x > y),
                    JMP_GT_IF => jmp_cmp!($W, $at, JMP_GT_IF, true, |x, y| x > y),
                    JMP_LT_EQ => jmp_cmp!($W, $at, JMP_LT_EQ, false, |x, y| x <= y),
                    JMP_LT_EQ_IF => jmp_cmp!($W, $at, JMP_LT_EQ_IF, true, |x, y| x <= y),
                    JMP_GT_EQ => jmp_cmp!($W, $at, JMP_GT_EQ, false, |x, y| x >= y),
                    JMP_GT_EQ_IF => jmp_cmp!($W, $at, JMP_GT_EQ_IF, true, |x, y| x >= y),
                    JMP_EQ => {
                        jmp_equal!($W, $at, JMP_EQ, false, |x, y| x.loose_equals_fast(y))
                    }
                    JMP_EQ_IF => {
                        jmp_equal!($W, $at, JMP_EQ_IF, true, |x, y| x.loose_equals_fast(y))
                    }
                    JMP_NOT_EQ => {
                        jmp_equal!($W, $at, JMP_NOT_EQ, true, |x, y| x.loose_equals_fast(y))
                    }
                    JMP_NOT_EQ_IF => {
                        jmp_equal!($W, $at, JMP_NOT_EQ_IF, false, |x, y| x.loose_equals_fast(y))
                    }
                    JMP_STRICT_EQ => {
                        jmp_equal!($W, $at, JMP_STRICT_EQ, false, |x, y| Some(x.strict_equals(y, &self.heap)))
                    }
                    JMP_STRICT_EQ_IF => {
                        jmp_equal!($W, $at, JMP_STRICT_EQ_IF, true, |x, y| Some(x.strict_equals(y, &self.heap)))
                    }
                    JMP_STRICT_NOT_EQ => {
                        jmp_equal!($W, $at, JMP_STRICT_NOT_EQ, true, |x, y| Some(x.strict_equals(y, &self.heap)))
                    }
                    JMP_STRICT_NOT_EQ_IF => {
                        jmp_equal!($W, $at, JMP_STRICT_NOT_EQ_IF, false, |x, y| Some(x.strict_equals(y, &self.heap)))
                    }
                    op::GetProp => {
                        let i = dec!($W, $at, op::GetProp);
                        let Instr::GetProp { dst, obj, name, ic } = i else {
                            unreachable!()
                        };
                        if let Some(g) = r!(obj).as_object() {
                            let o = self.heap.obj(g);
                            if let ObjectKind::Array { length, .. } = o.kind
                                && code.names()[name as usize] == names::LENGTH
                            {
                                set_r!(dst, Val::number(f64::from(length)));
                                continue;
                            }
                            let e = code.feedback.prop(ic);
                            if o.shape().map(|s| s + 1) == Some(e.shape) {
                                let holder = match e.kind {
                                    IcKind::Own => Some(o),
                                    IcKind::Proto
                                        if e.epoch == self.shapes.epoch()
                                            && proto_key(o.proto) == e.proto =>
                                    {
                                        Some(self.heap.obj(Gc::new(e.holder - 1)))
                                    }
                                    _ => None,
                                };
                                if let Some(v) = holder.and_then(|h| h.data_at(e.slot)) {
                                    set_r!(dst, v);
                                    continue;
                                }
                            }
                        } else if let Some(s) = r!(obj).as_str()
                            && code.names()[name as usize] == names::LENGTH
                        {
                            #[allow(clippy::cast_precision_loss)] // String lengths are far below 2^53.
                            let n = s.len(&self.heap) as f64;
                            set_r!(dst, Val::number(n));
                            continue;
                        }
                        slow!(i);
                    }
                    op::GetThisProp => {
                        let i = dec!($W, $at, op::GetThisProp);
                        let Instr::GetThisProp { dst, ic, .. } = i else {
                            unreachable!()
                        };
                        if let Some(g) = top!().this.as_object() {
                            let o = self.heap.obj(g);
                            let e = code.feedback.prop(ic);
                            if o.shape().map(|s| s + 1) == Some(e.shape) {
                                let holder = match e.kind {
                                    IcKind::Own => Some(o),
                                    IcKind::Proto
                                        if e.epoch == self.shapes.epoch()
                                            && proto_key(o.proto) == e.proto =>
                                    {
                                        Some(self.heap.obj(Gc::new(e.holder - 1)))
                                    }
                                    _ => None,
                                };
                                if let Some(v) = holder.and_then(|h| h.data_at(e.slot)) {
                                    set_r!(dst, v);
                                    continue;
                                }
                            }
                        }
                        slow!(i);
                    }
                    op::DefineNamed => {
                        let i = dec!($W, $at, op::DefineNamed);
                        let Instr::DefineNamed { obj, src, ic, .. } = i else {
                            unreachable!()
                        };
                        if let Some(g) = r!(obj).as_object() {
                            let e = code.feedback.prop(ic);
                            let o = self.heap.obj(g);
                            if e.kind == IcKind::Transition
                                && o.shape().map(|s| s + 1) == Some(e.shape)
                                && ic_kind_ok(&o.kind)
                                && o.extensible()
                                && !o.is_proto()
                                && !o.slots_full()
                                && self.shapes.is_live(e.holder)
                            {
                                let v = r!(src).clone();
                                self.heap.obj_mut_storing(g, &v).push_slot(e.holder, v);
                                self.heap.note_growth(24);
                                continue;
                            }
                        }
                        slow!(i);
                    }
                    op::SetProp => {
                        let i = dec!($W, $at, op::SetProp);
                        let Instr::SetProp { obj, src, ic, .. } = i else {
                            unreachable!()
                        };
                        if let Some(g) = r!(obj).as_object() {
                            let e = code.feedback.prop(ic);
                            if e.kind == IcKind::Own
                                && self.heap.obj(g).shape().map(|s| s + 1) == Some(e.shape)
                            {
                                let v = r!(src).clone();
                                self.heap.obj_mut_storing(g, &v).set_slot_at(e.slot, v);
                                continue;
                            }
                            if e.kind == IcKind::Transition && self.add_known(g, ic, &r!(src)) {
                                continue;
                            }
                        }
                        slow!(i);
                    }
                    op::GetElem => {
                        let i = dec!($W, $at, op::GetElem);
                        let Instr::GetElem { dst, obj, key } = i else {
                            unreachable!()
                        };
                        if let (Some(g), Some(n)) = (r!(obj).as_object(), r!(key).as_number()) {
                            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                            let k = n as u32;
                            let o = self.heap.obj(g);
                            if f64::from(k) == n
                                && let Some(d) = o.dense()
                                && let Some(v) = d.get(k as usize)
                                && !v.is_empty()
                                && !matches!(
                                    o.kind,
                                    ObjectKind::Arguments { env: Some(_), .. }
                                        | ObjectKind::Proxy(_)
                                        | ObjectKind::TypedArray(_)
                                )
                            {
                                set_r!(dst, v);
                                continue;
                            }
                            if f64::from(k) == n
                                && matches!(o.kind, ObjectKind::TypedArray(_))
                                && let Some(v) = self.ta_read(g, k)
                            {
                                set_r!(dst, v);
                                continue;
                            }
                        }
                        slow!(i);
                    }
                    op::SetElem => {
                        let i = dec!($W, $at, op::SetElem);
                        let Instr::SetElem { obj, key, src } = i else {
                            unreachable!()
                        };
                        if let (Some(g), Some(n)) = (r!(obj).as_object(), r!(key).as_number()) {
                            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                            let k = n as u32;
                            let v = r!(src).clone();
                            if f64::from(k) == n && k < u32::MAX {
                                if self.set_dense_fast(g, k, v) {
                                    continue;
                                }
                                if let Some(v) = r!(src).as_number()
                                    && self.ta_write(g, k, v)
                                {
                                    continue;
                                }
                            }
                        }
                        slow!(i);
                    }
                    op::JmpNullish => {
                        let Instr::JmpNullish { src, target } = dec!($W, $at, op::JmpNullish) else {
                            unreachable!()
                        };
                        if r!(src).is_nullish() {
                            jump!(target);
                        }
                    }
                    op::JmpNotNullish => {
                        let Instr::JmpNotNullish { src, target } = dec!($W, $at, op::JmpNotNullish) else {
                            unreachable!()
                        };
                        if !r!(src).is_nullish() {
                            jump!(target);
                        }
                    }
                    op::JmpUndefined => {
                        let Instr::JmpUndefined { src, target } = dec!($W, $at, op::JmpUndefined) else {
                            unreachable!()
                        };
                        if r!(src).is_undefined() {
                            jump!(target);
                        }
                    }
                    op::JmpNotUndefined => {
                        let Instr::JmpNotUndefined { src, target } = dec!($W, $at, op::JmpNotUndefined) else {
                            unreachable!()
                        };
                        if !r!(src).is_undefined() {
                            jump!(target);
                        }
                    }
                    op::JmpStrictEq => {
                        let Instr::JmpStrictEq { a, b, target } = dec!($W, $at, op::JmpStrictEq) else {
                            unreachable!()
                        };
                        if r!(a).strict_equals(&r!(b), &self.heap) {
                            jump!(target);
                        }
                    }
                    op::GetGlobal => {
                        let i = dec!($W, $at, op::GetGlobal);
                        let Instr::GetGlobal { dst, name, ic } = i else {
                            unreachable!()
                        };
                        if let Some(v) = self.global_ic_get(|| code.names()[name as usize], ic, &code) {
                            set_r!(dst, v);
                            continue;
                        }
                        slow!(i);
                    }
                    op::Call => {
                        let i = dec!($W, $at, op::Call);
                        let Instr::Call {
                            dst,
                            callee,
                            this,
                            args,
                            argc,
                        } = i
                        else {
                            unreachable!()
                        };
                        if let Some(g) = r!(callee).as_object()
                            && let ObjectKind::Function(c) = &self.heap.obj(g).kind
                            && c.may_call_fast()
                        {
                            let t = r!(this).clone();
                            top_mut!().pc = next;
                            self.push_closure_frame_from_stack(
                                g,
                                t,
                                base + args as usize,
                                argc as usize,
                                Ret::Reg(dst),
                            )?;
                            reload!();
                            continue;
                        }
                        // A native function in this realm: called with its arguments straight
                        // from the registers, which root them (as they root the callee and
                        // `this`). `f.call(...)` / `f.apply(...)` and bound functions without
                        // bound arguments whose target is bytecode push the target's frame here
                        // instead, so it runs in this loop rather than in a nested one.
                        let Some(g) = r!(callee).as_object() else {
                            slow!(i);
                        };
                        let (native, forwards) = match &self.heap.obj(g).kind {
                            ObjectKind::Native(n) if n.realm == self.realm => {
                                let forwards = matches!(n.imp, NativeImpl::Builtin(f)
                                    if std::ptr::fn_addr_eq(f, crate::builtins::function::CALL)
                                        || std::ptr::fn_addr_eq(f, crate::builtins::function::APPLY));
                                (Some(n.imp.clone()), forwards)
                            }
                            ObjectKind::Bound(_) => (None, true),
                            _ => slow!(i),
                        };
                        if forwards {
                            top_mut!().pc = next;
                            let this_value = r!(this).clone();
                            if let Some((target, this_arg, from, count, list)) = self.forwarded_call(
                                g,
                                &this_value,
                                base + args as usize,
                                argc as usize,
                            )? {
                                match list {
                                    None => self.push_closure_frame_from_stack(
                                        target,
                                        this_arg,
                                        from,
                                        count,
                                        Ret::Reg(dst),
                                    )?,
                                    Some(list) => self.push_closure_frame(
                                        target,
                                        this_arg.into_value(),
                                        &list,
                                        Value::Undefined,
                                        Ret::Reg(dst),
                                        false,
                                    )?,
                                }
                                reload!();
                                continue;
                            }
                        }
                        let Some(imp) = native else {
                            slow!(i);
                        };
                        top_mut!().pc = next;
                        let t = r!(this).get();
                        let v = self.call_native_from_stack(
                            &imp,
                            g,
                            &t,
                            base + args as usize,
                            argc as usize,
                        )?;
                        // The native may have run script, which can grow the stack.
                        sync_regs!();
                        set_r!(dst, Val::from(v));
                    }
                    op::Return => {
                        let i = dec!($W, $at, op::Return);
                        let Instr::Return { src } = i else {
                            unreachable!()
                        };
                        let frame = &top!();
                        if let Ret::Reg(ret) = frame.ret
                            && !frame.construct
                            && frame.async_promise.is_none()
                            && self.frames.len() > entry
                            && !self.gc_due_fast()
                        {
                            let v = r!(src).clone();
                            // The frame's straight-line run is at most its return position.
                            self.check_left = self.check_left.saturating_sub(steps_between(0, pc));
                            self.pop_frame();
                            let caller = self.frames.len() - 1;
                            let cb = self.frames[caller].base;
                            self.stack[cb + ret as usize] = v;
                            reload!();
                            continue;
                        }
                        // The entry frame of a call from Rust (a callback, a getter) returning
                        // a plain value: the activation ends here.
                        if frame.ret == Ret::Native
                            && !frame.construct
                            && frame.async_promise.is_none()
                            && !self.gc_due_fast()
                        {
                            let v = r!(src).clone();
                            self.pop_frame();
                            return Ok(v);
                        }
                        slow!(i);
                    }
                    // Wide instructions (registers, constants or jumps past one byte): the
                    // common ones here, the rest on the slow path.
                    op::WIDE => match bytes[pc + 1] {
                        op::Mov => {
                            let Instr::Mov { dst, src } = dec!(2, pc + 1, op::Mov) else {
                                unreachable!()
                            };
                            let v = r!(src).clone();
                            set_r!(dst, v);
                        }
                        op::LoadUndef => {
                            let Instr::LoadUndef { dst } = dec!(2, pc + 1, op::LoadUndef) else {
                                unreachable!()
                            };
                            set_r!(dst, Val::UNDEFINED);
                        }
                        op::LoadInt => {
                            let Instr::LoadInt { dst, value } = dec!(2, pc + 1, op::LoadInt) else {
                                unreachable!()
                            };
                            set_r!(dst, Val::number(f64::from(value)));
                        }
                        op::GetEnv => {
                            let Instr::GetEnv { dst, depth, slot } = dec!(2, pc + 1, op::GetEnv)
                            else {
                                unreachable!()
                            };
                            let e = self.get_env(top!().env, depth);
                            let v = self.heap.env(e).slots[slot as usize].clone();
                            set_r!(dst, v);
                        }
                        op::SetEnv => {
                            let Instr::SetEnv { depth, slot, src } = dec!(2, pc + 1, op::SetEnv)
                            else {
                                unreachable!()
                            };
                            let e = self.get_env(top!().env, depth);
                            let v = r!(src).clone();
                            let env = self.heap.env_mut_storing(e, &v);
                            env.slots[slot as usize] = v;
                        }
                        op::LoadConst => {
                            let i = dec!(2, pc + 1, op::LoadConst);
                            let Instr::LoadConst { dst, idx } = i else {
                                unreachable!()
                            };
                            let v = match &code.consts[idx as usize] {
                                Const::Number(n) => Val::number(*n),
                                Const::String(s) => Val::string(self.const_string(s)),
                                _ => slow!(i),
                            };
                            set_r!(dst, v);
                        }
                        op::Jmp => {
                            let i = dec!(2, pc + 1, op::Jmp);
                            let Instr::Jmp { target } = i else {
                                unreachable!()
                            };
                            jump!(target);
                        }
                        op::JmpTrue => {
                            let Instr::JmpTrue { cond, target } = dec!(2, pc + 1, op::JmpTrue)
                            else {
                                unreachable!()
                            };
                            if r!(cond).truthy(&self.heap) {
                                jump!(target);
                            }
                        }
                        op::JmpFalse => {
                            let Instr::JmpFalse { cond, target } = dec!(2, pc + 1, op::JmpFalse)
                            else {
                                unreachable!()
                            };
                            if !r!(cond).truthy(&self.heap) {
                                jump!(target);
                            }
                        }
                        _ => {
                            let Some((i, n)) = decode(bytes, pc) else {
                                unreachable!("verified code decodes");
                            };
                            next = n;
                            slow!(i);
                        }
                    },
                    // Integers past 16 bits (`% 1000000007`, hashes, masks).
                    op::EXTRA_WIDE if bytes[pc + 1] == op::LoadInt => {
                        let Instr::LoadInt { dst, value } = dec!(4, pc + 1, op::LoadInt) else {
                            unreachable!()
                        };
                        set_r!(dst, Val::number(f64::from(value)));
                    }
                    _ => {
                        let Some((i, n)) = decode(bytes, pc) else {
                            unreachable!("verified code decodes");
                        };
                        next = n;
                        slow!(i);
                    }
                }
                };
            }
            fast_ops!(1, pc, op);
        }
    }

    /// A checkpoint of the dispatch loop whose `spent` steps exhaust what is left before the
    /// periodic checks (or one where a collection is due): the steps are charged to the
    /// budget, the interrupt and the deadline are checked, a due collection runs, and the
    /// next chunk of steps is taken from the budget. The top frame's `pc` is current.
    #[cold]
    #[inline(never)]
    fn checkpoint_due(&mut self, spent: u64) -> JsResult<()> {
        let over = spent.saturating_sub(self.check_left);
        self.check_left = 0;
        if self.step_limited {
            if self.steps_left <= over {
                self.steps_left = 0;
                return Err(Throw::Terminate(Termination::StepLimit));
            }
            self.steps_left -= over;
        }
        self.check_interrupt()?;
        self.safepoint_gc()?;
        let chunk = if self.step_limited {
            let chunk = self.steps_left.min(CHECK_CHUNK);
            self.steps_left -= chunk;
            chunk
        } else {
            CHECK_CHUNK
        };
        self.check_left = chunk;
        Ok(())
    }

    /// Executes one instruction outside the fast paths of [`Runtime::exec`]. The current frame is
    /// the top one, and its `pc` already points past `instr`.
    #[inline(never)]
    fn exec_slow(&mut self, instr: Instr, pc: usize, entry: usize) -> JsResult<Flow> {
        let has_name = match instr {
            Instr::SetProp { .. } | Instr::GetProp { .. } | Instr::GetThisProp { .. } => true,
            Instr::GetElem { key, .. } | Instr::SetElem { key, .. } => {
                let base = self.frames[self.frames.len() - 1].base;
                self.stack[base + usize::from(key)].as_number().is_none()
            }
            _ => false,
        };
        // (Only calls at the end: nothing has to be kept for these.)
        if has_name {
            self.exec_known(instr, pc, entry)
        } else {
            self.exec_any(instr, pc, entry)
        }
    }

    /// Executes a get or set as a cache knows it, or in `exec_any`. That one prepares for all that
    /// an instruction may need, which costs more than most of these do.
    #[inline(never)]
    fn exec_known(&mut self, instr: Instr, pc: usize, entry: usize) -> JsResult<Flow> {
        let is_done = match instr {
            Instr::SetProp { .. } => self.set_prop_known(&instr),
            Instr::GetProp { .. } | Instr::GetThisProp { .. } => {
                match self.get_prop_known(&instr) {
                    Known::Value => true,
                    Known::Getter(g, getter, dst) => {
                        if let Some(flow) = self.run_getter(g, getter, dst)? {
                            return Ok(flow);
                        }
                        false
                    }
                    Known::Nothing => false,
                }
            }
            Instr::GetElem { .. } => self.get_elem_known(&instr),
            Instr::SetElem { .. } => self.set_elem_known(&instr),
            _ => false,
        };
        if is_done {
            return Ok(Flow::Next);
        }
        self.exec_any(instr, pc, entry)
    }

    /// Runs a getter for `g`, whose value register `dst` gets, or begins to, if it is a function of
    /// the engine or an ordinary one of this realm.
    #[inline]
    fn run_getter(&mut self, g: Gc, getter: Gc, dst: u16) -> JsResult<Option<Flow>> {
        match &self.heap.obj(getter).kind {
            ObjectKind::Function(c) if c.may_call_fast() && c.realm == self.realm => {
                let this = Val::object(g);
                self.push_closure_frame_from_stack(getter, this, 0, 0, Ret::Reg(dst))?;
                return Ok(Some(Flow::Reload));
            }
            ObjectKind::Native(_) => {}
            _ => return Ok(None),
        }
        let v = if let Some(length) = self.ta_length_by(getter, g) {
            length
        } else {
            self.drop_pins();
            Val::from(self.call(&Value::Object(getter), &Value::Object(g), &[])?)
        };
        let at = self.frames[self.frames.len() - 1].base + usize::from(dst);
        self.stack[at] = v;
        Ok(Some(Flow::Next))
    }

    /// What `GetProp` and `GetThisProp` read from.
    #[inline]
    fn receiver(&self, instr: &Instr) -> Val {
        let frame = &self.frames[self.frames.len() - 1];
        match *instr {
            Instr::GetProp { obj, .. } => self.stack[frame.base + usize::from(obj)].clone(),
            _ => frame.this.clone(),
        }
    }

    /// `SetProp` if the shared cache knows how; returns whether it did.
    #[inline(never)] // `exec_slow` stays small.
    fn set_prop_known(&mut self, instr: &Instr) -> bool {
        let Instr::SetProp { obj, name, src, ic } = *instr else {
            return false;
        };
        let frame = &self.frames[self.frames.len() - 1];
        let Some(g) = self.stack[frame.base + usize::from(obj)].as_object() else {
            return false;
        };
        let v = self.stack[frame.base + usize::from(src)].clone();
        let code = Rc::clone(&frame.code);
        self.set_prop_cached(g, name, &v, ic, &code)
    }

    /// `GetProp` and `GetThisProp` if a cache knows the value, or the function that gives it.
    #[inline]
    fn get_prop_known(&mut self, instr: &Instr) -> Known {
        let (Instr::GetProp { dst, name, ic, .. } | Instr::GetThisProp { dst, name, ic }) = *instr
        else {
            return Known::Nothing;
        };
        let from = self.receiver(instr);
        let frame = &self.frames[self.frames.len() - 1];
        let (base, code) = (frame.base, &frame.code);
        let name = code.names()[name as usize];
        let Some(g) = from.as_object() else {
            // The methods of strings.
            if from.as_str().is_none() || name == names::LENGTH {
                return Known::Nothing;
            }
            let Some(v) = self.string_method_ic(name, ic, code) else {
                return Known::Nothing;
            };
            self.stack[base + usize::from(dst)] = Val::from(v);
            return Known::Value;
        };
        let site = code.feedback.prop(ic);
        let o = self.heap.obj(g);
        let Some(shape) = o.shape() else {
            return Known::Nothing;
        };
        // A site that sees objects of several kinds: the shared cache may know this one.
        let is_site = site.shape == shape + 1
            && (site.kind == IcKind::Own || site.proto == proto_key(o.proto));
        let known = if is_site {
            Some(site)
        } else {
            self.lookup_cached(g, shape, name)
        };
        let Some(e) = known else {
            return Known::Nothing;
        };
        if !is_site {
            code.feedback.set_prop(ic, e);
        }
        if e.kind == IcKind::Getter {
            return (self.cached_getter(g, e, name))
                .map_or(Known::Nothing, |getter| Known::Getter(g, getter, dst));
        }
        let Some(v) = self.known_value(g, e, name) else {
            return Known::Nothing;
        };
        self.stack[base + usize::from(dst)] = v;
        Known::Value
    }

    /// The object in register `obj` and the name in register `key`, if they are that: a string or
    /// a symbol, but no index.
    #[inline]
    fn named(&mut self, base: usize, obj: u16, key: u16) -> Option<(Gc, Atom)> {
        let g = self.stack[base + usize::from(obj)].as_object()?;
        let key = &self.stack[base + usize::from(key)];
        let name = match (key.as_symbol(), key.as_str()) {
            (Some(symbol), _) => symbol,
            (None, Some(text)) => match self.key_js(text) {
                PropertyKey::Atom(name) => name,
                PropertyKey::Index(_) => return None,
            },
            (None, None) => return None,
        };
        Some((g, name))
    }

    /// `GetElem` with a name if a cache knows the value; returns whether it did.
    #[inline(never)] // As above.
    fn get_elem_known(&mut self, instr: &Instr) -> bool {
        let Instr::GetElem { dst, obj, key } = *instr else {
            return false;
        };
        let base = self.frames[self.frames.len() - 1].base;
        let Some((g, name)) = self.named(base, obj, key) else {
            return false;
        };
        let Some(v) = (self.heap.obj(g).shape())
            .and_then(|shape| self.lookup_cached(g, shape, name))
            .and_then(|e| self.known_value(g, e, name))
        else {
            return false;
        };
        self.stack[base + usize::from(dst)] = v;
        true
    }

    /// `SetElem` with a name if a cache knows how; returns whether it did.
    #[inline(never)] // As above.
    fn set_elem_known(&mut self, instr: &Instr) -> bool {
        let Instr::SetElem { obj, key, src } = *instr else {
            return false;
        };
        let base = self.frames[self.frames.len() - 1].base;
        let Some((g, name)) = self.named(base, obj, key) else {
            return false;
        };
        let v = self.stack[base + usize::from(src)].clone();
        self.set_known(g, name, &v).is_some()
    }

    /// The value that `name` of `g` has by the cache entry `e` for its shape and prototype, unless
    /// something gives it that has to be asked.
    #[inline]
    fn known_value(&self, g: Gc, e: IcEntry, name: Atom) -> Option<Val> {
        let o = self.heap.obj(g);
        if !self.may_cache_get(&o.kind, name)
            || (name == names::LENGTH && matches!(o.kind, ObjectKind::Array { .. }))
        {
            return None;
        }
        match e.kind {
            IcKind::Own => o.data_at(e.slot),
            IcKind::Absent if e.epoch == self.shapes.epoch() => Some(Val::UNDEFINED),
            IcKind::Proto if e.epoch == self.shapes.epoch() => {
                let holder = self.heap.obj(Gc::new(e.holder - 1));
                (holder.data_at(e.slot)).or_else(|| holder.dict_data_at(e.slot, name))
            }
            _ => None,
        }
    }

    /// Executes any instruction, in the full implementation of all of them (see `exec_slow`).
    #[inline(never)]
    #[allow(
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        clippy::float_cmp,
        unused_assignments
    )] // The complete instruction set; `reload!` keeps every frame local current even where
    // the instruction ends right after it.
    fn exec_any(&mut self, mut instr: Instr, pc: usize, entry: usize) -> JsResult<Flow> {
        self.drop_pins();
        let mut fi = self.frames.len() - 1;
        let mut code: Rc<FunctionCode> = self.frames[fi].code.clone();
        // Names arrive as indices into the function's name table.
        if let Some(n) = instr.atom_field() {
            *n = code.names()[*n as usize].0;
        }
        let mut base = self.frames[fi].base;
        let mut next = self.frames[fi].pc;
        let mut reloaded = false;
        macro_rules! reload {
            () => {{
                fi = self.frames.len() - 1;
                if self.frames[fi].realm != self.realm {
                    self.switch_realm(self.frames[fi].realm);
                }
                code = self.frames[fi].code.clone();
                base = self.frames[fi].base;
                next = self.frames[fi].pc;
                reloaded = true;
            }};
        }
        macro_rules! r {
            ($i:expr) => {
                self.stack[base + $i as usize]
            };
        }
        macro_rules! ret_or_reload {
            ($ret:expr, $v:expr) => {{
                if let Some(v) = self.deliver($ret, $v) {
                    return Ok(Flow::Done(v));
                }
                if self.frames.len() < entry {
                    return Ok(Flow::Done(Value::Undefined));
                }
                reload!();
            }};
        }
        'body: {
            match instr {
                Instr::Checkpoint | Instr::Debugger => {}
                Instr::Count { slot } => self.count(slot),
                Instr::Mov { dst, src } => {
                    let v = r!(src).clone();
                    r!(dst) = v;
                }
                Instr::LoadUndef { dst } => r!(dst) = Val::UNDEFINED,
                Instr::LoadNull { dst } => r!(dst) = Val::NULL,
                Instr::LoadBool { dst, value } => r!(dst) = Val::bool(value),
                Instr::LoadInt { dst, value } => r!(dst) = Val::number(f64::from(value)),
                Instr::LoadEmpty { dst } => r!(dst) = Val::EMPTY,
                Instr::LoadConst { dst, idx } => {
                    let v = match &code.consts[idx as usize] {
                        Const::Number(n) => Val::number(*n),
                        Const::String(s) => Val::string(self.const_string(s)),
                        Const::BigInt(b) => {
                            Val::from(Value::bigint_in((**b).clone(), &mut self.heap))
                        }
                        _ => Val::UNDEFINED,
                    };
                    r!(dst) = v;
                }
                Instr::LoadThis { dst } => {
                    let v = self.frames[fi].this.clone();
                    r!(dst) = v;
                }
                Instr::LoadNewTarget { dst } => {
                    let v = self.frames[fi].new_target.clone();
                    r!(dst) = v;
                }
                Instr::LoadCallee { dst } => {
                    let v = self.frames[fi]
                        .callee
                        .map_or(Value::Undefined, Value::Object);
                    r!(dst) = Val::from(v);
                }
                Instr::LoadHome { dst } => {
                    let v = self.frames[fi]
                        .callee
                        .and_then(|c| match &self.heap.obj(c).kind {
                            ObjectKind::Function(cl) => cl.home,
                            _ => None,
                        })
                        .map_or(Value::Undefined, Value::Object);
                    r!(dst) = Val::from(v);
                }
                Instr::LoadGlobalObject { dst } => r!(dst) = Val::object(self.global),
                Instr::CheckTdz { src, name } => {
                    if r!(src).is_empty() {
                        let n = self.atom_str(name);
                        return self.reference_error(&format!(
                            "Cannot access '{n}' before initialization"
                        ));
                    }
                }
                Instr::CheckThis { src } => {
                    if r!(src).is_empty() {
                        return self.reference_error(
                            "Must call super constructor before accessing 'this'",
                        );
                    }
                }
                Instr::CheckThisUninit { src } => {
                    if !r!(src).is_empty() {
                        return self.reference_error("Super constructor may only be called once");
                    }
                }
                Instr::ThrowConstAssign { name } => {
                    let n = self.atom_str(name);
                    return self.type_error(&format!("Assignment to constant variable '{n}'"));
                }
                Instr::ThrowError { kind, msg } => {
                    let m = match &code.consts[msg as usize] {
                        Const::String(s) => s.to_rust_string(),
                        _ => String::new(),
                    };
                    return match kind {
                        ErrorKind::Type => self.type_error(&m),
                        ErrorKind::Reference => self.reference_error(&m),
                        ErrorKind::Syntax => self.syntax_error(&m),
                        ErrorKind::Range => self.range_error(&m),
                    };
                }
                Instr::GetEnv { dst, depth, slot } => {
                    let e = self.get_env(self.frames[fi].env, depth);
                    let v = self.heap.env(e).slots[slot as usize].clone();
                    r!(dst) = v;
                }
                Instr::SetEnv { depth, slot, src } => {
                    let e = self.get_env(self.frames[fi].env, depth);
                    let v = r!(src).clone();
                    let env = self.heap.env_mut_storing(e, &v);
                    env.slots[slot as usize] = v;
                }
                Instr::PushEnv {
                    size,
                    names: ni,
                    flags,
                } => {
                    // Borrowed from the code (one count for the environment's reference).
                    let empty;
                    let layout = if let Const::Names(l) = &code.consts[ni as usize] {
                        l
                    } else {
                        empty = std::sync::Arc::new(crate::bytecode::EnvLayout {
                            names: std::sync::Arc::from(Vec::new()),
                            flags: std::sync::Arc::from(Vec::new()),
                        });
                        &empty
                    };
                    let parent = self.frames[fi].env;
                    let e = self.heap.alloc_env(
                        Env {
                            slots: EnvSlots::EMPTY,
                            parent,
                            layout: Some(std::sync::Arc::clone(layout)),
                            with_object: None,
                            extra_vars: None,
                            var_scope: flags & 1 != 0,
                            module: None,
                        },
                        size as usize,
                        |i| {
                            if layout.flags.get(i).is_some_and(|f| f & 2 != 0) {
                                Val::EMPTY
                            } else {
                                Val::UNDEFINED
                            }
                        },
                    );
                    let f = &mut self.frames[fi];
                    f.env = Some(e);
                    f.env_depth += 1;
                }
                Instr::PopEnv => {
                    let f = &mut self.frames[fi];
                    f.env = f.env.and_then(|e| self.heap.env(e).parent);
                    f.env_depth = f.env_depth.saturating_sub(1);
                }
                Instr::CopyEnv => {
                    if let Some(e) = self.frames[fi].env {
                        let n = self.heap.copy_env(e);
                        self.frames[fi].env = Some(n);
                    }
                }
                Instr::PushWith { obj } => {
                    let v = r!(obj).get();
                    let o = self.to_object(&v)?;
                    let parent = self.frames[fi].env;
                    let e = self.heap.alloc_env(
                        Env {
                            slots: EnvSlots::EMPTY,
                            parent,
                            layout: None,
                            with_object: Some(o),
                            extra_vars: None,
                            var_scope: false,
                            module: None,
                        },
                        0,
                        |_| Val::UNDEFINED,
                    );
                    let f = &mut self.frames[fi];
                    f.env = Some(e);
                    f.env_depth += 1;
                }
                Instr::GetGlobal { dst, name, ic } => {
                    if let Some(v) = self.global_ic_get(|| Atom(name), ic, &code) {
                        r!(dst) = v;
                        break 'body;
                    }
                    let v = self.get_global_binding(Atom(name), ic, &code, false)?;
                    r!(dst) = Val::from(v);
                }
                Instr::GetGlobalTypeof { dst, name } => {
                    let v = self.get_global_binding(Atom(name), u32::MAX, &code, true)?;
                    r!(dst) = Val::from(v);
                }
                Instr::SetGlobal { name, src, ic } => {
                    let v = r!(src).get();
                    self.set_global_ic(Atom(name), v, ic, &code)?;
                }
                Instr::InitGlobalLex { name, src } => {
                    let v = r!(src).get();
                    if let Some(b) = self.global_lex.get_mut(Atom(name)) {
                        b.value = v;
                    } else {
                        self.global_lex_version = self.next_global_lex_version();
                        self.global_lex.insert(
                            Atom(name),
                            GlobalLex {
                                value: v,
                                mutable: true,
                            },
                        );
                    }
                }
                Instr::DeclareGlobals { idx } => {
                    if let Const::Globals(d) = &code.consts[idx as usize] {
                        let d = d.clone();
                        self.declare_globals(&d)?;
                    }
                }
                Instr::GetName { dst, name } => {
                    let v = self.get_dynamic(Atom(name), false, code.strict)?;
                    r!(dst) = Val::from(v);
                }
                Instr::GetNameTypeof { dst, name } => {
                    let v = self.get_dynamic(Atom(name), true, code.strict)?;
                    r!(dst) = Val::from(v);
                }
                Instr::GetNameCall { dst, name } => {
                    let (f, this) = self.get_dynamic_call(Atom(name), code.strict)?;
                    r!(dst) = Val::from(f);
                    r!(dst + 1) = Val::from(this);
                }
                Instr::ResolveRef { dst, name } => {
                    // Declarative bindings are kept as a number: environment cell index
                    // * 2^16 + slot (the environment stays on this frame's scope chain).
                    #[allow(clippy::cast_precision_loss)] // At most 48 bits.
                    let v = match self.resolve_dynamic(Atom(name))? {
                        DynRef::Object(o) => Value::Object(o),
                        DynRef::Env(e, i) if i < 1 << 16 => {
                            Value::Number((u64::from(e.index()) << 16 | i as u64) as f64)
                        }
                        _ => Value::Undefined,
                    };
                    r!(dst) = Val::from(v);
                }
                Instr::GetRef { dst, base, name } => {
                    let v = if let Some(n) = r!(base).as_number() {
                        let (e, i) = env_ref(n);
                        // A reference from `ResolveRef` (code from bytes may forge one).
                        if !self.heap.has_env_slot(e, i) {
                            return self.type_error("invalid binding reference");
                        }
                        let v = self.heap.env(e).slots[i].get();
                        if v.is_empty() {
                            let n = self.atoms.debug_name(Atom(name));
                            return self.reference_error(&format!(
                                "Cannot access '{n}' before initialization"
                            ));
                        }
                        v
                    } else if let Some(o) = r!(base).as_object() {
                        if self.has_property(o, Atom(name).into())? {
                            self.get(o, Atom(name).into())?
                        } else if code.strict {
                            let n = self.atoms.debug_name(Atom(name));
                            return self.reference_error(&format!("{n} is not defined"));
                        } else {
                            Value::Undefined
                        }
                    } else {
                        self.get_dynamic(Atom(name), false, code.strict)?
                    };
                    r!(dst) = Val::from(v);
                }
                Instr::SetRef { base, name, src } => {
                    let v = r!(src).get();
                    if let Some(n) = r!(base).as_number() {
                        let (e, i) = env_ref(n);
                        if !self.heap.has_env_slot(e, i) {
                            return self.type_error("invalid binding reference");
                        }
                        self.set_env_binding(e, i, Atom(name), v, code.strict, false)?;
                    } else if let Some(o) = r!(base).as_object() {
                        // SetMutableBinding of an object environment checks the binding still
                        // exists.
                        if !self.has_property(o, Atom(name).into())? && code.strict {
                            let n = self.atoms.debug_name(Atom(name));
                            return self.reference_error(&format!("{n} is not defined"));
                        }
                        self.put_v(&Value::Object(o), Atom(name).into(), v, code.strict)?;
                    } else {
                        self.set_dynamic(Atom(name), v, code.strict, false)?;
                    }
                }
                Instr::SetName { name, src } => {
                    let v = r!(src).get();
                    self.set_dynamic(Atom(name), v, code.strict, false)?;
                }
                Instr::InitName { name, src } => {
                    let v = r!(src).get();
                    self.set_dynamic(Atom(name), v, code.strict, true)?;
                }
                Instr::DeleteName { dst, name } => {
                    let v = self.delete_dynamic(Atom(name))?;
                    r!(dst) = Val::from(Value::Bool(v));
                }
                Instr::EvalDeclareVar { name, function } => {
                    self.eval_declare_var(Atom(name), function, true)?;
                }
                Instr::EvalCheckVar { name, function } => {
                    self.eval_declare_var(Atom(name), function, false)?;
                }
                Instr::BinImm { op, dst, a, imm } => {
                    let y = Value::Number(f64::from(imm));
                    let x = r!(a).get();
                    let v = match op {
                        // A number is strictly equal only to an equal number.
                        ImmOp::StrictEq => Value::Bool(r!(a).as_number() == Some(f64::from(imm))),
                        ImmOp::StrictNotEq => {
                            Value::Bool(r!(a).as_number() != Some(f64::from(imm)))
                        }
                        _ => self.binary(op.bin_op(), &x, &y)?,
                    };
                    r!(dst) = Val::from(v);
                }
                Instr::Bin { op, dst, a, b } => {
                    let v = if let (Some(x), Some(y)) = (r!(a).as_number(), r!(b).as_number()) {
                        match op {
                            BinOp::Add => Val::number(x + y),
                            BinOp::Sub => Val::number(x - y),
                            BinOp::Mul => Val::number(x * y),
                            BinOp::Div => Val::number(x / y),
                            BinOp::Mod => Val::number(js_rem(x, y)),
                            BinOp::Lt => Val::bool(x < y),
                            BinOp::Gt => Val::bool(x > y),
                            BinOp::LtEq => Val::bool(x <= y),
                            BinOp::GtEq => Val::bool(x >= y),
                            BinOp::Eq | BinOp::StrictEq => Val::bool(x == y),
                            BinOp::NotEq | BinOp::StrictNotEq => Val::bool(x != y),
                            BinOp::BitAnd
                            | BinOp::BitOr
                            | BinOp::BitXor
                            | BinOp::Shl
                            | BinOp::Shr
                            | BinOp::UShr => {
                                let (x, y) =
                                    (crate::number::to_int32(x), crate::number::to_int32(y));
                                #[allow(clippy::cast_sign_loss)]
                                // Shift counts are masked to 0..31.
                                let shift = (y as u32) & 31;
                                Val::number(match op {
                                    BinOp::BitAnd => f64::from(x & y),
                                    BinOp::BitOr => f64::from(x | y),
                                    BinOp::BitXor => f64::from(x ^ y),
                                    BinOp::Shl => f64::from(x.wrapping_shl(shift)),
                                    BinOp::Shr => f64::from(x >> shift),
                                    #[allow(clippy::cast_sign_loss)]
                                    // ToUint32 of the left operand.
                                    _ => f64::from((x as u32) >> shift),
                                })
                            }
                            _ => {
                                let (x, y) = (r!(a).get(), r!(b).get());
                                Val::from(self.binary(op, &x, &y)?)
                            }
                        }
                    } else {
                        match op {
                            BinOp::StrictEq => Val::bool(r!(a).strict_equals(&r!(b), &self.heap)),
                            BinOp::StrictNotEq => {
                                Val::bool(!r!(a).strict_equals(&r!(b), &self.heap))
                            }
                            BinOp::Eq | BinOp::NotEq
                                if let Some(eq) = r!(a).loose_equals_fast(&r!(b)) =>
                            {
                                Val::bool(eq == (op == BinOp::Eq))
                            }
                            _ => {
                                let (x, y) = (r!(a).get(), r!(b).get());
                                if let (BinOp::Add, Value::String(x), Value::String(y)) =
                                    (op, &x, &y)
                                {
                                    Val::string(self.concat_registers(*x, *y)?)
                                } else {
                                    Val::from(self.binary(op, &x, &y)?)
                                }
                            }
                        }
                    };
                    r!(dst) = v;
                }
                Instr::Un { op, dst, src } => {
                    if let Some(n) = r!(src).as_number() {
                        let v = match op {
                            UnOp::Inc => Some(Val::number(n + 1.0)),
                            UnOp::Dec => Some(Val::number(n - 1.0)),
                            UnOp::Neg => Some(Val::number(-n)),
                            UnOp::Plus | UnOp::ToNumeric => Some(Val::number(n)),
                            UnOp::Not => Some(Val::bool(n == 0.0 || n.is_nan())),
                            UnOp::BitNot => {
                                Some(Val::number(f64::from(!crate::number::to_int32(n))))
                            }
                            _ => None,
                        };
                        if let Some(v) = v {
                            r!(dst) = v;
                            break 'body;
                        }
                    } else if op == UnOp::Not {
                        let v = Val::bool(!r!(src).truthy(&self.heap));
                        r!(dst) = v;
                        break 'body;
                    }
                    let x = r!(src).get();
                    let v = self.unary(op, &x)?;
                    r!(dst) = Val::from(v);
                }
                Instr::Concat { dst, src, count } => {
                    // The compiler converts every operand first; code from bytes is not trusted to.
                    let mut parts: Vec<JsStr> = Vec::with_capacity(usize::from(count));
                    for i in 0..count {
                        match r!(src + i).get() {
                            Value::String(s) => parts.push(s),
                            _ => return self.type_error("Concat operand is not a string"),
                        }
                    }
                    // A long result may collect what earlier instructions made.
                    self.drop_pins();
                    let s = self.concat_all(&parts)?;
                    r!(dst) = Val::string(s);
                }
                Instr::Jmp { target } => {
                    if (target as usize) <= pc {
                        self.safepoint_gc()?;
                    }
                    next = target as usize;
                }
                Instr::JmpTrue { cond, target } => {
                    if r!(cond).truthy(&self.heap) {
                        next = target as usize;
                    }
                }
                Instr::JmpFalse { cond, target } => {
                    if !r!(cond).truthy(&self.heap) {
                        next = target as usize;
                    }
                }
                Instr::JmpNullish { src, target } => {
                    if r!(src).is_nullish() {
                        next = target as usize;
                    }
                }
                Instr::JmpNotNullish { src, target } => {
                    if !r!(src).is_nullish() {
                        next = target as usize;
                    }
                }
                Instr::JmpUndefined { src, target } => {
                    if r!(src).is_undefined() {
                        next = target as usize;
                    }
                }
                Instr::JmpNotUndefined { src, target } => {
                    if !r!(src).is_undefined() {
                        next = target as usize;
                    }
                }
                Instr::JmpCmp {
                    op,
                    a,
                    b,
                    target,
                    jump_if,
                } => {
                    let taken = match (r!(a).as_number(), r!(b).as_number()) {
                        (Some(x), Some(y)) => match op {
                            BinOp::Lt => x < y,
                            BinOp::Gt => x > y,
                            BinOp::LtEq => x <= y,
                            BinOp::GtEq => x >= y,
                            BinOp::Eq | BinOp::StrictEq => x == y,
                            _ => x != y,
                        },
                        _ if matches!(op, BinOp::StrictEq | BinOp::StrictNotEq) => {
                            r!(a).strict_equals(&r!(b), &self.heap) == (op == BinOp::StrictEq)
                        }
                        _ if matches!(op, BinOp::Eq | BinOp::NotEq)
                            && let Some(eq) = r!(a).loose_equals_fast(&r!(b)) =>
                        {
                            eq == (op == BinOp::Eq)
                        }
                        _ => {
                            let (x, y) = (r!(a).get(), r!(b).get());
                            self.binary(op, &x, &y)?.truthy(&self.heap)
                        }
                    };
                    if taken == jump_if {
                        if (target as usize) <= pc {
                            self.safepoint_gc()?;
                        }
                        next = target as usize;
                    }
                }
                Instr::JmpTypeof {
                    src,
                    kind,
                    target,
                    jump_if,
                } => {
                    let v = r!(src).clone();
                    let t = match (v.typeof_index(), v.as_object()) {
                        (Some(t), _) => t,
                        (None, Some(g)) if self.heap.obj(g).is_callable() => 7,
                        _ => 1,
                    };
                    let taken = t == kind as u8;
                    if taken == jump_if {
                        if (target as usize) <= pc {
                            self.safepoint_gc()?;
                        }
                        next = target as usize;
                    }
                }
                Instr::JmpStrictEq { a, b, target } => {
                    if r!(a).strict_equals(&r!(b), &self.heap) {
                        next = target as usize;
                    }
                }
                Instr::NewObject { dst, slots } => {
                    let p = self.intrinsics.object_prototype;
                    let g = self.heap.alloc_with_slots(
                        Object::new(Some(p), ObjectKind::Ordinary),
                        usize::from(slots),
                    );
                    r!(dst) = Val::from(Value::Object(g));
                }
                Instr::NewArray { dst, cap } => {
                    let p = self.intrinsics.array_prototype;
                    let mut o = Object::new(
                        Some(p),
                        ObjectKind::Array {
                            length: 0,
                            length_writable: true,
                        },
                    );
                    if cap > 0 {
                        o.elements = crate::object::Elements::dense(
                            crate::heap::DenseVec::with_capacity(usize::from(cap)),
                        );
                    }
                    let g = self.heap.alloc(o);
                    r!(dst) = Val::from(Value::Object(g));
                }
                Instr::ArrayPush { arr, src } => {
                    let v = r!(src).get();
                    if let Some(g) = r!(arr).as_object() {
                        self.array_push_internal(g, v)?;
                    }
                }
                Instr::ArrayPushHole { arr } => {
                    if let Some(g) = r!(arr).as_object()
                        && let ObjectKind::Array { length, .. } = &mut self.heap.obj_mut(g).kind
                    {
                        if *length == u32::MAX {
                            return self.range_error("Invalid array length");
                        }
                        *length += 1;
                    }
                }
                Instr::ArraySpread { arr, src } => {
                    let v = r!(src).get();
                    if let Some(g) = r!(arr).as_object() {
                        self.array_spread(g, &v)?;
                    }
                }
                i @ (Instr::GetProp { .. } | Instr::GetThisProp { .. }) => {
                    // `this.name` reads the frame's `this` where `GetProp` reads a register.
                    let (dst, recv, name, ic) = match i {
                        Instr::GetProp { dst, obj, name, ic } => (dst, r!(obj).clone(), name, ic),
                        Instr::GetThisProp { dst, name, ic } => {
                            (dst, self.frames[fi].this.clone(), name, ic)
                        }
                        _ => unreachable!(),
                    };
                    let o = recv.get();
                    let v = self.get_prop_ic(&o, Atom(name), ic, &code)?;
                    r!(dst) = Val::from(v);
                }
                Instr::SetProp { obj, name, src, ic } => {
                    // A cached setter that is bytecode runs in this loop (its result is dropped).
                    if let Some(g) = r!(obj).as_object()
                        && let Some(f) =
                            self.cached_bytecode_setter(g, code.feedback.prop(ic), Atom(name))
                    {
                        let v = r!(src).get();
                        self.push_closure_frame(
                            f,
                            Value::Object(g),
                            &[v],
                            Value::Undefined,
                            Ret::Discard,
                            false,
                        )?;
                        reload!();
                        break 'body;
                    }
                    let (o, v) = (r!(obj).get(), r!(src).get());
                    if let Value::Object(g) = o {
                        self.set_prop_miss(g, &o, Atom(name), v, ic, &code)?;
                    } else {
                        self.put_v(&o, PropertyKey::Atom(Atom(name)), v, code.strict)?;
                    }
                }
                Instr::GetElem { dst, obj, key } => {
                    if let (Some(g), Some(n)) = (r!(obj).as_object(), r!(key).as_number()) {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let i = n as u32;
                        let o = self.heap.obj(g);
                        if f64::from(i) == n
                            && let Some(d) = o.dense()
                            && let Some(v) = d.get(i as usize)
                            && !v.is_empty()
                            && !matches!(
                                o.kind,
                                ObjectKind::Arguments { env: Some(_), .. }
                                    | ObjectKind::Proxy(_)
                                    | ObjectKind::TypedArray(_)
                            )
                        {
                            r!(dst) = v;
                            break 'body;
                        }
                        if f64::from(i) == n
                            && matches!(o.kind, ObjectKind::TypedArray(_))
                            && let Some(v) = self.ta_read(g, i)
                        {
                            r!(dst) = v;
                            break 'body;
                        }
                        if f64::from(i) == n
                            && matches!(o.kind, ObjectKind::List(_))
                            && let Some(v) = self.fresh_list(g).and_then(|l| l.get(i as usize))
                        {
                            r!(dst) = Val::from(v);
                            break 'body;
                        }
                        // A hole or an index past the end reads as undefined when nothing on
                        // the prototype chain has elements.
                        if f64::from(i) == n
                            && i < u32::MAX
                            && matches!(o.kind, ObjectKind::Ordinary | ObjectKind::Array { .. })
                            && o.dense()
                                .is_some_and(|d| d.get(i as usize).is_none_or(|v| v.is_empty()))
                            && self.protos_without_elements(o.proto)
                        {
                            r!(dst) = Val::UNDEFINED;
                            break 'body;
                        }
                    }
                    let (o, k) = (r!(obj).get(), r!(key).get());
                    let v = self.get_elem(&o, &k)?;
                    r!(dst) = Val::from(v);
                }
                Instr::SetElem { obj, key, src } => {
                    if let (Some(g), Some(n)) = (r!(obj).as_object(), r!(key).as_number()) {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let i = n as u32;
                        let v = r!(src).clone();
                        if f64::from(i) == n && i < u32::MAX {
                            if self.set_dense_fast(g, i, v) {
                                break 'body;
                            }
                            if let Some(v) = r!(src).as_number()
                                && self.ta_write(g, i, v)
                            {
                                break 'body;
                            }
                        }
                    }
                    let (o, k, v) = (r!(obj).get(), r!(key).get(), r!(src).get());
                    self.set_elem(&o, &k, v, code.strict)?;
                }
                Instr::DeleteProp { dst, obj, key } => {
                    let (o, k) = (r!(obj).get(), r!(key).get());
                    let g = self.to_object(&o)?;
                    let key = self.to_property_key(&k)?;
                    let ok = self.delete(g, key)?;
                    if !ok && code.strict {
                        return self.refuse_delete(g, key);
                    }
                    r!(dst) = Val::from(Value::Bool(ok));
                }
                Instr::DefineNamed { obj, name, src, ic } => {
                    let (o, v) = (r!(obj).get(), r!(src).get());
                    if let Value::Object(g) = o {
                        self.define_named(g, Atom(name), v, ic, &code)?;
                    }
                }
                Instr::DefineField { obj, key, src } => {
                    let (o, k, v) = (r!(obj).get(), r!(key).get(), r!(src).get());
                    if let Value::Object(g) = o {
                        let key = self.to_property_key(&k)?;
                        self.create_data_property_or_throw(g, key, v)?;
                    }
                }
                Instr::DefineMethod {
                    obj,
                    key,
                    func,
                    kind,
                    enumerable,
                } => {
                    let (o, k, f) = (r!(obj).get(), r!(key).get(), r!(func).get());
                    self.define_method_op(&o, &k, &f, kind, enumerable)?;
                }
                Instr::SetFunctionName { func, name, prefix } => {
                    let (f, n) = (r!(func).get(), r!(name).get());
                    if let Value::Object(g) = f {
                        let key = self.to_property_key(&n)?;
                        let p = match prefix {
                            1 => "get",
                            2 => "set",
                            _ => "",
                        };
                        self.set_function_name(g, key, p);
                    }
                }
                Instr::CopyDataProps { dst, src, excluded } => {
                    let (d, s) = (r!(dst).get(), r!(src).get());
                    let ex = if excluded == u16::MAX {
                        Vec::new()
                    } else {
                        let e = r!(excluded).get();
                        self.list_from_array_like(&e)?
                    };
                    if let Value::Object(dg) = d {
                        self.copy_data_properties(dg, &s, &ex)?;
                    }
                }
                Instr::SetProtoLiteral { obj, src } => {
                    let (o, p) = (r!(obj).get(), r!(src).get());
                    if let Value::Object(g) = o {
                        match p {
                            Value::Object(pg) => {
                                self.heap.set_proto(g, Some(pg), &self.shapes);
                            }
                            Value::Null => self.heap.set_proto(g, None, &self.shapes),
                            _ => {}
                        }
                    }
                }
                Instr::GetSuper { dst, base: b, key } => {
                    let (home, this, k) = (r!(b).get(), r!(b + 1).get(), r!(key).get());
                    let v = self.super_get(&home, &this, &k)?;
                    r!(dst) = Val::from(v);
                }
                Instr::SuperBase { dst } => {
                    let Value::Object(h) = r!(dst).get() else {
                        return self.syntax_error("'super' keyword unexpected here");
                    };
                    let proto = self.get_prototype_of(h)?;
                    r!(dst) = proto.map_or_else(|| Val::from(Value::Null), Val::object);
                }
                Instr::SetSuper { base: b, key, src } => {
                    let (home, this, k, v) =
                        (r!(b).get(), r!(b + 1).get(), r!(key).get(), r!(src).get());
                    self.super_set(&home, &this, &k, v, code.strict)?;
                }
                Instr::GetPrivate { dst, obj, name } => {
                    let (o, n) = (r!(obj).clone(), r!(name).clone());
                    let v = match self.private_data(&o, &n) {
                        Some(v) => v,
                        None => Val::from(self.private_get(&o.get(), &n.get())?),
                    };
                    r!(dst) = v;
                }
                Instr::SetPrivate { obj, name, src } => {
                    let (o, n, v) = (r!(obj).clone(), r!(name).clone(), r!(src).clone());
                    if !self.private_store(&o, &n, &v) {
                        self.private_set(&o.get(), &n.get(), v.into_value())?;
                    }
                }
                Instr::DefinePrivate { obj, name, src } => {
                    let (o, n, v) = (r!(obj).get(), r!(name).get(), r!(src).get());
                    self.private_define(&o, &n, PrivateElement::Field(v))?;
                }
                Instr::PrivateIn { dst, obj, name } => {
                    let (o, n) = (r!(obj).get(), r!(name).get());
                    let Value::Object(g) = o else {
                        return self.type_error("right-hand side of 'in' should be an object");
                    };
                    let Value::Symbol(a) = n else {
                        return self.type_error("invalid private name");
                    };
                    let has = self.heap.obj(g).get_private(&self.shapes, a).is_some();
                    r!(dst) = Val::from(Value::Bool(has));
                }
                Instr::NewPrivateName { dst, desc } => {
                    let d = match &code.consts[desc as usize] {
                        Const::String(s) => Some(s.clone()),
                        _ => None,
                    };
                    let a = self.atoms.new_symbol(d);
                    r!(dst) = Val::from(Value::Symbol(a));
                }
                Instr::SetHome { func, home } => {
                    if let (Value::Object(f), Value::Object(h)) = (r!(func).get(), r!(home).get())
                        && let ObjectKind::Function(c) = &mut self.heap.obj_mut(f).kind
                    {
                        c.home = Some(h);
                    }
                }
                Instr::AddPrivateMethod {
                    ctor,
                    name,
                    func,
                    kind,
                    is_static,
                } => {
                    let (c, n, f) = (r!(ctor).get(), r!(name).get(), r!(func).get());
                    self.add_private_method(&c, &n, &f, kind, is_static);
                }
                Instr::AddField {
                    ctor,
                    key,
                    init,
                    private,
                } => {
                    let c = r!(ctor).get();
                    let k = r!(key).get();
                    let i = if init == u16::MAX {
                        None
                    } else {
                        r!(init).as_object()
                    };
                    let k = if private {
                        k
                    } else {
                        let pk = self.to_property_key(&k)?;
                        self.key_to_value(pk)
                    };
                    if let Value::Object(cg) = c
                        && let ObjectKind::Function(cl) = &mut self.heap.obj_mut(cg).kind
                    {
                        cl.class_mut().fields.push(FieldRecord {
                            key: k,
                            private,
                            init: i,
                        });
                    }
                }
                Instr::InitFields { obj, func } => {
                    if let (Value::Object(o), Value::Object(f)) = (r!(obj).get(), r!(func).get()) {
                        self.init_instance(o, f)?;
                    }
                }
                Instr::InitInstance => {
                    let this = self.frames[fi].this.get();
                    let callee = self.frames[fi].callee;
                    if let (Value::Object(o), Some(c)) = (this, callee) {
                        self.init_instance(o, c)?;
                    }
                }
                Instr::NewRegExp { dst, idx } => {
                    let (p, f) = match &code.consts[idx as usize] {
                        Const::RegExp(p, f) => (p.clone(), f.clone()),
                        _ => (ConstStr::empty(), ConstStr::empty()),
                    };
                    let v = self.regexp_create_literal(&p, &f)?;
                    r!(dst) = Val::from(v);
                }
                Instr::NewClosure { dst, idx } => {
                    // This runtime's instance of the function, shared by all its closures, once
                    // a call made it; until then the closure names the function by its place
                    // here (most functions are never called).
                    let env = self.frames[fi].env;
                    let c = match code.nested_made(idx as usize) {
                        Some(c) => ClosureCode::instance(Rc::clone(c)),
                        None => match ClosureCode::nested_in(&code, idx as usize) {
                            Some(c) => c,
                            None => match code.nested(idx as usize) {
                                Some(c) => ClosureCode::instance(c),
                                None => break 'body,
                            },
                        },
                    };
                    let g = self.make_closure_of(c, env, None);
                    r!(dst) = Val::from(Value::Object(g));
                }
                Instr::TemplateObject { dst, idx } => {
                    let key = (Self::code_key(&code), idx);
                    let v = if let Some(made) = self.template_cache.get(&key) {
                        Value::Object(made.object)
                    } else {
                        let t = match &code.consts[idx as usize] {
                            Const::Template(t) => t.clone(),
                            _ => break 'body,
                        };
                        let object = self.template_object(&t)?;
                        let made = super::TemplateObject {
                            code: Rc::downgrade(&code),
                            object,
                            realm: self.realm,
                        };
                        self.template_cache.insert(key, made);
                        Value::Object(object)
                    };
                    r!(dst) = Val::from(v);
                }
                Instr::CreateClass { dst, idx, heritage } => {
                    let desc = match &code.consts[idx as usize] {
                        Const::Class(d) => d.clone(),
                        _ => break 'body,
                    };
                    let Some(constructor) = code.nested(idx as usize) else {
                        break 'body;
                    };
                    let h = if heritage == u16::MAX {
                        None
                    } else {
                        Some(r!(heritage).get())
                    };
                    let env = self.frames[fi].env;
                    let (ctor, proto) = self.create_class(&desc, constructor, h, env)?;
                    r!(dst) = Val::from(Value::Object(ctor));
                    r!(dst + 1) = Val::from(Value::Object(proto));
                }
                Instr::Call {
                    dst,
                    callee,
                    this,
                    args,
                    argc,
                } => {
                    if let Some(g) = r!(callee).as_object()
                        && let ObjectKind::Function(c) = &self.heap.obj(g).kind
                        && c.may_call_fast()
                    {
                        let t = r!(this).clone();
                        self.push_closure_frame_from_stack(
                            g,
                            t,
                            base + args as usize,
                            argc as usize,
                            Ret::Reg(dst),
                        )?;
                        reload!();
                        break 'body;
                    }
                    let (f, t) = (r!(callee).get(), r!(this).get());
                    let start = base + args as usize;
                    let v = self.call_with_stack_args(&f, &t, start, argc as usize)?;
                    r!(dst) = Val::from(v);
                }
                Instr::CallSpread {
                    dst,
                    callee,
                    this,
                    arr,
                } => {
                    let (f, t, a) = (r!(callee).get(), r!(this).get(), r!(arr).get());
                    let argv = self.list_from_array_like(&a)?;
                    if let Value::Object(g) = f
                        && let ObjectKind::Function(c) = &self.heap.obj(g).kind
                        && c.may_call_fast()
                    {
                        self.push_closure_frame(
                            g,
                            t,
                            &argv,
                            Value::Undefined,
                            Ret::Reg(dst),
                            false,
                        )?;
                        reload!();
                        break 'body;
                    }
                    let v = self.call(&f, &t, &argv)?;
                    r!(dst) = Val::from(v);
                }
                Instr::New {
                    dst,
                    callee,
                    args,
                    argc,
                } => {
                    let f = r!(callee).get();
                    let start = base + args as usize;
                    let argv: Vec<Value> = self.stack[start..start + argc as usize]
                        .iter()
                        .map(Val::get)
                        .collect();
                    // A bytecode constructor runs in this loop (its frame returns into `dst`)
                    // instead of a nested run.
                    if let Value::Object(g) = f
                        && let ObjectKind::Function(c) = &self.heap.obj(g).kind
                        && let Some(code) = c.ready_constructor()
                    {
                        let slots = code.slack.slots.get();
                        let this = if code.is_derived() {
                            Value::Empty
                        } else {
                            let op = self.intrinsics.object_prototype;
                            let proto = self.proto_from_ctor(Some(&f), op)?;
                            Value::Object(self.new_instance(proto, slots))
                        };
                        self.push_closure_frame(g, this, &argv, f, Ret::Reg(dst), true)?;
                        reload!();
                        break 'body;
                    }
                    let v = self.construct(&f, &argv, None)?;
                    r!(dst) = Val::from(v);
                }
                Instr::NewSpread { dst, callee, arr } => {
                    let (f, a) = (r!(callee).get(), r!(arr).get());
                    let argv = self.list_from_array_like(&a)?;
                    let v = self.construct(&f, &argv, None)?;
                    r!(dst) = Val::from(v);
                }
                Instr::SuperCall {
                    dst,
                    func,
                    args,
                    argc,
                } => {
                    let (active, nt) = (r!(func).get(), r!(func + 1).get());
                    let start = base + args as usize;
                    let argv: Vec<Value> = self.stack[start..start + argc as usize]
                        .iter()
                        .map(Val::get)
                        .collect();
                    // A bytecode parent constructor runs in this loop: its frame returns the
                    // object into `dst`, as `super_call_op` would.
                    if let Value::Object(f) = active
                        && let Some(p) = self.get_prototype_of(f)?
                        && let ObjectKind::Function(c) = &self.heap.obj(p).kind
                        && let Some(code) = c.ready_constructor()
                    {
                        let slots = self.instance_slots(&nt, code.slack.slots.get());
                        let this = if code.is_derived() {
                            Value::Empty
                        } else {
                            let op = self.intrinsics.object_prototype;
                            let proto = self.proto_from_ctor(Some(&nt), op)?;
                            Value::Object(self.new_instance(proto, slots))
                        };
                        self.push_closure_frame(p, this, &argv, nt, Ret::Reg(dst), true)?;
                        reload!();
                        break 'body;
                    }
                    let v = self.super_call_op(&active, &nt, &argv)?;
                    r!(dst) = Val::from(v);
                }
                Instr::SuperCallSpread { dst, func, arr } => {
                    let (active, nt, a) = (r!(func).get(), r!(func + 1).get(), r!(arr).get());
                    let argv = self.list_from_array_like(&a)?;
                    let v = self.super_call_op(&active, &nt, &argv)?;
                    r!(dst) = Val::from(v);
                }
                Instr::CallEvalSpread {
                    dst,
                    callee,
                    arr,
                    scope,
                } => {
                    let f = r!(callee).get();
                    let a = r!(arr).get();
                    let argv = self.list_from_array_like(&a)?;
                    if self.call_eval(&code, &f, &argv, scope, dst)? {
                        reload!();
                    }
                }
                Instr::CallEval {
                    dst,
                    callee,
                    args,
                    argc,
                    scope,
                } => {
                    let f = r!(callee).get();
                    let start = base + args as usize;
                    let argv: Vec<Value> = self.stack[start..start + argc as usize]
                        .iter()
                        .map(Val::get)
                        .collect();
                    if self.call_eval(&code, &f, &argv, scope, dst)? {
                        reload!();
                    }
                }
                Instr::Return { src } => {
                    let mut v = r!(src).clone();
                    let frame = &self.frames[fi];
                    let (ret, async_promise, construct) =
                        (frame.ret, frame.async_promise, frame.construct);
                    if construct && v.as_object().is_none() {
                        if frame.code.is_derived {
                            let uninit = v.is_empty();
                            self.pop_frame();
                            // [[Construct]] checks the result after leaving the callee: the
                            // error comes from the caller's realm.
                            let realm = match ret {
                                Ret::Reg(_) | Ret::Discard => self
                                    .frames
                                    .last()
                                    .map_or(self.run_caller_realm, |f| f.realm),
                                Ret::Native => self.run_caller_realm,
                            };
                            self.switch_realm(realm);
                            if uninit {
                                return self.reference_error(
                                    "Must call super constructor in derived class before returning",
                                );
                            }
                            return self.type_error(
                                "Derived constructors may only return object or undefined",
                            );
                        }
                        v = frame.this.clone();
                    }
                    if construct && let Some(o) = v.as_object() {
                        // Slack tracking: the next instance gets as many inline slots as this
                        // one ended up with.
                        let n = self.heap.obj(o).named_len().clamp(1, MAX_INLINE_SLOTS);
                        let slack = &frame.code.slack.slots;
                        #[allow(clippy::cast_possible_truncation)] // Clamped above.
                        if usize::from(slack.get()) < n {
                            slack.set(n as u8);
                        }
                    }
                    self.pop_frame();
                    if let Some(p) = async_promise {
                        self.resolve_promise_value(p, v.into_value());
                        v = Val::object(p);
                    }
                    if self.gc_due() {
                        // The frame is gone: keep the result reachable while collecting.
                        self.stack.push(v.clone());
                        self.safepoint_gc()?;
                        self.stack.pop();
                    }
                    match ret {
                        Ret::Native => return Ok(Flow::Done(v.into_value())),
                        Ret::Discard => {}
                        Ret::Reg(r) => {
                            let base = self.frames.last().map_or(0, |f| f.base);
                            self.stack[base + r as usize] = v;
                        }
                    }
                    if self.frames.len() < entry {
                        return Ok(Flow::Done(Value::Undefined));
                    }
                    reload!();
                }
                Instr::Throw { src } => {
                    let v = r!(src).get();
                    return Err(Throw::Value(v));
                }
                Instr::GetIterator { dst, obj, is_async } => {
                    let o = r!(obj).get();
                    let (it, next) = if is_async {
                        self.get_async_iterator(&o)?
                    } else {
                        self.get_iterator(&o)?
                    };
                    r!(dst) = Val::from(it);
                    r!(dst + 1) = Val::from(next);
                }
                Instr::IterNext { dst, iter, done } => {
                    let (it, next_fn) = (r!(iter).get(), r!(iter + 1).get());
                    match self.iterator_step_value(&it, &next_fn)? {
                        Some(v) => r!(dst) = Val::from(v),
                        None => next = done as usize,
                    }
                }
                Instr::IterNextRaw { dst, iter } => {
                    let (it, next) = (r!(iter).get(), r!(iter + 1).get());
                    let v = self.call(&next, &it, &[])?;
                    r!(dst) = Val::from(v);
                }
                Instr::IterResult {
                    done,
                    value,
                    result,
                } => {
                    let res = r!(result).get();
                    let Value::Object(g) = res else {
                        return self.type_error("iterator result is not an object");
                    };
                    let d = self.get(g, names::DONE.into())?.truthy(&self.heap);
                    r!(done) = Val::from(Value::Bool(d));
                    if !d || value != done {
                        let v = self.get(g, names::VALUE.into())?;
                        r!(value) = Val::from(v);
                    }
                }
                Instr::IterDone { done, result } => {
                    let Value::Object(g) = r!(result).get() else {
                        return self.type_error("iterator result is not an object");
                    };
                    let d = self.get(g, names::DONE.into())?.truthy(&self.heap);
                    r!(done) = Val::from(Value::Bool(d));
                }
                Instr::IterValue { dst, result } => {
                    let Value::Object(g) = r!(result).get() else {
                        return self.type_error("iterator result is not an object");
                    };
                    let v = self.get(g, names::VALUE.into())?;
                    r!(dst) = Val::from(v);
                }
                Instr::IterClose { iter } => {
                    let it = r!(iter).get();
                    self.iterator_close(&it)?;
                }
                Instr::IterCloseQuiet { iter } => {
                    let it = r!(iter).get();
                    if let Err(Throw::Terminate(t)) = self.iterator_close(&it) {
                        return Err(Throw::Terminate(t));
                    }
                }
                Instr::AddResource {
                    list,
                    src,
                    is_async,
                } => {
                    let (l, v) = (r!(list).get(), r!(src).get());
                    let l = self.add_scope_resource(l, &v, is_async)?;
                    r!(list) = Val::from(l);
                }
                Instr::DisposeNext { base, done } => {
                    let at = base;
                    let mut wait = None;
                    if let Value::Object(list) = r!(at + 2).get() {
                        let threw = r!(at).get().same_value(&Value::from(1), &self.heap);
                        let thrown = threw.then(|| r!(at + 1).get());
                        match self.dispose_scope_next(list, thrown)? {
                            Ok(v) => wait = Some(v),
                            Err(Some(e)) => {
                                r!(at) = Val::from(Value::from(1));
                                r!(at + 1) = Val::from(e);
                            }
                            Err(None) => {}
                        }
                    }
                    match wait {
                        Some(v) => r!(at + 3) = Val::from(v),
                        None => next = done as usize,
                    }
                }
                Instr::DisposeFailed { list, error } => {
                    if let Value::Object(list) = r!(list).get() {
                        let e = r!(error).get();
                        self.disposal_failed(list, e);
                    }
                }
                Instr::IterCall {
                    dst,
                    iter,
                    mode,
                    value,
                    missing,
                } => {
                    let (it, v) = (r!(iter).get(), r!(value).get());
                    if mode == 0 {
                        let next_fn = r!(iter + 1).get();
                        let res = self.call(&next_fn, &it, &[v])?;
                        r!(dst) = Val::from(res);
                    } else {
                        let key = if mode == 1 {
                            names::THROW
                        } else {
                            names::RETURN
                        };
                        match self.get_method(&it, key.into())? {
                            Some(m) => {
                                let res = self.call(&m, &it, &[v])?;
                                if !res.is_object() && !code.is_async {
                                    return self.type_error("iterator result is not an object");
                                }
                                r!(dst) = Val::from(res);
                            }
                            None => next = missing as usize,
                        }
                    }
                }
                Instr::ForInStart { dst, obj } => {
                    let o = r!(obj).get();
                    let target = if o.is_nullish() {
                        None
                    } else {
                        Some(self.to_object(&o)?)
                    };
                    let g = self.heap.alloc_payload(
                        None,
                        ForInData {
                            object: target,
                            pending: Vec::new(),
                            at: 0,
                            visited: std::collections::BTreeSet::new(),
                            shape: None,
                            loaded: false,
                        },
                        ObjectKind::ForIn,
                        0,
                    );
                    r!(dst) = Val::from(Value::Object(g));
                }
                Instr::ForInNext { dst, iter, done } => {
                    let it = r!(iter).get();
                    let Value::Object(g) = it else { break 'body };
                    match self.for_in_next(g)? {
                        Some(k) => r!(dst) = Val::from(k),
                        None => next = done as usize,
                    }
                }
                Instr::GeneratorStart => {
                    let (g, ret) = self.generator_start()?;
                    ret_or_reload!(ret, g);
                }
                Instr::Yield { dst, src } | Instr::YieldRaw { dst, src } => {
                    let raw = matches!(instr, Instr::YieldRaw { .. });
                    let v = r!(src).get();
                    let co = self.frames[fi].coroutine;
                    let saved = self.save_top_frame(dst);
                    if let Some(co) = co
                        && let ObjectKind::Generator(d) = &mut self.heap.obj_mut(co).kind
                    {
                        d.frame = Some(Box::new(saved));
                    }
                    self.suspend = Suspend::Yield { raw };
                    return Ok(Flow::Done(v));
                }
                Instr::Await { dst, src } => {
                    let v = r!(src).get();
                    let (promise, ret) = self.await_suspend(v, dst)?;
                    let pv = promise.unwrap_or(Value::Undefined);
                    if ret == Ret::Native {
                        return Ok(Flow::Done(pv));
                    }
                    self.suspend = Suspend::None;
                    ret_or_reload!(ret, pv);
                }
                Instr::ResumeDispatch {
                    mode,
                    value,
                    ret_target,
                } => match r!(mode).as_number() {
                    Some(n) if (n - 1.0).abs() < f64::EPSILON => {
                        let v = r!(value).get();
                        return Err(Throw::Value(v));
                    }
                    Some(n) if (n - 2.0).abs() < f64::EPSILON => {
                        next = ret_target as usize;
                    }
                    _ => {}
                },
                Instr::CreateArguments { dst, mapped } => {
                    let g = self.create_arguments(mapped);
                    r!(dst) = Val::from(Value::Object(g));
                }
                Instr::CreateRest { dst, from } => {
                    let rest: Vec<Value> = self
                        .frame_args(fi)
                        .iter()
                        .skip(from as usize)
                        .map(Val::get)
                        .collect();
                    let g = self.new_array_internal(rest);
                    r!(dst) = Val::from(Value::Object(g));
                }
                Instr::Catch { dst } => {
                    let v = self.pending_exception.take().unwrap_or_default();
                    r!(dst) = Val::from(v);
                }
                Instr::ImportMeta { dst } => {
                    let v = self.import_meta(&code)?;
                    r!(dst) = Val::from(v);
                }
                Instr::DynamicImport { dst, src, options } => {
                    let s = r!(src).get();
                    let options = (options != src).then(|| r!(options).get());
                    let v = self.dynamic_import(&s, options.as_ref(), &code);
                    r!(dst) = Val::from(v);
                }
                Instr::GetImport { dst, idx } => {
                    let v = self.get_import(&code, idx)?;
                    r!(dst) = Val::from(v);
                }
            }
        }
        self.frames[fi].pc = next;
        Ok(if reloaded { Flow::Reload } else { Flow::Next })
    }

    // ----- helpers used by the loop -----

    /// A call of `eval` that may be direct: returns whether a frame for the eval code was
    /// pushed (the result arrives in `dst` when it returns).
    fn call_eval(
        &mut self,
        code: &FunctionCode,
        f: &Value,
        argv: &[Value],
        scope: u32,
        dst: crate::bytecode::Reg,
    ) -> JsResult<bool> {
        let base = self.frames.last().map_or(0, |fr| fr.base);
        if f.as_object() == Some(self.intrinsics.eval) {
            let Const::Scope(desc) = &code.consts[scope as usize] else {
                return Ok(false);
            };
            let desc = desc.clone();
            let argument = argv.first().cloned().unwrap_or(Value::Undefined);
            if let Some(s) = self.code_for_eval(&argument, super::CompileKind::DirectEval)? {
                return self.push_direct_eval(s, &desc, dst);
            }
            self.stack[base + dst as usize] = Val::from(&argument);
            return Ok(false);
        }
        let v = self.call(f, &Value::Undefined, argv)?;
        self.stack[base + dst as usize] = Val::from(v);
        Ok(false)
    }

    pub(crate) fn new_array_internal(&mut self, values: Vec<Value>) -> Gc {
        let p = self.intrinsics.array_prototype;
        let len = u32::try_from(values.len()).unwrap_or(u32::MAX);
        let mut o = Object::new(
            Some(p),
            ObjectKind::Array {
                length: len,
                length_writable: true,
            },
        );
        o.elements = crate::object::Elements::from_values(values);
        self.heap.alloc(o)
    }

    fn array_push_internal(&mut self, g: Gc, v: Value) -> JsResult<()> {
        let o = self.heap.obj_mut(g);
        if let ObjectKind::Array { length, .. } = &mut o.kind {
            let i = *length;
            if i == u32::MAX {
                return self.range_error("Invalid array length");
            }
            *length += 1;
            o.put_element(i, Slot::Data(Val::from(v)), crate::shape::WEC);
        }
        Ok(())
    }

    fn array_spread(&mut self, g: Gc, v: &Value) -> JsResult<()> {
        let (it, next) = self.get_iterator(v)?;
        // A spread of a huge (sparse) array runs here, not in the interpreter: it is bounded
        // like a script's loop. The iterator and its `next` stay pinned across collections.
        for held in [&it, &next] {
            if let Value::Object(o) = held {
                self.heap.pin(*o);
            }
        }
        let mut count = 0u32;
        while let Some(x) = self.iterator_step_value(&it, &next)? {
            self.array_push_internal(g, x)?;
            count = count.wrapping_add(1);
            if count.is_multiple_of(1024) {
                self.native_loop_check(1024)?;
            }
        }
        Ok(())
    }

    #[inline]
    fn get_prop_ic(
        &mut self,
        obj: &Value,
        name: Atom,
        ic: u32,
        code: &FunctionCode,
    ) -> JsResult<Value> {
        if let Value::Object(g) = obj {
            if let Some(shape) = self.heap.obj(*g).shape() {
                let e = code.feedback.prop(ic);
                if e.shape == shape + 1
                    && let Some(r) = self.ic_get_hit(*g, obj, e, name)
                {
                    return r;
                }
                if let Some(m) = self.lookup_cached(*g, shape, name)
                    && let Some(r) = self.ic_get_hit(*g, obj, m, name)
                {
                    code.feedback.set_prop(ic, m);
                    return r;
                }
            }
            return self.get_prop_miss(*g, obj, name, ic, code);
        }
        if name == names::LENGTH
            && let Value::String(s) = obj
        {
            #[allow(clippy::cast_precision_loss)] // String lengths are far below 2^53.
            return Ok(Value::Number(s.len(&self.heap) as f64));
        }
        if let Value::String(_) = obj
            && let Some(v) = self.string_method_ic(name, ic, code)
        {
            return Ok(v);
        }
        self.get_v(obj, PropertyKey::Atom(name))
    }

    /// The shared lookup cache's entry for a get of `name` on `g` (whose shape is `shape`).
    #[inline]
    fn lookup_cached(&self, g: Gc, shape: u32, name: Atom) -> Option<IcEntry> {
        let proto = proto_key(self.heap.obj(g).proto);
        let found = lookup_probe(&self.lookup_cache, shape, proto, name);
        #[cfg(test)]
        {
            let (h, miss) = self.lookup_stats.get();
            self.lookup_stats.set(if found.is_some() {
                (h + 1, miss)
            } else {
                (h, miss + 1)
            });
        }
        found
    }

    /// The shared lookup cache's entry for a set of `name` on `g` (whose shape is `shape`):
    /// an own writable data property or an add transition. Set entries live in the same
    /// table as get entries under the complemented name, so the two never alias.
    #[inline]
    pub(super) fn set_cached(&self, g: Gc, shape: u32, name: Atom) -> Option<IcEntry> {
        let proto = proto_key(self.heap.obj(g).proto);
        let key = Atom(!name.0);
        lookup_probe(&self.lookup_cache, shape, proto, key)
    }

    /// Records a set entry for [`Runtime::set_cached`].
    pub(super) fn note_set_cached(&mut self, shape: u32, proto: u32, name: Atom, e: IcEntry) {
        let key = Atom(!name.0);
        self.lookup_store(shape, proto, key, IcEntry { proto, ..e });
    }

    /// A named get on a string primitive that `String.prototype` itself holds as a data
    /// property (the methods): a string's own properties are only its indices and `length`,
    /// so the lookup starts at the prototype and is cached like an own get on it. `None`
    /// leaves anything else (accessors, inherited or absent names) to the generic path.
    fn string_method_ic(&self, name: Atom, ic: u32, code: &FunctionCode) -> Option<Value> {
        let sp = self.intrinsics.string_prototype;
        let proto = self.heap.obj(sp);
        let shape = proto.shape()?;
        let e = code.feedback.prop(ic);
        if e.shape == shape + 1
            && e.kind == IcKind::Own
            && let Some(v) = proto.data_at(e.slot)
        {
            return Some(v.get());
        }
        let (slot, p) = proto.get_named(&self.shapes, name)?;
        let Slot::Data(v) = p.slot else {
            return None;
        };
        code.feedback.set_prop(
            ic,
            IcEntry {
                kind: IcKind::Own,
                shape: shape + 1,
                slot,
                holder: 0,
                proto: proto_key(proto.proto),
                epoch: self.shapes.epoch(),
            },
        );
        Some(v.get())
    }

    /// A named get through inline cache entry `e`, already known to name the receiver's
    /// shape; `None` when the entry no longer applies.
    #[inline]
    fn ic_get_hit(
        &mut self,
        g: Gc,
        obj: &Value,
        entry: IcEntry,
        name: Atom,
    ) -> Option<JsResult<Value>> {
        let recv = self.heap.obj(g);
        let protos_ok =
            || entry.epoch == self.shapes.epoch() && proto_key(recv.proto) == entry.proto;
        match entry.kind {
            IcKind::Own => {
                if let Some(v) = recv.data_at(entry.slot) {
                    return Some(Ok(v.get()));
                }
            }
            // An exotic receiver (a proxy, a module namespace) can have the shape and
            // prototype of an ordinary object the entry was recorded for, yet answer for
            // itself, so entries made from a prototype walk apply to ordinary receivers only.
            IcKind::Absent
                if protos_ok()
                    && self.may_cache_get(&recv.kind, name)
                    && !has_own_length(&recv.kind, name) =>
            {
                return Some(Ok(Value::Undefined));
            }
            IcKind::Proto if protos_ok() && self.may_cache_get(&recv.kind, name) => {
                let holder = self.heap.obj(Gc::new(entry.holder - 1));
                if let Some(v) = holder
                    .data_at(entry.slot)
                    .or_else(|| holder.dict_data_at(entry.slot, name))
                {
                    return Some(Ok(v.get()));
                }
            }
            IcKind::Getter
                if (entry.holder == 0 || protos_ok()) && !has_own_length(&recv.kind, name) =>
            {
                let holder = if entry.holder == 0 {
                    recv
                } else {
                    self.heap.obj(Gc::new(entry.holder - 1))
                };
                if let Some(Slot::Accessor { get: Some(f), .. }) = holder
                    .slot_at(entry.slot)
                    .or_else(|| holder.dict_slot_at(entry.slot, name))
                {
                    return Some(self.call(&Value::Object(f), obj, &[]));
                }
            }
            _ => {}
        }
        None
    }

    /// Records a setter found for `name` on `g` or its prototypes in set site `ic`.
    fn note_setter_ic(&self, g: Gc, name: Atom, ic: u32, code: &FunctionCode) {
        let recv = self.heap.obj(g);
        let Some(shape) = recv.shape().filter(|_| ic_kind_ok_to_set(&recv.kind)) else {
            return;
        };
        // Typed arrays ignore these, see `get_named_miss`.
        if self.numeric_key(PropertyKey::Atom(name)).is_some() {
            return;
        }
        let proto = proto_key(recv.proto);
        let mut cur = g;
        for _ in 0..16 {
            let o = self.heap.obj(cur);
            if !ic_kind_ok(&o.kind) {
                return;
            }
            if let Some((slot, p)) = o.get_named(&self.shapes, name) {
                if let Slot::Accessor { set: Some(_), .. } = p.slot {
                    let holder = if cur == g { 0 } else { cur.index() + 1 };
                    code.feedback.set_prop(
                        ic,
                        IcEntry {
                            kind: IcKind::Setter,
                            shape: shape + 1,
                            slot,
                            holder,
                            proto,
                            epoch: self.shapes.epoch(),
                        },
                    );
                }
                return;
            }
            match o.proto {
                Some(p) => cur = p,
                None => return,
            }
        }
    }

    /// The setter that inline cache entry `e` names for receiver `g` (as
    /// [`Runtime::cached_getter`]).
    fn cached_bytecode_setter(&self, g: Gc, e: IcEntry, name: Atom) -> Option<Gc> {
        let recv = self.heap.obj(g);
        if e.kind != IcKind::Setter
            || recv.shape().map(|s| s + 1) != Some(e.shape)
            || has_own_length(&recv.kind, name)
        {
            return None;
        }
        let holder = if e.holder == 0 {
            recv
        } else if e.epoch == self.shapes.epoch() && proto_key(recv.proto) == e.proto {
            self.heap.obj(Gc::new(e.holder - 1))
        } else {
            return None;
        };
        let Some(Slot::Accessor { set: Some(f), .. }) = holder
            .slot_at(e.slot)
            .or_else(|| holder.dict_slot_at(e.slot, name))
        else {
            return None;
        };
        match &self.heap.obj(f).kind {
            ObjectKind::Function(c) if c.may_call_fast() && c.realm == self.realm => Some(f),
            _ => None,
        }
    }

    /// Whether getting `name` from an object of this kind can be cached: typed arrays answer for
    /// themselves to names that are numbers, such as `1.5` and `NaN`, and only to those.
    #[inline]
    fn may_cache_get(&self, kind: &ObjectKind, name: Atom) -> bool {
        ic_kind_ok(kind)
            || (matches!(kind, ObjectKind::TypedArray(_))
                && self.numeric_key(PropertyKey::Atom(name)).is_none())
    }

    /// The getter that inline cache entry `e` names for receiver `g`, when it still applies.
    #[allow(clippy::inline_always)] // Getters are 1% slower without it, by instructions.
    #[inline(always)]
    fn cached_getter(&self, g: Gc, e: IcEntry, name: Atom) -> Option<Gc> {
        let recv = self.heap.obj(g);
        if e.kind != IcKind::Getter
            || recv.shape().map(|s| s + 1) != Some(e.shape)
            || has_own_length(&recv.kind, name)
        {
            return None;
        }
        let holder = if e.holder == 0 {
            recv
        } else if e.epoch == self.shapes.epoch() && proto_key(recv.proto) == e.proto {
            self.heap.obj(Gc::new(e.holder - 1))
        } else {
            return None;
        };
        match holder
            .slot_at(e.slot)
            .or_else(|| holder.dict_slot_at(e.slot, name))
        {
            Some(Slot::Accessor { get: Some(f), .. }) => Some(f),
            _ => None,
        }
    }

    /// The inline cache miss path of a named get: looks the property up and records the
    /// lookup when it only involved ordinary storage.
    fn get_prop_miss(
        &mut self,
        g: Gc,
        obj: &Value,
        name: Atom,
        ic: u32,
        code: &FunctionCode,
    ) -> JsResult<Value> {
        self.get_named_miss(g, obj, name, Some((ic, code)))
    }

    /// A keyed get (`obj[key]`) whose key is a string or symbol that is not an array index:
    /// the shared lookup cache's entry for the receiver's shape, prototype and name, else the
    /// named miss path, which records the lookup there. Keyed sites have no inline cache of
    /// their own (a site sees many names), so the shared cache is their only cache.
    fn get_keyed_named(&mut self, g: Gc, obj: &Value, name: Atom) -> JsResult<Value> {
        // Dictionary-mode objects (bags of many keys) have no shape to cache by: their own
        // data properties are read directly, and the lookup goes on at their prototype with
        // `obj` still the receiver.
        let mut cur = g;
        for _ in 0..16 {
            let o = self.heap.obj(cur);
            if !self.may_cache_get(&o.kind, name)
                || (name == names::LENGTH && matches!(o.kind, ObjectKind::Array { .. }))
            {
                break;
            }
            let Some(shape) = o.shape() else {
                match o.get_named(&self.shapes, name) {
                    Some((_, p)) => {
                        if let Slot::Data(v) = p.slot {
                            return Ok(v.into_value());
                        }
                        break;
                    }
                    None => match o.proto {
                        Some(p) => {
                            cur = p;
                            continue;
                        }
                        None => return Ok(Value::Undefined),
                    },
                }
            };
            if let Some(m) = self.lookup_cached(cur, shape, name)
                && let Some(r) = self.ic_get_hit(cur, obj, m, name)
            {
                return r;
            }
            break;
        }
        self.get_named_miss(cur, obj, name, None)
    }

    /// [`Runtime::get_prop_miss`], recording the lookup in `site`'s inline cache too when
    /// there is one.
    fn get_named_miss(
        &mut self,
        g: Gc,
        obj: &Value,
        name: Atom,
        site: Option<(u32, &FunctionCode)>,
    ) -> JsResult<Value> {
        let set_site = |e: IcEntry| {
            if let Some((ic, code)) = site {
                code.feedback.set_prop(ic, e);
            }
        };
        let recv = self.heap.obj(g);
        if name == names::LENGTH
            && let ObjectKind::Array { length, .. } = recv.kind
        {
            return Ok(Value::Number(f64::from(length)));
        }
        if let Some(shape) = recv.shape()
            && self.may_cache_get(&recv.kind, name)
        {
            let proto = proto_key(recv.proto);
            let mut cur = g;
            for _ in 0..16 {
                let o = self.heap.obj(cur);
                if !self.may_cache_get(&o.kind, name)
                    || (name == names::LENGTH && matches!(o.kind, ObjectKind::Array { .. }))
                {
                    break;
                }
                if let Some((slot, p)) = o.get_named(&self.shapes, name) {
                    let holder = if cur == g { 0 } else { cur.index() + 1 };
                    // A typed array can have the same shape and prototype, but does not
                    // inherit names that are numbers, and arrays and strings no `length`. (Who
                    // finds an accessor in the cache asks for that.)
                    let is_cached = holder == 0
                        || self.numeric_key(PropertyKey::Atom(name)).is_none()
                            && !(name == names::LENGTH && matches!(p.slot, Slot::Data(_)));
                    let entry = |kind| IcEntry {
                        kind,
                        shape: shape + 1,
                        slot,
                        holder,
                        proto,
                        epoch: self.shapes.epoch(),
                    };
                    return match p.slot {
                        Slot::Data(v) => {
                            let kind = if holder == 0 {
                                IcKind::Own
                            } else {
                                IcKind::Proto
                            };
                            if is_cached {
                                let e = entry(kind);
                                set_site(e);
                                self.lookup_store(shape, proto, name, e);
                            }
                            Ok(v.into_value())
                        }
                        Slot::Accessor { get: Some(f), .. } => {
                            if is_cached {
                                let e = entry(IcKind::Getter);
                                set_site(e);
                                self.lookup_store(shape, proto, name, e);
                            }
                            self.call(&Value::Object(f), obj, &[])
                        }
                        Slot::Accessor { get: None, .. } => Ok(Value::Undefined),
                        Slot::LazyPrototype | Slot::LazyBuiltin(_) => {
                            Ok(self.materialize_slot(cur, name.into()))
                        }
                        // Not cached now: the next miss finds the materialized pair.
                        Slot::LazyAccessor(index) => {
                            match self.materialize_accessor(cur, name, index) {
                                (Some(f), _) => self.call(&Value::Object(f), obj, &[]),
                                (None, _) => Ok(Value::Undefined),
                            }
                        }
                    };
                }
                let Some(p) = o.proto else {
                    let e = IcEntry {
                        kind: IcKind::Absent,
                        shape: shape + 1,
                        slot: 0,
                        holder: 0,
                        proto,
                        epoch: self.shapes.epoch(),
                    };
                    match site {
                        Some((ic, code)) => code.feedback.set_prop(ic, e),
                        // A keyed site has only the shared cache.
                        None => self.lookup_store(shape, proto, name, e),
                    }
                    return Ok(Value::Undefined);
                };
                cur = p;
            }
        }
        self.get_with_receiver(g, PropertyKey::Atom(name), obj)
    }

    /// Adds a property to `g` as site `ic` of the running function did it to another object, if
    /// `g` has the shape of that one, nothing that matters has changed since then, and there is
    /// room for one more; returns whether it did.
    #[inline(never)] // The loop of the interpreter stays small.
    fn add_known(&mut self, g: Gc, ic: u32, v: &Val) -> bool {
        let e = self.frames[self.frames.len() - 1].code.feedback.prop(ic);
        self.heap.obj(g).shape().map(|s| s + 1) == Some(e.shape) && self.add_cached(g, &e, v)
    }

    /// Does that when `g` has the shape.
    #[inline]
    fn add_cached(&mut self, g: Gc, e: &IcEntry, v: &Val) -> bool {
        let o = self.heap.obj(g);
        if !(e.epoch == self.shapes.epoch()
            && proto_key(o.proto) == e.proto
            // Not to arrays: their `length` is no name of the shape, so one that has the shape
            // of an ordinary object without it would get a second one.
            && !matches!(o.kind, ObjectKind::Array { .. })
            && ic_kind_ok(&o.kind)
            && o.extensible()
            && !o.is_proto()
            && !o.slots_full()
            && self.shapes.is_live(e.holder))
        {
            return false;
        }
        self.heap
            .obj_mut_storing(g, v)
            .push_slot(e.holder, v.clone());
        self.heap.note_growth(24);
        true
    }

    /// Sets the property of `g` that `code` has as its name `name` to `v` if the shared cache knows
    /// how, for places that see objects of several kinds; the site gets its entry then. Returns
    /// whether it did.
    #[inline]
    fn set_prop_cached(&mut self, g: Gc, name: u32, v: &Val, ic: u32, code: &FunctionCode) -> bool {
        let Some(shape) = self.heap.obj(g).shape() else {
            return false;
        };
        // (The loop has asked the entry of the site.)
        let site = code.feedback.prop(ic);
        if site.shape == shape + 1 && site.kind == IcKind::Setter {
            return false;
        }
        let Some(e) = self.set_known(g, code.names()[name as usize], v) else {
            return false;
        };
        code.feedback.set_prop(ic, e);
        true
    }

    /// Sets `name` of `g` to `v` by the shared cache, and returns its entry if it did.
    #[inline]
    fn set_known(&mut self, g: Gc, name: Atom, v: &Val) -> Option<IcEntry> {
        let shape = self.heap.obj(g).shape()?;
        let e = self.set_cached(g, shape, name)?;
        match e.kind {
            IcKind::Own => self
                .heap
                .obj_mut_storing(g, v)
                .set_slot_at(e.slot, v.clone()),
            IcKind::Transition if self.add_cached(g, &e, v) => {}
            _ => return None,
        }
        Some(e)
    }

    /// `DefineNamed` off its cache: defines the property and records the shape transition
    /// when it added a property to an ordinary shaped object.
    fn define_named(
        &mut self,
        g: Gc,
        name: Atom,
        v: Value,
        ic: u32,
        code: &FunctionCode,
    ) -> JsResult<()> {
        let recv = self.heap.obj(g);
        let before = if ic_kind_ok_to_set(&recv.kind)
            && recv.extensible()
            && !recv.is_proto()
            && recv.get_named(&self.shapes, name).is_none()
        {
            recv.shape().map(|s| (s, self.shapes.count(s)))
        } else {
            None
        };
        self.create_data_property_or_throw(g, name.into(), v)?;
        if let Some((shape, count)) = before
            && let Some(next) = self.heap.obj(g).shape()
            && self.shapes.count(next) == count + 1
        {
            code.feedback.set_prop(
                ic,
                IcEntry {
                    kind: IcKind::Transition,
                    shape: shape + 1,
                    slot: count,
                    holder: next,
                    ..IcEntry::default()
                },
            );
        }
        Ok(())
    }

    /// The inline cache miss path of a named set.
    fn set_prop_miss(
        &mut self,
        g: Gc,
        obj: &Value,
        name: Atom,
        v: Value,
        ic: u32,
        code: &FunctionCode,
    ) -> JsResult<()> {
        self.set_named_miss(g, obj, name, v, Some((ic, code)), code.strict)
    }

    /// A keyed set (`obj[key] = v`) whose key is a string or symbol that is not an array
    /// index: the shared lookup cache's write entry (an own writable data property, or an
    /// addition) for the receiver's shape, prototype and name, else the named miss path,
    /// which records the write there.
    fn set_keyed_named(
        &mut self,
        g: Gc,
        obj: &Value,
        name: Atom,
        v: Value,
        strict: bool,
    ) -> JsResult<()> {
        let o = self.heap.obj(g);
        if let Some(shape) = o.shape()
            && ic_kind_ok(&o.kind)
            && !(name == names::LENGTH && matches!(o.kind, ObjectKind::Array { .. }))
            && let Some(e) = self.set_cached(g, shape, name)
        {
            match e.kind {
                IcKind::Own => {
                    self.heap.obj_mut(g).set_slot_at(e.slot, Val::from(&v));
                    return Ok(());
                }
                IcKind::Transition if self.add_cached(g, &e, &Val::from(&v)) => return Ok(()),
                _ => {}
            }
        }
        self.set_named_miss(g, obj, name, v, None, strict)
    }

    /// [`Runtime::set_prop_miss`], recording the write in `site`'s inline cache too when there
    /// is one.
    fn set_named_miss(
        &mut self,
        g: Gc,
        obj: &Value,
        name: Atom,
        v: Value,
        site: Option<(u32, &FunctionCode)>,
        strict: bool,
    ) -> JsResult<()> {
        let set_site = |e: IcEntry| {
            if let Some((ic, code)) = site {
                code.feedback.set_prop(ic, e);
            }
        };
        let recv = self.heap.obj(g);
        let cacheable = ic_kind_ok_to_set(&recv.kind)
            && !(name == names::LENGTH && matches!(recv.kind, ObjectKind::Array { .. }));
        if recv.shape().is_none() && self.try_set_dict(g, name, &v) {
            return Ok(());
        }
        let recv = self.heap.obj(g);
        if let (Some(shape), true) = (recv.shape(), cacheable) {
            if let Some((slot, p)) = recv.get_named(&self.shapes, name) {
                if matches!(p.slot, Slot::Data(_)) && p.attrs & WRITABLE != 0 {
                    let proto = proto_key(recv.proto);
                    self.heap.obj_mut(g).set_slot_at(slot, Val::from(v));
                    let e = IcEntry {
                        kind: IcKind::Own,
                        shape: shape + 1,
                        slot,
                        ..IcEntry::default()
                    };
                    set_site(e);
                    self.note_set_cached(shape, proto, name, e);
                    return Ok(());
                }
            } else if recv.extensible() && !recv.is_proto() {
                // Adding a property: cacheable when no prototype has the name, or the first that
                // does has it as a writable value. (Other attributes start a new epoch.)
                // (The shared lookup cache remembers that; see `Runtime::chain_allows`.)
                let proto = recv.proto;
                let mut may_add = self.chain_is_open(g, name);
                if !may_add {
                    let mut cur = proto;
                    may_add = true;
                    while let Some(p) = cur {
                        let o = self.heap.obj(p);
                        if !ic_kind_ok(&o.kind)
                            || matches!(o.kind, ObjectKind::Array { .. }) && name == names::LENGTH
                        {
                            may_add = false;
                            break;
                        }
                        if let Some((_, p)) = o.get_named(&self.shapes, name) {
                            may_add = matches!(p.slot, Slot::Data(_)) && p.attrs & WRITABLE != 0;
                            break;
                        }
                        cur = o.proto;
                    }
                    if may_add {
                        self.note_chain_open(proto, name);
                    }
                }
                if may_add {
                    let count = self.shapes.count(shape);
                    let epoch = self.shapes.epoch();
                    self.heap.put_new_named(
                        g,
                        &mut self.shapes,
                        name,
                        Slot::Data(Val::from(v)),
                        WEC,
                    );
                    self.heap.note_growth(24);
                    if let Some(next) = self.heap.obj(g).shape()
                        && self.shapes.count(next) == count + 1
                    {
                        let e = IcEntry {
                            kind: IcKind::Transition,
                            shape: shape + 1,
                            slot: count,
                            holder: next,
                            proto: proto_key(proto),
                            epoch,
                        };
                        set_site(e);
                        self.note_set_cached(shape, proto_key(proto), name, e);
                    }
                    return Ok(());
                }
            }
        }
        if let Some((ic, code)) = site {
            self.note_setter_ic(g, name, ic, code);
        }
        self.put_v(obj, PropertyKey::Atom(name), v, strict)
    }

    #[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
    fn get_elem(&mut self, obj: &Value, key: &Value) -> JsResult<Value> {
        if let (Value::Object(g), Value::Number(n)) = (obj, key) {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let i = *n as u32;
            if f64::from(i) == *n {
                let o = self.heap.obj(*g);
                if matches!(o.kind, ObjectKind::TypedArray(_)) {
                    return Ok(self
                        .ta_valid_index(*g, f64::from(i))
                        .map_or(Value::Undefined, |i| self.ta_get(*g, i)));
                }
                if let Some(d) = o.dense()
                    && !matches!(
                        o.kind,
                        ObjectKind::Arguments { env: Some(_), .. } | ObjectKind::Proxy(_)
                    )
                    && let Some(v) = d.get(i as usize)
                    && !v.is_empty()
                {
                    return Ok(v.into_value());
                }
            }
        }
        if obj.is_nullish() {
            let what = if obj.is_undefined() {
                "undefined"
            } else {
                "null"
            };
            let k = self.display_value(key);
            return self.type_error(&format!("Cannot read properties of {what} (reading '{k}')"));
        }
        let k = self.to_property_key(key)?;
        if let (Value::Object(g), PropertyKey::Atom(name)) = (obj, k) {
            return self.get_keyed_named(*g, obj, name);
        }
        self.get_v(obj, k)
    }

    /// Overwrites an existing dense element of an ordinary object or array; returns whether
    /// it did.
    #[inline]
    fn set_dense_fast(&mut self, g: Gc, i: u32, value: Val) -> bool {
        let o = self.heap.obj_mut_storing(g, &value);
        let ok_kind = matches!(o.kind, ObjectKind::Ordinary)
            || matches!(
                o.kind,
                ObjectKind::Array {
                    length_writable: true,
                    ..
                }
            );
        if !ok_kind {
            return false;
        }
        let Some(d) = o.elements.dense_mut() else {
            return false;
        };
        let idx = i as usize;
        if d.set_present(idx, value.clone()) {
            return true;
        }
        // A hole or the next index: an ordinary addition when no prototype has elements.
        if idx > d.len() || idx >= crate::heap::DenseVec::MAX_LEN || !o.extensible() {
            return false;
        }
        let proto = o.proto;
        if !self.protos_without_elements(proto) {
            return false;
        }
        let o = self.heap.obj_mut_storing(g, &value);
        if let Some(d) = o.elements.dense_mut() {
            if idx == d.len() {
                let pushed = d.try_push(value);
                debug_assert!(pushed, "checked against the dense limit");
            } else {
                d.set(idx, value);
            }
        }
        if let ObjectKind::Array { length, .. } = &mut o.kind
            && i >= *length
        {
            *length = i + 1;
        }
        true
    }

    /// Whether no object on the prototype chain starting at `proto` can have (or intercept)
    /// indexed properties: each is an ordinary object or array with no elements.
    #[inline]
    pub(crate) fn protos_without_elements(&self, mut proto: Option<Gc>) -> bool {
        while let Some(p) = proto {
            let o = self.heap.obj(p);
            if !matches!(o.kind, ObjectKind::Ordinary | ObjectKind::Array { .. })
                || !o.has_no_elements()
            {
                return false;
            }
            proto = o.proto;
        }
        true
    }

    #[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
    fn set_elem(&mut self, obj: &Value, key: &Value, v: Value, strict: bool) -> JsResult<()> {
        if let (Value::Object(g), Value::Number(n)) = (obj, key) {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let i = *n as u32;
            if f64::from(i) == *n && i < u32::MAX && self.set_dense_fast(*g, i, Val::from(&v)) {
                return Ok(());
            }
        }
        if obj.is_nullish() {
            let what = if obj.is_undefined() {
                "undefined"
            } else {
                "null"
            };
            return self.type_error(&format!("cannot set properties of {what}"));
        }
        let k = self.to_property_key(key)?;
        if let (Value::Object(g), PropertyKey::Atom(name)) = (obj, k) {
            return self.set_keyed_named(*g, obj, name, v, strict);
        }
        self.put_v(obj, k, v, strict)
    }

    fn binary(&mut self, op: BinOp, a: &Value, b: &Value) -> JsResult<Value> {
        Ok(match op {
            BinOp::Add => {
                let pa = self.to_primitive(a, None)?;
                let pb = self.to_primitive(b, None)?;
                if matches!(pa, Value::String(_)) || matches!(pb, Value::String(_)) {
                    let sa = self.to_string(&pa)?;
                    let sb = self.to_string(&pb)?;
                    return Ok(Value::String(self.concat_strings(sa, sb)?));
                }
                return self.numeric_op(op, &pa, &pb);
            }
            BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Mod
            | BinOp::Exp
            | BinOp::Shl
            | BinOp::Shr
            | BinOp::UShr
            | BinOp::BitAnd
            | BinOp::BitOr
            | BinOp::BitXor => {
                let pa = self.to_numeric(a)?;
                let pb = self.to_numeric(b)?;
                return self.numeric_op(op, &pa, &pb);
            }
            BinOp::Eq => Value::Bool(self.loose_equals(a, b)?),
            BinOp::NotEq => Value::Bool(!self.loose_equals(a, b)?),
            BinOp::StrictEq => Value::Bool(a.strict_equals(b, &self.heap)),
            BinOp::StrictNotEq => Value::Bool(!a.strict_equals(b, &self.heap)),
            BinOp::Lt => Value::Bool(self.less_than(a, b, true)? == Some(true)),
            BinOp::Gt => Value::Bool(self.less_than(b, a, false)? == Some(true)),
            BinOp::LtEq => Value::Bool(self.less_than(b, a, false)? == Some(false)),
            BinOp::GtEq => Value::Bool(self.less_than(a, b, true)? == Some(false)),
            BinOp::In => {
                let Value::Object(g) = b else {
                    return self.type_error(
                        "cannot use 'in' operator to search for a key in a non-object",
                    );
                };
                let k = self.to_property_key(a)?;
                Value::Bool(self.has_property(*g, k)?)
            }
            BinOp::InstanceOf => Value::Bool(self.instance_of(a, b)?),
        })
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub(crate) fn numeric_op(&mut self, op: BinOp, a: &Value, b: &Value) -> JsResult<Value> {
        match (a, b) {
            (Value::BigInt(x), Value::BigInt(y)) => {
                let (x, y) = (x.get(&self.heap).clone(), y.get(&self.heap).clone());
                self.bigint_op(op, &x, &y)
            }
            (Value::BigInt(_), _) | (_, Value::BigInt(_)) => {
                self.type_error("Cannot mix BigInt and other types, use explicit conversions")
            }
            _ => {
                let x = self.to_number(a)?;
                let y = self.to_number(b)?;
                Ok(Value::Number(match op {
                    BinOp::Add => x + y,
                    BinOp::Sub => x - y,
                    BinOp::Mul => x * y,
                    BinOp::Div => x / y,
                    BinOp::Mod => js_rem(x, y),
                    BinOp::Exp => js_pow(x, y),
                    BinOp::Shl => f64::from(
                        crate::number::to_int32(x).wrapping_shl(crate::number::to_uint32(y) & 31),
                    ),
                    BinOp::Shr => {
                        f64::from(crate::number::to_int32(x) >> (crate::number::to_uint32(y) & 31))
                    }
                    BinOp::UShr => {
                        f64::from(crate::number::to_uint32(x) >> (crate::number::to_uint32(y) & 31))
                    }
                    BinOp::BitAnd => {
                        f64::from(crate::number::to_int32(x) & crate::number::to_int32(y))
                    }
                    BinOp::BitOr => {
                        f64::from(crate::number::to_int32(x) | crate::number::to_int32(y))
                    }
                    BinOp::BitXor => {
                        f64::from(crate::number::to_int32(x) ^ crate::number::to_int32(y))
                    }
                    _ => f64::NAN,
                }))
            }
        }
    }

    fn bigint_op(&mut self, op: BinOp, x: &BigInt, y: &BigInt) -> JsResult<Value> {
        let r = match op {
            BinOp::Add => x.add(y),
            BinOp::Sub => x.sub(y),
            BinOp::Mul if x.bit_len() + y.bit_len() > MAX_BITS + 1 => {
                return self.range_error("Maximum BigInt size exceeded");
            }
            BinOp::Mul => x.mul(y),
            BinOp::Div => match x.divrem(y) {
                Some((q, _)) => q,
                None => return self.range_error("Division by zero"),
            },
            BinOp::Mod => match x.divrem(y) {
                Some((_, r)) => r,
                None => return self.range_error("Division by zero"),
            },
            BinOp::Exp => {
                if y.is_negative() {
                    return self.range_error("Exponent must be non-negative");
                }
                if y.bit_len() > 32 {
                    // Only 0, 1 and -1 survive a huge exponent (which does not fit a u64).
                    if x.is_zero() {
                        return Ok(Value::bigint_in(x.clone(), &mut self.heap));
                    }
                    if x.abs() == BigInt::from_i64(1) {
                        let odd = !y.and(&BigInt::from_i64(1)).is_zero();
                        let one = if odd { x.clone() } else { BigInt::from_i64(1) };
                        return Ok(Value::bigint_in(one, &mut self.heap));
                    }
                    return self.range_error("Maximum BigInt size exceeded");
                }
                let e = u64::try_from(y.to_i64_wrapping()).unwrap_or(0);
                if (x.bit_len() as u64).saturating_sub(1) * e > MAX_BITS as u64 {
                    return self.range_error("Maximum BigInt size exceeded");
                }
                x.pow(e)
            }
            BinOp::Shl | BinOp::Shr => {
                let left = op == BinOp::Shl;
                let neg = y.is_negative();
                let amount = y.abs();
                if amount.bit_len() > 32 {
                    // Zero shifted any way is zero.
                    if left != neg && !x.is_zero() {
                        return self.range_error("Maximum BigInt size exceeded");
                    }
                    return Ok(Value::bigint_in(
                        if x.is_negative() {
                            BigInt::from_i64(-1)
                        } else {
                            BigInt::zero()
                        },
                        &mut self.heap,
                    ));
                }
                let n = usize::try_from(amount.to_i64_wrapping()).unwrap_or(0);
                if left == neg {
                    x.shr_floor(n)
                } else {
                    if n > MAX_BITS && !x.is_zero() {
                        return self.range_error("Maximum BigInt size exceeded");
                    }
                    if x.is_zero() {
                        BigInt::zero()
                    } else {
                        x.shl(n)
                    }
                }
            }
            BinOp::UShr => {
                return self.type_error("BigInts have no unsigned right shift, use >> instead");
            }
            BinOp::BitAnd => x.and(y),
            BinOp::BitOr => x.or(y),
            BinOp::BitXor => x.xor(y),
            _ => return self.type_error("invalid BigInt operation"),
        };
        if r.bit_len() > MAX_BITS {
            return self.range_error("Maximum BigInt size exceeded");
        }
        Ok(Value::bigint_in(r, &mut self.heap))
    }

    /// `IsLessThan`: `None` means undefined (NaN involved).
    pub(crate) fn less_than(
        &mut self,
        a: &Value,
        b: &Value,
        left_first: bool,
    ) -> JsResult<Option<bool>> {
        let (pa, pb) = if left_first {
            let pa = self.to_primitive(a, Some("number"))?;
            let pb = self.to_primitive(b, Some("number"))?;
            (pa, pb)
        } else {
            let pb = self.to_primitive(b, Some("number"))?;
            let pa = self.to_primitive(a, Some("number"))?;
            (pa, pb)
        };
        if let (Value::String(x), Value::String(y)) = (&pa, &pb) {
            return Ok(Some(x.units(&self.heap) < y.units(&self.heap)));
        }
        if let (Value::BigInt(x), Value::String(y)) = (&pa, &pb) {
            return Ok(super::ops::string_to_bigint(*y, &self.heap)
                .map(|y| x.get(&self.heap).cmp_big(&y) == std::cmp::Ordering::Less));
        }
        if let (Value::String(x), Value::BigInt(y)) = (&pa, &pb) {
            return Ok(super::ops::string_to_bigint(*x, &self.heap)
                .map(|x| x.cmp_big(y.get(&self.heap)) == std::cmp::Ordering::Less));
        }
        let na = self.to_numeric(&pa)?;
        let nb = self.to_numeric(&pb)?;
        Ok(match (&na, &nb) {
            (Value::Number(x), Value::Number(y)) => {
                if x.is_nan() || y.is_nan() {
                    None
                } else {
                    Some(x < y)
                }
            }
            (Value::BigInt(x), Value::BigInt(y)) => {
                Some(x.get(&self.heap).cmp_big(y.get(&self.heap)) == std::cmp::Ordering::Less)
            }
            (Value::BigInt(x), Value::Number(y)) => bigint_lt_number(x.get(&self.heap), *y, false),
            (Value::Number(x), Value::BigInt(y)) => bigint_lt_number(y.get(&self.heap), *x, true),
            _ => None,
        })
    }

    fn unary(&mut self, op: UnOp, x: &Value) -> JsResult<Value> {
        Ok(match op {
            UnOp::Not => Value::Bool(!x.truthy(&self.heap)),
            UnOp::Typeof => Value::String(self.type_of_string(x)),
            UnOp::Plus => Value::Number(self.to_number(x)?),
            UnOp::Neg => match self.to_numeric(x)? {
                Value::BigInt(b) => {
                    let r = b.get(&self.heap).neg();
                    Value::bigint_in(r, &mut self.heap)
                }
                Value::Number(n) => Value::Number(-n),
                _ => Value::Number(f64::NAN),
            },
            UnOp::BitNot => match self.to_numeric(x)? {
                Value::BigInt(b) => {
                    let r = b.get(&self.heap).not();
                    Value::bigint_in(r, &mut self.heap)
                }
                Value::Number(n) => Value::Number(f64::from(!crate::number::to_int32(n))),
                _ => Value::Number(-1.0),
            },
            UnOp::Inc | UnOp::Dec => {
                let d = if op == UnOp::Inc { 1.0 } else { -1.0 };
                match x {
                    Value::Number(n) => Value::Number(n + d),
                    Value::BigInt(b) => {
                        let r = b.get(&self.heap).add(&BigInt::from_i64(if op == UnOp::Inc {
                            1
                        } else {
                            -1
                        }));
                        Value::bigint_in(r, &mut self.heap)
                    }
                    _ => {
                        match self.to_numeric(x)? {
                            Value::BigInt(b) => {
                                let r = b
                                    .get(&self.heap)
                                    .add(&BigInt::from_i64(if op == UnOp::Inc { 1 } else { -1 }));
                                Value::bigint_in(r, &mut self.heap)
                            }
                            Value::Number(n) => Value::Number(n + d),
                            _ => Value::Number(f64::NAN),
                        }
                    }
                }
            }
            UnOp::ToNumeric => match x {
                Value::Number(_) | Value::BigInt(_) => x.clone(),
                _ => self.to_numeric(x)?,
            },
            UnOp::ToPropertyKey => match x {
                Value::String(_) | Value::Symbol(_) | Value::Number(_) => x.clone(),
                _ => {
                    let k = self.to_property_key(x)?;
                    self.key_to_value(k)
                }
            },
            UnOp::ToString => match x {
                Value::String(_) => x.clone(),
                _ => Value::String(self.to_string(x)?),
            },
            UnOp::ToPrimString => {
                if let Value::String(_) = x {
                    x.clone()
                } else {
                    let p = self.to_primitive(x, None)?;
                    Value::String(self.to_string(&p)?)
                }
            }
            UnOp::ToObject => {
                if x.is_nullish() {
                    return self.throw_not_destructurable(x);
                }
                x.clone()
            }
        })
    }

    // ----- globals and dynamic names -----

    fn get_global_binding(
        &mut self,
        name: Atom,
        ic: u32,
        code: &FunctionCode,
        typeof_: bool,
    ) -> JsResult<Value> {
        let g = self.global;
        if ic != u32::MAX {
            let e = code.feedback.global(ic);
            if e.epoch == self.global_lex_version {
                let o = self.heap.obj(g);
                let v = match e.kind {
                    IcKind::Own if o.shape().map(|s| s + 1) == Some(e.shape) => o.data_at(e.slot),
                    IcKind::GlobalDict => o.dict_data_at(e.slot, name),
                    _ => None,
                };
                if let Some(v) = v {
                    return Ok(v.get());
                }
            }
        }
        if let Some(i) = self.global_lex.index_of(name) {
            let v = self
                .global_lex
                .at(i)
                .map_or(Value::Undefined, |b| b.value.clone());
            if matches!(v, Value::Empty) {
                let n = self.atoms.debug_name(name);
                return self.reference_error(&format!("Cannot access '{n}' before initialization"));
            }
            if ic != u32::MAX {
                code.feedback.set_global(
                    ic,
                    GlobalIc {
                        kind: IcKind::GlobalLex,
                        slot: i,
                        ..GlobalIc::default()
                    },
                );
            }
            return Ok(v);
        }
        if let Some(sandbox) = self.sandbox_of(g) {
            if let Some(v) = self.context_binding(sandbox, name, ic, code)? {
                return Ok(v);
            }
        } else if ic != u32::MAX {
            let o = self.heap.obj(g);
            if let Some((slot, p)) = o.get_named(&self.shapes, name)
                && let Slot::Data(v) = p.slot
            {
                let (kind, shape) = o
                    .shape()
                    .map_or((IcKind::GlobalDict, 0), |s| (IcKind::Own, s + 1));
                code.feedback.set_global(
                    ic,
                    GlobalIc {
                        kind,
                        shape,
                        slot,
                        epoch: self.global_lex_version,
                    },
                );
                return Ok(v.into_value());
            }
        }
        if self.has_property(g, name.into())? {
            return self.get(g, name.into());
        }
        if typeof_ {
            return Ok(Value::Undefined);
        }
        let n = self.atoms.debug_name(name);
        self.reference_error(&format!("{n} is not defined"))
    }

    /// The inline-cached value of a global name, if the cache holds it.
    #[inline]
    fn global_ic_get(
        &self,
        name: impl FnOnce() -> Atom,
        ic: u32,
        code: &FunctionCode,
    ) -> Option<Val> {
        let e = code.feedback.global(ic);
        match e.kind {
            IcKind::GlobalLex => {
                let b = self.global_lex.at(e.slot)?;
                (!b.value.is_empty()).then(|| Val::from(&b.value))
            }
            IcKind::Own | IcKind::GlobalDict if e.epoch == self.global_lex_version => {
                let o = self.heap.obj(self.global);
                if e.kind == IcKind::Own {
                    if o.shape().map(|s| s + 1) != Some(e.shape) {
                        return None;
                    }
                    o.data_at(e.slot)
                } else {
                    o.dict_data_at(e.slot, name())
                }
            }
            IcKind::Sandbox | IcKind::Context if e.epoch == self.global_lex_version => {
                self.context_ic_get(e, name())
            }
            _ => None,
        }
    }

    /// `SetGlobal` with an inline cache for writable data properties of the global object.
    fn set_global_ic(
        &mut self,
        name: Atom,
        v: Value,
        ic: u32,
        code: &FunctionCode,
    ) -> JsResult<()> {
        let g = self.global;
        let e = code.feedback.global(ic);
        if e.kind == IcKind::GlobalLex
            && let Some(b) = self.global_lex.at_mut(e.slot)
            && b.mutable
            && !b.value.is_empty()
        {
            b.value = v;
            return Ok(());
        }
        if let Some(i) = self.global_lex.index_of(name) {
            if self.global_lex.at(i).is_some_and(|b| b.mutable) {
                code.feedback.set_global(
                    ic,
                    GlobalIc {
                        kind: IcKind::GlobalLex,
                        slot: i,
                        ..GlobalIc::default()
                    },
                );
            }
            return self.set_global_binding(name, v, code.strict);
        }
        if e.epoch == self.global_lex_version && e.kind != IcKind::Empty {
            let o = self.heap.obj_mut(g);
            match e.kind {
                IcKind::Own if o.shape().map(|s| s + 1) == Some(e.shape) => {
                    o.set_slot_at(e.slot, Val::from(v));
                    return Ok(());
                }
                IcKind::GlobalDict => {
                    if let Some((Slot::Data(slot), attrs)) = o.dict_entry_mut(e.slot, name)
                        && *attrs & WRITABLE != 0
                    {
                        *slot = Val::from(v);
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        if !self.global_lex.contains_key(name) && self.sandbox_of(g).is_none() {
            let o = self.heap.obj(g);
            if let Some((slot, p)) = o.get_named(&self.shapes, name)
                && matches!(p.slot, Slot::Data(_))
                && p.attrs & WRITABLE != 0
            {
                let (kind, shape) = o
                    .shape()
                    .map_or((IcKind::GlobalDict, 0), |s| (IcKind::Own, s + 1));
                code.feedback.set_global(
                    ic,
                    GlobalIc {
                        kind,
                        shape,
                        slot,
                        epoch: self.global_lex_version,
                    },
                );
            }
        }
        self.set_global_binding(name, v, code.strict)
    }

    fn set_global_binding(&mut self, name: Atom, v: Value, strict: bool) -> JsResult<()> {
        if let Some(b) = self.global_lex.get_mut(name) {
            if matches!(b.value, Value::Empty) {
                let n = self.atoms.debug_name(name);
                return self.reference_error(&format!("Cannot access '{n}' before initialization"));
            }
            if !b.mutable {
                let n = self.atoms.debug_name(name);
                return self.type_error(&format!("Assignment to constant variable '{n}'"));
            }
            b.value = v;
            return Ok(());
        }
        let g = self.intrinsics.global;
        if strict && !self.has_global(name)? {
            let n = self.atoms.debug_name(name);
            return self.reference_error(&format!("{n} is not defined"));
        }
        self.put_v(&Value::Object(g), name.into(), v, strict)
    }

    fn declare_globals(&mut self, d: &crate::bytecode::GlobalDecls) -> JsResult<()> {
        let g = self.intrinsics.global;
        let redeclare = std::mem::take(&mut self.redeclare);
        for (n, _) in &d.lexical {
            if !redeclare && self.global_lex.contains_key(*n) {
                let s = self.atoms.debug_name(*n);
                return self.syntax_error(&format!("Identifier '{s}' has already been declared"));
            }
            // What only the sandbox of a context has may be hidden.
            if let Some(p) = self.ordinary_get_own_property(g, (*n).into())
                && p.configurable == Some(false)
            {
                let s = self.atoms.debug_name(*n);
                return self.syntax_error(&format!("Identifier '{s}' has already been declared"));
            }
        }
        for n in d.vars.iter().chain(&d.functions) {
            if self.global_lex.contains_key(*n) {
                let s = self.atoms.debug_name(*n);
                return self.syntax_error(&format!("Identifier '{s}' has already been declared"));
            }
        }
        for n in &d.functions {
            let existing = self.get_own_property(g, (*n).into())?;
            let ok = match &existing {
                None => self.is_extensible(g)?,
                Some(p) => {
                    p.configurable == Some(true)
                        || (p.is_data() && p.writable == Some(true) && p.enumerable == Some(true))
                }
            };
            if !ok {
                let s = self.atoms.debug_name(*n);
                return self.type_error(&format!("cannot declare global function '{s}'"));
            }
        }
        for n in &d.vars {
            if self.get_own_property(g, (*n).into())?.is_none() && !self.is_extensible(g)? {
                let s = self.atoms.debug_name(*n);
                return self.type_error(&format!("cannot declare global variable '{s}'"));
            }
        }
        let conf = if d.eval { CONFIGURABLE } else { 0 };
        // A value set later keeps what the property is.
        let shows_another = self.sandbox_of(g).is_some();
        for n in &d.functions {
            let existing = self.get_own_property(g, (*n).into())?;
            if existing.is_none_or(|p| p.configurable == Some(true) && !shows_another) {
                self.declare_global(*n, WRITABLE | ENUMERABLE | conf)?;
            }
        }
        for n in &d.vars {
            if self.get_own_property(g, (*n).into())?.is_none() {
                self.declare_global(*n, WRITABLE | ENUMERABLE | conf)?;
            }
        }
        for (n, is_const) in &d.lexical {
            self.global_lex_version = self.next_global_lex_version();
            self.global_lex.insert(
                *n,
                GlobalLex {
                    value: Value::Empty,
                    mutable: !is_const,
                },
            );
        }
        Ok(())
    }

    fn resolve_dynamic(&mut self, name: Atom) -> JsResult<DynRef> {
        let mut env = self.frames.last().and_then(|f| f.env);
        while let Some(e) = env {
            let (with, names, extra, parent) = {
                let en = self.heap.env(e);
                (
                    en.with_object,
                    en.names().cloned(),
                    en.extra_vars,
                    en.parent,
                )
            };
            if let Some(w) = with {
                if self.has_property(w, name.into())? {
                    let unscopables = self.get(w, symbols::UNSCOPABLES.into())?;
                    let blocked = match unscopables {
                        Value::Object(u) => self.get(u, name.into())?.truthy(&self.heap),
                        _ => false,
                    };
                    if !blocked {
                        return Ok(DynRef::Object(w));
                    }
                }
            } else if let Some(names) = names
                && let Some(i) = names.iter().rposition(|n| *n == name)
            {
                return Ok(DynRef::Env(e, i));
            }
            if let Some(x) = extra
                && self.has_own_property(x, name.into())?
            {
                return Ok(DynRef::Object(x));
            }
            env = parent;
        }
        if self.global_lex.contains_key(name) {
            return Ok(DynRef::GlobalLex(name));
        }
        if self.has_global(name)? {
            return Ok(DynRef::Object(self.global));
        }
        Ok(DynRef::Unresolvable)
    }

    fn hidden_fallback(&self, name: Atom) -> Option<Value> {
        let s = self.atoms.string(name)?;
        if s.units().first() != Some(&u16::from(b'%')) {
            return None;
        }
        let f = self.frames.last()?;
        Some(match s.to_rust_string().as_str() {
            "%this" => f.this.get(),
            "%newtarget" => f.new_target.get(),
            "%callee" => f.callee.map_or(Value::Undefined, Value::Object),
            "%home" => f
                .callee
                .and_then(|c| match &self.heap.obj(c).kind {
                    ObjectKind::Function(cl) => cl.home,
                    _ => None,
                })
                .map_or(Value::Undefined, Value::Object),
            _ => Value::Undefined,
        })
    }

    fn get_dynamic(&mut self, name: Atom, typeof_: bool, strict: bool) -> JsResult<Value> {
        let r = self.resolve_dynamic(name)?;
        self.get_resolved(r, name, typeof_, strict)
    }

    /// `GetValue` of a resolved name.
    fn get_resolved(
        &mut self,
        found: DynRef,
        name: Atom,
        typeof_: bool,
        strict: bool,
    ) -> JsResult<Value> {
        match found {
            DynRef::Env(e, i) => {
                let v = self.heap.env(e).slots[i].get();
                if v.is_empty() {
                    let n = self.atoms.debug_name(name);
                    return self
                        .reference_error(&format!("Cannot access '{n}' before initialization"));
                }
                Ok(v)
            }
            DynRef::Object(o) if o == self.intrinsics.global => self.get(o, name.into()),
            DynRef::Object(o) => {
                // GetBindingValue of an object environment: the binding may be gone.
                if self.has_property(o, name.into())? {
                    self.get(o, name.into())
                } else if strict {
                    let n = self.atoms.debug_name(name);
                    self.reference_error(&format!("{n} is not defined"))
                } else {
                    Ok(Value::Undefined)
                }
            }
            DynRef::GlobalLex(n) => {
                let v = self.global_lex.get(n).map_or_default(|b| b.value.clone());
                if v.is_empty() {
                    let s = self.atoms.debug_name(name);
                    return self
                        .reference_error(&format!("Cannot access '{s}' before initialization"));
                }
                Ok(v)
            }
            DynRef::Unresolvable => {
                if let Some(v) = self.hidden_fallback(name) {
                    return Ok(v);
                }
                if typeof_ {
                    return Ok(Value::Undefined);
                }
                let n = self.atoms.debug_name(name);
                self.reference_error(&format!("{n} is not defined"))
            }
        }
    }

    fn get_dynamic_call(&mut self, name: Atom, strict: bool) -> JsResult<(Value, Value)> {
        let r = self.resolve_dynamic(name)?;
        let this = match r {
            DynRef::Object(o) if o != self.intrinsics.global && self.is_with_object(o) => {
                Value::Object(o)
            }
            _ => Value::Undefined,
        };
        Ok((self.get_resolved(r, name, false, strict)?, this))
    }

    fn is_with_object(&self, o: Gc) -> bool {
        let mut env = self.frames.last().and_then(|f| f.env);
        while let Some(e) = env {
            let en = self.heap.env(e);
            if en.with_object == Some(o) {
                return true;
            }
            env = en.parent;
        }
        false
    }

    fn set_dynamic(&mut self, name: Atom, v: Value, strict: bool, init: bool) -> JsResult<()> {
        match self.resolve_dynamic(name)? {
            DynRef::Env(e, i) => self.set_env_binding(e, i, name, v, strict, init),
            DynRef::Object(o) => {
                // SetMutableBinding of an object environment: the binding may be gone.
                if o != self.intrinsics.global && !self.has_property(o, name.into())? && strict {
                    let n = self.atoms.debug_name(name);
                    return self.reference_error(&format!("{n} is not defined"));
                }
                let ok = self.set(o, name.into(), v, &Value::Object(o))?;
                if !ok && strict {
                    return self.refuse_set(&Value::Object(o), name.into());
                }
                Ok(())
            }
            DynRef::GlobalLex(n) => self.set_global_lex_dynamic(n, v, strict, init),
            DynRef::Unresolvable => self.set_unresolvable(name, v, strict),
        }
    }

    /// Assigns (or with `init`, initializes) slot `i` of the environment `e`.
    fn set_env_binding(
        &mut self,
        e: Gc,
        i: usize,
        name: Atom,
        v: Value,
        strict: bool,
        init: bool,
    ) -> JsResult<()> {
        let (cur_empty, flags) = {
            let en = self.heap.env(e);
            (
                en.slots[i].is_empty(),
                en.consts().and_then(|c| c.get(i).copied()).unwrap_or(0),
            )
        };
        if !init {
            if cur_empty {
                let n = self.atoms.debug_name(name);
                return self.reference_error(&format!("Cannot access '{n}' before initialization"));
            }
            if flags & 1 != 0 {
                if flags & 2 == 0 && !strict {
                    return Ok(());
                }
                let n = self.atoms.debug_name(name);
                return self.type_error(&format!("Assignment to constant variable '{n}'"));
            }
        }
        self.heap.env_mut(e).slots[i] = Val::from(v);
        Ok(())
    }

    fn set_global_lex_dynamic(
        &mut self,
        n: Atom,
        v: Value,
        strict: bool,
        init: bool,
    ) -> JsResult<()> {
        if init {
            if let Some(b) = self.global_lex.get_mut(n) {
                b.value = v;
            }
            return Ok(());
        }
        self.set_global_binding(n, v, strict)
    }

    fn set_unresolvable(&mut self, name: Atom, v: Value, strict: bool) -> JsResult<()> {
        if strict {
            let n = self.atoms.debug_name(name);
            return self.reference_error(&format!("{n} is not defined"));
        }
        let g = self.intrinsics.global;
        self.set(g, name.into(), v, &Value::Object(g))?;
        Ok(())
    }

    fn delete_dynamic(&mut self, name: Atom) -> JsResult<bool> {
        match self.resolve_dynamic(name)? {
            DynRef::Env(..) | DynRef::GlobalLex(_) => Ok(false),
            DynRef::Object(o) => self.delete(o, name.into()),
            DynRef::Unresolvable => Ok(true),
        }
    }

    /// `EvalDeclarationInstantiation` for one name: checks it can be declared and, with
    /// `declare`, declares it.
    fn eval_declare_var(&mut self, name: Atom, function: bool, declare: bool) -> JsResult<()> {
        // Find the caller's variable environment.
        let mut env = self.frames.last().and_then(|f| f.env);
        while let Some(e) = env {
            let en = self.heap.env(e);
            if let Some(names) = en.names()
                && names.contains(&name)
                && !en.var_scope
            {
                // A lexical binding in between conflicts with the var.
                let flags = en
                    .consts()
                    .and_then(|c| {
                        names
                            .iter()
                            .position(|n| *n == name)
                            .and_then(|i| c.get(i).copied())
                    })
                    .unwrap_or(0);
                if flags & 2 != 0 {
                    let n = self.atoms.debug_name(name);
                    return self
                        .syntax_error(&format!("Identifier '{n}' has already been declared"));
                }
            }
            if en.var_scope {
                if !declare || en.names().is_some_and(|n| n.contains(&name)) {
                    return Ok(());
                }
                let extra = if let Some(x) = en.extra_vars {
                    x
                } else {
                    let x = self.heap.alloc(Object::new(None, ObjectKind::Ordinary));
                    self.heap.env_mut(e).extra_vars = Some(x);
                    x
                };
                if !self.has_own_property(extra, name.into())? {
                    self.define_value(
                        extra,
                        name.into(),
                        Value::Undefined,
                        WRITABLE | ENUMERABLE | CONFIGURABLE,
                    );
                }
                return Ok(());
            }
            env = en.parent;
        }
        // Global variable environment.
        if self.global_lex.contains_key(name) {
            let n = self.atoms.debug_name(name);
            return self.syntax_error(&format!("Identifier '{n}' has already been declared"));
        }
        let g = self.intrinsics.global;
        let existing = self.get_own_property(g, name.into())?;
        if function {
            // CanDeclareGlobalFunction: a non-configurable property must be a writable,
            // enumerable data property.
            if let Some(p) = &existing
                && p.configurable != Some(true)
                && !(p.value.is_some() && p.writable == Some(true) && p.enumerable == Some(true))
            {
                let n = self.atoms.debug_name(name);
                return self.type_error(&format!("Cannot declare global function '{n}'"));
            }
            if !declare {
                if existing.is_none() && !self.is_extensible(g)? {
                    let n = self.atoms.debug_name(name);
                    return self.type_error(&format!("Cannot declare global function '{n}'"));
                }
                return Ok(());
            }
            let shows_another = self.sandbox_of(g).is_some();
            if existing.is_none_or(|p| p.configurable == Some(true) && !shows_another) {
                self.declare_global(name, crate::shape::WEC)?;
            }
        } else if existing.is_none() {
            if !declare {
                // CanDeclareGlobalVar: a new global needs an extensible global object.
                if !self.is_extensible(g)? {
                    let n = self.atoms.debug_name(name);
                    return self.type_error(&format!("Cannot declare global variable '{n}'"));
                }
                return Ok(());
            }
            self.declare_global(name, crate::shape::WEC)?;
        }
        Ok(())
    }

    // ----- functions, classes, private names -----

    /// Creates a function object for `code` closing over `env`.
    pub(crate) fn make_closure(
        &mut self,
        code: Rc<FunctionCode>,
        env: Option<Gc>,
        home: Option<Gc>,
    ) -> Gc {
        self.make_closure_of(ClosureCode::instance(code), env, home)
    }

    /// Creates a function object with the code `code` closing over `env`.
    pub(crate) fn make_closure_of(
        &mut self,
        code: ClosureCode,
        env: Option<Gc>,
        home: Option<Gc>,
    ) -> Gc {
        use crate::ast::FunctionKind as K;
        let f = code.code();
        let i = &self.intrinsics;
        let proto = if f.is_async && f.is_generator {
            i.async_generator_function_prototype
        } else if f.is_generator {
            i.generator_function_prototype
        } else if f.is_async {
            i.async_function_prototype
        } else {
            i.function_prototype
        };
        let needs_prototype = f.is_generator || (f.kind == K::Normal && !f.is_async);
        let length = f.length;
        let name = f.name.clone();
        let g = self
            .heap
            .alloc_closure(Some(proto), Closure::of(code, env, home, self.realm));
        if self.in_native {
            self.scratch.push(Value::Object(g));
        }
        let name = self.const_string(&name);
        // Every closure gets the same properties (`length`, `name`, then a lazy `prototype`
        // for constructors): after the first, it gets the resulting shape and its slots in
        // one step instead of a shape transition per property.
        let known = self.closure_shapes[usize::from(needs_prototype)];
        if known != 0 && self.shapes.is_live(known - 1) {
            let length = Slot::Data(Val::from(Value::from(length)));
            let name = Slot::Data(Val::string(name));
            let slots = [length, name, Slot::LazyPrototype];
            let n = if needs_prototype { 3 } else { 2 };
            self.heap.set_shaped_slots(g, &slots[..n], known - 1);
            return g;
        }
        self.define_value(g, names::LENGTH.into(), Value::from(length), CONFIGURABLE);
        self.define_value(g, names::NAME.into(), Value::String(name), CONFIGURABLE);
        if needs_prototype {
            // The prototype object is made on first access (most functions are never
            // constructors).
            self.heap.put_named(
                g,
                &mut self.shapes,
                names::PROTOTYPE,
                Slot::LazyPrototype,
                WRITABLE,
            );
        }
        if let Some(shape) = self.heap.obj(g).shape() {
            self.closure_shapes[usize::from(needs_prototype)] = shape + 1;
        }
        g
    }

    /// Creates the `prototype` object of function `f` whose `prototype` property is still a
    /// [`Slot::LazyPrototype`], stores it in the property and returns it.
    pub(crate) fn materialize_prototype(&mut self, f: Gc) -> Value {
        if let Some(realm) = self.own_function_realm(f)
            && realm != self.realm
        {
            return self.with_realm(Realm(realm), |rt| rt.materialize_prototype(f));
        }
        let (is_gen, is_async) = match &self.heap.obj(f).kind {
            ObjectKind::Function(c) => (c.code().is_generator, c.code().is_async),
            _ => (false, false),
        };
        let pp = if is_gen {
            if is_async {
                self.intrinsics.async_generator_prototype
            } else {
                self.intrinsics.generator_prototype
            }
        } else {
            self.intrinsics.object_prototype
        };
        let p = self.heap.alloc(Object::new(Some(pp), ObjectKind::Ordinary));
        if !is_gen {
            self.define_value(
                p,
                names::CONSTRUCTOR.into(),
                Value::Object(f),
                WRITABLE | CONFIGURABLE,
            );
        }
        let o = self.heap.obj_mut(f);
        o.replace_named(
            &self.shapes,
            names::PROTOTYPE,
            Slot::Data(Val::from(Value::Object(p))),
        );
        Value::Object(p)
    }

    /// Creates the value of a lazy slot (a function's `prototype`, a builtin method, `Intl`)
    /// of `holder`'s own property `key`, stores it and returns it.
    pub(crate) fn materialize_slot(&mut self, holder: Gc, key: PropertyKey) -> Value {
        let PropertyKey::Atom(atom) = key else {
            return Value::Undefined;
        };
        let slot = self
            .heap
            .obj(holder)
            .get_named(&self.shapes, atom)
            .map(|(_, p)| p.slot);
        match slot {
            Some(Slot::LazyBuiltin(index)) => {
                let Some(entry) = self.lazy_builtins.get(index) else {
                    return Value::Undefined;
                };
                // The function's name is its key (`define_method` interned it).
                let name = if self.atoms.is_symbol(atom) {
                    let description = self.atoms.description(atom);
                    let text = description.map_or_default(crate::string::ConstStr::to_rust_string);
                    format!("[{text}]")
                } else {
                    self.atoms
                        .string(atom)
                        .map_or_default(crate::string::ConstStr::to_rust_string)
                };
                // Made in the realm that owns the holder, whichever realm touches it.
                let fun = match entry.f {
                    super::LazyFn::Builtin(f) => self.with_realm(Realm(entry.realm), |rt| {
                        rt.native_fn(&name, entry.length, f, false)
                    }),
                    super::LazyFn::Host(id) => self.with_realm(Realm(entry.realm), |rt| {
                        rt.native_fn_with(
                            &name,
                            entry.length,
                            NativeImpl::Id(id),
                            false,
                            Vec::new(),
                        )
                    }),
                };
                let o = self.heap.obj_mut(holder);
                o.replace_named(&self.shapes, atom, Slot::Data(Val::object(fun)));
                Value::Object(fun)
            }
            // On a global object it is a global created on first access (in that realm).
            Some(Slot::LazyPrototype) => match self.realm_of_global(holder) {
                Some(realm) => self.with_realm(Realm(realm), |rt| {
                    crate::builtins::materialize_global(rt, atom)
                }),
                None => self.materialize_prototype(holder),
            },
            Some(Slot::Data(value)) => value.into_value(),
            _ => Value::Undefined,
        }
    }

    /// Materializes a lazy slot before its property is read as a descriptor.
    pub(crate) fn force_lazy_prototype(&mut self, g: Gc, key: PropertyKey) {
        // Cheap checks first: this runs before every descriptor read.
        if let PropertyKey::Atom(a) = key
            && let Some(realm) = self.realm_of_global(g)
            && let Some((_, p)) = self.heap.obj(g).get_named(&self.shapes, a)
            && matches!(p.slot, Slot::LazyPrototype)
        {
            self.with_realm(Realm(realm), |rt| {
                crate::builtins::materialize_global(rt, a)
            });
            return;
        }
        if key != PropertyKey::Atom(names::PROTOTYPE) {
            return;
        }
        let o = self.heap.obj(g);
        if matches!(o.kind, ObjectKind::Function(_))
            && let Some((_, p)) = o.get_named(&self.shapes, names::PROTOTYPE)
            && matches!(p.slot, Slot::LazyPrototype)
        {
            self.materialize_prototype(g);
        }
    }

    pub(crate) fn set_function_name(&mut self, f: Gc, key: PropertyKey, prefix: &str) {
        if prefix.is_empty()
            && let PropertyKey::Atom(a) = key
            && !self.atoms.is_symbol(a)
        {
            // A plain name is its atom's string.
            let s = self.atom_string(a);
            self.define_value(f, names::NAME.into(), Value::String(s), CONFIGURABLE);
            return;
        }
        let base = match key {
            PropertyKey::Atom(a) if self.atoms.is_symbol(a) => match self.atoms.description(a) {
                Some(d) => {
                    let s = d.to_rust_string();
                    if !self.heap.obj(f).has_private() && s.starts_with('#') {
                        s
                    } else {
                        format!("[{s}]")
                    }
                }
                None => String::new(),
            },
            k => self.key_name(k),
        };
        let name = if prefix.is_empty() {
            base
        } else {
            format!("{prefix} {base}")
        };
        let string_value = Value::string_in(&name, &mut self.heap);
        self.define_value(f, names::NAME.into(), string_value, CONFIGURABLE);
    }

    fn define_method_op(
        &mut self,
        o: &Value,
        k: &Value,
        f: &Value,
        kind: u8,
        enumerable: bool,
    ) -> JsResult<()> {
        let (Value::Object(og), Value::Object(fg)) = (o, f) else {
            return Ok(());
        };
        let key = self.to_property_key(k)?;
        if let ObjectKind::Function(c) = &mut self.heap.obj_mut(*fg).kind {
            c.home = Some(*og);
        }
        let prefix = match kind {
            1 => "get",
            2 => "set",
            _ => "",
        };
        self.set_function_name(*fg, key, prefix);
        let e = if enumerable { ENUMERABLE } else { 0 };
        let desc = match kind {
            1 => PropDesc {
                get: Some(f.clone()),
                enumerable: Some(enumerable),
                configurable: Some(true),
                ..PropDesc::default()
            },
            2 => PropDesc {
                set: Some(f.clone()),
                enumerable: Some(enumerable),
                configurable: Some(true),
                ..PropDesc::default()
            },
            _ => PropDesc::data(f.clone(), WRITABLE | CONFIGURABLE | e),
        };
        self.define_property_or_throw(*og, key, desc)
    }

    fn copy_data_properties(&mut self, dst: Gc, src: &Value, excluded: &[Value]) -> JsResult<()> {
        if src.is_nullish() {
            return Ok(());
        }
        let from = self.to_object(src)?;
        // Excluded keys are primitives (numbers stay numbers after `ToPropertyKey`).
        let mut excluded_keys = Vec::with_capacity(excluded.len());
        for e in excluded {
            excluded_keys.push(self.to_property_key(e)?);
        }
        let keys = self.own_property_keys(from)?;
        for k in keys {
            if excluded_keys.contains(&k) {
                continue;
            }
            if let Some(d) = self.get_own_property(from, k)?
                && d.enumerable == Some(true)
            {
                let v = self.get(from, k)?;
                self.create_data_property(dst, k, v)?;
            }
        }
        Ok(())
    }

    fn super_get(&mut self, base: &Value, this: &Value, key: &Value) -> JsResult<Value> {
        let Value::Object(p) = base else {
            return self.type_error("cannot read properties of null (super)");
        };
        let p = *p;
        let k = self.to_property_key(key)?;
        self.get_with_receiver(p, k, this)
    }

    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    fn super_set(
        &mut self,
        base: &Value,
        this: &Value,
        key: &Value,
        v: Value,
        strict: bool,
    ) -> JsResult<()> {
        let Value::Object(p) = base else {
            return self.type_error("cannot set properties of null (super)");
        };
        let p = *p;
        let k = self.to_property_key(key)?;
        if !self.set(p, k, v, this)? && strict {
            return self.refuse_set(this, k);
        }
        Ok(())
    }

    /// The `private_slots` / `private_adds` entry for `shape` and private name `name`.
    const fn private_cache_index(shape: u32, name: Atom) -> usize {
        (shape ^ name.0.wrapping_mul(0x9E37_79B9).rotate_left(5)) as usize
            % super::PRIVATE_CACHE_SIZE
    }

    /// Object `o`'s private element `n` (a private name): its object, name, slot index (when
    /// its properties are shaped) and property.
    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    fn private_lookup(
        &mut self,
        o: &Value,
        n: &Value,
    ) -> JsResult<(Gc, Atom, Option<u32>, OwnProperty)> {
        let Value::Object(g) = o else {
            return self.type_error("cannot read private member from a non-object");
        };
        let Value::Symbol(a) = n else {
            return self.type_error("invalid private name");
        };
        let (g, a) = (*g, *a);
        let obj = self.heap.obj(g);
        let shape = obj.shape();
        if let Some(shape) = shape {
            let e = self.private_slots[Self::private_cache_index(shape, a)];
            if e[0] == shape + 1
                && e[1] == a.0
                && let Some(slot) = obj.slot_at(e[2])
            {
                #[allow(clippy::cast_possible_truncation)] // Stored from an `Attrs`.
                let attrs = e[3] as u8;
                return Ok((g, a, Some(e[2]), OwnProperty { slot, attrs }));
            }
        }
        if let Some((i, p)) = obj.get_private(&self.shapes, a) {
            if let Some(shape) = shape {
                self.private_slots[Self::private_cache_index(shape, a)] =
                    [shape + 1, a.0, i, u32::from(p.attrs)];
            }
            Ok((g, a, shape.map(|_| i), p))
        } else {
            let d = self.atoms.debug_name(a);
            self.type_error(&format!(
                "cannot access private member {d} on an object whose class did not declare it"
            ))
        }
    }

    /// The slot index of private element `n` of object `o` from the lookup cache, with its
    /// attributes, when `o`'s properties are shaped and the cache knows its shape.
    #[inline]
    fn private_cached(&self, object: &Val, name: &Val) -> Option<(Gc, u32, u32)> {
        let (g, name) = (object.as_object()?, name.as_symbol()?);
        let shape = self.heap.obj(g).shape()?;
        let entry = self.private_slots[Self::private_cache_index(shape, name)];
        (entry[0] == shape + 1 && entry[1] == name.0).then_some((g, entry[2], entry[3]))
    }

    /// A cached private data element's value (a field or a method), without conversions.
    #[inline]
    fn private_data(&self, o: &Val, n: &Val) -> Option<Val> {
        let (g, i, attrs) = self.private_cached(o, n)?;
        if attrs & u32::from(ACCESSOR) != 0 {
            return None;
        }
        self.heap.obj(g).data_at(i)
    }

    /// Writes a cached private field; false when the cache does not know it as one.
    #[inline]
    fn private_store(&mut self, object: &Val, name: &Val, value: &Val) -> bool {
        let Some((g, slot, attrs)) = self.private_cached(object, name) else {
            return false;
        };
        if attrs & u32::from(ACCESSOR | WRITABLE) != u32::from(WRITABLE) {
            return false;
        }
        self.heap
            .obj_mut_storing(g, value)
            .set_slot_at(slot, value.clone());
        true
    }

    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    fn private_get(&mut self, o: &Value, n: &Value) -> JsResult<Value> {
        let (_, _, _, p) = self.private_lookup(o, n)?;
        match p.slot {
            Slot::Accessor { get: Some(f), .. } => self.call(&Value::Object(f), o, &[]),
            Slot::Accessor { get: None, .. } => self.type_error("private accessor has no getter"),
            slot => Ok(slot.value()),
        }
    }

    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    fn private_set(&mut self, o: &Value, n: &Value, v: Value) -> JsResult<()> {
        let (g, a, i, p) = self.private_lookup(o, n)?;
        match p.slot {
            Slot::Accessor { set: Some(f), .. } => {
                self.call(&Value::Object(f), o, &[v]).map(|_| ())
            }
            Slot::Accessor { set: None, .. } => self.type_error("private accessor has no setter"),
            _ if p.attrs & WRITABLE == 0 => self.type_error("private method is not writable"),
            _ => {
                let v = Val::from(v);
                let obj = self.heap.obj_mut_storing(g, &v);
                match i {
                    Some(i) => obj.set_slot_at(i, v),
                    None => obj.replace_named(&self.shapes, a, Slot::Data(v)),
                }
                Ok(())
            }
        }
    }

    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    fn private_define(&mut self, o: &Value, n: &Value, e: PrivateElement) -> JsResult<()> {
        let Value::Object(g) = o else {
            return self.type_error("cannot define private member on a non-object");
        };
        let Value::Symbol(a) = n else {
            return self.type_error("invalid private name");
        };
        let (g, a) = (*g, *a);
        // A field added to a shaped object with a shape seen before: the cached transition
        // (which also shows the object lacks the name).
        // Prototypes take the slow path, which starts a new prototype epoch.
        if let PrivateElement::Field(v) = &e
            && !self.heap.obj(g).is_proto()
            && let Some(shape) = self.heap.obj(g).shape()
        {
            let at = Self::private_cache_index(shape, a);
            let c = self.private_adds[at];
            if c[0] == shape + 1 && c[1] == a.0 && self.shapes.is_live(c[2]) {
                if self.heap.obj(g).slots_full() {
                    self.heap.reserve_slots(g, 1);
                }
                let v = Val::from(v);
                let obj = self.heap.obj_mut_storing(g, &v);
                obj.set_has_private();
                obj.push_slot(c[2], v);
                return Ok(());
            }
        }
        if self.heap.obj(g).get_private(&self.shapes, a).is_some() {
            return self.type_error("cannot initialize private member twice on the same object");
        }
        let field = matches!(e, PrivateElement::Field(_));
        let before = self.heap.obj(g).shape();
        self.put_private(g, a, e);
        if field && let (Some(from), Some(to)) = (before, self.heap.obj(g).shape()) {
            self.private_adds[Self::private_cache_index(from, a)] = [from + 1, a.0, to, 0];
        }
        Ok(())
    }

    /// Adds (or replaces) private element `name` of object `g` as a named property with the
    /// `PRIVATE` attribute, whether or not the object is extensible.
    fn put_private(&mut self, g: Gc, name: Atom, e: PrivateElement) {
        let (slot, attrs) = match e {
            PrivateElement::Field(v) => (Slot::Data(Val::from(v)), PRIVATE | WRITABLE),
            PrivateElement::Method(m) => (Slot::Data(Val::object(m)), PRIVATE),
            PrivateElement::Accessor { get, set } => {
                (Slot::Accessor { get, set }, PRIVATE | ACCESSOR)
            }
        };
        self.heap.obj_mut(g).set_has_private();
        self.heap.put_named(g, &mut self.shapes, name, slot, attrs);
    }

    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    fn add_private_method(&mut self, c: &Value, n: &Value, f: &Value, kind: u8, is_static: bool) {
        let (Value::Object(cg), Value::Symbol(a), Value::Object(fg)) = (c, n, f) else {
            return;
        };
        let d = self
            .atoms
            .description(*a)
            .cloned()
            .unwrap_or_else(ConstStr::empty);
        let prefix = match kind {
            1 => "get ",
            2 => "set ",
            _ => "",
        };
        let name = format!("{prefix}{d}");
        let name = Value::string_in(&name, &mut self.heap);
        self.define_value(*fg, names::NAME.into(), name, CONFIGURABLE);
        if is_static {
            // Static private methods and accessors go straight onto the constructor; a getter
            // and a setter with the same name merge into one accessor.
            let existing = self
                .heap
                .obj(*cg)
                .get_private(&self.shapes, *a)
                .map(|(_, p)| p.slot);
            let e = match (kind, existing) {
                (0, _) => PrivateElement::Method(*fg),
                (1, Some(Slot::Accessor { set, .. })) => PrivateElement::Accessor {
                    get: Some(*fg),
                    set,
                },
                (1, _) => PrivateElement::Accessor {
                    get: Some(*fg),
                    set: None,
                },
                (_, Some(Slot::Accessor { get, .. })) => PrivateElement::Accessor {
                    get,
                    set: Some(*fg),
                },
                _ => PrivateElement::Accessor {
                    get: None,
                    set: Some(*fg),
                },
            };
            self.put_private(*cg, *a, e);
            return;
        }
        let list = match &mut self.heap.obj_mut(*cg).kind {
            ObjectKind::Function(cl) => &mut cl.class_mut().private_methods,
            _ => return,
        };
        let existing = list.iter().position(|(x, _)| x == a);
        match (kind, existing) {
            (0, _) => list.push((*a, PrivateElement::Method(*fg))),
            (_, Some(i)) => {
                if let PrivateElement::Accessor { get, set } = &mut list[i].1 {
                    if kind == 1 {
                        *get = Some(*fg);
                    } else {
                        *set = Some(*fg);
                    }
                }
            }
            (1, None) => list.push((
                *a,
                PrivateElement::Accessor {
                    get: Some(*fg),
                    set: None,
                },
            )),
            (_, None) => list.push((
                *a,
                PrivateElement::Accessor {
                    get: None,
                    set: Some(*fg),
                },
            )),
        }
    }

    /// `InitializeInstanceElements`.
    pub(crate) fn init_instance(&mut self, o: Gc, ctor: Gc) -> JsResult<()> {
        let (methods, fields) = match &self.heap.obj(ctor).kind {
            ObjectKind::Function(c) => match &c.class {
                Some(e) => (e.private_methods.clone(), e.fields.clone()),
                None => return Ok(()),
            },
            _ => return Ok(()),
        };
        for (n, e) in methods {
            self.private_define(&Value::Object(o), &Value::Symbol(n), e)?;
        }
        for f in fields {
            let v = match f.init {
                Some(init) => self.call(&Value::Object(init), &Value::Object(o), &[])?,
                None => Value::Undefined,
            };
            if f.private {
                self.private_define(&Value::Object(o), &f.key, PrivateElement::Field(v))?;
            } else {
                let k = self.to_property_key(&f.key)?;
                self.create_data_property_or_throw(o, k, v)?;
            }
        }
        Ok(())
    }

    fn create_class(
        &mut self,
        desc: &crate::bytecode::ClassDesc,
        constructor: Rc<FunctionCode>,
        heritage: Option<Value>,
        env: Option<Gc>,
    ) -> JsResult<(Gc, Gc)> {
        let (proto_parent, ctor_parent) = match heritage {
            None => (
                Some(self.intrinsics.object_prototype),
                self.intrinsics.function_prototype,
            ),
            Some(Value::Null) => (None, self.intrinsics.function_prototype),
            Some(h) => {
                let hg = match h {
                    Value::Object(hg) if self.is_constructor(&h) => hg,
                    _ => return self.throw_not_extendable(&h),
                };
                let pp = self.get(hg, names::PROTOTYPE.into())?;
                let pp = match pp {
                    Value::Object(p) => Some(p),
                    Value::Null => None,
                    _ => {
                        return self.type_error(
                            "Class extends value does not have valid prototype property",
                        );
                    }
                };
                (pp, hg)
            }
        };
        let proto = self
            .heap
            .alloc(Object::new(proto_parent, ObjectKind::Ordinary));
        let code = constructor;
        let length = code.length;
        let mut closure = Closure::new(code, env, Some(proto), self.realm);
        closure.is_class_constructor = true;
        let ctor = self.heap.alloc_closure(Some(ctor_parent), closure);
        if self.in_native {
            self.scratch.push(Value::Object(ctor));
            self.scratch.push(Value::Object(proto));
        }
        self.define_value(
            ctor,
            names::LENGTH.into(),
            Value::from(length),
            CONFIGURABLE,
        );
        let name = self.const_string(&desc.name);
        self.define_value(ctor, names::NAME.into(), Value::String(name), CONFIGURABLE);
        self.define_value(ctor, names::PROTOTYPE.into(), Value::Object(proto), 0);
        self.define_value(
            proto,
            names::CONSTRUCTOR.into(),
            Value::Object(ctor),
            WRITABLE | CONFIGURABLE,
        );
        Ok((ctor, proto))
    }

    #[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
    fn super_call_op(&mut self, active: &Value, nt: &Value, args: &[Value]) -> JsResult<Value> {
        let Value::Object(f) = active else {
            return self.syntax_error("'super' keyword unexpected here");
        };
        let parent = self.get_prototype_of(*f)?;
        let pv = parent.map_or(Value::Null, Value::Object);
        if !self.is_constructor(&pv) {
            return self.type_error("Super constructor is not a constructor");
        }
        self.construct(&pv, args, Some(nt))
    }

    #[allow(clippy::unnecessary_wraps)] // Mirrors the fallible spec operation.
    fn template_object(&mut self, t: &crate::bytecode::TemplateStrings) -> JsResult<Gc> {
        let cooked: Vec<Value> = t
            .cooked
            .iter()
            .map(|c| {
                c.as_ref().map_or(Value::Undefined, |s| {
                    Value::String(JsStr::from_units(s, &mut self.heap))
                })
            })
            .collect();
        let raw: Vec<Value> = t
            .raw
            .iter()
            .map(|s| Value::String(JsStr::from_units(s, &mut self.heap)))
            .collect();
        let raw_arr = self.new_array_internal(raw);
        let arr = self.new_array_internal(cooked);
        self.freeze_array(raw_arr);
        self.define_value(arr, names::RAW.into(), Value::Object(raw_arr), 0);
        self.freeze_array(arr);
        Ok(arr)
    }

    fn freeze_array(&mut self, g: Gc) {
        let o = self.heap.obj_mut(g);
        o.ensure_sparse();
        if let Some(m) = o.elements.sparse_mut() {
            for (_, a) in m.values_mut() {
                *a = ENUMERABLE;
            }
        }
        if let ObjectKind::Array {
            length_writable, ..
        } = &mut o.kind
        {
            *length_writable = false;
        }
        o.set_extensible(false);
    }

    fn create_arguments(&mut self, mapped: bool) -> Gc {
        let fi = self.frames.len() - 1;
        let args: Vec<Value> = self.frame_args(fi).iter().map(Val::get).collect();
        let f = &self.frames[fi];
        let env = f.env;
        let callee = f.callee;
        let param_names: Box<[Atom]> = f.code.param_names().into();
        let len = u32::try_from(args.len()).unwrap_or(u32::MAX);
        let mut map = Vec::new();
        let mapped_env = if mapped {
            if let Some(e) = env {
                let names = self.heap.env(e).names().cloned();
                for i in 0..args.len().min(param_names.len()) {
                    let n = param_names[i];
                    // Only the last parameter with a given name is mapped.
                    let last = param_names.iter().rposition(|x| *x == n) == Some(i);
                    let slot = if last {
                        names
                            .as_ref()
                            .and_then(|ns| ns.iter().position(|x| *x == n))
                    } else {
                        None
                    };
                    map.push(slot.and_then(|s| u32::try_from(s).ok()));
                }
            }
            env
        } else {
            None
        };
        let p = self.intrinsics.object_prototype;
        let mut o = Object::new(
            Some(p),
            ObjectKind::Arguments {
                env: mapped_env,
                map: Box::new(map),
            },
        );
        o.elements = crate::object::Elements::from_values(args);
        let g = self.heap.alloc(o);
        self.define_value(
            g,
            names::LENGTH.into(),
            Value::from(len),
            WRITABLE | CONFIGURABLE,
        );
        let values = self.intrinsics.array_values;
        self.define_value(
            g,
            symbols::ITERATOR.into(),
            Value::Object(values),
            WRITABLE | CONFIGURABLE,
        );
        if mapped {
            if let Some(c) = callee {
                self.define_value(
                    g,
                    names::CALLEE.into(),
                    Value::Object(c),
                    WRITABLE | CONFIGURABLE,
                );
            }
        } else {
            let thrower = self.intrinsics.throw_type_error;
            self.define_accessor(g, names::CALLEE.into(), Some(thrower), Some(thrower), 0);
        }
        g
    }

    /// Whether `object`, or one that it inherits from, can have enumerable properties. (Most
    /// inherit from `Object.prototype` and the like alone, which have none.)
    fn may_enumerate_from(&self, object: Gc) -> bool {
        let mut at = Some(object);
        while let Some(object) = at {
            let o = self.heap.obj(object);
            if !ic_kind_ok_to_set(&o.kind) || o.has_enumerable(&self.shapes) {
                return true;
            }
            at = o.proto;
        }
        false
    }

    fn for_in_next(&mut self, it: Gc) -> JsResult<Option<Value>> {
        loop {
            let (object, loaded) = match &self.heap.obj(it).kind {
                ObjectKind::ForIn(d) => (d.object, d.loaded),
                _ => return Ok(None),
            };
            let Some(obj) = object else {
                // Done: the key lists go now rather than when the iterator is collected.
                if let ObjectKind::ForIn(d) = &mut self.heap.obj_mut(it).kind
                    && (d.pending.capacity() != 0 || !d.visited.is_empty())
                {
                    d.pending = Vec::new();
                    d.visited = std::collections::BTreeSet::new();
                }
                return Ok(None);
            };
            if !loaded {
                if !self.may_enumerate_from(obj) {
                    if let ObjectKind::ForIn(d) = &mut self.heap.obj_mut(it).kind {
                        d.object = None;
                    }
                    continue;
                }
                let mut keys = self.own_property_keys(obj)?;
                keys.retain(|k| !self.key_is_symbol(*k));
                // The keys to come, and each again among those seen.
                crate::heap::external::note(3 * keys.len() * size_of::<PropertyKey>());
                let o = self.heap.obj(obj);
                let shape = (ic_kind_ok(&o.kind) && !has_own_length(&o.kind, names::LENGTH))
                    .then(|| o.enumerable_shape(&self.shapes))
                    .flatten();
                if let ObjectKind::ForIn(d) = &mut self.heap.obj_mut(it).kind {
                    let d: &mut ForInData = d;
                    d.visited.extend(std::mem::replace(&mut d.pending, keys));
                    d.at = 0;
                    d.shape = shape;
                    d.loaded = true;
                }
            }
            let ObjectKind::ForIn(d) = &mut self.heap.obj_mut(it).kind else {
                return Ok(None);
            };
            let Some(&k) = d.pending.get(d.at) else {
                let proto = self.get_prototype_of(obj)?;
                if let ObjectKind::ForIn(d) = &mut self.heap.obj_mut(it).kind {
                    d.object = proto;
                    d.loaded = false;
                }
                continue;
            };
            d.at += 1;
            if !d.visited.is_empty() && d.visited.contains(&k) {
                continue;
            }
            let shape = d.shape;
            if matches!(k, PropertyKey::Atom(_))
                && shape.is_some_and(|shape| self.heap.obj(obj).is_shaped(shape))
            {
                return Ok(Some(self.key_to_value(k)));
            }
            // Ordinary storage answers enumerability without building a descriptor.
            let o = self.heap.obj(obj);
            let enumerable = if ic_kind_ok(&o.kind)
                && !(k == PropertyKey::Atom(names::LENGTH)
                    && matches!(o.kind, ObjectKind::Array { .. }))
            {
                o.get_own(&self.shapes, k)
                    .map(|p| p.attrs & ENUMERABLE != 0)
            } else {
                self.get_own_property(obj, k)?
                    .map(|d| d.enumerable == Some(true))
            };
            if enumerable == Some(true) {
                return Ok(Some(self.key_to_value(k)));
            }
        }
    }

    // ----- iteration -----

    /// `GetIterator(obj, sync)`: returns (iterator, next method).
    ///
    /// # Errors
    ///
    /// * The value is not iterable.
    pub fn get_iterator(&mut self, o: &Value) -> JsResult<(Value, Value)> {
        if let Some(r) = self.plain_array_iterator(o) {
            return Ok(r);
        }
        if o.is_nullish() {
            return self.throw_not_iterable(o);
        }
        let Some(m) = self.get_method(o, symbols::ITERATOR.into())? else {
            return self.throw_not_iterable(o);
        };
        let it = self.call(&m, o, &[])?;
        if !it.is_object() {
            return self.type_error("Result of the Symbol.iterator method is not an object");
        }
        let next = self.get_v(&it, names::NEXT.into())?;
        Ok((it, next))
    }

    /// `GetIterator` of an array whose iteration nobody changed: `Array.prototype[@@iterator]`
    /// is still `Array.prototype.values`, the array has no own `@@iterator`, and the array
    /// iterators' `next` is the built-in one. The iterator is made directly, without calling
    /// the method or looking `next` up generically.
    fn plain_array_iterator(&mut self, o: &Value) -> Option<(Value, Value)> {
        let Value::Object(g) = o else {
            return None;
        };
        let ap = self.intrinsics.array_prototype;
        let arr = self.heap.obj(*g);
        if !matches!(arr.kind, ObjectKind::Array { .. })
            || arr.proto != Some(ap)
            || arr.get_named(&self.shapes, symbols::ITERATOR).is_some()
        {
            return None;
        }
        let data = |obj: &Object, key: Atom| match obj.get_named(&self.shapes, key) {
            Some((_, p)) => match p.slot {
                Slot::Data(v) => v.get().as_object(),
                _ => None,
            },
            None => None,
        };
        if data(self.heap.obj(ap), symbols::ITERATOR) != Some(self.intrinsics.array_values) {
            return None;
        }
        let aip = self.heap.obj(self.intrinsics.array_iterator_prototype);
        let next = self.intrinsics.array_iterator_next;
        if data(aip, names::NEXT) != Some(next) {
            return None;
        }
        let it = crate::builtins::create_array_iterator(self, *g, IterKind::Values);
        Some((it, Value::Object(next)))
    }

    pub(crate) fn get_async_iterator(&mut self, o: &Value) -> JsResult<(Value, Value)> {
        if let Some(m) = self.get_method(o, symbols::ASYNC_ITERATOR.into())? {
            let it = self.call(&m, o, &[])?;
            if !it.is_object() {
                return self
                    .type_error("Result of the Symbol.asyncIterator method is not an object");
            }
            let next = self.get_v(&it, names::NEXT.into())?;
            return Ok((it, next));
        }
        let (sync, next) = self.get_iterator(o)?;
        let p = self.intrinsics.async_from_sync_iterator_prototype;
        let g = self.new_object_with(
            Some(p),
            ObjectKind::AsyncFromSyncIterator(Box::new((sync, next))),
        );
        let n = self.get(g, names::NEXT.into())?;
        Ok((Value::Object(g), n))
    }

    /// `IteratorStepValue`: `None` when done.
    ///
    /// # Errors
    ///
    /// * `next` throws or returns a non-object.
    pub fn iterator_step_value(&mut self, it: &Value, next: &Value) -> JsResult<Option<Value>> {
        self.native_tick()?;
        // Fast path: an unmodified array iterator.
        if let Value::Object(ig) = it
            && next.as_object() == Some(self.intrinsics.array_iterator_next)
            && let ObjectKind::ArrayIterator {
                target: Some(t),
                index,
                kind: IterKind::Values,
            } = &self.heap.obj(*ig).kind
        {
            let (t, index) = (*t, *index);
            let o = self.heap.obj(t);
            if let ObjectKind::Array { length, .. } = &o.kind
                && let Some(d) = o.dense()
            {
                if index >= *length {
                    if let ObjectKind::ArrayIterator { target, .. } =
                        &mut self.heap.obj_mut(*ig).kind
                    {
                        *target = None;
                    }
                    return Ok(None);
                }
                if let Some(v) = d.get(index as usize)
                    && !v.is_empty()
                {
                    let v = v.into_value();
                    if let ObjectKind::ArrayIterator { index, .. } =
                        &mut self.heap.obj_mut(*ig).kind
                    {
                        *index += 1;
                    }
                    return Ok(Some(v));
                }
            }
        }
        self.iterator_step_slow(it, next)
    }

    fn iterator_step_slow(&mut self, it: &Value, next: &Value) -> JsResult<Option<Value>> {
        // An unmodified iterator over a typed array: no result objects.
        if let Value::Object(ig) = it
            && next.as_object() == Some(self.intrinsics.array_iterator_next)
            && let ObjectKind::ArrayIterator {
                target: Some(t),
                index,
                kind: IterKind::Values,
            } = self.heap.obj(*ig).kind
            && let Some(len) = self.ta_length(t)
        {
            let more = (index as usize) < len;
            if let ObjectKind::ArrayIterator { target, index, .. } =
                &mut self.heap.obj_mut(*ig).kind
            {
                if more {
                    *index += 1;
                } else {
                    *target = None;
                }
            }
            return Ok(more.then(|| self.ta_get(t, index as usize)));
        }
        // And one over a list.
        if let Value::Object(ig) = it
            && next.as_object() == Some(self.intrinsics.array_iterator_next)
            && let ObjectKind::ArrayIterator {
                target: Some(t),
                index,
                kind: IterKind::Values,
            } = self.heap.obj(*ig).kind
            && let Some(items) = self.list_items(t)
        {
            let item = items.get(index as usize).cloned();
            if let ObjectKind::ArrayIterator { target, index, .. } =
                &mut self.heap.obj_mut(*ig).kind
            {
                if item.is_some() {
                    *index += 1;
                } else {
                    *target = None;
                }
            }
            return Ok(item);
        }
        // The call may run script, so every value the callers hold is rooted, and this is a
        // place to collect: a built-in `next` has none of its own.
        if self.gc_due() {
            self.collect_between_steps()?;
        }
        let (pins, scratch) = (self.heap.pins.len(), self.scratch.len());
        let r = self.call(next, it, &[])?;
        let Value::Object(g) = r else {
            return self.type_error("iterator result is not an object");
        };
        let value = if self.get(g, names::DONE.into())?.truthy(&self.heap) {
            None
        } else {
            Some(self.get(g, names::VALUE.into())?)
        };
        // Of what the step made, the caller holds the value only: a loop over many steps
        // does not keep the others' result objects.
        self.heap.pins.truncate(pins);
        self.scratch.truncate(scratch);
        if let Some(cell) = value.as_ref().and_then(Value::as_cell) {
            self.heap.pin(cell);
        }
        Ok(value)
    }

    /// A collection between the steps of a native loop over an iterator. The loop's own list
    /// may be most of the heap, and each collection reads it again, so they wait for as much
    /// garbage as half of what lives, or for the bound.
    #[cold]
    fn collect_between_steps(&mut self) -> JsResult<()> {
        if self.heap.allocated_since_gc() > self.heap.bytes / 2
            || self.check_heap_room(1 << 20).is_err()
        {
            self.maybe_gc()?;
            // Cells made since the last collection do not make one due by themselves.
            self.make_room(1 << 20);
        }
        Ok(())
    }

    /// The values left in an iterator.
    ///
    /// # Errors
    ///
    /// * As for [`Self::iterator_step_value`].
    pub(crate) fn list_from_iterator(&mut self, it: &Value, next: &Value) -> JsResult<Vec<Value>> {
        let mut out = Vec::new();
        while let Some(v) = self.iterator_step_value(it, next)? {
            if out.len() == out.capacity() {
                self.check_heap_room(2 * out.capacity() * size_of::<Value>())?;
            }
            out.push(v);
        }
        Ok(out)
    }

    /// `IteratorClose` for a normal completion.
    ///
    /// # Errors
    ///
    /// * `return` throws or returns a non-object.
    pub fn iterator_close(&mut self, it: &Value) -> JsResult<()> {
        let m = self.get_method(it, names::RETURN.into())?;
        if let Some(m) = m {
            let r = self.call(&m, it, &[])?;
            if !r.is_object() {
                return self.type_error("iterator result is not an object");
            }
        }
        Ok(())
    }
}

/// A bitwise or shift operator on two numbers.
#[inline]
fn int_bin(op: BinOp, x: f64, y: f64) -> f64 {
    let (x, y) = (crate::number::to_int32(x), crate::number::to_int32(y));
    #[allow(clippy::cast_sign_loss)] // Shift counts are masked to 0..31.
    let shift = (y as u32) & 31;
    match op {
        BinOp::BitAnd => f64::from(x & y),
        BinOp::BitOr => f64::from(x | y),
        BinOp::BitXor => f64::from(x ^ y),
        BinOp::Shl => f64::from(x.wrapping_shl(shift)),
        BinOp::Shr => f64::from(x >> shift),
        #[allow(clippy::cast_sign_loss)] // ToUint32 of the left operand.
        _ => f64::from((x as u32) >> shift),
    }
}

/// `Number::remainder`. Integer operands below 2^53 (the common `i % n`) take an integer
/// remainder, which is exact for them, instead of `fmod`.
#[inline]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp
)] // Integers checked exactly.
fn js_rem(x: f64, y: f64) -> f64 {
    const LIMIT: f64 = 9_007_199_254_740_992.0;
    if x.abs() < LIMIT && y.abs() < LIMIT && y != 0.0 {
        let (dividend, divisor) = (x as i64, y as i64);
        if dividend as f64 == x && divisor as f64 == y {
            let rem = dividend % divisor;
            // A zero remainder keeps the dividend's sign (`-4 % 2` is -0).
            return if rem == 0 {
                0.0f64.copysign(x)
            } else {
                rem as f64
            };
        }
    }
    js_rem_slow(x, y)
}

#[inline(never)]
fn js_rem_slow(x: f64, y: f64) -> f64 {
    if x.is_nan() || y.is_nan() || x.is_infinite() || y == 0.0 {
        return f64::NAN;
    }
    if y.is_infinite() || x == 0.0 {
        return x;
    }
    let r = x % y;
    if r == 0.0 { 0.0f64.copysign(x) } else { r }
}

/// `Number::exponentiate`.
#[allow(clippy::float_cmp)] // Exact IEEE comparisons are what the spec requires.
#[must_use]
pub fn js_pow(x: f64, y: f64) -> f64 {
    if y.is_nan() {
        return f64::NAN;
    }
    if y == 0.0 {
        return 1.0;
    }
    if (x == 1.0 || x == -1.0) && y.is_infinite() {
        return f64::NAN;
    }
    crate::math::pow(x, y)
}

fn bigint_lt_number(b: &BigInt, n: f64, reversed: bool) -> Option<bool> {
    if n.is_nan() {
        return None;
    }
    if n.is_infinite() {
        return Some(if reversed { n < 0.0 } else { n > 0.0 });
    }
    let nb = BigInt::from_f64(n.floor());
    let ord = b.cmp_big(&nb);
    let frac = n - n.floor() != 0.0;
    Some(if reversed {
        // n < b
        match ord {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Equal | std::cmp::Ordering::Less => false,
        }
    } else {
        // b < n
        match ord {
            std::cmp::Ordering::Less => true,
            std::cmp::Ordering::Equal => frac,
            std::cmp::Ordering::Greater => false,
        }
    })
}

/// Whether `name` is the `length` that objects of this kind have beside their shape. That may be
/// the one of an ordinary object, for which a cache knows something else.
#[inline]
pub(super) fn has_own_length(kind: &ObjectKind, name: Atom) -> bool {
    name == names::LENGTH
        && matches!(
            kind,
            ObjectKind::Array { .. } | ObjectKind::String(_) | ObjectKind::List(_)
        )
}

/// Object kinds whose named properties live entirely in their shape or dictionary, so a named
/// lookup on them can be cached.
pub(super) const fn ic_kind_ok(kind: &ObjectKind) -> bool {
    !matches!(
        kind,
        ObjectKind::Proxy(_)
            | ObjectKind::String(_)
            | ObjectKind::Arguments { env: Some(_), .. }
            | ObjectKind::Namespace(_)
            | ObjectKind::Context(_)
            | ObjectKind::TypedArray(_)
            | ObjectKind::List(_)
    )
}

/// Whether what a set does to an object of this kind can be cached, too. (Its shape is one that
/// only guarded objects have, so there is nothing to ask when a cache knows the shape.)
const fn ic_kind_ok_to_set(kind: &ObjectKind) -> bool {
    ic_kind_ok(kind) && !matches!(kind, ObjectKind::Guarded(_))
}

impl Runtime {
    /// Records a lookup in [`Runtime::lookup_cache`], doubling the cache (up to
    /// `LOOKUP_CACHE_SIZE` entries) once it has taken as many stores as it has entries: a page
    /// that keeps missing has more (shape, prototype, name) triples than the cache holds, or
    /// three that share a pair of slots and evict each other until the cache has another size.
    #[inline]
    fn lookup_store(&mut self, shape: u32, proto: u32, name: Atom, e: IcEntry) {
        let len = self.lookup_cache.len();
        lookup_insert(
            &mut self.lookup_cache,
            (shape + 1, name.0, IcEntry { proto, ..e }),
        );
        self.lookup_stores += 1;
        if self.lookup_stores as usize > len && len < super::LOOKUP_CACHE_SIZE {
            self.grow_lookup_cache();
        }
    }

    #[cold]
    fn grow_lookup_cache(&mut self) {
        let len = self.lookup_cache.len() * 2;
        let mut grown = vec![(0, 0, IcEntry::default()); len].into_boxed_slice();
        for &(s, a, e) in &*self.lookup_cache {
            if s != 0 {
                lookup_insert(&mut grown, (s, a, e));
            }
        }
        self.lookup_cache = grown;
        self.lookup_stores = 0;
    }
}

/// The slot of a (shape, prototype, name) triple in a [`Runtime::lookup_cache`] of `len`
/// entries (a power of two). The prototype is part of the key because objects of different
/// classes built the same way share a shape: keyed by shape alone, a site that sees several
/// such classes would evict its own entries.
///
/// The three parts go into one 64-bit key, multiplied once by a Fibonacci-hashing constant, and
/// the slot is the product's top bits, which depend on every bit of the key. (Multiplying each
/// part on its own and taking low bits made the slot depend only on the parts' low bits, so
/// moving prototypes to other cell indexes changed which entries collided: a prototype layout
/// change once raised `get_prop_ic` misses fifteenfold.)
///
/// Shapes, cells and names are numbered in the order they are made, so the keys of one site
/// are evenly spaced. The fold by 33 keeps them so for almost all numberings. With 29, the name's
/// low bits met the shape's, and for some numberings half of all lookups missed.
#[inline]
const fn lookup_index(shape: u32, proto: u32, name: Atom, len: usize) -> usize {
    let key = ((name.0 as u64) << 32 | shape as u64) ^ (proto as u64).rotate_left(21);
    let h = (key ^ (key >> 33)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // The top `log2(len)` bits: below `len`, so the cast keeps them.
    #[allow(clippy::cast_possible_truncation)]
    let slot = (h >> (64 - len.trailing_zeros())) as usize;
    slot
}

/// The cached entry for (shape, prototype, name) in a lookup cache: each triple has a pair of
/// slots (two-way set associative), so two triples that hash alike do not evict each other on
/// every use.
#[inline]
fn lookup_probe(
    cache: &[(u32, u32, IcEntry)],
    shape: u32,
    proto: u32,
    name: Atom,
) -> Option<IcEntry> {
    let at = lookup_index(shape, proto, name, cache.len()) & !1;
    cache[at..at + 2]
        .iter()
        .find(|(s, a, m)| *s == shape + 1 && *a == name.0 && m.proto == proto)
        .map(|&(_, _, m)| m)
}

/// Stores `entry` (shape + 1, name, entry with its prototype) in its pair of slots: over an
/// entry for the same triple, else first, with the pair's previous first entry moved second
/// (the oldest of the pair goes).
#[inline]
fn lookup_insert(cache: &mut [(u32, u32, IcEntry)], entry: (u32, u32, IcEntry)) {
    let (s, a, e) = entry;
    let at = lookup_index(s - 1, e.proto, Atom(a), cache.len()) & !1;
    let same = |x: &(u32, u32, IcEntry)| x.0 == s && x.1 == a && x.2.proto == e.proto;
    if same(&cache[at + 1]) {
        cache[at + 1] = entry;
    } else {
        if !same(&cache[at]) {
            cache[at + 1] = cache[at];
        }
        cache[at] = entry;
    }
}

/// The shape under which [`Runtime::lookup_cache`] keeps the set entries that say that
/// no prototype keeps a name from being added (see `Runtime::chain_is_open`): they hold for any
/// receiver with that prototype, so they name no receiver shape. No real shape reaches it (`Shapes::add` stops below it), and
/// stored as shape + 1 it is `u32::MAX`, which no reader treats as empty (0 is empty).
pub(super) const CHAIN_SHAPE: u32 = u32::MAX - 1;

/// A prototype as stored in inline cache entries: its cell index + 1, or 0 for none.
pub(super) const fn proto_key(proto: Option<Gc>) -> u32 {
    match proto {
        Some(g) => g.index() + 1,
        None => 0,
    }
}

/// Decodes a declarative binding reference made by `ResolveRef`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Encoded from u32 / u16.
const fn env_ref(n: f64) -> (Gc, usize) {
    let bits = n as u64;
    (Gc::new((bits >> 16) as u32), (bits & 0xFFFF) as usize)
}

/// The opcode of `Bin` with operator `o`.
const fn bin(o: BinOp) -> u8 {
    op::Bin + o as u8
}

/// The opcode of `BinImm` with operator `o`.
const fn bin_imm(o: ImmOp) -> u8 {
    op::BinImm + o as u8
}

const BI_ADD: u8 = bin_imm(ImmOp::Add);
const BI_SUB: u8 = bin_imm(ImmOp::Sub);
const BI_MUL: u8 = bin_imm(ImmOp::Mul);
const BI_MOD: u8 = bin_imm(ImmOp::Mod);
const BI_SHL: u8 = bin_imm(ImmOp::Shl);
const BI_SHR: u8 = bin_imm(ImmOp::Shr);
const BI_USHR: u8 = bin_imm(ImmOp::UShr);
const BI_BIT_AND: u8 = bin_imm(ImmOp::BitAnd);
const BI_BIT_OR: u8 = bin_imm(ImmOp::BitOr);
const BI_BIT_XOR: u8 = bin_imm(ImmOp::BitXor);
const BI_STRICT_EQ: u8 = bin_imm(ImmOp::StrictEq);
const BI_STRICT_NOT_EQ: u8 = bin_imm(ImmOp::StrictNotEq);
const BI_LT: u8 = bin_imm(ImmOp::Lt);
const BI_GT: u8 = bin_imm(ImmOp::Gt);
const BI_LT_EQ: u8 = bin_imm(ImmOp::LtEq);
const BI_GT_EQ: u8 = bin_imm(ImmOp::GtEq);

/// The opcode of `Un` with operator `o`.
const fn un(o: UnOp) -> u8 {
    op::Un + o as u8
}

/// The opcode of `JmpCmp` with operator `o`, jumping when the comparison is `jump_if`.
const fn jmp_cmp(o: BinOp, jump_if: bool) -> u8 {
    op::JmpCmp + o as u8 + if jump_if { <BinOp as Fold>::COUNT } else { 0 }
}

const BIN_ADD: u8 = bin(BinOp::Add);
const BIN_SUB: u8 = bin(BinOp::Sub);
const BIN_MUL: u8 = bin(BinOp::Mul);
const BIN_DIV: u8 = bin(BinOp::Div);
const BIN_MOD: u8 = bin(BinOp::Mod);
const BIN_LT: u8 = bin(BinOp::Lt);
const BIN_GT: u8 = bin(BinOp::Gt);
const BIN_LT_EQ: u8 = bin(BinOp::LtEq);
const BIN_GT_EQ: u8 = bin(BinOp::GtEq);
const BIN_EQ: u8 = bin(BinOp::Eq);
const BIN_STRICT_EQ: u8 = bin(BinOp::StrictEq);
const BIN_NOT_EQ: u8 = bin(BinOp::NotEq);
const BIN_STRICT_NOT_EQ: u8 = bin(BinOp::StrictNotEq);
const BIN_BIT_AND: u8 = bin(BinOp::BitAnd);
const BIN_BIT_OR: u8 = bin(BinOp::BitOr);
const BIN_BIT_XOR: u8 = bin(BinOp::BitXor);
const BIN_SHL: u8 = bin(BinOp::Shl);
const BIN_SHR: u8 = bin(BinOp::Shr);
const BIN_USHR: u8 = bin(BinOp::UShr);
const UN_INC: u8 = un(UnOp::Inc);
const UN_DEC: u8 = un(UnOp::Dec);
const UN_NEG: u8 = un(UnOp::Neg);
const UN_PLUS: u8 = un(UnOp::Plus);
const UN_TO_NUMERIC: u8 = un(UnOp::ToNumeric);
const UN_BIT_NOT: u8 = un(UnOp::BitNot);
const UN_NOT: u8 = un(UnOp::Not);
const UN_TO_STRING: u8 = un(UnOp::ToString);
const UN_TO_PRIM_STRING: u8 = un(UnOp::ToPrimString);
const UN_TO_PROPERTY_KEY: u8 = un(UnOp::ToPropertyKey);
const JMP_LT: u8 = jmp_cmp(BinOp::Lt, false);
const JMP_LT_IF: u8 = jmp_cmp(BinOp::Lt, true);
const JMP_GT: u8 = jmp_cmp(BinOp::Gt, false);
const JMP_GT_IF: u8 = jmp_cmp(BinOp::Gt, true);
const JMP_LT_EQ: u8 = jmp_cmp(BinOp::LtEq, false);
const JMP_LT_EQ_IF: u8 = jmp_cmp(BinOp::LtEq, true);
const JMP_GT_EQ: u8 = jmp_cmp(BinOp::GtEq, false);
const JMP_GT_EQ_IF: u8 = jmp_cmp(BinOp::GtEq, true);
const JMP_EQ: u8 = jmp_cmp(BinOp::Eq, false);
const JMP_EQ_IF: u8 = jmp_cmp(BinOp::Eq, true);
const JMP_STRICT_EQ: u8 = jmp_cmp(BinOp::StrictEq, false);
const JMP_STRICT_EQ_IF: u8 = jmp_cmp(BinOp::StrictEq, true);
const JMP_NOT_EQ: u8 = jmp_cmp(BinOp::NotEq, false);
const JMP_NOT_EQ_IF: u8 = jmp_cmp(BinOp::NotEq, true);
const JMP_STRICT_NOT_EQ: u8 = jmp_cmp(BinOp::StrictNotEq, false);
const JMP_STRICT_NOT_EQ_IF: u8 = jmp_cmp(BinOp::StrictNotEq, true);

/// Steps between the periodic checks of the dispatch loop (interrupt, deadline, collection).
const CHECK_CHUNK: u64 = 1 << 12;

/// The steps a `Checkpoint` in straight-line code charges (it follows at most a few hundred
/// instructions, see `compiler::stmt`).
const CHECKPOINT_STEPS: u64 = 256;

/// The steps charged for running the bytecode from `from` to `to` (a loop body at its back
/// edge, a frame up to its return; see `jump!` in [`Runtime::exec`]): about one per
/// instruction (bytecode averages about two bytes an instruction), and at least one.
const fn steps_between(from: usize, to: usize) -> u64 {
    (to.saturating_sub(from) >> 1) as u64 + 1
}

#[cfg(test)]
mod lookup_cache_tests {
    use super::lookup_index;
    use crate::value::Atom;
    use crate::{Runtime, RuntimeOptions};

    /// Slots a typical working set of (shape, prototype, name) triples takes in a table of
    /// `len` entries, with its prototypes at cell indexes `base + i * stride`.
    fn occupied(base: u32, stride: u32, len: usize) -> usize {
        let mut used = vec![false; len];
        for p in 0..8 {
            for s in 0..6 {
                for a in 0..4 {
                    let slot = lookup_index(40 + s, base + p * stride + 1, Atom(900 + a), len);
                    used[slot] = true;
                }
            }
        }
        used.iter().filter(|&&u| u).count()
    }

    /// 192 triples in 256 slots occupy about 135 of them when the slots are spread evenly;
    /// wherever the prototypes sit (any base, the strides cells come in), the table must stay
    /// close to that. (The previous index, built from the parts' low bits, dropped to a few
    /// dozen slots for some layouts.)
    #[test]
    fn lookup_slots_spread_wherever_prototypes_sit() {
        for stride in [1, 2, 4, 7, 8, 16, 56, 64, 256] {
            for base in (0..4096).step_by(37) {
                let n = occupied(base, stride, 256);
                assert!(n >= 110, "stride {stride} base {base}: {n} of 256 slots");
            }
        }
    }

    /// Megamorphic sites (32 classes whose instances share a shape, six names) read through the
    /// shared lookup cache; whatever was made first, almost every read hits. The layouts differ in
    /// the cells the prototypes have (cells come in size classes, so other classes move them), in
    /// their size, and in the numbers of names and shapes.
    #[test]
    fn lookup_cache_hit_rate_survives_shifted_allocation() {
        const LAYOUTS: u32 = 400;
        // A minute for all of them without optimization.
        const STEP: usize = if cfg!(debug_assertions) { 16 } else { 1 };
        const METHODS: &str = "a() {} b() {} c() {} d() {} e() {} f() {} ";
        let mut rates = Vec::new();
        for i in (0..LAYOUTS).step_by(STEP) {
            let mut rt = Runtime::new(RuntimeOptions::default());
            let more = METHODS.split_inclusive("} ").take(i as usize % 7);
            let more: String = more.collect();
            let src = format!(
                "var junk = []; for (var i = 0; i < {i}; i++) junk.push(class {{ m() {{}} }});
                 for (var i = 0; i < {names}; i++) junk['name' + i] = i;
                 for (var i = 0; i < {shapes}; i++) junk.push({{ ['key' + i]: i }});
                 var classes = [];
                 for (var c = 0; c < 32; c++) {{
                   classes.push(class {{
                     constructor(v) {{ this.x = v; this.y = v + 1; this.z = v + 2; }}
                     get g() {{ return this.y; }}
                     m() {{ return this.x; }}
                     n() {{ return this.z; }}
                     {more}
                   }});
                 }}
                 var objs = [];
                 for (var k = 0; k < 128; k++) objs.push(new classes[k % 32](k));
                 var s = 0;
                 for (var r = 0; r < 100; r++)
                   for (var k = 0; k < 128; k++) {{
                     var o = objs[k];
                     s += o.x + o.y + o.z + o.g + o.m() + o.n();
                   }}
                 s",
                names = i * 7 % 61,
                shapes = i * 5 % 47,
            );
            rt.eval_script(&src, "lookup.js").expect("script runs");
            let (hits, misses) = rt.lookup_stats.get();
            rates.push((f64::from(misses) / f64::from(hits + misses), i));
        }
        rates.sort_by(|a, b| a.0.total_cmp(&b.0));
        let count = f64::from(u32::try_from(rates.len()).expect("few"));
        let mean = rates.iter().map(|rate| rate.0).sum::<f64>() / count;
        let (worst, layout) = rates[rates.len() - 1];
        println!("misses: mean {mean:.4}, worst {worst:.4} (layout {layout})");
        // Measured: 0.6% on average and at worst. (With a fold by 29 and a cache that grew after
        // twice as many stores: 2.1%, and 50% at worst.) Simulated for other numberings too, the
        // worst was 6%.
        assert!(mean < 0.015, "a mean of {mean:.4} of all lookups miss");
        assert!(
            worst < 0.1,
            "{worst:.4} of all lookups miss in layout {layout}"
        );
    }
}
