//! Expression compilation.

use std::sync::Arc;

use super::analysis::{CALLEE, HOME, NEW_TARGET};
use super::pattern::BindMode;
use super::{BindKind, CResult, Compiler, Resolved, places};
use crate::ast::{
    AssignOp, BinaryOp, Expr, ExprOrSpread, LogicalOp, MemberProp, Name, Pattern, Prop, PropKey,
    UnaryOp,
};
use crate::bytecode::{BinOp, Const, ImmOp, Instr, Reg, TypeofKind, UnOp};
use crate::lexer::Span;
use crate::string::ConstStr;

/// `typeof x` compared with one of the eight `typeof` strings (on either side): `x` and the kind.
fn typeof_test<'a, 's>(a: &'a Expr<'s>, b: &'a Expr<'s>) -> Option<(&'a Expr<'s>, TypeofKind)> {
    let (t, s) = match (a.unparen(), b.unparen()) {
        (Expr::Unary(UnaryOp::Typeof, x, _), Expr::String(s, _))
        | (Expr::String(s, _), Expr::Unary(UnaryOp::Typeof, x, _)) => (*x, *s),
        _ => return None,
    };
    TypeofKind::of_name(s).map(|k| (t, k))
}

/// The integer literal `e` when it fits an [`Instr::BinImm`] operand (not `-0`).
fn small_int(e: &Expr<'_>) -> Option<i16> {
    let Expr::Number(n, _) = e.unparen() else {
        return None;
    };
    #[allow(clippy::cast_possible_truncation)] // Checked below: exactly an `i16`.
    let i = *n as i16;
    (f64::from(i).to_bits() == n.to_bits()).then_some(i)
}

const fn bin_op(op: BinaryOp) -> BinOp {
    match op {
        BinaryOp::Add => BinOp::Add,
        BinaryOp::Sub => BinOp::Sub,
        BinaryOp::Mul => BinOp::Mul,
        BinaryOp::Div => BinOp::Div,
        BinaryOp::Mod => BinOp::Mod,
        BinaryOp::Exp => BinOp::Exp,
        BinaryOp::Shl => BinOp::Shl,
        BinaryOp::Shr => BinOp::Shr,
        BinaryOp::UShr => BinOp::UShr,
        BinaryOp::BitAnd => BinOp::BitAnd,
        BinaryOp::BitOr => BinOp::BitOr,
        BinaryOp::BitXor => BinOp::BitXor,
        BinaryOp::Eq => BinOp::Eq,
        BinaryOp::NotEq => BinOp::NotEq,
        BinaryOp::StrictEq => BinOp::StrictEq,
        BinaryOp::StrictNotEq => BinOp::StrictNotEq,
        BinaryOp::Lt => BinOp::Lt,
        BinaryOp::Gt => BinOp::Gt,
        BinaryOp::LtEq => BinOp::LtEq,
        BinaryOp::GtEq => BinOp::GtEq,
        BinaryOp::In => BinOp::In,
        BinaryOp::InstanceOf => BinOp::InstanceOf,
    }
}

/// Whether evaluating `e` cannot have side effects that change a variable.
const fn is_simple<'s>(e: &'s Expr<'s>) -> bool {
    matches!(
        e.unparen(),
        Expr::Number(..)
            | Expr::String(..)
            | Expr::Bool(..)
            | Expr::Null(_)
            | Expr::Ident(..)
            | Expr::This(_)
    )
}

/// Whether evaluating `e` may assign the binding `name` (conservative: unknown forms say
/// yes). Closures never see register locals (captured bindings live in environments), so
/// function bodies are not searched.
pub(super) fn assigns<'s>(e: &'s Expr<'s>, name: &str) -> bool {
    if crate::stack::is_low() {
        return true;
    }
    let any = |xs: &'s [Expr<'s>]| xs.iter().any(|x| assigns(x, name));
    let args = |xs: &'s [ExprOrSpread<'s>]| xs.iter().any(|x| assigns(&x.expr, name));
    let key = |k: &PropKey<'s>| match k {
        PropKey::Computed(x) => assigns(x, name),
        _ => false,
    };
    let prop = |p: &MemberProp| match p {
        MemberProp::Computed(k) => assigns(k, name),
        MemberProp::Name(_) | MemberProp::Private(_) => false,
    };
    match e {
        Expr::Ident(..)
        | Expr::This(_)
        | Expr::Null(_)
        | Expr::Bool(..)
        | Expr::Number(..)
        | Expr::BigInt(..)
        | Expr::String(..)
        | Expr::RegExp { .. }
        | Expr::Function(_)
        | Expr::Arrow(_) => false,
        Expr::Template { exprs, .. } => any(exprs),
        Expr::Array(items, _) => items.iter().flatten().any(|x| assigns(&x.expr, name)),
        Expr::Unary(_, x, _) | Expr::Paren(x, _) | Expr::Await(x, _) => assigns(x, name),
        Expr::Update { target, .. } => match target.unparen() {
            Expr::Ident(n, _) => &**n == name,
            t => assigns(t, name),
        },
        Expr::Binary(_, a, b, _) | Expr::Logical(_, a, b, _) => {
            assigns(a, name) || assigns(b, name)
        }
        Expr::Cond(t, c, a, _) => assigns(t, name) || assigns(c, name) || assigns(a, name),
        Expr::Call {
            callee, args: a, ..
        }
        | Expr::New {
            callee, args: a, ..
        } => assigns(callee, name) || args(a),
        Expr::Member {
            object, prop: p, ..
        } => assigns(object, name) || prop(p),
        Expr::Seq(xs, _) => any(xs),
        Expr::Object(props, _) => props.iter().any(|p| match p {
            Prop::KeyValue(k, v) => key(k) || assigns(v, name),
            Prop::Method(k, _) => key(k),
            Prop::Spread(x) | Prop::Proto(x) => assigns(x, name),
        }),
        Expr::Assign { target, value, .. } => {
            (match &**target {
                Pattern::Ident(n, _) => &**n == name,
                Pattern::Expr(t) => match t.unparen() {
                    Expr::Member {
                        object, prop: p, ..
                    } => assigns(object, name) || prop(p),
                    _ => true,
                },
                _ => true,
            }) || assigns(value, name)
        }
        _ => true,
    }
}

/// Whether compiling `e` into a register writes that register only with its final
/// instruction (so an exception part-way leaves the old value in place).
pub(super) fn writes_dst_last<'s>(e: &'s Expr<'s>) -> bool {
    if crate::stack::is_low() {
        return false;
    }
    match e.unparen() {
        Expr::Number(..)
        | Expr::String(..)
        | Expr::Bool(..)
        | Expr::Null(_)
        | Expr::Ident(..)
        | Expr::This(_)
        | Expr::Binary(..)
        | Expr::Function(_)
        | Expr::Arrow(_)
        | Expr::New { .. } => true,
        Expr::Call {
            optional, callee, ..
        } => !optional && !matches!(&**callee, Expr::Ident(n, _) if &**n == "eval"),
        Expr::Member { optional, .. } => !optional,
        // Each branch writes the register once, the test not at all.
        Expr::Cond(_, c, a, _) => writes_dst_last(c) && writes_dst_last(a),
        _ => false,
    }
}

/// A member reference evaluated once (for compound assignment and updates).
enum MemberRef {
    Named { obj: Reg, name: u32 },
    Keyed { obj: Reg, key: Reg },
    Private { obj: Reg, name: Reg },
    Super { base: Reg, key: Reg },
}

