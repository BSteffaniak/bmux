//! The bytecode verifier.
//!
//! Encoded code runs only after this check, at compile (in debug builds) and whenever code
//! comes from bytes (the code cache): every instruction decodes, every register operand (and
//! every register block an instruction reads or writes) lies below the frame's register
//! count, names, constants and inline cache sites exist and constants have the kind the
//! instruction reads, jump targets and exception handler ranges land on instruction
//! boundaries, and execution cannot run off the end. The interpreter relies on it: it reads
//! registers and operands without bounds checks.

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
    let regs = u32::from(f.num_regs);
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
            OperandKind::Name => (*x as usize) < f.names.len(),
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

/// Checks `f`'s encoded code against its tables.
///
/// # Errors
///
/// Returns the first problem found.
pub fn verify(f: &FunctionCode) -> Result<(), VerifyError> {
    let code = &f.code[..];
    if f.param_regs > f.num_regs {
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
    let mut last = Variant::Nop;
    while pc < code.len() {
        let err = |what| VerifyError { at: pc, what };
        starts[pc / 64] |= 1 << (pc % 64);
        let (mut i, next) = decode(code, pc).ok_or_else(|| err("undecodable instruction"))?;
        if let Some(what) = check_operands(f, &mut i, pc, &mut targets) {
            return Err(err(what));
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
