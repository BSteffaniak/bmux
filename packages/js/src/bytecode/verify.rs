//! The bytecode verifier.
//!
//! Encoded code runs only after this check, at compile (in debug builds) and whenever code
//! comes from bytes (the code cache): every instruction decodes, every register operand (and
//! every register block an instruction reads or writes) lies below the frame's register
//! count, names, constants and inline cache sites exist and constants have the kind the
//! instruction reads, jump targets and exception handler ranges land on instruction
//! boundaries, and execution cannot run off the end. The interpreter relies on it: it reads
//! registers and operands without bounds checks.
//!
//! [`ScopeCheck`] adds the scope chain: it follows every path through a function, tracking the
//! environments the function pushes, so every environment access names an existing environment
//! and slot. Accesses past the function's own environments become needs on the chain around it,
//! which every place that creates a closure of the code must meet, up to the script (which has
//! none around it) or the module (whose environment the module record sizes).

use std::cell::RefCell;
use std::collections::BTreeMap;

use super::{Const, FunctionCode, Instr, OperandKind, Variant, decode};

/// Why code was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyError {
    /// The byte offset of the offending instruction (or the code length).
    pub at: usize,
    /// What is wrong.
    pub what: &'static str,
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid bytecode at {}: {}", self.at, self.what)
    }
}

/// What kind of constant an instruction's `ConstIx` operand must name.
const fn const_ok(v: Variant, c: &Const) -> bool {
    match v {
        Variant::LoadConst => matches!(c, Const::Number(_) | Const::String(_) | Const::BigInt(_)),
        Variant::ThrowError | Variant::NewPrivateName => matches!(c, Const::String(_)),
        Variant::PushEnv => matches!(c, Const::Names(_)),
        Variant::DeclareGlobals => matches!(c, Const::Globals(_)),
        Variant::NewRegExp => matches!(c, Const::RegExp(..)),
        Variant::NewClosure => matches!(c, Const::Function(_)),
        Variant::TemplateObject => matches!(c, Const::Template(_)),
        Variant::CreateClass => matches!(c, Const::Class(_)),
        Variant::CallEval | Variant::CallEvalSpread => matches!(c, Const::Scope(_)),
        _ => false,
    }
}

/// The register blocks an instruction uses beyond its plain register operands:
/// (first register, count).
const fn reg_block(i: &Instr) -> Option<(u16, u16)> {
    Some(match *i {
        Instr::Call { args, argc, .. }
        | Instr::New { args, argc, .. }
        | Instr::SuperCall { args, argc, .. }
        | Instr::CallEval { args, argc, .. } => (args, argc),
        Instr::Concat { src, count, .. } => (src, count),
        Instr::GetNameCall { dst, .. }
        | Instr::CreateClass { dst, .. }
        | Instr::GetIterator { dst, .. }
        | Instr::Yield { dst, .. }
        | Instr::YieldRaw { dst, .. } => (dst, 2),
        Instr::SuperCallSpread { func, .. } => (func, 2),
        Instr::GetSuper { base, .. } | Instr::SetSuper { base, .. } => (base, 2),
        Instr::IterNext { iter, .. }
        | Instr::IterNextRaw { iter, .. }
        | Instr::IterCall { iter, .. } => (iter, 2),
        _ => return None,
    })
}

/// Whether execution never continues after the instruction.
const fn ends_flow(v: Variant) -> bool {
    matches!(
        v,
        Variant::Return
            | Variant::Throw
            | Variant::Jmp
            | Variant::ThrowError
            | Variant::ThrowConstAssign
    )
}