impl<'s> Compiler<'_, 's> {
    /// [`string_chain`] of the sum `e`, without walking a chain again from each of its `+`.
    fn string_sum(&mut self, e: &'s Expr<'s>) -> Option<Vec<TemplatePart<'s>>> {
        let known_plain = self.plain_sum.take().is_some_and(|p| std::ptr::eq(p, e));
        if !known_plain && let Some(parts) = string_chain(e) {
            return Some(parts);
        }
        if let Expr::Binary(_, a, ..) = e {
            self.plain_sum = Some(a);
        }
        None
    }

    /// Compiles `e` into `dst`.
    pub(super) fn expr(&mut self, e: &'s Expr<'s>, dst: Reg) -> CResult<()> {
        self.expr_named(e, dst, None)
    }

    /// Builds the string `parts` spell into `dst` with one `Concat`: each expression is
    /// evaluated and converted in order into its own register of a contiguous block.
    fn concat_parts(&mut self, parts: &[TemplatePart<'s>], dst: Reg) -> CResult<()> {
        if parts.is_empty() {
            let c = self.str_const(ConstStr::empty());
            self.emit(Instr::LoadConst { dst, idx: c });
            return Ok(());
        }
        let count = u16::try_from(parts.len()).unwrap_or(u16::MAX);
        let base = self.regs(count);
        for (i, part) in parts.iter().take(usize::from(count)).enumerate() {
            let r = base + u16::try_from(i).unwrap_or(u16::MAX);
            match part {
                TemplatePart::Text(t) => {
                    let c = self.str_const_of_units(t);
                    self.emit(Instr::LoadConst { dst: r, idx: c });
                }
                TemplatePart::Expr(x, op) => {
                    self.expr(x, r)?;
                    self.emit(Instr::Un {
                        op: *op,
                        dst: r,
                        src: r,
                    });
                }
            }
        }
        self.emit(Instr::Concat {
            dst,
            src: base,
            count,
        });
        self.free_to(base);
        Ok(())
    }

    /// The register of `name` when it is a plain, initialized, assignable local.
    pub(super) fn plain_local(&self, name: &str) -> Option<Reg> {
        match self.local_binding(name) {
            Some((reg, BindKind::Var | BindKind::Let | BindKind::Class, false)) => Some(reg),
            _ => None,
        }
    }

    /// The register of a `let`, `const` or `class` binding `name` being initialized, when it
    /// is a local needing no TDZ check.
    pub(super) fn init_local(&self, name: &str) -> Option<Reg> {
        match self.local_binding(name) {
            Some((reg, BindKind::Let | BindKind::Const | BindKind::Class, false)) => Some(reg),
            _ => None,
        }
    }

    /// Compiles `e` for its side effects only (the value is discarded).
    pub(super) fn effect_expr(&mut self, e: &'s Expr<'s>) -> CResult<()> {
        crate::stack::check(0)?;
        let m = self.mark();
        match e.unparen() {
            Expr::Update {
                increment, target, ..
            } => {
                if let Expr::Ident(n, _) = target.unparen()
                    && let Some(reg) = self.plain_local(n)
                {
                    let op = if *increment { UnOp::Inc } else { UnOp::Dec };
                    self.emit(Instr::Un {
                        op,
                        dst: reg,
                        src: reg,
                    });
                    return Ok(());
                }
            }
            Expr::Assign {
                op: AssignOp::Assign,
                target,
                value,
                ..
            } if matches!(&**target, Pattern::Expr(t) if matches!(t.unparen(), Expr::Member { .. })) =>
            {
                self.note_names(target, value);
                // The stored value need not be copied into a result register.
                if let Pattern::Expr(t) = &**target
                    && let Some(r) = self.member_ref(t, false, Some(value))?
                {
                    let v = self.expr_any(value)?;
                    self.mark_position(self.after(t));
                    self.member_ref_set(&r, v);
                }
                self.free_to(m);
                return Ok(());
            }
            Expr::Assign {
                op, target, value, ..
            } => {
                self.note_names(target, value);
                if let Pattern::Ident(n, _) = &**target
                    && let Some(reg) = self.plain_local(n)
                    && !assigns(value, n)
                {
                    match op {
                        AssignOp::Binary(b) => {
                            let rv = self.expr_any(value)?;
                            self.emit(Instr::Bin {
                                op: bin_op(*b),
                                dst: reg,
                                a: reg,
                                b: rv,
                            });
                            self.free_to(m);
                            return Ok(());
                        }
                        AssignOp::Assign if writes_dst_last(value) => {
                            self.expr_named(value, reg, Some(n))?;
                            self.free_to(m);
                            return Ok(());
                        }
                        _ => {}
                    }
                } else if let (AssignOp::Assign, Pattern::Ident(n, _)) = (op, &**target)
                    && let Some(v) = self.stable_local(value, &|_| false)
                    && !matches!(self.resolve(n), Resolved::Dynamic(_))
                {
                    // An environment or global binding stores a local's register directly.
                    self.store_name(n, v);
                    self.free_to(m);
                    return Ok(());
                }
            }
            Expr::Seq(items, _) => {
                for x in *items {
                    self.effect_expr(x)?;
                }
                return Ok(());
            }
            _ => {}
        }
        let r = self.reg();
        self.expr(e, r)?;
        self.free_to(m);
        Ok(())
    }

    /// Whether `typeof arg` can be tested from `arg`'s value: anything but a name that may be
    /// undeclared (a global or dynamic lookup, where `typeof` must not throw).
    fn typeof_fusable(&mut self, arg: &Expr<'_>) -> bool {
        match arg.unparen() {
            Expr::Ident(n, _) => !matches!(
                self.resolve_name(n),
                Resolved::Global(_) | Resolved::Dynamic(_)
            ),
            _ => true,
        }
    }

    /// Emits a jump taken when `test` is truthy (`jump_if`) or falsy; returns it for patching.
    /// Relational tests compile to one compare-and-jump instruction.
    pub(super) fn cond_jump(&mut self, test: &'s Expr<'s>, jump_if: bool) -> CResult<u32> {
        crate::stack::check(0)?;
        let m = self.mark();
        match test.unparen() {
            Expr::Binary(op, a, b, _)
                if matches!(
                    op,
                    BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::StrictEq | BinaryOp::StrictNotEq
                ) && typeof_test(a, b).is_some_and(|(x, _)| self.typeof_fusable(x)) =>
            {
                // `typeof x === "string"`: one test-and-jump on `x`'s value.
                let Some((arg, kind)) = typeof_test(a, b) else {
                    unreachable!()
                };
                let src = self.expr_any(arg)?;
                let equal = matches!(op, BinaryOp::Eq | BinaryOp::StrictEq);
                let j = self.emit(Instr::JmpTypeof {
                    src,
                    kind,
                    target: u32::MAX,
                    jump_if: jump_if == equal,
                });
                self.free_to(m);
                Ok(j)
            }
            Expr::Binary(op, a, b, _)
                if matches!(
                    op,
                    BinaryOp::Lt
                        | BinaryOp::Gt
                        | BinaryOp::LtEq
                        | BinaryOp::GtEq
                        | BinaryOp::Eq
                        | BinaryOp::NotEq
                        | BinaryOp::StrictEq
                        | BinaryOp::StrictNotEq
                ) =>
            {
                let stable = is_simple(b)
                    || matches!(a.unparen(), Expr::Ident(n, _) if self.plain_local(n).is_some() && !assigns(b, n));
                let ra = if stable {
                    self.expr_any(a)?
                } else {
                    let r = self.reg();
                    self.expr(a, r)?;
                    r
                };
                let rb = self.expr_any(b)?;
                let j = self.emit(Instr::JmpCmp {
                    op: bin_op(*op),
                    a: ra,
                    b: rb,
                    target: u32::MAX,
                    jump_if,
                });
                self.free_to(m);
                Ok(j)
            }
            Expr::Unary(UnaryOp::Not, x, _) => self.cond_jump(x, !jump_if),
            // Short-circuit operators jump on each operand's truthiness, never building the
            // value: `a && b` is falsy when either is, `a || b` truthy when either is.
            Expr::Logical(op @ (LogicalOp::And | LogicalOp::Or), a, b, _) => {
                let either = (*op == LogicalOp::Or) == jump_if;
                if either {
                    let ja = self.cond_jump(a, jump_if)?;
                    self.count_operand(a, b);
                    let jb = self.cond_jump(b, jump_if)?;
                    Ok(self.chain_jumps(ja, jb))
                } else {
                    let skip = self.cond_jump(a, !jump_if)?;
                    self.count_operand(a, b);
                    let jb = self.cond_jump(b, jump_if)?;
                    self.patch_here(skip);
                    Ok(jb)
                }
            }
            _ => {
                let r = self.expr_any(test)?;
                let j = if jump_if {
                    self.emit(Instr::JmpTrue {
                        cond: r,
                        target: u32::MAX,
                    })
                } else {
                    self.emit(Instr::JmpFalse {
                        cond: r,
                        target: u32::MAX,
                    })
                };
                self.free_to(m);
                Ok(j)
            }
        }
    }

    /// Returns a register holding `e`'s value: the binding register itself for plain local
    /// variables, otherwise a fresh temporary.
    fn expr_any(&mut self, e: &'s Expr<'s>) -> CResult<Reg> {
        if let Some(reg) = self.stable_local(e, &|_| false) {
            return Ok(reg);
        }
        let r = self.reg();
        self.expr(e, r)?;
        Ok(r)
    }

    /// Compiles `e` into `dst`, naming anonymous functions and classes `name`.
    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    #[allow(clippy::too_many_lines)] // One arm per expression form.
    pub(super) fn expr_named(
        &mut self,
        e: &'s Expr<'s>,
        dst: Reg,
        name: Option<&Name<'s>>,
    ) -> CResult<()> {
        crate::stack::check(0)?;
        let m = self.mark();
        match e {
            Expr::Ident(n, _) => {
                if &**n == "undefined" && matches!(self.resolve(n), Resolved::Global(_)) {
                    self.emit(Instr::LoadUndef { dst });
                } else {
                    self.load_name(n, dst);
                }
            }
            Expr::This(_) => self.load_this(dst),
            Expr::Null(_) => {
                self.emit(Instr::LoadNull { dst });
            }
            Expr::Bool(b, _) => {
                self.emit(Instr::LoadBool { dst, value: *b });
            }
            Expr::Number(n, _) => self.load_number(*n, dst),
            Expr::BigInt(d, _) => {
                if crate::bigint::too_long(d, 10) {
                    return Err(crate::lexer::SyntaxError::new(
                        "BigInt literal is too long",
                        0,
                    ));
                }
                let v = crate::bigint::BigInt::parse_digits(d, 10).unwrap_or_default();
                let c = self.konst(Const::BigInt(Arc::new(v)));
                self.emit(Instr::LoadConst { dst, idx: c });
            }
            Expr::String(s, _) => {
                let c = self.str_const_of_units(s);
                self.emit(Instr::LoadConst { dst, idx: c });
            }
            Expr::Template { strings, exprs, .. } => {
                // Each substitution is evaluated and converted in order, then all the pieces
                // join in one allocation.
                let mut parts: Vec<TemplatePart<'_>> = Vec::new();
                for (i, cooked) in strings.cooked.iter().enumerate() {
                    if let Some(c) = cooked
                        && !c.is_empty()
                    {
                        parts.push(TemplatePart::Text(c));
                    }
                    if let Some(x) = exprs.get(i) {
                        parts.push(TemplatePart::Expr(x, UnOp::ToString));
                    }
                }
                self.concat_parts(&parts, dst)?;
            }
            Expr::TaggedTemplate {
                tag,
                strings,
                exprs,
                ..
            } => {
                let (callee, this) =
                    self.callee_and_this(tag, &|n| exprs.iter().any(|x| assigns(x, n)))?;
                let args = self.regs(u16::try_from(exprs.len() + 1).unwrap_or(u16::MAX));
                let c = self.konst(Const::Template(owned_template(strings)));
                self.emit(Instr::TemplateObject { dst: args, idx: c });
                for (i, x) in exprs.iter().enumerate() {
                    self.expr(x, args + 1 + u16::try_from(i).unwrap_or(0))?;
                }
                self.mark_position(places::after(&self.source, tag));
                self.emit(Instr::Call {
                    dst,
                    callee,
                    this,
                    args,
                    argc: u16::try_from(exprs.len() + 1).unwrap_or(u16::MAX),
                });
            }
            Expr::RegExp { pattern, flags, .. } => {
                let (p, fl) = (self.cstr(pattern.0), self.cstr(flags.0));
                let c = self.konst(Const::RegExp(p, fl));
                self.emit(Instr::NewRegExp { dst, idx: c });
            }
            Expr::Array(items, _) => {
                // A literal with a spread grows by the spread's length anyway.
                let spread = items.iter().flatten().any(|it| it.spread);
                let cap = if spread {
                    0
                } else {
                    u16::try_from(items.len()).unwrap_or(u16::MAX)
                };
                self.emit(Instr::NewArray { dst, cap });
                for it in *items {
                    self.checkpoint_if_due();
                    match it {
                        None => {
                            self.emit(Instr::ArrayPushHole { arr: dst });
                        }
                        Some(ExprOrSpread { expr, spread }) => {
                            let t = self.reg();
                            self.expr(expr, t)?;
                            if *spread {
                                self.mark_position(places::value(&self.source, expr));
                                self.emit(Instr::ArraySpread { arr: dst, src: t });
                            } else {
                                self.emit(Instr::ArrayPush { arr: dst, src: t });
                            }
                            self.free_to(t);
                        }
                    }
                }
            }
            Expr::Object(props, _) => self.object_literal(props, dst)?,
            Expr::Function(f) => {
                let n = name.filter(|_| f.name.is_none()).map(|n| self.cstr(n.0));
                if f.name.is_some() {
                    self.self_name.clone_from(&f.name);
                }
                let code = self.compile_function(f, n)?;
                let c = self.konst(Const::Function(code));
                self.emit(Instr::NewClosure { dst, idx: c });
            }
            Expr::Arrow(f) => {
                let n = name.map(|n| self.cstr(n.0));
                let code = self.compile_function(f, n)?;
                let c = self.konst(Const::Function(code));
                self.emit(Instr::NewClosure { dst, idx: c });
            }
            Expr::Class(c) => self.class(c, dst, name)?,
            Expr::Unary(op, arg, _) => self.unary(*op, arg, dst)?,
            Expr::Update {
                increment,
                prefix,
                target,
                ..
            } => self.update(*increment, *prefix, target, dst)?,
            Expr::Binary(BinaryOp::Add, ..) if let Some(parts) = self.string_sum(e) => {
                self.concat_parts(&parts, dst)?;
            }
            Expr::Binary(op, a, b, _)
                if let (Some(iop), Some(imm)) = (ImmOp::of(bin_op(*op)), small_int(b)) =>
            {
                // `a op 12`: the integer is an operand, not a register loaded first.
                let ra = self.expr_any(a)?;
                self.emit(Instr::BinImm {
                    op: iop,
                    dst,
                    a: ra,
                    imm,
                });
            }
            Expr::Binary(op, a, b, _) => {
                let stable = is_simple(b)
                    || matches!(a.unparen(), Expr::Ident(n, _) if self.plain_local(n).is_some() && !assigns(b, n));
                let ra = if stable {
                    self.expr_any(a)?
                } else {
                    let r = self.reg();
                    self.expr(a, r)?;
                    r
                };
                let rb = self.expr_any(b)?;
                self.emit(Instr::Bin {
                    op: bin_op(*op),
                    dst,
                    a: ra,
                    b: rb,
                });
            }
            Expr::Logical(op, a, b, _) => {
                self.expr(a, dst)?;
                let j = match op {
                    LogicalOp::And => self.emit(Instr::JmpFalse {
                        cond: dst,
                        target: u32::MAX,
                    }),
                    LogicalOp::Or => self.emit(Instr::JmpTrue {
                        cond: dst,
                        target: u32::MAX,
                    }),
                    LogicalOp::Nullish => self.emit(Instr::JmpNotNullish {
                        src: dst,
                        target: u32::MAX,
                    }),
                };
                self.count_operand(a, b);
                self.expr(b, dst)?;
                self.patch_here(j);
            }
            Expr::Assign {
                op, target, value, ..
            } => self.assign(*op, target, value, dst)?,
            Expr::Cond(t, c, a, _) => {
                let jf = self.cond_jump(t, false)?;
                self.count_operand(t, c);
                self.expr_named(c, dst, name)?;
                let je = self.jmp();
                self.patch_here(jf);
                self.count_operand(c, a);
                self.expr_named(a, dst, name)?;
                self.patch_here(je);
            }
            Expr::Call {
                callee,
                args,
                optional,
                span,
            } => self.call(callee, args, optional.then_some(span.end), dst)?,
            Expr::New { callee, args, span } => {
                let c = if let Some(c) =
                    self.stable_local(callee, &|n| args.iter().any(|a| assigns(&a.expr, n)))
                {
                    c
                } else {
                    let c = self.reg();
                    self.expr(callee, c)?;
                    c
                };
                if args.iter().any(|a| a.spread) {
                    let arr = self.spread_args(args, span.start)?;
                    self.mark_position(span.start);
                    self.emit(Instr::NewSpread {
                        dst,
                        callee: c,
                        arr,
                    });
                } else {
                    let base = self.args(args)?;
                    self.mark_position(span.start);
                    self.emit(Instr::New {
                        dst,
                        callee: c,
                        args: base,
                        argc: u16::try_from(args.len()).unwrap_or(u16::MAX),
                    });
                }
            }
            Expr::Member {
                object,
                prop: MemberProp::Name(n),
                optional: false,
                ..
            } if matches!(**object, Expr::This(_)) && self.this_is_frame_this() => {
                // `this.name`: one instruction, with no register for `this`.
                let name = self.atom(n);
                let ic = self.ic();
                self.mark_position(self.member_position(e));
                self.emit(Instr::GetThisProp { dst, name, ic });
            }
            Expr::Member {
                object,
                prop,
                optional,
                ..
            } => {
                let obj = self.expr_any(object)?;
                if *optional {
                    self.optional_check(obj, object, e.span().end);
                }
                let position = match self.chain_exits.last() {
                    Some(_) => self.after(object),
                    None => self.member_position(e),
                };
                // (V8 names the dot in an optional chain.)
                self.member_get(obj, prop, dst, position)?;
            }
            Expr::SuperMember(prop, _) => {
                let base = self.regs(2);
                self.load_special(HOME, base);
                self.load_this(base + 1);
                let key = self.reg();
                self.super_key(prop, key)?;
                self.emit(Instr::SuperBase { dst: base });
                self.emit(Instr::GetSuper { dst, base, key });
            }
            Expr::SuperCall(args, span) => self.super_call(args, *span, dst)?,
            Expr::OptionalChain(inner, _) => {
                self.chain_exits.push(Vec::new());
                self.expr(inner, dst)?;
                let exits = self.chain_exits.pop().unwrap_or_default();
                if !exits.is_empty() {
                    let j = self.jmp();
                    for x in exits {
                        self.patch_here(x);
                    }
                    self.emit(Instr::LoadUndef { dst });
                    self.patch_here(j);
                }
            }
            Expr::Seq(items, _) => {
                for (i, x) in items.iter().enumerate() {
                    if i + 1 == items.len() {
                        self.expr(x, dst)?;
                    } else {
                        let t = self.reg();
                        self.expr(x, t)?;
                        self.free_to(t);
                    }
                }
            }
            Expr::Paren(inner, _) => self.expr_named(inner, dst, name)?,
            Expr::Yield {
                arg,
                delegate,
                span,
            } => {
                if *delegate {
                    self.yield_star(arg.as_deref(), dst)?;
                } else {
                    let v = self.reg();
                    match arg {
                        Some(a) => self.expr(a, v)?,
                        None => {
                            self.emit(Instr::LoadUndef { dst: v });
                        }
                    }
                    self.yield_value(v, dst, false);
                }
                self.count_resumed(span.end);
            }
            Expr::Await(a, span) => {
                self.expr(a, dst)?;
                self.emit(Instr::Await { dst, src: dst });
                self.count_resumed(span.end);
            }
            Expr::NewTarget(_) => self.load_special(NEW_TARGET, dst),
            Expr::ImportMeta(_) => {
                self.emit(Instr::ImportMeta { dst });
            }
            Expr::ImportCall(src, opts, _) => {
                let r = self.reg();
                self.expr(src, r)?;
                let mut options = r;
                if let Some(o) = opts {
                    options = self.reg();
                    self.expr(o, options)?;
                }
                self.emit(Instr::DynamicImport {
                    dst,
                    src: r,
                    options,
                });
            }
            Expr::PrivateIn(n, obj, _) => {
                let o = self.reg();
                self.expr(obj, o)?;
                let p = self.reg();
                self.load_name(&format!("#{n}"), p);
                self.emit(Instr::PrivateIn {
                    dst,
                    obj: o,
                    name: p,
                });
            }
        }
        self.free_to(m);
        Ok(())
    }

    pub(super) fn load_number(&mut self, n: f64, dst: Reg) {
        #[allow(clippy::cast_possible_truncation)]
        let i = n as i32;
        if f64::from(i).to_bits() == n.to_bits() {
            self.emit(Instr::LoadInt { dst, value: i });
        } else {
            let c = self.konst(Const::Number(n));
            self.emit(Instr::LoadConst { dst, idx: c });
        }
    }

    /// Leaves the chain if `obj`, the value of `object`, is nullish. What is left out then goes
    /// to `end`.
    fn optional_check(&mut self, obj: Reg, object: &'s Expr<'s>, end: u32) {
        let j = self.emit(Instr::JmpNullish {
            src: obj,
            target: u32::MAX,
        });
        if let Some(v) = self.chain_exits.last_mut() {
            v.push(j);
        }
        if self.coverage.is_some() {
            self.count_range(self.after(object), end);
        }
    }

    fn super_key(&mut self, prop: &'s MemberProp<'s>, key: Reg) -> CResult<()> {
        match prop {
            MemberProp::Name(n) => {
                let c = self.str_const_of(n.0);
                self.emit(Instr::LoadConst { dst: key, idx: c });
            }
            // Converted to a property key by the access, after the super base is read.
            MemberProp::Computed(k) => self.expr(k, key)?,
            MemberProp::Private(_) => {}
        }
        Ok(())
    }

    /// Reads `prop` of `obj`, which errors and calls of getters are reported to be at `position`.
    fn member_get(
        &mut self,
        obj: Reg,
        prop: &'s MemberProp<'s>,
        dst: Reg,
        position: u32,
    ) -> CResult<()> {
        match prop {
            MemberProp::Name(n) => {
                let name = self.atom(n);
                let ic = self.ic();
                self.mark_position(position);
                self.emit(Instr::GetProp { dst, obj, name, ic });
            }
            MemberProp::Computed(k) => {
                let key = self.expr_any(k)?;
                self.mark_position(position);
                self.emit(Instr::GetElem { dst, obj, key });
            }
            MemberProp::Private(n) => {
                let p = self.reg();
                self.load_name(&format!("#{n}"), p);
                self.mark_position(position);
                self.emit(Instr::GetPrivate { dst, obj, name: p });
            }
        }
        Ok(())
    }

    fn args(&mut self, args: &'s [ExprOrSpread<'s>]) -> CResult<Reg> {
        let n = u16::try_from(args.len()).unwrap_or(u16::MAX);
        let base = self.regs(n);
        for (i, a) in args.iter().enumerate() {
            self.expr(&a.expr, base + u16::try_from(i).unwrap_or(0))?;
        }
        Ok(base)
    }

    /// The arguments of the call at `call` as an array.
    fn spread_args(&mut self, args: &'s [ExprOrSpread<'s>], call: u32) -> CResult<Reg> {
        let spreads_last = places::spreads_last(args);
        let arr = self.reg();
        self.emit(Instr::NewArray { dst: arr, cap: 0 });
        for a in args {
            let t = self.reg();
            self.expr(&a.expr, t)?;
            if a.spread {
                self.mark_position(if spreads_last {
                    call
                } else {
                    places::value(&self.source, &a.expr)
                });
                self.emit(Instr::ArraySpread { arr, src: t });
            } else {
                self.emit(Instr::ArrayPush { arr, src: t });
            }
            self.free_to(t);
        }
        Ok(arr)
    }

    /// The register of `e` itself when it is a plain local that can be read in place, with no
    /// copy: nothing evaluated before the register is read assigns it (`later` says whether
    /// those expressions may assign a name).
    pub(super) fn stable_local(
        &self,
        e: &'s Expr<'s>,
        later: &dyn Fn(&str) -> bool,
    ) -> Option<Reg> {
        match e.unparen() {
            Expr::Ident(n, _) => match self.local_binding(n) {
                Some((reg, _, false)) if !later(n) => Some(reg),
                _ => None,
            },
            // (`this` is a register binding only in derived constructors, where it may be
            // uninitialized, so it is always loaded.)
            _ => None,
        }
    }

    /// Evaluates a callee and its `this` value. Either may be a local's own register when the
    /// call's arguments (`later`) cannot assign it; an `undefined` `this` is `UNDEFINED_REG`.
    fn callee_and_this(
        &mut self,
        callee: &'s Expr<'s>,
        later: &dyn Fn(&str) -> bool,
    ) -> CResult<(Reg, Reg)> {
        if let Expr::Member {
            object,
            prop,
            optional,
            ..
        } = callee
        {
            let key_assigns = |n: &str| match prop {
                MemberProp::Computed(k) => assigns(k, n),
                _ => false,
            };
            if let Some(this) = self.stable_local(object, &|n| later(n) || key_assigns(n)) {
                if *optional {
                    self.optional_check(this, object, callee.span().end);
                }
                let f = self.reg();
                self.member_get(this, prop, f, self.member_position(callee))?;
                return Ok((f, this));
            }
        }
        if matches!(callee, Expr::Ident(..))
            && let Some(f) = self.stable_local(callee, later)
        {
            return Ok((f, super::UNDEFINED_REG));
        }
        let f = self.regs(2);
        let mut this = f + 1;
        match callee {
            Expr::Member {
                object,
                prop,
                optional,
                ..
            } => {
                self.expr(object, this)?;
                if *optional {
                    self.optional_check(this, object, callee.span().end);
                }
                self.member_get(this, prop, f, self.member_position(callee))?;
            }
            Expr::SuperMember(prop, _) => {
                let base = self.regs(2);
                self.load_special(HOME, base);
                self.load_this(base + 1);
                let key = self.reg();
                self.super_key(prop, key)?;
                self.emit(Instr::SuperBase { dst: base });
                self.emit(Instr::GetSuper { dst: f, base, key });
                self.emit(Instr::Mov {
                    dst: this,
                    src: base + 1,
                });
            }
            Expr::Ident(n, _) => {
                if let Resolved::Dynamic(name) = self.resolve_name(n) {
                    self.emit(Instr::GetNameCall { dst: f, name });
                } else {
                    self.load_name(n, f);
                    this = super::UNDEFINED_REG;
                }
            }
            Expr::Paren(inner, _)
                if matches!(&**inner, Expr::Member { .. } | Expr::SuperMember(..)) =>
            {
                return self.callee_and_this(inner, later);
            }
            // `(a?.b)()` keeps `a` as the receiver (undefined when the chain short-circuits).
            Expr::Paren(inner, _) if matches!(&**inner, Expr::OptionalChain(c, _) if matches!(c.unparen(), Expr::Member { .. })) =>
            {
                let Expr::OptionalChain(chain, _) = &**inner else {
                    return Ok((f, this));
                };
                self.chain_exits.push(Vec::new());
                let inner_mark = self.mark();
                let (f2, this2) = self.callee_and_this(chain.unparen(), later)?;
                self.emit(Instr::Mov { dst: f, src: f2 });
                self.emit(Instr::Mov {
                    dst: this,
                    src: this2,
                });
                self.free_to(inner_mark);
                let exits = self.chain_exits.pop().unwrap_or_default();
                if !exits.is_empty() {
                    let j = self.jmp();
                    for x in exits {
                        self.patch_here(x);
                    }
                    self.emit(Instr::LoadUndef { dst: f });
                    self.emit(Instr::LoadUndef { dst: this });
                    self.patch_here(j);
                }
            }
            _ => {
                self.expr(callee, f)?;
                this = super::UNDEFINED_REG;
            }
        }
        Ok((f, this))
    }

    #[allow(clippy::similar_names)] // Names mirror the intrinsics they hold.
    fn call(
        &mut self,
        callee: &'s Expr<'s>,
        args: &'s [ExprOrSpread<'s>],
        optional: Option<u32>,
        dst: Reg,
    ) -> CResult<()> {
        // `eval?.()` is an ordinary (indirect) call.
        let is_eval = optional.is_none() && matches!(callee, Expr::Ident(n, _) if &**n == "eval");
        let (f, this) =
            self.callee_and_this(callee, &|n| args.iter().any(|a| assigns(&a.expr, n)))?;
        if let Some(end) = optional {
            self.optional_check(f, callee, end);
        }
        let pos = places::call(&self.source, callee);
        if args.iter().any(|a| a.spread) {
            let arr = self.spread_args(args, pos)?;
            self.mark_position(pos);
            if is_eval {
                let scope = self.eval_scope_desc();
                self.emit(Instr::CallEvalSpread {
                    dst,
                    callee: f,
                    arr,
                    scope,
                });
                return Ok(());
            }
            self.emit(Instr::CallSpread {
                dst,
                callee: f,
                this,
                arr,
            });
            return Ok(());
        }
        let base = self.args(args)?;
        let argc = u16::try_from(args.len()).unwrap_or(u16::MAX);
        self.mark_position(pos);
        if is_eval {
            let scope = self.eval_scope_desc();
            self.emit(Instr::CallEval {
                dst,
                callee: f,
                args: base,
                argc,
                scope,
            });
        } else {
            self.emit(Instr::Call {
                dst,
                callee: f,
                this,
                args: base,
                argc,
            });
        }
        Ok(())
    }

    fn eval_scope_desc(&mut self) -> u32 {
        let f = self.fr();
        let mut private_names = Vec::new();
        for f in &self.fns {
            for s in &f.scopes {
                for k in s.bindings.keys() {
                    if let Some(p) = k.strip_prefix('#') {
                        private_names.push(Arc::from(p));
                    }
                }
            }
        }
        let in_method = self
            .fns
            .iter()
            .rev()
            .find(|f| f.kind != crate::ast::FunctionKind::Arrow);
        let kind = in_method.map(|f| f.kind);
        let desc = crate::bytecode::ScopeDesc {
            strict: f.strict,
            new_target: self
                .fns
                .iter()
                .skip(1)
                .any(|f| f.kind != crate::ast::FunctionKind::Arrow && !f.is_eval),
            super_property: matches!(
                kind,
                Some(
                    crate::ast::FunctionKind::Method
                        | crate::ast::FunctionKind::Getter
                        | crate::ast::FunctionKind::Setter
                        | crate::ast::FunctionKind::ClassConstructor
                        | crate::ast::FunctionKind::DerivedConstructor
                        | crate::ast::FunctionKind::ClassInitializer
                )
            ),
            super_call: kind == Some(crate::ast::FunctionKind::DerivedConstructor),
            class_field: kind == Some(crate::ast::FunctionKind::ClassInitializer),
            this_in_env: true,
            private_names,
            in_function: self.fns.len() > 1,
            in_params: f.in_params && f.kind != crate::ast::FunctionKind::Arrow,
            in_arrow_params: f.in_params && f.kind == crate::ast::FunctionKind::Arrow,
        };
        self.konst(Const::Scope(Arc::new(desc)))
    }

    fn super_call(&mut self, args: &'s [ExprOrSpread<'s>], span: Span, dst: Reg) -> CResult<()> {
        let func = self.regs(2);
        self.load_special(CALLEE, func);
        self.load_special(NEW_TARGET, func + 1);
        if let [
            ExprOrSpread {
                expr: Expr::Ident(n, _),
                spread: true,
            },
        ] = args
            && &**n == super::class::DEFAULT_ARGS
        {
            // A default derived constructor forwards its arguments list as is.
            let arr = self.reg();
            self.load_name(n, arr);
            self.emit(Instr::SuperCallSpread { dst, func, arr });
        } else if args.iter().any(|a| a.spread) {
            let arr = self.spread_args(args, span.start)?;
            self.emit(Instr::SuperCallSpread { dst, func, arr });
        } else {
            let base = self.args(args)?;
            self.emit(Instr::SuperCall {
                dst,
                func,
                args: base,
                argc: u16::try_from(args.len()).unwrap_or(u16::MAX),
            });
        }
        // Bind `this` (a second super() call throws).
        let t = self.reg();
        self.load_this_raw(t);
        self.emit(Instr::CheckThisUninit { src: t });
        self.init_name(super::THIS, dst);
        self.emit(Instr::InitFields { obj: dst, func });
        Ok(())
    }

    fn load_this_raw(&mut self, dst: Reg) {
        match self.resolve(super::THIS) {
            Resolved::Local { reg, .. } => {
                self.emit(Instr::Mov { dst, src: reg });
            }
            Resolved::Env { depth, slot, .. } => {
                self.emit(Instr::GetEnv { dst, depth, slot });
            }
            _ => {
                let n = self.atom(super::THIS);
                self.emit(Instr::GetName { dst, name: n });
            }
        }
    }

    /// The register holding a literal property's value: a local's own (read after the key),
    /// or a new one, with an anonymous function named after the key in `k`.
    fn property_value(
        &mut self,
        key: &'s PropKey<'s>,
        k: Reg,
        value: &'s Expr<'s>,
    ) -> CResult<Reg> {
        if let Some(v) = self.stable_local(value, &|_| false) {
            return Ok(v);
        }
        let v = self.reg();
        if let Some(n) = self.key_name(key) {
            self.expr_named(value, v, Some(&n))?;
        } else if matches!(key, PropKey::Number(_) | PropKey::BigInt(_)) {
            self.expr(value, v)?;
        } else {
            self.expr(value, v)?;
            if value.is_anonymous_function() {
                self.emit(Instr::SetFunctionName {
                    func: v,
                    name: k,
                    prefix: 0,
                });
            }
        }
        Ok(v)
    }

    fn object_literal(&mut self, props: &'s [Prop<'s>], dst: Reg) -> CResult<()> {
        // Built in place, like array literals: `dst` is a temporary or a `let` / `const`
        // binding being initialized, which no property value can read.
        let obj = dst;
        // The literal's own properties size its inline slots (a literal with a spread, or an
        // empty one, gets the default: properties are usually added after).
        let slots = if props.is_empty() || props.iter().any(|p| matches!(p, Prop::Spread(_))) {
            0
        } else {
            let named = props
                .iter()
                .filter(|p| !matches!(p, Prop::Proto(_)))
                .count()
                .min(crate::heap::MAX_INLINE_SLOTS);
            u8::try_from(named.max(1)).unwrap_or(0)
        };
        self.emit(Instr::NewObject { dst: obj, slots });
        for p in props {
            self.checkpoint_if_due();
            let pm = self.mark();
            match p {
                Prop::KeyValue(key, value) => {
                    // An identifier or string key that is not an array index needs no key register:
                    // the property is defined by name, through a shape-transition cache.
                    let named = match key {
                        PropKey::Name(units) if crate::atoms::array_index(units).is_none() => {
                            Some(self.atoms.intern(units).0)
                        }
                        _ => None,
                    };
                    let k = self.reg();
                    if named.is_none() {
                        self.property_key(key, k)?;
                    }
                    let v = self.property_value(key, k, value)?;
                    if let Some(name) = named {
                        let ic = self.ic();
                        self.emit(Instr::DefineNamed {
                            obj,
                            name,
                            src: v,
                            ic,
                        });
                    } else {
                        self.emit(Instr::DefineField {
                            obj,
                            key: k,
                            src: v,
                        });
                    }
                }
                Prop::Method(key, f) => {
                    let k = self.reg();
                    self.property_key(key, k)?;
                    let kind = match f.kind {
                        crate::ast::FunctionKind::Getter => 1,
                        crate::ast::FunctionKind::Setter => 2,
                        _ => 0,
                    };
                    let name = match key {
                        PropKey::Name(s) => Some(self.cstr_units(s)),
                        _ => None,
                    };
                    let code = self.compile_function(f, name)?;
                    let c = self.konst(Const::Function(code));
                    let v = self.reg();
                    self.emit(Instr::NewClosure { dst: v, idx: c });
                    self.emit(Instr::DefineMethod {
                        obj,
                        key: k,
                        func: v,
                        kind,
                        enumerable: true,
                    });
                }
                Prop::Spread(e) => {
                    let v = self.reg();
                    self.expr(e, v)?;
                    self.emit(Instr::CopyDataProps {
                        dst: obj,
                        src: v,
                        excluded: Reg::MAX,
                    });
                }
                Prop::Proto(e) => {
                    let v = self.reg();
                    self.expr(e, v)?;
                    self.emit(Instr::SetProtoLiteral { obj, src: v });
                }
            }
            self.free_to(pm);
        }
        Ok(())
    }

    fn unary(&mut self, op: UnaryOp, arg: &'s Expr<'s>, dst: Reg) -> CResult<()> {
        match op {
            UnaryOp::Typeof => {
                if let Expr::Ident(n, _) = arg.unparen() {
                    match self.resolve_name(n) {
                        Resolved::Global(a) => {
                            self.emit(Instr::GetGlobalTypeof { dst, name: a });
                        }
                        Resolved::Dynamic(a) => {
                            self.emit(Instr::GetNameTypeof { dst, name: a });
                        }
                        Resolved::Local {
                            reg, check: false, ..
                        } => {
                            self.emit(Instr::Un {
                                op: UnOp::Typeof,
                                dst,
                                src: reg,
                            });
                            return Ok(());
                        }
                        _ => self.load_name(n, dst),
                    }
                } else {
                    self.expr(arg, dst)?;
                }
                self.emit(Instr::Un {
                    op: UnOp::Typeof,
                    dst,
                    src: dst,
                });
            }
            UnaryOp::Delete => self.delete(arg, dst)?,
            UnaryOp::Void => {
                // `void 0` (minifiers' `undefined`): a literal has no effect to keep.
                if !matches!(
                    arg,
                    Expr::Number(..) | Expr::Bool(..) | Expr::Null(..) | Expr::String(..)
                ) {
                    let t = self.reg();
                    self.expr(arg, t)?;
                }
                self.emit(Instr::LoadUndef { dst });
            }
            UnaryOp::Not => {
                // `!0` / `!1` (minifiers' `true` / `false`) and other literals fold.
                let folded = match arg {
                    Expr::Number(n, _) => Some(*n == 0.0 || n.is_nan()),
                    Expr::Bool(b, _) => Some(!*b),
                    Expr::Null(_) => Some(true),
                    Expr::String(s, _) => Some(s.is_empty()),
                    _ => None,
                };
                if let Some(value) = folded {
                    self.emit(Instr::LoadBool { dst, value });
                } else {
                    let r = self.expr_any(arg)?;
                    self.emit(Instr::Un {
                        op: UnOp::Not,
                        dst,
                        src: r,
                    });
                }
            }
            UnaryOp::Minus => {
                if let Expr::Number(n, _) = arg {
                    self.load_number(-n, dst);
                } else {
                    let r = self.expr_any(arg)?;
                    self.emit(Instr::Un {
                        op: UnOp::Neg,
                        dst,
                        src: r,
                    });
                }
            }
            UnaryOp::Plus => {
                let r = self.expr_any(arg)?;
                self.emit(Instr::Un {
                    op: UnOp::Plus,
                    dst,
                    src: r,
                });
            }
            UnaryOp::BitNot => {
                let r = self.expr_any(arg)?;
                self.emit(Instr::Un {
                    op: UnOp::BitNot,
                    dst,
                    src: r,
                });
            }
        }
        Ok(())
    }

    fn delete(&mut self, arg: &'s Expr<'s>, dst: Reg) -> CResult<()> {
        match arg.unparen() {
            Expr::Member {
                object,
                prop,
                optional,
                ..
            } => {
                let o = self.reg();
                self.expr(object, o)?;
                if *optional {
                    self.optional_check(o, object, arg.span().end);
                }
                let k = self.reg();
                match prop {
                    MemberProp::Name(n) => {
                        let c = self.str_const_of(n.0);
                        self.emit(Instr::LoadConst { dst: k, idx: c });
                    }
                    MemberProp::Computed(e) => self.expr(e, k)?,
                    MemberProp::Private(_) => {}
                }
                self.emit(Instr::DeleteProp {
                    dst,
                    obj: o,
                    key: k,
                });
            }
            Expr::OptionalChain(inner, _) => {
                self.chain_exits.push(Vec::new());
                self.delete(inner, dst)?;
                let exits = self.chain_exits.pop().unwrap_or_default();
                if !exits.is_empty() {
                    let j = self.jmp();
                    for x in exits {
                        self.patch_here(x);
                    }
                    self.emit(Instr::LoadBool { dst, value: true });
                    self.patch_here(j);
                }
            }
            Expr::SuperMember(prop, _) => {
                // `this` is read first, then the key expression evaluated (its conversion to a
                // property key is deferred and never happens).
                let t = self.reg();
                self.load_this(t);
                if let MemberProp::Computed(e) = prop {
                    let k = self.reg();
                    self.expr(e, k)?;
                }
                self.throw_error(
                    crate::bytecode::ErrorKind::Reference,
                    "cannot delete a super property",
                );
            }
            Expr::Ident(n, _) => match self.resolve_name(n) {
                Resolved::Global(a) | Resolved::Dynamic(a) => {
                    self.emit(Instr::DeleteName { dst, name: a });
                }
                _ => {
                    self.emit(Instr::LoadBool { dst, value: false });
                }
            },
            e => {
                let t = self.reg();
                self.expr(e, t)?;
                self.emit(Instr::LoadBool { dst, value: true });
            }
        }
        Ok(())
    }

    /// Evaluates a member reference once. With `read_first` (compound assignment and
    /// updates, which read before writing) a nullish base throws before the key is
    /// converted, as `GetValue` does.
    /// Evaluates the reference `e` for a store whose right side (`value`, evaluated after the
    /// reference) follows. The object and key may be locals' own registers when nothing
    /// evaluated before the store assigns them.
    fn member_ref(
        &mut self,
        e: &'s Expr<'s>,
        read_first: bool,
        value: Option<&'s Expr<'s>>,
    ) -> CResult<Option<MemberRef>> {
        let value_assigns = |n: &str| value.is_some_and(|v| assigns(v, n));
        Ok(match e.unparen() {
            Expr::Member { object, prop, .. } => {
                let key_assigns = |n: &str| match prop {
                    MemberProp::Computed(k) => assigns(k, n),
                    _ => false,
                };
                let obj = if let Some(obj) =
                    self.stable_local(object, &|n| key_assigns(n) || value_assigns(n))
                {
                    obj
                } else {
                    let obj = self.reg();
                    self.expr(object, obj)?;
                    obj
                };
                Some(match prop {
                    MemberProp::Name(n) => {
                        let name = self.atom(n);
                        MemberRef::Named { obj, name }
                    }
                    // A read-modify-write converts the key in its register.
                    MemberProp::Computed(k)
                        if !read_first && let Some(key) = self.stable_local(k, &value_assigns) =>
                    {
                        MemberRef::Keyed { obj, key }
                    }
                    MemberProp::Computed(k) => {
                        let key = self.reg();
                        self.expr(k, key)?;
                        if read_first {
                            let ok = self.emit(Instr::JmpNotNullish {
                                src: obj,
                                target: u32::MAX,
                            });
                            let t = self.reg();
                            self.emit(Instr::GetElem { dst: t, obj, key });
                            self.free_to(t);
                            self.patch_here(ok);
                            // A plain assignment converts the key only when it stores (after the
                            // right-hand side); a read-modify-write converts it once, here.
                            self.emit(Instr::Un {
                                op: UnOp::ToPropertyKey,
                                dst: key,
                                src: key,
                            });
                        }
                        MemberRef::Keyed { obj, key }
                    }
                    MemberProp::Private(n) => {
                        let name = self.reg();
                        self.load_name(&format!("#{n}"), name);
                        MemberRef::Private { obj, name }
                    }
                })
            }
            Expr::SuperMember(prop, _) => {
                let base = self.regs(2);
                self.load_special(HOME, base);
                self.load_this(base + 1);
                let key = self.reg();
                self.super_key(prop, key)?;
                self.emit(Instr::SuperBase { dst: base });
                if read_first {
                    self.emit(Instr::Un {
                        op: UnOp::ToPropertyKey,
                        dst: key,
                        src: key,
                    });
                }
                Some(MemberRef::Super { base, key })
            }
            _ => None,
        })
    }

    fn member_ref_get(&mut self, r: &MemberRef, dst: Reg) {
        match *r {
            MemberRef::Named { obj, name } => {
                let ic = self.ic();
                self.emit(Instr::GetProp { dst, obj, name, ic });
            }
            MemberRef::Keyed { obj, key } => {
                self.emit(Instr::GetElem { dst, obj, key });
            }
            MemberRef::Private { obj, name } => {
                self.emit(Instr::GetPrivate { dst, obj, name });
            }
            MemberRef::Super { base, key } => {
                self.emit(Instr::GetSuper { dst, base, key });
            }
        }
    }

    /// Where the operator after the operand `e` is, or the comment between them.
    fn after(&self, e: &'s Expr<'s>) -> u32 {
        places::after(&self.source, e)
    }

    /// The source position a get of the member `e` is reported at (error stacks), as V8 does it:
    /// its name, or the bracket before its key.
    fn member_position(&self, e: &'s Expr<'s>) -> u32 {
        match e.unparen() {
            Expr::Member {
                object,
                prop: MemberProp::Computed(_),
                ..
            } => self.after(object),
            Expr::Member {
                prop: MemberProp::Private(name),
                span,
                ..
            } => {
                // (With the `#`.)
                let length = u32::try_from(name.len() + 1).unwrap_or(0);
                span.end.saturating_sub(length).max(span.start)
            }
            Expr::Member {
                prop: MemberProp::Name(name),
                span,
                ..
            } => places::name_place(name.len(), *span),
            e => e.span().start,
        }
    }

    fn member_ref_set(&mut self, r: &MemberRef, src: Reg) {
        match *r {
            MemberRef::Named { obj, name } => {
                let ic = self.ic();
                self.emit(Instr::SetProp { obj, name, src, ic });
            }
            MemberRef::Keyed { obj, key } => {
                self.emit(Instr::SetElem { obj, key, src });
            }
            MemberRef::Private { obj, name } => {
                self.emit(Instr::SetPrivate { obj, name, src });
            }
            MemberRef::Super { base, key } => {
                self.emit(Instr::SetSuper { base, key, src });
            }
        }
    }

    /// `++` / `--` on a dynamically resolved name (the reference is resolved once).
    fn update_dynamic(&mut self, op: UnOp, prefix: bool, name: u32, dst: Reg) {
        let base = self.reg();
        self.emit(Instr::ResolveRef { dst: base, name });
        let old = self.reg();
        self.emit(Instr::GetRef {
            dst: old,
            base,
            name,
        });
        self.emit(Instr::Un {
            op: UnOp::ToNumeric,
            dst: old,
            src: old,
        });
        let new = self.reg();
        self.emit(Instr::Un {
            op,
            dst: new,
            src: old,
        });
        self.emit(Instr::SetRef {
            base,
            name,
            src: new,
        });
        self.emit(Instr::Mov {
            dst,
            src: if prefix { new } else { old },
        });
    }

    /// `name op= value` on a dynamically resolved name (the reference is resolved once).
    fn compound_dynamic(
        &mut self,
        op: BinOp,
        name: u32,
        value: &'s Expr<'s>,
        dst: Reg,
    ) -> CResult<()> {
        let base = self.reg();
        self.emit(Instr::ResolveRef { dst: base, name });
        let cur = self.reg();
        self.emit(Instr::GetRef {
            dst: cur,
            base,
            name,
        });
        let v = self.reg();
        self.expr(value, v)?;
        self.emit(Instr::Bin {
            op,
            dst,
            a: cur,
            b: v,
        });
        self.emit(Instr::SetRef {
            base,
            name,
            src: dst,
        });
        Ok(())
    }

    fn update(
        &mut self,
        increment: bool,
        prefix: bool,
        target: &'s Expr<'s>,
        dst: Reg,
    ) -> CResult<()> {
        let op = if increment { UnOp::Inc } else { UnOp::Dec };
        if let Expr::Ident(n, _) = target.unparen()
            && let Some(reg) = self.plain_local(n)
            && reg != dst
        {
            if prefix {
                self.emit(Instr::Un {
                    op,
                    dst: reg,
                    src: reg,
                });
                self.emit(Instr::Mov { dst, src: reg });
            } else {
                self.emit(Instr::Un {
                    op: UnOp::ToNumeric,
                    dst,
                    src: reg,
                });
                self.emit(Instr::Un {
                    op,
                    dst: reg,
                    src: dst,
                });
            }
            return Ok(());
        }
        if let Expr::Ident(n, _) = target.unparen()
            && let Resolved::Dynamic(name) = self.resolve_name(n)
        {
            self.update_dynamic(op, prefix, name, dst);
            return Ok(());
        }
        if let Expr::Ident(n, _) = target.unparen() {
            let old = self.reg();
            self.load_name(n, old);
            self.emit(Instr::Un {
                op: UnOp::ToNumeric,
                dst: old,
                src: old,
            });
            let new = self.reg();
            self.emit(Instr::Un {
                op,
                dst: new,
                src: old,
            });
            self.store_name(n, new);
            self.emit(Instr::Mov {
                dst,
                src: if prefix { new } else { old },
            });
            return Ok(());
        }
        let Some(r) = self.member_ref(target, true, None)? else {
            return Ok(());
        };
        let old = self.reg();
        self.member_ref_get(&r, old);
        self.emit(Instr::Un {
            op: UnOp::ToNumeric,
            dst: old,
            src: old,
        });
        let new = self.reg();
        self.emit(Instr::Un {
            op,
            dst: new,
            src: old,
        });
        self.member_ref_set(&r, new);
        self.emit(Instr::Mov {
            dst,
            src: if prefix { new } else { old },
        });
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // One arm per assignment operator and target form.
    fn assign(
        &mut self,
        op: AssignOp,
        target: &'s Pattern<'s>,
        value: &'s Expr<'s>,
        dst: Reg,
    ) -> CResult<()> {
        self.note_names(target, value);
        match op {
            AssignOp::Assign => match target {
                Pattern::Ident(n, span) => {
                    // `(f) = function () {}` infers no name (see the parser's cover grammar).
                    let paren = self.source.as_bytes().get(span.start as usize) == Some(&b'(');
                    let hint = (!paren).then_some(n);
                    // A dynamic reference (`with`, sloppy `eval`) is resolved before the right
                    // side runs, and the value is put to that same binding object.
                    if let Resolved::Dynamic(name) = self.resolve_name(n) {
                        let base = self.reg();
                        self.emit(Instr::ResolveRef { dst: base, name });
                        self.expr_named(value, dst, hint)?;
                        self.emit(Instr::SetRef {
                            base,
                            name,
                            src: dst,
                        });
                    } else {
                        self.expr_named(value, dst, hint)?;
                        self.store_name(n, dst);
                    }
                }
                Pattern::Expr(e) => {
                    if let Some(r) = self.member_ref(e, false, Some(value))? {
                        self.expr(value, dst)?;
                        self.mark_position(self.after(e));
                        self.member_ref_set(&r, dst);
                    }
                }
                p => {
                    self.expr(value, dst)?;
                    self.array_value(p, value, false);
                    self.bind_pattern(p, dst, BindMode::Assign)?;
                }
            },
            AssignOp::Binary(b) => {
                let target_expr: &'s Expr<'s> = match target {
                    Pattern::Ident(n, s) => self.arena.alloc(Expr::Ident(*n, *s)),
                    Pattern::Expr(e) => e,
                    _ => return Ok(()),
                };
                if let Expr::Ident(n, _) = target_expr
                    && let Resolved::Dynamic(name) = self.resolve_name(n)
                {
                    self.compound_dynamic(bin_op(b), name, value, dst)?;
                } else if let Expr::Ident(n, _) = target_expr {
                    let cur = self.reg();
                    self.load_name(n, cur);
                    let v = self.reg();
                    self.expr(value, v)?;
                    self.emit(Instr::Bin {
                        op: bin_op(b),
                        dst,
                        a: cur,
                        b: v,
                    });
                    self.store_name(n, dst);
                } else if let Some(r) = self.member_ref(target_expr, true, Some(value))? {
                    let cur = self.reg();
                    self.member_ref_get(&r, cur);
                    let v = self.reg();
                    self.expr(value, v)?;
                    self.emit(Instr::Bin {
                        op: bin_op(b),
                        dst,
                        a: cur,
                        b: v,
                    });
                    self.member_ref_set(&r, dst);
                }
            }
            AssignOp::Logical(l) => {
                let target_expr: &'s Expr<'s> = match target {
                    Pattern::Ident(n, s) => self.arena.alloc(Expr::Ident(*n, *s)),
                    Pattern::Expr(e) => e,
                    _ => return Ok(()),
                };
                let short = |c: &mut Self, r: Reg| match l {
                    LogicalOp::And => c.emit(Instr::JmpFalse {
                        cond: r,
                        target: u32::MAX,
                    }),
                    LogicalOp::Or => c.emit(Instr::JmpTrue {
                        cond: r,
                        target: u32::MAX,
                    }),
                    LogicalOp::Nullish => c.emit(Instr::JmpNotNullish {
                        src: r,
                        target: u32::MAX,
                    }),
                };
                if let Expr::Ident(n, _) = target_expr
                    && let Resolved::Dynamic(name) = self.resolve_name(n)
                {
                    let base = self.reg();
                    self.emit(Instr::ResolveRef { dst: base, name });
                    self.emit(Instr::GetRef { dst, base, name });
                    let j = short(self, dst);
                    self.expr_named(value, dst, Some(n))?;
                    self.emit(Instr::SetRef {
                        base,
                        name,
                        src: dst,
                    });
                    self.patch_here(j);
                } else if let Expr::Ident(n, _) = target_expr {
                    self.load_name(n, dst);
                    let j = short(self, dst);
                    self.expr_named(value, dst, Some(n))?;
                    self.store_name(n, dst);
                    self.patch_here(j);
                } else if let Some(r) = self.member_ref(target_expr, true, Some(value))? {
                    self.member_ref_get(&r, dst);
                    let j = short(self, dst);
                    self.expr(value, dst)?;
                    self.member_ref_set(&r, dst);
                    self.patch_here(j);
                }
            }
        }
        Ok(())
    }

    /// Emits a yield of `v`, leaving the sent value in `dst`; handles `return` resumption.
    fn yield_value(&mut self, v: Reg, dst: Reg, raw: bool) {
        let r = self.regs(2);
        if self.fr().is_async {
            // Async generators await the operand before yielding.
            self.emit(Instr::Await { dst: v, src: v });
        }
        if raw {
            self.emit(Instr::YieldRaw { dst: r, src: v });
        } else {
            self.emit(Instr::Yield { dst: r, src: v });
        }
        let j = self.emit(Instr::ResumeDispatch {
            mode: r + 1,
            value: r,
            ret_target: u32::MAX,
        });
        let skip = self.jmp();
        self.patch_here(j);
        // `return` resumption: async generators await the value first.
        if self.fr().is_async {
            self.emit(Instr::Await { dst: r, src: r });
        }
        self.compile_jump(super::Route::Return, Some(r));
        self.patch_here(skip);
        self.emit(Instr::Mov { dst, src: r });
    }

    #[allow(clippy::too_many_lines)] // The `yield*` protocol has many steps.
    fn yield_star(&mut self, arg: Option<&'s Expr<'s>>, dst: Reg) -> CResult<()> {
        let is_async = self.fr().is_async;
        let obj = self.reg();
        if let Some(a) = arg {
            self.expr(a, obj)?;
        }
        let iter = self.regs(2);
        self.emit(Instr::GetIterator {
            dst: iter,
            obj,
            is_async,
        });
        let received = self.regs(2); // value, mode
        self.emit(Instr::LoadUndef { dst: received });
        self.emit(Instr::LoadInt {
            dst: received + 1,
            value: 0,
        });
        let res = self.reg();
        let done = self.reg();
        let value = self.reg();
        let k = self.reg();
        let top = self.here();
        // Dispatch on the resume mode.
        self.emit(Instr::LoadInt { dst: k, value: 1 });
        let to_throw = self.emit(Instr::JmpStrictEq {
            a: received + 1,
            b: k,
            target: u32::MAX,
        });
        self.emit(Instr::LoadInt { dst: k, value: 2 });
        let to_return = self.emit(Instr::JmpStrictEq {
            a: received + 1,
            b: k,
            target: u32::MAX,
        });
        // next
        self.emit(Instr::IterCall {
            dst: res,
            iter,
            mode: 0,
            value: received,
            missing: u32::MAX,
        });
        let after_call = self.jmp();
        // throw
        self.patch_here(to_throw);
        let throw_missing = self.emit(Instr::IterCall {
            dst: res,
            iter,
            mode: 1,
            value: received,
            missing: u32::MAX,
        });
        let after_throw = self.jmp();
        self.patch_here(throw_missing);
        // No `throw` method: close the iterator and throw a TypeError.
        if is_async {
            self.async_close_for_delegate(iter);
        } else {
            self.emit(Instr::IterClose { iter });
        }
        self.throw_error(
            crate::bytecode::ErrorKind::Type,
            "iterator does not have a throw method",
        );
        // return
        self.patch_here(to_return);
        if is_async {
            // AsyncGeneratorYield awaits a return value before delegating it; a rejection
            // resumes the delegation as a throw.
            let start = self.here();
            self.emit(Instr::Await {
                dst: received,
                src: received,
            });
            let end = self.here();
            let awaited = self.jmp();
            let h = self.here();
            let env_depth = self.fr().env_depth;
            self.f().handlers.push(crate::bytecode::Handler {
                start,
                end,
                target: h,
                env_depth,
            });
            self.emit(Instr::Catch { dst: received });
            self.emit(Instr::LoadInt {
                dst: received + 1,
                value: 1,
            });
            self.emit(Instr::Jmp { target: top });
            self.patch_here(awaited);
        }
        let return_missing = self.emit(Instr::IterCall {
            dst: res,
            iter,
            mode: 2,
            value: received,
            missing: u32::MAX,
        });
        if is_async {
            self.emit(Instr::Await { dst: res, src: res });
            self.emit(Instr::IterResult {
                done,
                value,
                result: res,
            });
        } else {
            // A sync delegate's result is passed on unread unless it is done.
            self.emit(Instr::IterDone { done, result: res });
        }
        let not_done = self.emit(Instr::JmpFalse {
            cond: done,
            target: u32::MAX,
        });
        if !is_async {
            self.emit(Instr::IterValue {
                dst: value,
                result: res,
            });
        }
        self.compile_jump(super::Route::Return, Some(value));
        self.patch_here(return_missing);
        if is_async {
            self.emit(Instr::Await {
                dst: received,
                src: received,
            });
        }
        self.compile_jump(super::Route::Return, Some(received));
        // Common path after next / throw.
        self.patch_here(after_call);
        self.patch_here(after_throw);
        if is_async {
            self.emit(Instr::Await { dst: res, src: res });
            self.emit(Instr::IterResult {
                done,
                value,
                result: res,
            });
        } else {
            self.emit(Instr::IterDone { done, result: res });
        }
        let finished = self.emit(Instr::JmpTrue {
            cond: done,
            target: u32::MAX,
        });
        self.patch_here(not_done);
        // Yield the inner result.
        if is_async {
            // Async generators yield the value (already awaited by the iterator protocol).
            self.emit(Instr::Yield {
                dst: received,
                src: value,
            });
        } else {
            self.emit(Instr::YieldRaw {
                dst: received,
                src: res,
            });
        }
        self.emit(Instr::Jmp { target: top });
        self.patch_here(finished);
        if !is_async {
            self.emit(Instr::IterValue {
                dst: value,
                result: res,
            });
        }
        self.emit(Instr::Mov { dst, src: value });
        Ok(())
    }

    fn async_close_for_delegate(&mut self, iter: Reg) {
        let r = self.reg();
        let u = self.reg();
        self.emit(Instr::LoadUndef { dst: u });
        let missing = self.emit(Instr::IterCall {
            dst: r,
            iter,
            mode: 2,
            value: u,
            missing: u32::MAX,
        });
        self.emit(Instr::Await { dst: r, src: r });
        self.patch_here(missing);
    }
}

