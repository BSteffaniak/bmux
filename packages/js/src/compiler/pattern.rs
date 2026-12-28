//! Destructuring for declarations, parameters and assignment.

use super::{CResult, Compiler, Jump, places};
use crate::ast::{Expr, MemberProp, Pattern, PropKey};
use crate::bytecode::{Handler, Instr, Reg, UnOp};

/// How names in a pattern are bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindMode {
    /// Initialize declared bindings (`let`, `const`, parameters, catch).
    Init,
    /// Assign (`var` declarations and assignment expressions).
    Assign,
}

/// An assignment target whose reference was evaluated before the value.
enum Prepared {
    None,
    Member { obj: Reg, name: u32 },
    Elem { obj: Reg, key: Reg },
    Private { obj: Reg, name: Reg },
    Super { base: Reg, key: Reg },
}

impl<'s> Compiler<'_, 's> {
    /// Binds `pattern` to the value in `src`.
    pub(super) fn bind_pattern(
        &mut self,
        pattern: &'s Pattern<'s>,
        src: Reg,
        mode: BindMode,
    ) -> CResult<()> {
        crate::stack::check(0)?;
        match pattern {
            Pattern::Ident(n, _) => {
                match mode {
                    BindMode::Init => self.init_name(n, src),
                    BindMode::Assign => self.store_name(n, src),
                }
                Ok(())
            }
            Pattern::Expr(e) => {
                let m = self.mark();
                let p = self.prepare_target(e)?;
                self.assign_prepared(&p, src);
                self.free_to(m);
                Ok(())
            }
            Pattern::Assign(target, default) => {
                let m = self.mark();
                let v = self.reg();
                self.emit(Instr::Mov { dst: v, src });
                let j = self.emit(Instr::JmpNotUndefined {
                    src: v,
                    target: u32::MAX,
                });
                if let Pattern::Ident(n, _) = &**target {
                    self.expr_named(default, v, Some(n))?;
                } else {
                    self.expr(default, v)?;
                }
                self.patch_here(j);
                self.bind_pattern(target, v, mode)?;
                self.free_to(m);
                Ok(())
            }
            Pattern::Object { props, rest, span } => {
                self.array_value = None;
                self.mark_position(places::object_pattern(&self.source, props, *rest, *span));
                self.bind_object(props, rest.as_deref(), src, mode)
            }
            Pattern::Array { elems, rest, span } => {
                let place = self.array_value.take().unwrap_or(span.start);
                self.mark_position(place);
                self.bind_array(elems, rest.as_deref(), src, mode)
            }
        }
    }

    /// Notes where `value` is, for the error that it cannot be taken apart by `target`, which
    /// is bound next.
    pub(super) fn array_value(&mut self, target: &Pattern<'s>, value: &Expr<'s>, declares: bool) {
        self.array_value = matches!(target, Pattern::Array { .. })
            .then(|| places::array_value(&self.source, target, value, declares));
    }

    /// Binds `{ name: x }` or `{ name: x = d }` (and the shorthands) by reading the property
    /// straight into `x`'s register: a register local, with a default only when initializing
    /// (an assigned `var` keeps its old value if the default throws). Whether it applied.
    fn bind_named_prop_direct(
        &mut self,
        p: &'s crate::ast::PatProp<'s>,
        src: Reg,
        mode: BindMode,
    ) -> CResult<bool> {
        let PropKey::Name(key) = &p.key else {
            return Ok(false);
        };
        // Index-like keys stay on the keyed path.
        if key
            .first()
            .is_none_or(|&u| (u16::from(b'0')..=u16::from(b'9')).contains(&u))
        {
            return Ok(false);
        }
        let (n, default) = match &p.value {
            Pattern::Ident(n, _) => (n, None),
            Pattern::Assign(Pattern::Ident(n, _), d) if mode == BindMode::Init => (n, Some(d)),
            _ => return Ok(false),
        };
        let reg = match mode {
            BindMode::Init => self.init_local(n),
            BindMode::Assign => self.plain_local(n),
        };
        // The source object stays readable for the properties after this one.
        let Some(reg) = reg.filter(|&r| r != src) else {
            return Ok(false);
        };
        if default.is_some_and(|d| super::expr::assigns(d, n)) {
            return Ok(false);
        }
        let name = self.atoms.intern(key).0;
        let ic = self.ic();
        self.emit(Instr::GetProp {
            dst: reg,
            obj: src,
            name,
            ic,
        });
        if let Some(d) = default {
            let j = self.emit(Instr::JmpNotUndefined {
                src: reg,
                target: u32::MAX,
            });
            self.expr_named(d, reg, Some(n))?;
            self.patch_here(j);
        }
        match mode {
            BindMode::Init => self.init_name(n, reg),
            BindMode::Assign => self.store_name(n, reg),
        }
        Ok(true)
    }

    fn prepare_target(&mut self, e: &'s Expr<'s>) -> CResult<Prepared> {
        Ok(match e.unparen() {
            Expr::Member { object, prop, .. } => {
                let obj = self.reg();
                self.expr(object, obj)?;
                match prop {
                    MemberProp::Name(n) => {
                        let name = self.atom(n);
                        Prepared::Member { obj, name }
                    }
                    MemberProp::Computed(k) => {
                        // The key is converted when the value is put (after the value is
                        // read), not here.
                        let key = self.reg();
                        self.expr(k, key)?;
                        Prepared::Elem { obj, key }
                    }
                    MemberProp::Private(n) => {
                        let name = self.reg();
                        self.load_name(&format!("#{n}"), name);
                        Prepared::Private { obj, name }
                    }
                }
            }
            Expr::SuperMember(prop, _) => {
                let base = self.regs(2);
                self.load_special(super::HOME, base);
                self.load_this(base + 1);
                let key = self.reg();
                match prop {
                    MemberProp::Name(n) => {
                        let c = self.str_const_of(n.0);
                        self.emit(Instr::LoadConst { dst: key, idx: c });
                    }
                    MemberProp::Computed(k) => {
                        self.expr(k, key)?;
                        self.emit(Instr::SuperBase { dst: base });
                        self.emit(Instr::Un {
                            op: UnOp::ToPropertyKey,
                            dst: key,
                            src: key,
                        });
                    }
                    MemberProp::Private(_) => {}
                }
                if !matches!(prop, MemberProp::Computed(_)) {
                    self.emit(Instr::SuperBase { dst: base });
                }
                Prepared::Super { base, key }
            }
            _ => Prepared::None,
        })
    }

    fn assign_prepared(&mut self, p: &Prepared, src: Reg) {
        match *p {
            Prepared::None => {}
            Prepared::Member { obj, name } => {
                let ic = self.ic();
                self.emit(Instr::SetProp { obj, name, src, ic });
            }
            Prepared::Elem { obj, key } => {
                self.emit(Instr::SetElem { obj, key, src });
            }
            Prepared::Private { obj, name } => {
                self.emit(Instr::SetPrivate { obj, name, src });
            }
            Prepared::Super { base, key } => {
                self.emit(Instr::SetSuper { base, key, src });
            }
        }
    }

    fn prop_key(&mut self, key: &'s PropKey<'s>, dst: Reg) -> CResult<()> {
        match key {
            PropKey::Name(s) => {
                let c = self.str_const_of_units(s);
                self.emit(Instr::LoadConst { dst, idx: c });
            }
            PropKey::Number(n) => {
                let s = self.name(&crate::number::number_to_string(*n));
                let c = self.str_const_of(s.0);
                self.emit(Instr::LoadConst { dst, idx: c });
            }
            PropKey::BigInt(d) => {
                let c = self.str_const_of(d.0);
                self.emit(Instr::LoadConst { dst, idx: c });
            }
            PropKey::Computed(e) => {
                self.expr(e, dst)?;
                self.emit(Instr::Un {
                    op: UnOp::ToPropertyKey,
                    dst,
                    src: dst,
                });
            }
            PropKey::Private(_) => {}
        }
        Ok(())
    }

    /// Loads a property key into `dst` (shared with object literals and classes).
    pub(super) fn property_key(&mut self, key: &'s PropKey<'s>, dst: Reg) -> CResult<()> {
        self.prop_key(key, dst)
    }

    fn bind_object(
        &mut self,
        props: &'s [crate::ast::PatProp<'s>],
        rest: Option<&'s Pattern<'s>>,
        src: Reg,
        mode: BindMode,
    ) -> CResult<()> {
        let m = self.mark();
        // RequireObjectCoercible.
        let t = self.reg();
        self.emit(Instr::Un {
            op: UnOp::ToObject,
            dst: t,
            src,
        });
        let excluded = if rest.is_some() {
            let a = self.reg();
            self.emit(Instr::NewArray { dst: a, cap: 0 });
            Some(a)
        } else {
            None
        };
        for p in props {
            let pm = self.mark();
            if excluded.is_none() && self.bind_named_prop_direct(p, src, mode)? {
                self.free_to(pm);
                continue;
            }
            let key = self.reg();
            self.prop_key(&p.key, key)?;
            if let Some(a) = excluded {
                self.emit(Instr::ArrayPush { arr: a, src: key });
            }
            // Assignment targets are evaluated before the property is read.
            let target_expr = match &p.value {
                Pattern::Expr(e) => Some((&**e, None)),
                Pattern::Assign(Pattern::Expr(e), d) => Some((&**e, Some(d))),
                _ => None,
            };
            if let Some((e, default)) = target_expr {
                let prepared = self.prepare_target(e)?;
                let v = self.reg();
                self.emit(Instr::GetElem {
                    dst: v,
                    obj: src,
                    key,
                });
                if let Some(d) = default {
                    let j = self.emit(Instr::JmpNotUndefined {
                        src: v,
                        target: u32::MAX,
                    });
                    self.expr(d, v)?;
                    self.patch_here(j);
                }
                self.assign_prepared(&prepared, v);
            } else if mode == BindMode::Assign && self.bind_dynamic_prop(&p.value, src, key)? {
            } else {
                let v = self.reg();
                self.emit(Instr::GetElem {
                    dst: v,
                    obj: src,
                    key,
                });
                self.bind_pattern(&p.value, v, mode)?;
            }
            self.free_to(pm);
        }
        if let (Some(r), Some(a)) = (rest, excluded) {
            let prepared = match r {
                Pattern::Expr(e) => Some(self.prepare_target(e)?),
                _ => None,
            };
            let o = self.reg();
            self.emit(Instr::NewObject { dst: o, slots: 0 });
            self.emit(Instr::CopyDataProps {
                dst: o,
                src,
                excluded: a,
            });
            match prepared {
                Some(p) => self.assign_prepared(&p, o),
                None => self.bind_pattern(r, o, mode)?,
            }
        }
        self.free_to(m);
        Ok(())
    }

    /// Binds an identifier target (with an optional default) of an assignment pattern
    /// property when it resolves dynamically (inside `with`, or after sloppy eval): the
    /// reference is resolved before the property is read. Returns whether it applied.
    fn bind_dynamic_prop(&mut self, target: &'s Pattern<'s>, src: Reg, key: Reg) -> CResult<bool> {
        let (n, default) = match target {
            Pattern::Ident(n, _) => (n, None),
            Pattern::Assign(Pattern::Ident(n, _), d) => (n, Some(d)),
            _ => return Ok(false),
        };
        let super::Resolved::Dynamic(name) = self.resolve_name(n) else {
            return Ok(false);
        };
        let base = self.reg();
        self.emit(Instr::ResolveRef { dst: base, name });
        let v = self.reg();
        self.emit(Instr::GetElem {
            dst: v,
            obj: src,
            key,
        });
        if let Some(d) = default {
            let j = self.emit(Instr::JmpNotUndefined {
                src: v,
                target: u32::MAX,
            });
            self.expr_named(d, v, Some(n))?;
            self.patch_here(j);
        }
        self.emit(Instr::SetRef { base, name, src: v });
        Ok(true)
    }

    #[allow(clippy::too_many_lines)] // Iterator protocol bookkeeping for each element form.
    fn bind_array(
        &mut self,
        elems: &'s [Option<Pattern<'s>>],
        rest: Option<&'s Pattern<'s>>,
        src: Reg,
        mode: BindMode,
    ) -> CResult<()> {
        let m = self.mark();
        let iter = self.regs(2);
        self.emit(Instr::GetIterator {
            dst: iter,
            obj: src,
            is_async: false,
        });
        let done = self.reg();
        self.emit(Instr::LoadBool {
            dst: done,
            value: false,
        });
        let env_depth = self.fr().env_depth;
        // A generator `return` while the pattern runs (a `yield` in a default or target)
        // closes the iterator unless it is done.
        self.f().jumps.push(Jump::IterClose {
            iter,
            is_async: false,
            done: Some(done),
        });
        let start = self.here();
        for el in elems {
            let em = self.mark();
            // Evaluate a member target before stepping the iterator.
            let (target, default) = match el {
                Some(Pattern::Assign(t, d)) => (Some(&**t), Some(&**d)),
                Some(p) => (Some(p), None),
                None => (None, None),
            };
            let prepared = match target {
                Some(Pattern::Expr(e)) => Some(self.prepare_target(e)?),
                _ => None,
            };
            let v = self.reg();
            self.step_iterator(iter, done, v);
            if let Some(t) = target {
                if let Some(d) = default {
                    let j = self.emit(Instr::JmpNotUndefined {
                        src: v,
                        target: u32::MAX,
                    });
                    if let Pattern::Ident(n, _) = t {
                        self.expr_named(d, v, Some(n))?;
                    } else {
                        self.expr(d, v)?;
                    }
                    self.patch_here(j);
                }
                match prepared {
                    Some(p) => self.assign_prepared(&p, v),
                    None => self.bind_pattern(t, v, mode)?,
                }
            }
            self.free_to(em);
        }
        if let Some(r) = rest {
            let prepared = match r {
                Pattern::Expr(e) => Some(self.prepare_target(e)?),
                _ => None,
            };
            let arr = self.reg();
            self.emit(Instr::NewArray { dst: arr, cap: 0 });
            let v = self.reg();
            let top = self.here();
            let jd = self.emit(Instr::JmpTrue {
                cond: done,
                target: u32::MAX,
            });
            self.emit(Instr::LoadBool {
                dst: done,
                value: true,
            });
            let jn = self.emit(Instr::IterNext {
                dst: v,
                iter,
                done: u32::MAX,
            });
            self.emit(Instr::LoadBool {
                dst: done,
                value: false,
            });
            self.emit(Instr::ArrayPush { arr, src: v });
            self.emit(Instr::Jmp { target: top });
            self.patch_here(jd);
            self.patch_here(jn);
            match prepared {
                Some(p) => self.assign_prepared(&p, arr),
                None => self.bind_pattern(r, arr, mode)?,
            }
        }
        self.f().jumps.pop();
        let end = self.here();
        // Normal completion: close the iterator unless it is exhausted.
        let jd = self.emit(Instr::JmpTrue {
            cond: done,
            target: u32::MAX,
        });
        self.emit(Instr::IterClose { iter });
        let after = self.jmp();
        // Abrupt completion: close quietly (unless exhausted or `next` threw) and rethrow.
        let h = self.here();
        self.f().handlers.push(Handler {
            start,
            end,
            target: h,
            env_depth,
        });
        let exc = self.reg();
        self.emit(Instr::Catch { dst: exc });
        let skip = self.emit(Instr::JmpTrue {
            cond: done,
            target: u32::MAX,
        });
        self.emit(Instr::IterCloseQuiet { iter });
        self.patch_here(skip);
        self.emit(Instr::Throw { src: exc });
        self.patch_here(jd);
        self.patch_here(after);
        self.free_to(m);
        Ok(())
    }

    /// `v` = next value or undefined; maintains the `done` flag (true while `next` runs, so a
    /// throwing `next` is not closed).
    fn step_iterator(&mut self, iter: Reg, done: Reg, v: Reg) {
        self.emit(Instr::LoadUndef { dst: v });
        let skip = self.emit(Instr::JmpTrue {
            cond: done,
            target: u32::MAX,
        });
        self.emit(Instr::LoadBool {
            dst: done,
            value: true,
        });
        let jn = self.emit(Instr::IterNext {
            dst: v,
            iter,
            done: u32::MAX,
        });
        self.emit(Instr::LoadBool {
            dst: done,
            value: false,
        });
        let j = self.jmp();
        self.patch_here(jn);
        self.emit(Instr::LoadUndef { dst: v });
        self.patch_here(j);
        self.patch_here(skip);
    }
}