/// Checks one instruction's operands against `f`'s tables (collecting its jump targets):
/// what is wrong, if anything.
fn check_operands(
    f: &FunctionCode,
    i: &mut Instr,
    pc: usize,
    targets: &mut Vec<(usize, u32)>,
) -> Option<&'static str> {
    let regs = u32::from(f.num_regs());
    let mut bad = None;
    i.for_each_reg(|r, optional| {
        if u32::from(r) >= regs && !(optional && r == u16::MAX) {
            bad = Some("register out of range");
        }
    });
    // An empty block may start at the register count, not past it.
    if let Some((first, count)) = reg_block(i)
        && u32::from(first) + u32::from(count) > regs
    {
        bad = Some("register block out of range");
    }
    let v = i.variant();
    i.for_each_index_mut(|kind, x| {
        let ok = match kind {
            OperandKind::Name => (*x as usize) < f.names().len(),
            OperandKind::Const => f.consts.get(*x as usize).is_some_and(|c| const_ok(v, c)),
            OperandKind::Ic => {
                *x < if matches!(v, Variant::GetGlobal | Variant::SetGlobal) {
                    f.feedback.globals
                } else {
                    f.feedback.props
                }
            }
            OperandKind::Label => {
                targets.push((pc, *x));
                true
            }
        };
        if !ok {
            bad = Some(match kind {
                OperandKind::Name => "name out of range",
                OperandKind::Const => "constant out of range or of the wrong kind",
                OperandKind::Ic => "inline cache site out of range",
                OperandKind::Label => "jump target",
            });
        }
    });
    bad
}

/// What an instruction does to the environment chain (all the scope analysis reads).
#[derive(Clone, Copy)]
enum EnvEffect {
    /// Nothing.
    None,
    /// Reads or writes slot `slot` of the environment `depth` out.
    Reach { depth: u16, slot: u16 },
    /// Pushes an environment of this many slots (0 for `with`).
    Push(u32),
    /// Pops the current environment.
    Pop,
    /// Makes a closure of this constant's code (a function or a class).
    Closure(u32),
}

const fn env_effect(i: &Instr) -> EnvEffect {
    match *i {
        Instr::GetEnv { depth, slot, .. } | Instr::SetEnv { depth, slot, .. } => {
            EnvEffect::Reach { depth, slot }
        }
        Instr::PushEnv { size, .. } => EnvEffect::Push(size as u32),
        Instr::PushWith { .. } => EnvEffect::Push(0),
        Instr::PopEnv => EnvEffect::Pop,
        Instr::NewClosure { idx, .. } | Instr::CreateClass { idx, .. } => EnvEffect::Closure(idx),
        _ => EnvEffect::None,
    }
}

/// The code a closure-making constant holds.
fn closure_code(c: Option<&Const>) -> Option<&FunctionCode> {
    match c? {
        Const::Function(c) => Some(c),
        Const::Class(c) => Some(&c.constructor),
        _ => None,
    }
}

/// Checks `f`'s encoded code against its tables.
///
/// # Errors
///
/// Returns the first problem found.
pub fn verify(f: &FunctionCode) -> Result<(), VerifyError> {
    check(f, None)
}

/// [`verify`], and `f`'s needs on the environments around it from the same pass when that is
/// enough.
///
/// They are at least what [`ScopeCheck::needs`] finds (more only for accesses no path
/// reaches), and found only where it accepts the code.
///
/// Until the first instruction that pushes or pops an environment, every instruction runs
/// with the closure's environment current, so each access is a need as it stands. From
/// there the pass follows the environment chain in code order: an instruction runs with the
/// chain the instruction before it falls through with, or that the jumps and exception
/// handlers passed so far lead to it with (those before the first push lead with the
/// closure's), and all of them must agree. `None` when that is not enough (a backward jump
/// to an instruction nothing led to before), when the chains disagree or an access is out of
/// range (the full analysis then finds the error), or when the function makes a closure of
/// compiled code (whose own needs the full analysis checks).
///
/// # Errors
///
/// Returns the first problem found.
pub fn verify_with_needs(f: &FunctionCode) -> Result<Option<EnvNeeds>, VerifyError> {
    let mut scratch = SCRATCH.with(|s| std::mem::take(&mut *s.borrow_mut()));
    let mut flow = Some(Flow::new(f, &mut scratch));
    let r = check(f, Some(&mut flow));
    let needs = flow.map(|mut fl| {
        let needs = std::mem::take(&mut fl.needs).into_boxed_slice();
        fl.done(&mut scratch);
        needs
    });
    if scratch.at.capacity() <= 1 << 16 {
        SCRATCH.with(|s| *s.borrow_mut() = scratch);
    }
    r.map(|()| needs)
}

/// No jump or handler seen so far leads to the instruction.
const UNLED: u32 = u32::MAX;
/// Nothing led to the instruction when the pass reached it.
const SKIPPED: u32 = u32::MAX - 1;

