//! Class definitions.

use std::rc::Rc;

use super::{BindKind, CResult, Compiler, ScopeKind};
use crate::ast::{
    Class, ClassMemberKind, Expr, ExprOrSpread, Function, FunctionKind, Name, Param, Pattern,
    PropKey, Span, Stmt,
};
use crate::bytecode::{ClassDesc, Const, Instr, Reg};
use crate::string::ConstStr;

/// Class context passed to constructor compilation.
pub struct ClassInfo {
    /// Compiling the class constructor.
    pub is_constructor: bool,
}

/// The rest parameter of a synthesized derived constructor.
pub const DEFAULT_ARGS: &str = "%args";

fn default_constructor(arena: &crate::arena::Arena, derived: bool, span: Span) -> Function<'_> {
    let (params, body): (&[Param<'_>], &[Stmt<'_>]) = if derived {
        // A hidden name: `super(...%args)` passes the arguments on without iterating them.
        let args = Name(DEFAULT_ARGS);
        let spread = arena.alloc_slice(&[ExprOrSpread {
            expr: Expr::Ident(args, span),
            spread: true,
        }]);
        (
            arena.alloc_slice(&[Param {
                pattern: Pattern::Ident(args, span),
                rest: true,
            }]),
            arena.alloc_slice(&[Stmt::Expr(arena.alloc(Expr::SuperCall(spread, span)), span)]),
        )
    } else {
        (&[], &[])
    };
    Function {
        name: None,
        simple_params: !derived,
        params,
        body,
        kind: if derived {
            FunctionKind::DerivedConstructor
        } else {
            FunctionKind::ClassConstructor
        },
        is_async: false,
        is_generator: false,
        strict: true,
        expression_body: false,
        has_direct_eval: false,
        uses_arguments: false,
        span,
        lazy: None,
    }
}