/// One piece of a string built in a single `Concat`.
pub(super) enum TemplatePart<'e> {
    /// Literal text.
    Text(&'e [u16]),
    /// An expression, converted with the given operator right after it is evaluated.
    Expr(&'e Expr<'e>, UnOp),
}

/// The pieces of `a + b + c + ...` when its leftmost operand is a string literal (or a
/// template), so every `+` concatenates: each later operand becomes
/// `ToString(ToPrimitive(x))`, converted right after it is evaluated as the spec orders it.
/// `None` for chains of fewer than three operands, which gain nothing.
fn string_chain<'e>(e: &'e Expr<'e>) -> Option<Vec<TemplatePart<'e>>> {
    let mut rights = Vec::new();
    let mut cur = e;
    while let Expr::Binary(BinaryOp::Add, a, b, _) = cur {
        rights.push(&**b);
        cur = a;
    }
    let mut parts = match cur {
        Expr::String(s, _) => vec![TemplatePart::Text(&s[..])],
        Expr::Template { .. } => vec![TemplatePart::Expr(cur, UnOp::ToString)],
        _ => return None,
    };
    if rights.len() < 2 {
        return None;
    }
    for b in rights.into_iter().rev() {
        match b {
            Expr::String(s, _) => parts.push(TemplatePart::Text(&s[..])),
            _ => parts.push(TemplatePart::Expr(b, UnOp::ToPrimString)),
        }
    }
    Some(parts)
}

/// The compiled code's copy of a template literal's strings.
fn owned_template(t: &crate::ast::TemplateStrings<'_>) -> Arc<crate::bytecode::TemplateStrings> {
    Arc::new(crate::bytecode::TemplateStrings {
        cooked: t.cooked.iter().map(|c| c.map(Arc::from)).collect(),
        raw: t.raw.iter().map(|&r| Arc::from(r)).collect(),
    })
}