/// The scope analysis in the verifier's pass (see [`verify_with_needs`]).
struct Flow {
    st: Stacks,
    /// Following chains (from the first push or pop on): per code byte, the chain an
    /// instruction runs with once passed, or the one a jump or handler seen so far leads to it
    /// with ([`UNLED`], [`SKIPPED`]). Empty before.
    at: Vec<u32>,
    following: bool,
    /// The chain the next instruction falls through with (`None` after one that ends flow).
    fall: Option<u32>,
    needs: Vec<u32>,
}

impl Flow {
    fn new(f: &FunctionCode, scratch: &mut Scratch) -> Self {
        let mut flow = Self {
            st: Stacks::new(std::mem::take(&mut scratch.nodes)),
            at: std::mem::take(&mut scratch.at),
            following: false,
            fall: Some(0),
            needs: Vec::new(),
        };
        // A handler resuming deeper than the closure's environment needs chains followed
        // from the start.
        if f.handlers().iter().any(|h| h.env_depth != 0) {
            flow.follow(f, 0, &[]);
        }
        flow
    }

    fn done(self, scratch: &mut Scratch) {
        scratch.at = self.at;
        scratch.nodes = self.st.nodes;
    }

    /// Starts following chains at `pc`: everything before ran with the closure's environment
    /// current (taken as reached), and the jumps (`earlier`) and handlers there lead with it.
    fn follow(&mut self, f: &FunctionCode, pc: usize, earlier: &[(usize, u32)]) -> bool {
        self.following = true;
        let len = f.code().len();
        self.at.clear();
        self.at.resize(len, UNLED);
        self.at[..pc].fill(0);
        for &(from, t) in earlier {
            if t as usize >= pc && !self.lead(from, t as usize, 0) {
                return false;
            }
        }
        for h in f.handlers() {
            if (h.start as usize) < pc
                && h.target as usize >= pc
                && !self.lead(h.start as usize, h.target as usize, 0)
            {
                return false;
            }
        }
        true
    }

    /// A jump or handler at `from` leads to `to` with chain `s`; false when that disagrees
    /// with what is known there (or `to` was passed with nothing leading to it).
    fn lead(&mut self, from: usize, to: usize, s: u32) -> bool {
        let Some(slot) = self.at.get_mut(to) else {
            return false;
        };
        if to > from && *slot == UNLED {
            *slot = s;
        }
        *slot == s
    }

    /// An access `d` environments out at slot `slot` (`None`: the environment only).
    fn reach(&mut self, s: u32, d: u16, slot: Option<u16>) -> bool {
        let depth = self.st.depth(s);
        let d = u32::from(d);
        let want = slot.map_or(0, |x| u32::from(x) + 1);
        if d < depth {
            return self.st.pop(s, d).is_some_and(|id| self.st.size(id) >= want);
        }
        let k = (d - depth) as usize;
        if self.needs.len() <= k {
            self.needs.resize(k + 1, 0);
        }
        self.needs[k] = self.needs[k].max(want);
        true
    }

