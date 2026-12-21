//! Module bodies: bindings live in an environment created by the runtime before evaluation.

use std::rc::Rc;

use super::{BindKind, Binding, CResult, Compiler, Loc, Scope, ScopeKind, stmt};
use crate::ast::{ExportDecl, FunctionKind, ImportSpec, Name, Program, Stmt};
use crate::bytecode::{FunctionCode, Instr};
use crate::module::ModuleInfo;
use crate::string::ConstStr;
use crate::value::Atom;

fn request_index(requests: &mut Vec<Rc<str>>, s: &Name) -> usize {
    if let Some(i) = requests.iter().position(|r| **r == **s) {
        return i;
    }
    requests.push(s.clone());
    requests.len() - 1
}

impl Compiler<'_> {
    /// Compiles a module body and its static import / export records.
    ///
    /// # Errors
    ///
    /// * Reserved for compile-time limits.
    #[allow(clippy::too_many_lines)] // Collects every kind of module record in one pass.
    pub fn compile_module(&mut self, program: &Program) -> CResult<(Rc<FunctionCode>, ModuleInfo)> {
        let mut info = ModuleInfo {
            has_tla: program.has_top_level_await,
            ..ModuleInfo::default()
        };
        let mut names: Vec<(Name, BindKind)> = Vec::new();
        // Imports first (their indices are the import binding numbers).
        for s in &program.body {
            match s {
                Stmt::Import(d) => {
                    let req = request_index(&mut info.requests, &d.source);
                    for spec in &d.specifiers {
                        let (local, imported) = match spec {
                            ImportSpec::Default(l) => {
                                (l.clone(), Some(self.atoms.intern_str("default")))
                            }
                            ImportSpec::Namespace(l) => (l.clone(), None),
                            ImportSpec::Named { imported, local } => {
                                (local.clone(), Some(self.atoms.intern_str(imported)))
                            }
                        };
                        let idx = u32::try_from(info.imports.len()).unwrap_or(u32::MAX);
                        info.imports.push((req, imported));
                        names.push((local, BindKind::Import(idx)));
                    }
                }
                Stmt::Export(e) => match &**e {
                    ExportDecl::NamedFrom(_, src)
                    | ExportDecl::All(src)
                    | ExportDecl::AllAs(_, src) => {
                        request_index(&mut info.requests, src);
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        for n in stmt::var_declared_names(&program.body, false) {
            names.push((n, BindKind::Var));
        }
        let fns = stmt::top_function_decls(&program.body);
        for f in &fns {
            names.push((
                f.name.clone().unwrap_or_else(|| Rc::from("*default*")),
                BindKind::Var,
            ));
        }
        names.extend(stmt::lexical_bindings(&program.body));
        let has_default_binding = program.body.iter().any(|s| {
            matches!(s, Stmt::Export(e) if matches!(&**e,
                ExportDecl::DefaultExpr(_) |
ExportDecl::DefaultDecl(Stmt::Class(_) | Stmt::Function(_))))
        });
        if has_default_binding && !names.iter().any(|(n, _)| &**n == "*default*") {
            names.push((Rc::from("*default*"), BindKind::Let));
        }
        // Export records.
        for s in &program.body {
            let Stmt::Export(e) = s else { continue };
            match &**e {
                ExportDecl::Decl(d) => {
                    let mut bound: Vec<Name> = Vec::new();
                    match d {
                        Stmt::Var { decls, .. } => {
                            for dc in decls {
                                let mut v = Vec::new();
                                dc.target.bound_names(&mut v);
                                bound.extend(v.into_iter().map(|(n, _)| n));
                            }
                        }
                        Stmt::Function(f) => bound.extend(f.name.clone()),
                        Stmt::Class(c) => bound.extend(c.name.clone()),
                        _ => {}
                    }
                    for n in bound {
                        let a = self.atoms.intern_str(&n);
                        info.local_exports.push((a, a));
                    }
                }
                ExportDecl::DefaultDecl(d) => {
                    let local = match d {
                        Stmt::Function(f) => f.name.clone(),
                        Stmt::Class(c) => c.name.clone(),
                        _ => None,
                    }
                    .unwrap_or_else(|| Rc::from("*default*"));
                    let ex = self.atoms.intern_str("default");
                    let l = self.atoms.intern_str(&local);
                    info.local_exports.push((ex, l));
                }
                ExportDecl::DefaultExpr(_) => {
                    let ex = self.atoms.intern_str("default");
                    let l = self.atoms.intern_str("*default*");
                    info.local_exports.push((ex, l));
                }
                ExportDecl::Named(specs) => {
                    for sp in specs {
                        let ex = self.atoms.intern_str(&sp.exported);
                        // Re-exporting an import is an indirect export.
                        let import = names.iter().find_map(|(n, k)| match k {
                            BindKind::Import(i) if *n == sp.local => Some(*i),
                            _ => None,
                        });
                        if let Some(i) = import {
                            let (req, imported) = info.imports[i as usize];
                            info.indirect_exports.push((ex, req, imported));
                        } else {
                            let l = self.atoms.intern_str(&sp.local);
                            info.local_exports.push((ex, l));
                        }
                    }
                }
                ExportDecl::NamedFrom(specs, src) => {
                    let req = request_index(&mut info.requests, src);
                    for sp in specs {
                        let ex = self.atoms.intern_str(&sp.exported);
                        let imported = if &*sp.local == "*" {
                            None
                        } else {
                            Some(self.atoms.intern_str(&sp.local))
                        };
                        info.indirect_exports.push((ex, req, imported));
                    }
                }
                ExportDecl::All(src) => {
                    let req = request_index(&mut info.requests, src);
                    info.star_exports.push(req);
                }
                ExportDecl::AllAs(name, src) => {
                    let req = request_index(&mut info.requests, src);
                    let ex = self.atoms.intern_str(name);
                    info.indirect_exports.push((ex, req, None));
                }
            }
        }
        // The module function: every binding lives in the runtime-created environment.
        let mut captures = self.analysis.captures_of_body(&[], &program.body);
        captures.dynamic = true;
        self.push_fn(FunctionKind::Normal, captures, true);
        {
            let f = self.f();
            f.is_module = true;
            f.is_async = program.has_top_level_await;
        }
        let mut scope = Scope::new(ScopeKind::Function);
        scope.has_env = true;
        for (n, k) in &names {
            if scope.bindings.contains_key(n) {
                continue;
            }
            let slot = u16::try_from(scope.env_names.len()).unwrap_or(u16::MAX);
            let flags = u8::from(*k == BindKind::Const) | (u8::from(k.lexical()) << 1);
            scope.env_names.push((n.clone(), flags));
            scope.bindings.insert(
                n.clone(),
                Binding {
                    loc: Loc::Env(slot),
                    kind: *k,
                    initialized: !k.lexical(),
                },
            );
        }
        info.env_names = scope
            .env_names
            .iter()
            .map(|(n, _)| self.atoms.intern_str(n))
            .collect();
        info.env_flags = scope.env_names.iter().map(|(_, f)| *f).collect();
        self.f().scopes.push(scope);
        // Hoisted functions are created by the runtime when the environment is initialized.
        for f in fns {
            let local: Name = f.name.clone().unwrap_or_else(|| Rc::from("*default*"));
            let name = if f.name.is_none() {
                Some(ConstStr::from("default"))
            } else {
                None
            };
            let code = self.compile_function(f, name)?;
            let Some(Loc::Env(slot)) = self
                .fr()
                .scopes
                .last()
                .and_then(|s| s.bindings.get(&local))
                .map(|b| b.loc)
            else {
                continue;
            };
            info.functions.push((slot, code));
        }
        let r = self.reg();
        for s in &program.body {
            self.stmt(s)?;
        }
        self.emit(Instr::LoadUndef { dst: r });
        self.emit(Instr::Return { src: r });
        self.f().scopes.pop();
        let len = u32::try_from(self.source.len()).unwrap_or(u32::MAX);
        let code = self.finish_fn(ConstStr::empty(), 0, 0, (0, len), false, false);
        let _: Option<Atom> = None;
        Ok((code, info))
    }
}