impl<'s> Compiler<'_, 's> {
    /// Compiles a class definition into `dst` (the constructor).
    #[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
    #[allow(clippy::too_many_lines)] // ClassDefinitionEvaluation is one long ordered algorithm.
    pub(super) fn class(
        &mut self,
        c: &'s Class<'s>,
        dst: Reg,
        name: Option<&Name<'s>>,
    ) -> CResult<()> {
        let saved_strict = self.fr().strict;
        self.f().strict = true;
        let m = self.mark();
        // Class scope: the inner name binding, private names and computed field keys.
        let mut names: Vec<(Name<'s>, BindKind)> = Vec::new();
        if let Some(n) = &c.name {
            names.push((*n, BindKind::Const));
        }
        let mut private: Vec<Name<'s>> = Vec::new();
        for mem in c.members {
            if let PropKey::Private(n) = &mem.key {
                let pn: Name<'s> = self.name(&format!("#{n}"));
                if !private.contains(&pn) {
                    private.push(pn);
                }
            }
        }
        for p in &private {
            names.push((*p, BindKind::Hidden));
        }
        self.open_scope(ScopeKind::Block, &names, false);
        for p in &private {
            let r = self.reg();
            let desc = self.str_const(ConstStr::from(&**p));
            self.emit(Instr::NewPrivateName { dst: r, desc });
            self.init_name(p, r);
            self.free_to(r);
        }
        let heritage = match &c.super_class {
            Some(h) => {
                let r = self.reg();
                self.expr(h, r)?;
                r
            }
            None => Reg::MAX,
        };
        let class_name = c
            .name
            .as_deref()
            .or_else(|| name.map(|n| &**n))
            .map_or_else(ConstStr::empty, ConstStr::from);
        let derived = c.super_class.is_some();
        let ctor_ref = match c.constructor {
            Some(f) => f,
            None => self
                .arena
                .alloc(default_constructor(self.arena, derived, c.span)),
        };
        let info = ClassInfo {
            is_constructor: true,
        };
        let code = self.compile_function_with(ctor_ref, Some(class_name.clone()), Some(&info))?;
        // Class constructors report the class source text.
        let code = Rc::new(crate::bytecode::FunctionCode {
            span: (c.span.start, c.span.end),
            ..Rc::try_unwrap(code).unwrap_or_else(|rc| clone_code(&rc))
        });
        let idx = self.konst(Const::Class(Rc::new(ClassDesc {
            constructor: code,
            name: class_name,
            derived,
        })));
        let ctor = self.regs(2);
        let proto = ctor + 1;
        self.emit(Instr::CreateClass {
            dst: ctor,
            idx,
            heritage,
        });
        // Elements in order: methods are defined now, field keys evaluated now.
        let mut statics: Vec<(usize, Option<Reg>)> = Vec::new();
        for (i, mem) in c.members.iter().enumerate() {
            let target = if mem.is_static { ctor } else { proto };
            match mem.kind {
                ClassMemberKind::Method | ClassMemberKind::Getter | ClassMemberKind::Setter => {
                    let kind = match mem.kind {
                        ClassMemberKind::Getter => 1,
                        ClassMemberKind::Setter => 2,
                        _ => 0,
                    };
                    let Some(f) = &mem.value else { continue };
                    if let PropKey::Private(n) = &mem.key {
                        let pn = format!("#{n}");
                        let code = self.compile_function(f, Some(ConstStr::from(pn.as_str())))?;
                        let ci = self.konst(Const::Function(code));
                        let fr = self.reg();
                        self.emit(Instr::NewClosure { dst: fr, idx: ci });
                        self.emit(Instr::SetHome {
                            func: fr,
                            home: target,
                        });
                        let nr = self.reg();
                        self.load_name(&pn, nr);
                        self.emit(Instr::AddPrivateMethod {
                            ctor,
                            name: nr,
                            func: fr,
                            kind,
                            is_static: mem.is_static,
                        });
                        self.free_to(fr);
                    } else {
                        let k = self.reg();
                        self.property_key(&mem.key, k)?;
                        let name = match &mem.key {
                            PropKey::Name(s) => Some(self.cstr_units(s)),
                            _ => None,
                        };
                        let code = self.compile_function(f, name)?;
                        let ci = self.konst(Const::Function(code));
                        let fr = self.reg();
                        self.emit(Instr::NewClosure { dst: fr, idx: ci });
                        self.emit(Instr::DefineMethod {
                            obj: target,
                            key: k,
                            func: fr,
                            kind,
                            enumerable: false,
                        });
                        self.free_to(k);
                    }
                }
                ClassMemberKind::Field => {
                    // Keep the key in a register that lives until the fields are recorded.
                    let k = self.reg();
                    match &mem.key {
                        PropKey::Private(n) => self.load_name(&format!("#{n}"), k),
                        key => self.property_key(key, k)?,
                    }
                    if mem.is_static {
                        statics.push((i, Some(k)));
                    } else {
                        let init = match &mem.value {
                            Some(f) => {
                                self.field_name = match &mem.key {
                                    PropKey::Private(n) => Some(self.name(&format!("#{n}"))),
                                    key => key.static_name().map(|s| self.name(&s)),
                                };
                                let code = self.compile_function(f, None)?;
                                self.field_name = None;
                                let ci = self.konst(Const::Function(code));
                                let fr = self.reg();
                                self.emit(Instr::NewClosure { dst: fr, idx: ci });
                                self.emit(Instr::SetHome {
                                    func: fr,
                                    home: proto,
                                });
                                fr
                            }
                            None => Reg::MAX,
                        };
                        self.emit(Instr::AddField {
                            ctor,
                            key: k,
                            init,
                            private: matches!(mem.key, PropKey::Private(_)),
                        });
                    }
                }
                ClassMemberKind::StaticBlock => statics.push((i, None)),
            }
        }
        if let Some(n) = &c.name {
            self.init_name(n, ctor);
        }
        // Static fields and blocks, in order, with `this` = the constructor.
        for (i, key) in statics {
            let mem = &c.members[i];
            let sm = self.mark();
            let v = self.reg();
            match &mem.value {
                Some(f) => {
                    if key.is_some() {
                        self.field_name = match &mem.key {
                            PropKey::Private(n) => Some(self.name(&format!("#{n}"))),
                            k => k.static_name().map(|s| self.name(&s)),
                        };
                    }
                    let code = self.compile_function(f, None)?;
                    self.field_name = None;
                    let ci = self.konst(Const::Function(code));
                    let fr = self.regs(2);
                    self.emit(Instr::NewClosure { dst: fr, idx: ci });
                    self.emit(Instr::SetHome {
                        func: fr,
                        home: ctor,
                    });
                    self.emit(Instr::Mov {
                        dst: fr + 1,
                        src: ctor,
                    });
                    self.emit(Instr::Call {
                        dst: v,
                        callee: fr,
                        this: fr + 1,
                        args: fr + 2,
                        argc: 0,
                    });
                }
                None => {
                    self.emit(Instr::LoadUndef { dst: v });
                }
            }
            if let Some(k) = key {
                if matches!(mem.key, PropKey::Private(_)) {
                    self.emit(Instr::DefinePrivate {
                        obj: ctor,
                        name: k,
                        src: v,
                    });
                } else {
                    self.emit(Instr::DefineField {
                        obj: ctor,
                        key: k,
                        src: v,
                    });
                }
            }
            self.free_to(sm);
        }
        self.emit(Instr::Mov { dst, src: ctor });
        self.close_scope();
        self.free_to(m);
        self.f().strict = saved_strict;
        Ok(())
    }
}

fn clone_code(c: &crate::bytecode::FunctionCode) -> crate::bytecode::FunctionCode {
    crate::bytecode::FunctionCode {
        name: c.name.clone(),
        instrs: c.instrs.clone(),
        consts: c.consts.clone(),
        num_regs: c.num_regs,
        length: c.length,
        param_regs: c.param_regs,
        kind: c.kind,
        is_async: c.is_async,
        is_generator: c.is_generator,
        strict: c.strict,
        this_mode: c.this_mode,
        handlers: c.handlers.clone(),
        ics: c
            .ics
            .iter()
            .map(|x| std::cell::Cell::new(x.get()))
            .collect(),
        source: c.source.clone(),
        span: c.span,
        needs_args: c.needs_args,
        script_name: c.script_name.clone(),
        is_class_constructor: c.is_class_constructor,
        is_derived: c.is_derived,
        is_module: c.is_module,
        positions: c.positions.clone(),
        param_names: c.param_names.clone(),
        lazy: None,
        slack: crate::bytecode::Slack::default(),
    }
}