    /// Passes the instruction `i` at `pc` (`targets` are the jump targets so far, from
    /// `before` on this instruction's); false to leave the function to the full analysis.
    fn step(
        &mut self,
        f: &FunctionCode,
        i: &Instr,
        pc: usize,
        targets: &[(usize, u32)],
        before: usize,
    ) -> bool {
        if !self.following {
            let effect = env_effect(i);
            match effect {
                EnvEffect::Push(_) | EnvEffect::Pop => {
                    if !self.follow(f, pc, &targets[..before]) {
                        return false;
                    }
                }
                EnvEffect::None => {}
                EnvEffect::Reach { depth, slot } => {
                    self.reach(0, depth, Some(slot));
                }
                EnvEffect::Closure(idx) => {
                    if closure_code(f.consts.get(idx as usize))
                        .is_some_and(|c| !c.code().is_empty())
                    {
                        return false;
                    }
                }
            }
            if !self.following {
                self.fall = (!ends_flow(i.variant())).then_some(0);
                return true;
            }
        }
        let labels = &targets[before..];
        let mut s = self.fall.take();
        let led = self.at[pc];
        if led != UNLED {
            match s {
                None => s = Some(led),
                Some(x) if x != led => return false,
                Some(_) => {}
            }
        }
        let Some(s) = s else {
            // Nothing reaches it from before; a later backward jump to it gives up.
            self.at[pc] = SKIPPED;
            return true;
        };
        self.at[pc] = s;
        let mut s2 = s;
        match env_effect(i) {
            EnvEffect::None => {}
            EnvEffect::Reach { depth, slot } => {
                if !self.reach(s, depth, Some(slot)) {
                    return false;
                }
            }
            EnvEffect::Push(size) => s2 = self.st.push(s, size),
            EnvEffect::Pop => match self.st.pop(s, 1) {
                Some(p) => s2 = p,
                None => return false,
            },
            EnvEffect::Closure(idx) => {
                if closure_code(f.consts.get(idx as usize)).is_some_and(|c| !c.code().is_empty()) {
                    return false;
                }
            }
        }
        // As in the full analysis: handlers covering a throwing instruction resume at their
        // depth (a forward jump cannot throw).
        let throws = !matches!(*i, Instr::Jmp { target } if target as usize > pc);
        if throws {
            let depth = self.st.depth(s);
            for h in f.handlers() {
                if (h.start as usize) <= pc && pc < h.end as usize {
                    let d = u32::from(h.env_depth);
                    let Some(hs) = depth.checked_sub(d).and_then(|n| self.st.pop(s, n)) else {
                        return false;
                    };
                    if !self.lead(pc, h.target as usize, hs) {
                        return false;
                    }
                }
            }
        }
        for &(_, t) in labels {
            if !self.lead(pc, t as usize, s2) {
                return false;
            }
        }
        if !ends_flow(i.variant()) {
            self.fall = Some(s2);
        }
        true
    }
}

/// [`verify`], following the environment chain (see [`verify_with_needs`]) when asked to.
fn check(f: &FunctionCode, mut flow: Option<&mut Option<Flow>>) -> Result<(), VerifyError> {
    let code = f.code();
    if f.param_regs() > f.num_regs() {
        return Err(VerifyError {
            at: 0,
            what: "more parameter registers than registers",
        });
    }
    if code.len() >= u32::MAX as usize {
        return Err(VerifyError {
            at: 0,
            what: "code too long",
        });
    }
    if code.is_empty() {
        // Placeholder code of a function compiled on its first call never runs.
        return if f.lazy.is_some() && f.handlers().is_empty() {
            Ok(())
        } else {
            Err(VerifyError {
                at: 0,
                what: "no code",
            })
        };
    }
    let mut starts = vec![0u64; code.len().div_ceil(64) + 1];
    let mut targets: Vec<(usize, u32)> = Vec::new();
    let mut pc = 0;
    let mut last = Variant::Checkpoint;
    while pc < code.len() {
        let err = |what| VerifyError { at: pc, what };
        starts[pc / 64] |= 1 << (pc % 64);
        let (mut i, next) = decode(code, pc).ok_or_else(|| err("undecodable instruction"))?;
        let before = targets.len();
        if let Some(what) = check_operands(f, &mut i, pc, &mut targets) {
            return Err(err(what));
        }
        if let Some(fl) = flow.as_deref_mut()
            && fl
                .as_mut()
                .is_some_and(|x| !x.step(f, &i, pc, &targets, before))
        {
            *fl = None;
        }
        last = i.variant();
        pc = next;
    }
    if !ends_flow(last) {
        return Err(VerifyError {
            at: code.len(),
            what: "execution can run off the end",
        });
    }
    let is_start = |at: u32| {
        let at = at as usize;
        at < code.len() && starts[at / 64] & (1 << (at % 64)) != 0
    };
    for (at, t) in targets {
        if !is_start(t) {
            return Err(VerifyError {
                at,
                what: "jump target is not an instruction",
            });
        }
    }
    for h in f.handlers() {
        if !is_start(h.start)
            || !is_start(h.target)
            || !(is_start(h.end) || h.end as usize == code.len())
            || h.start > h.end
        {
            return Err(VerifyError {
                at: h.start as usize,
                what: "exception handler range",
            });
        }
    }
    Ok(())
}
/// The environments a function's code needs around it.
///
/// By depth from its closure's environment: `needs[k]` is the slot count the `k`th enclosing environment must at least
/// have. Empty for code that reaches no outer environment.
pub type EnvNeeds = Box<[u32]>;

/// The environment chain shapes the scope analysis tracks: persistent stacks of the slot
/// counts of the environments the function pushed itself (`with` environments have none),
/// interned so equal stacks have equal ids (a function has a handful, so they are found by
/// a scan).
struct Stacks {
    /// (parent id, slot count, depth); id 0 is the empty stack.
    nodes: Vec<(u32, u32, u32)>,
}

impl Stacks {
    fn new(mut nodes: Vec<(u32, u32, u32)>) -> Self {
        nodes.clear();
        nodes.push((0, 0, 0));
        Self { nodes }
    }

    #[allow(clippy::cast_possible_truncation)] // Far below 2^32 shapes.
    fn push(&mut self, parent: u32, size: u32) -> u32 {
        if let Some(id) = self
            .nodes
            .iter()
            .skip(1)
            .position(|&(p, s, _)| (p, s) == (parent, size))
        {
            return id as u32 + 1;
        }
        let id = self.nodes.len() as u32;
        let depth = self.depth(parent) + 1;
        self.nodes.push((parent, size, depth));
        id
    }

    fn depth(&self, id: u32) -> u32 {
        self.nodes[id as usize].2
    }

    fn size(&self, id: u32) -> u32 {
        self.nodes[id as usize].1
    }

    /// The stack `n` environments shallower (`None` past the function's own).
    fn pop(&self, mut id: u32, n: u32) -> Option<u32> {
        for _ in 0..n {
            if id == 0 {
                return None;
            }
            id = self.nodes[id as usize].0;
        }
        Some(id)
    }
}

/// The scope analysis's buffers, kept between the functions a thread checks.
#[derive(Default)]
struct Scratch {
    at: Vec<u32>,
    work: Vec<(usize, u32)>,
    nodes: Vec<(u32, u32, u32)>,
}

thread_local! {
    // A nested analysis (a compiled closure's) finds it empty and makes its own.
    static SCRATCH: RefCell<Scratch> = RefCell::default();
}

/// The scope-chain part of the verifier: walks every path through the code, tracking which
/// environments the function has pushed (by `PushEnv` / `PushWith`, popped by `PopEnv` and
/// by exception handlers), so every `GetEnv` / `SetEnv` is proven to name an existing
/// environment and slot. Accesses past the function's own environments become `needs` on
/// the environments around it, which the creator of every closure of this code
/// (`NewClosure`, `CreateClass`) must provide: `child` gives a nested function's needs.
///
/// # Errors
///
/// The first instruction that can reach a missing environment or slot, pop an environment
/// the function did not push, or meets a join with a different chain of environments.
fn scopes(
    f: &FunctionCode,
    child: &dyn Fn(&FunctionCode) -> Result<Option<EnvNeeds>, VerifyError>,
) -> Result<EnvNeeds, VerifyError> {
    let mut scratch = SCRATCH.with(|s| std::mem::take(&mut *s.borrow_mut()));
    let mut st = Stacks::new(std::mem::take(&mut scratch.nodes));
    let r = walk(f, child, &mut st, &mut scratch);
    scratch.nodes = st.nodes;
    // Kept unless a huge function grew them.
    if scratch.at.capacity() <= 1 << 16 {
        SCRATCH.with(|s| *s.borrow_mut() = scratch);
    }
    r
}

/// [`scopes`] with its buffers.
fn walk(
    f: &FunctionCode,
    child: &dyn Fn(&FunctionCode) -> Result<Option<EnvNeeds>, VerifyError>,
    st: &mut Stacks,
    scratch: &mut Scratch,
) -> Result<EnvNeeds, VerifyError> {
    let code = f.code();
    // The chain at each instruction start (`u32::MAX` while unreached).
    let at = &mut scratch.at;
    at.clear();
    at.resize(code.len(), u32::MAX);
    let mut needs: Vec<u32> = Vec::new();
    let work = &mut scratch.work;
    work.clear();
    work.push((0usize, 0u32));
    while let Some((pc, s)) = work.pop() {
        let err = |what| VerifyError { at: pc, what };
        match at.get(pc) {
            None => return Err(err("jump target is not an instruction")),
            Some(&u32::MAX) => at[pc] = s,
            Some(&seen) if seen == s => continue,
            Some(_) => return Err(err("paths join with different environments")),
        }
        let (i, next) = decode(code, pc).ok_or_else(|| err("undecodable instruction"))?;
        let depth = st.depth(s);
        // An access `d` environments out at slot `slot` (`None`: the environment only).
        let mut reach = |d: u16, slot: Option<u16>, st: &Stacks| -> Result<(), VerifyError> {
            let d = u32::from(d);
            let want = slot.map_or(0, |x| u32::from(x) + 1);
            if d < depth {
                let id = st.pop(s, d).ok_or_else(|| err("environment depth"))?;
                if st.size(id) < want {
                    return Err(err("environment slot out of range"));
                }
            } else {
                let k = (d - depth) as usize;
                if needs.len() <= k {
                    needs.resize(k + 1, 0);
                }
                needs[k] = needs[k].max(want);
            }
            Ok(())
        };
        let mut s2 = s;
        match env_effect(&i) {
            EnvEffect::None => {}
            EnvEffect::Reach { depth: d, slot } => reach(d, Some(slot), st)?,
            EnvEffect::Push(size) => s2 = st.push(s, size),
            EnvEffect::Pop => {
                s2 = st
                    .pop(s, 1)
                    .ok_or_else(|| err("pops an environment it did not push"))?;
            }
            EnvEffect::Closure(idx) => {
                let inner = match closure_code(f.consts.get(idx as usize)) {
                    Some(c) => child(c)?,
                    None => None,
                };
                // A closure made here sees this chain: the current environment is its
                // depth 0.
                for (k, &want) in inner.iter().flat_map(|n| n.iter().enumerate()) {
                    let k = u16::try_from(k).map_err(|_| err("environment depth"))?;
                    let slot = want
                        .checked_sub(1)
                        .map(|x| u16::try_from(x).unwrap_or(u16::MAX));
                    reach(k, slot, st)?;
                }
            }
        }
        // Exception handlers covering this instruction resume at their depth. A forward jump
        // cannot throw (only backward jumps are collection safe points, and what those raise
        // is a termination no handler sees): a `break` out of a `try` inside a `catch` pops
        // the catch's environment and jumps out while still inside the inner range.
        let throws = !matches!(i, Instr::Jmp { target } if target as usize > pc);
        for h in f.handlers().iter().filter(|_| throws) {
            if (h.start as usize) <= pc && pc < h.end as usize {
                let d = u32::from(h.env_depth);
                if d > depth {
                    return Err(err("exception handler depth"));
                }
                let hs = st
                    .pop(s, depth - d)
                    .ok_or_else(|| err("exception handler depth"))?;
                work.push((h.target as usize, hs));
            }
        }
        let mut i = i;
        i.for_each_index_mut(|kind, x| {
            if kind == OperandKind::Label {
                work.push((*x as usize, s2));
            }
        });
        if !ends_flow(i.variant()) {
            work.push((next, s2));
        }
    }
    Ok(needs.into_boxed_slice())
}

/// Scope-chain verification of a function and everything nested in it, each function
/// analysed once.
#[derive(Debug, Default)]
pub struct ScopeCheck {
    memo: RefCell<BTreeMap<usize, EnvNeeds>>,
}

impl ScopeCheck {
    /// `f`'s needs on its surrounding environments (`None` for a placeholder not compiled
    /// yet, whose code is checked when it is compiled).
    ///
    /// # Errors
    ///
    /// The first scope error in `f` or a function nested in it.
    pub fn needs(&self, f: &FunctionCode) -> Result<Option<EnvNeeds>, VerifyError> {
        if f.code().is_empty() {
            return Ok(None);
        }
        let key = std::ptr::from_ref(f) as usize;
        if let Some(n) = self.memo.borrow().get(&key) {
            return Ok(Some(n.clone()));
        }
        let n = scopes(f, &|c| self.needs(c))?;
        self.memo.borrow_mut().insert(key, n.clone());
        Ok(Some(n))
    }
}

/// [`ScopeCheck::needs`] of one compiled function, without remembering it (a fresh check
/// analyses any compiled closure it makes).
///
/// # Errors
///
/// The first scope error in `f` or a function nested in it.
pub fn scope_needs(f: &FunctionCode) -> Result<EnvNeeds, VerifyError> {
    let check = ScopeCheck::default();
    scopes(f, &|c| check.needs(c))
}

/// Whether `needs` asks at least what `of` does of every environment.
#[must_use]
pub fn covers(needs: &[u32], of: &[u32]) -> bool {
    of.len() <= needs.len() && of.iter().zip(needs).all(|(a, b)| a <= b)
}
