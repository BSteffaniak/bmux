//! Compiled code as bytes: scripts compiled once can be evaluated again (in any runtime)
//! without parsing or compiling.
//!
//! The encoding is private to this crate version and carries no source text: the source is
//! supplied again on load (it backs `Function.prototype.toString` and error positions).
//! Atoms (property and binding names) are written as strings in a table at the end and
//! interned again on load, so the bytes do not depend on the runtime that compiled them.
//! Inline caches start empty.

use std::collections::BTreeMap;
use std::rc::Rc;

use crate::ast::FunctionKind;
use crate::atoms::Atoms;
use crate::bigint::BigInt;
use crate::bytecode::TemplateStrings;
use crate::bytecode::{
    ClassDesc, Const, Feedback, FunctionCode, GlobalDecls, Handler, LazyCode, OuterNames, OuterRef,
    Reader, ScopeDesc, ThisMode,
};
use crate::compiler::BindKind;
use crate::module::ModuleInfo;
use crate::string::ConstStr;
use crate::value::Atom;

/// The format version written first; bytes with another version are rejected.
const VERSION: u32 = 12;

struct Writer<'a> {
    out: Vec<u8>,
    atoms: &'a Atoms,
    table: BTreeMap<Atom, u32>,
    /// The table's atoms in index order (their text is written at the end).
    strings: Vec<Atom>,
}

impl Writer<'_> {
    fn u8(&mut self, v: u8) {
        self.out.push(v);
    }

    fn bool(&mut self, v: bool) {
        self.out.push(u8::from(v));
    }

    fn u16(&mut self, v: u16) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }

    fn len(&mut self, n: usize) {
        self.u32(u32::try_from(n).unwrap_or(u32::MAX));
    }

    fn units(&mut self, units: &[u16]) {
        self.len(units.len());
        for u in units {
            self.u16(*u);
        }
    }

    fn text(&mut self, s: &str) {
        self.len(s.len());
        self.out.extend_from_slice(s.as_bytes());
    }

    fn atom_index(&mut self, a: Atom) -> u32 {
        let next = u32::try_from(self.table.len()).unwrap_or(u32::MAX);
        *self.table.entry(a).or_insert_with(|| {
            self.strings.push(a);
            next
        })
    }

    fn atom(&mut self, a: Atom) {
        let i = self.atom_index(a);
        self.u32(i);
    }

    fn function(&mut self, f: &FunctionCode) {
        if let Some(c) = f.lazy.as_ref().and_then(|l| l.compiled.get()) {
            let c = c.clone();
            self.function(&c);
            return;
        }
        self.units(f.name.units());
        self.len(f.code.len());
        self.out.extend_from_slice(&f.code);
        self.len(f.names.len());
        for a in &f.names {
            self.atom(*a);
        }
        self.len(f.consts.len());
        for c in &f.consts {
            self.konst(c);
        }
        self.u16(f.num_regs);
        self.u32(f.length);
        self.u16(f.param_regs);
        self.u8(match f.kind {
            FunctionKind::Normal => 0,
            FunctionKind::Arrow => 1,
            FunctionKind::Method => 2,
            FunctionKind::Getter => 3,
            FunctionKind::Setter => 4,
            FunctionKind::ClassConstructor => 5,
            FunctionKind::DerivedConstructor => 6,
            FunctionKind::ClassInitializer => 7,
        });
        self.bool(f.is_async);
        self.bool(f.is_generator);
        self.bool(f.strict);
        self.u8(match f.this_mode {
            ThisMode::Lexical => 0,
            ThisMode::Strict => 1,
            ThisMode::Sloppy => 2,
        });
        self.len(f.handlers().len());
        for h in f.handlers() {
            self.u32(h.start);
            self.u32(h.end);
            self.u32(h.target);
            self.u16(h.env_depth);
        }
        self.u32(f.feedback.props);
        self.u32(f.feedback.globals);
        self.bool(f.source().is_some());
        self.u32(f.span.0);
        self.u32(f.span.1);
        self.bool(f.needs_args);
        self.bool(f.is_class_constructor);
        self.bool(f.is_derived);
        self.bool(f.is_module);
        self.len(f.positions.bytes().len());
        self.out.extend_from_slice(f.positions.bytes());
        self.len(f.param_names().len());
        for a in f.param_names() {
            self.atom(*a);
        }
        self.bool(f.lazy.is_some());
        if let Some(l) = &f.lazy {
            self.lazy(l);
        }
    }

    fn lazy(&mut self, l: &LazyCode) {
        self.u32(l.offset);
        self.u16(l.ctx.bits());
        self.bool(l.outer_static_block);
        // 0 none, 1 a source range, 2 decoded text.
        match &l.binding_name {
            None => self.u8(0),
            Some(crate::bytecode::BindingName::Source { start, len }) => {
                self.u8(1);
                self.u32(*start);
                self.u32(*len);
            }
            Some(crate::bytecode::BindingName::Owned(n)) => {
                self.u8(2);
                self.text(n);
            }
        }
        self.bool(l.self_binding);
        self.outer_ref(l.outer.fallback);
        self.bool(l.outer.derived);
        self.len(l.outer.extra.len());
        for e in &l.outer.extra {
            self.text(e);
        }
        self.len(l.outer.names.len());
        for (n, r) in &l.outer.names {
            self.u32(n.start);
            self.u32(n.len);
            self.outer_ref(*r);
        }
    }

    fn outer_ref(&mut self, r: OuterRef) {
        match r {
            OuterRef::Global => self.u8(0),
            OuterRef::Dynamic => self.u8(1),
            OuterRef::Import(i) => {
                self.u8(2);
                self.u32(i);
            }
            OuterRef::Env { depth, slot, kind } => {
                self.u8(3);
                self.u16(depth);
                self.u16(slot);
                let (k, i) = match kind {
                    BindKind::Var => (0, 0),
                    BindKind::Let => (1, 0),
                    BindKind::Const => (2, 0),
                    BindKind::Class => (3, 0),
                    BindKind::FnName => (4, 0),
                    BindKind::Hidden => (5, 0),
                    BindKind::Import(i) => (6, i),
                };
                self.u8(k);
                self.u32(i);
            }
        }
    }

    fn konst(&mut self, c: &Const) {
        match c {
            Const::Number(n) => {
                self.u8(0);
                self.out.extend_from_slice(&n.to_bits().to_le_bytes());
            }
            Const::String(s) => {
                self.u8(1);
                self.units(s.units());
            }
            Const::BigInt(b) => {
                self.u8(2);
                self.text(&b.to_string_radix(16));
            }
            Const::Function(f) => {
                self.u8(3);
                self.function(f);
            }
            Const::Template(t) => {
                self.u8(4);
                self.len(t.cooked.len());
                for c in &t.cooked {
                    self.bool(c.is_some());
                    if let Some(c) = c {
                        self.units(c);
                    }
                }
                self.len(t.raw.len());
                for r in &t.raw {
                    self.units(r);
                }
            }
            Const::RegExp(p, fl) => {
                self.u8(5);
                self.units(p.units());
                self.units(fl.units());
            }
            Const::Names(layout) => {
                let (names, flags) = (&layout.names, &layout.flags);
                self.u8(6);
                self.len(names.len());
                for a in names.iter() {
                    self.atom(*a);
                }
                self.len(flags.len());
                self.out.extend_from_slice(flags);
            }
            Const::Globals(g) => {
                self.u8(7);
                self.len(g.vars.len());
                for a in &g.vars {
                    self.atom(*a);
                }
                self.len(g.functions.len());
                for a in &g.functions {
                    self.atom(*a);
                }
                self.len(g.lexical.len());
                for (a, c) in &g.lexical {
                    self.atom(*a);
                    self.bool(*c);
                }
                self.bool(g.eval);
            }
            Const::Scope(d) => {
                self.u8(8);
                for b in [
                    d.strict,
                    d.new_target,
                    d.super_property,
                    d.super_call,
                    d.class_field,
                    d.this_in_env,
                    d.in_function,
                    d.in_params,
                    d.in_arrow_params,
                ] {
                    self.bool(b);
                }
                self.len(d.private_names.len());
                for n in &d.private_names {
                    self.text(n);
                }
            }
            Const::Class(c) => {
                self.u8(9);
                self.function(&c.constructor);
                self.units(c.name.units());
                self.bool(c.derived);
            }
            Const::Import(i, a) => {
                self.u8(10);
                self.u32(*i);
                self.bool(a.is_some());
                if let Some(a) = a {
                    self.atom(*a);
                }
            }
        }
    }
}

impl Writer<'_> {
    fn module_info(&mut self, info: &ModuleInfo) {
        self.len(info.env_names.len());
        for a in &info.env_names {
            self.atom(*a);
        }
        self.len(info.env_flags.len());
        self.out.extend_from_slice(&info.env_flags);
        self.len(info.requests.len());
        for r in &info.requests {
            self.text(r);
        }
        self.len(info.imports.len());
        for (req, name) in &info.imports {
            self.len(*req);
            self.opt_atom(*name);
        }
        self.len(info.local_exports.len());
        for (ex, local) in &info.local_exports {
            self.atom(*ex);
            self.atom(*local);
        }
        self.len(info.indirect_exports.len());
        for (ex, req, name) in &info.indirect_exports {
            self.atom(*ex);
            self.len(*req);
            self.opt_atom(*name);
        }
        self.len(info.star_exports.len());
        for r in &info.star_exports {
            self.len(*r);
        }
        self.len(info.functions.len());
        for (slot, f) in &info.functions {
            self.u16(*slot);
            self.function(f);
        }
        self.bool(info.has_tla);
    }

    fn opt_atom(&mut self, a: Option<Atom>) {
        self.bool(a.is_some());
        if let Some(a) = a {
            self.atom(a);
        }
    }
}

fn finish(code: &FunctionCode, atoms: &Atoms, info: Option<&ModuleInfo>) -> Vec<u8> {
    let mut w = Writer {
        out: Vec::new(),
        atoms,
        table: BTreeMap::new(),
        strings: Vec::new(),
    };
    w.u32(VERSION);
    w.bool(info.is_some());
    w.text(code.script_name());
    w.function(code);
    if let Some(info) = info {
        w.module_info(info);
    }
    let strings = std::mem::take(&mut w.strings);
    let at = w.out.len();
    w.len(strings.len());
    let atoms = w.atoms;
    for a in &strings {
        w.units(atoms.string(*a).map_or(&[][..], |s| s.units()));
    }
    w.u32(u32::try_from(at).unwrap_or(u32::MAX));
    w.out
}

/// Serializes a compiled script.
#[must_use]
pub fn serialize(code: &FunctionCode, atoms: &Atoms) -> Vec<u8> {
    finish(code, atoms, None)
}

/// Serializes a compiled module with its static module record.
#[must_use]
pub fn serialize_module(code: &FunctionCode, info: &ModuleInfo, atoms: &Atoms) -> Vec<u8> {
    finish(code, atoms, Some(info))
}

struct Loader<'a, 'b> {
    r: Reader<'a>,
    atoms: &'b [Atom],
    /// The script with its source, and without (for functions written without one).
    script: Rc<crate::bytecode::Script>,
    bare: Rc<crate::bytecode::Script>,
}

impl Loader<'_, '_> {
    fn len(&mut self) -> Option<usize> {
        self.r.u32().map(|n| n as usize)
    }

    fn bool(&mut self) -> Option<bool> {
        self.r.u8().map(|b| b != 0)
    }

    fn units(&mut self) -> Option<Vec<u16>> {
        let n = self.len()?;
        let bytes = self.r.take(n.checked_mul(2)?)?;
        Some(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect(),
        )
    }

    fn text(&mut self) -> Option<String> {
        let n = self.len()?;
        String::from_utf8(self.r.take(n)?.to_vec()).ok()
    }

    fn atom(&mut self) -> Option<Atom> {
        self.atoms.get(self.r.u32()? as usize).copied()
    }

    fn atoms(&mut self) -> Option<Vec<Atom>> {
        let n = self.len()?;
        (0..n).map(|_| self.atom()).collect()
    }

    fn function(&mut self) -> Option<Rc<FunctionCode>> {
        let name = ConstStr::from_units(self.units()?);
        let n = self.len()?;
        let code: Box<[u8]> = self.r.take(n)?.into();
        let names = self.atoms()?.into_boxed_slice();
        let n = self.len()?;
        let mut consts = Vec::with_capacity(n.min(1 << 20));
        for _ in 0..n {
            consts.push(self.konst()?);
        }
        let num_regs = self.r.u16()?;
        let length = self.r.u32()?;
        let param_regs = self.r.u16()?;
        let kind = match self.r.u8()? {
            0 => FunctionKind::Normal,
            1 => FunctionKind::Arrow,
            2 => FunctionKind::Method,
            3 => FunctionKind::Getter,
            4 => FunctionKind::Setter,
            5 => FunctionKind::ClassConstructor,
            6 => FunctionKind::DerivedConstructor,
            7 => FunctionKind::ClassInitializer,
            _ => return None,
        };
        let is_async = self.bool()?;
        let is_generator = self.bool()?;
        let strict = self.bool()?;
        let this_mode = match self.r.u8()? {
            0 => ThisMode::Lexical,
            1 => ThisMode::Strict,
            2 => ThisMode::Sloppy,
            _ => return None,
        };
        let n = self.len()?;
        let mut handlers = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            handlers.push(Handler {
                start: self.r.u32()?,
                end: self.r.u32()?,
                target: self.r.u32()?,
                env_depth: self.r.u16()?,
            });
        }
        let feedback = Feedback::new(self.r.u32()?, self.r.u32()?);
        let has_source = self.bool()?;
        let span = (self.r.u32()?, self.r.u32()?);
        // Spans index the source (`Function.prototype.toString`, lazy compilation).
        let src = self.script.source.as_deref().unwrap_or("");
        if span.0 > span.1
            || !src.is_char_boundary(span.0 as usize)
            || !src.is_char_boundary(span.1 as usize)
        {
            return None;
        }
        let needs_args = self.bool()?;
        let is_class_constructor = self.bool()?;
        let is_derived = self.bool()?;
        let is_module = self.bool()?;
        let n = self.len()?;
        let positions = crate::bytecode::Positions::from_bytes(self.r.take(n)?)?;
        let param_names = self.atoms()?;
        let lazy = if self.bool()? {
            Some(Box::new(self.lazy()?))
        } else {
            None
        };
        let f = FunctionCode {
            name,
            code,
            names,
            consts: consts.into(),
            num_regs,
            length,
            param_regs,
            kind,
            is_async,
            is_generator,
            strict,
            this_mode,
            extra: crate::bytecode::Extra::new(handlers.into(), param_names.into()),
            feedback,
            script: if has_source {
                self.script.clone()
            } else {
                self.bare.clone()
            },
            span,
            needs_args,
            is_class_constructor,
            is_derived,
            is_module,
            positions,
            lazy,
            slack: crate::bytecode::Slack::default(),
        };
        // Bytes from outside are checked before anything runs them.
        crate::bytecode::verify::verify(&f).ok()?;
        crate::bytecode::stats::note_function(0, f.code.len(), 0, f.meta_bytes());
        Some(Rc::new(f))
    }

    fn lazy(&mut self) -> Option<LazyCode> {
        let offset = self.r.u32()?;
        let ctx = crate::parser::Ctx::from_bits(self.r.u16()?);
        let outer_static_block = self.bool()?;
        let binding_name = match self.r.u8()? {
            0 => None,
            1 => {
                let (start, len) = (self.r.u32()?, self.r.u32()?);
                // The range must name text of this script's source (damaged bytes are rejected).
                let source = self.script.source.as_deref()?;
                source.get(start as usize..(start as usize).checked_add(len as usize)?)?;
                Some(crate::bytecode::BindingName::Source { start, len })
            }
            2 => Some(crate::bytecode::BindingName::Owned(Rc::from(
                self.text()?.as_str(),
            ))),
            _ => return None,
        };
        let self_binding = self.bool()?;
        let fallback = self.outer_ref()?;
        let derived = self.bool()?;
        let n = self.len()?;
        let mut extra = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            extra.push(Rc::<str>::from(self.text()?.as_str()));
        }
        let n = self.len()?;
        let mut names = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let start = self.r.u32()?;
            let len = self.r.u32()?;
            names.push((
                crate::bytecode::SourceName { start, len },
                self.outer_ref()?,
            ));
        }
        Some(LazyCode {
            offset,
            ctx,
            outer_static_block,
            binding_name,
            self_binding,
            outer: OuterNames {
                names: names.into_boxed_slice(),
                extra: extra.into_boxed_slice(),
                fallback,
                derived,
            },
            inner: std::cell::RefCell::default(),
            compiled: std::cell::OnceCell::new(),
        })
    }

    fn outer_ref(&mut self) -> Option<OuterRef> {
        Some(match self.r.u8()? {
            0 => OuterRef::Global,
            1 => OuterRef::Dynamic,
            2 => OuterRef::Import(self.r.u32()?),
            3 => {
                let depth = self.r.u16()?;
                let slot = self.r.u16()?;
                let k = self.r.u8()?;
                let i = self.r.u32()?;
                let kind = match k {
                    0 => BindKind::Var,
                    1 => BindKind::Let,
                    2 => BindKind::Const,
                    3 => BindKind::Class,
                    4 => BindKind::FnName,
                    5 => BindKind::Hidden,
                    6 => BindKind::Import(i),
                    _ => return None,
                };
                OuterRef::Env { depth, slot, kind }
            }
            _ => return None,
        })
    }

    fn konst(&mut self) -> Option<Const> {
        Some(match self.r.u8()? {
            0 => Const::Number(f64::from_bits(self.r.u64()?)),
            1 => Const::String(ConstStr::from_units(self.units()?)),
            2 => Const::BigInt(Rc::new(BigInt::parse_digits(&self.text()?, 16)?)),
            3 => Const::Function(self.function()?),
            4 => {
                let n = self.len()?;
                let mut cooked = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    cooked.push(if self.bool()? {
                        Some(Rc::from(self.units()?))
                    } else {
                        None
                    });
                }
                let n = self.len()?;
                let mut raw = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    raw.push(Rc::from(self.units()?));
                }
                Const::Template(Rc::new(TemplateStrings { cooked, raw }))
            }
            5 => Const::RegExp(
                ConstStr::from_units(self.units()?),
                ConstStr::from_units(self.units()?),
            ),
            6 => {
                let names = self.atoms()?;
                let n = self.len()?;
                let flags = self.r.take(n)?.to_vec();
                Const::Names(Rc::new(crate::bytecode::EnvLayout {
                    names: Rc::from(names),
                    flags: Rc::from(flags),
                }))
            }
            7 => {
                let vars = self.atoms()?;
                let functions = self.atoms()?;
                let n = self.len()?;
                let mut lexical = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    lexical.push((self.atom()?, self.bool()?));
                }
                let eval = self.bool()?;
                Const::Globals(Rc::new(GlobalDecls {
                    vars,
                    functions,
                    lexical,
                    eval,
                }))
            }
            8 => {
                let mut b = [false; 9];
                for x in &mut b {
                    *x = self.bool()?;
                }
                let n = self.len()?;
                let mut private_names = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    private_names.push(Rc::from(self.text()?));
                }
                Const::Scope(Rc::new(ScopeDesc {
                    strict: b[0],
                    new_target: b[1],
                    super_property: b[2],
                    super_call: b[3],
                    class_field: b[4],
                    this_in_env: b[5],
                    in_function: b[6],
                    in_params: b[7],
                    in_arrow_params: b[8],
                    private_names,
                }))
            }
            9 => {
                let constructor = self.function()?;
                let name = ConstStr::from_units(self.units()?);
                let derived = self.bool()?;
                Const::Class(Rc::new(ClassDesc {
                    constructor,
                    name,
                    derived,
                }))
            }
            10 => {
                let i = self.r.u32()?;
                let a = if self.bool()? {
                    Some(self.atom()?)
                } else {
                    None
                };
                Const::Import(i, a)
            }
            _ => return None,
        })
    }
}

impl Loader<'_, '_> {
    #[allow(clippy::option_option)] // Outer: malformed input; inner: the optional name.
    fn opt_atom(&mut self) -> Option<Option<Atom>> {
        Some(if self.bool()? {
            Some(self.atom()?)
        } else {
            None
        })
    }

    fn module_info(&mut self) -> Option<ModuleInfo> {
        let env_names = self.atoms()?;
        let n = self.len()?;
        let env_flags = self.r.take(n)?.to_vec();
        let n = self.len()?;
        let mut requests = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            requests.push(Rc::from(self.text()?));
        }
        let n = self.len()?;
        let mut imports = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            imports.push((self.len()?, self.opt_atom()?));
        }
        let n = self.len()?;
        let mut local_exports = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            local_exports.push((self.atom()?, self.atom()?));
        }
        let n = self.len()?;
        let mut indirect_exports = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            indirect_exports.push((self.atom()?, self.len()?, self.opt_atom()?));
        }
        let n = self.len()?;
        let mut star_exports = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            star_exports.push(self.len()?);
        }
        let n = self.len()?;
        let mut functions = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            functions.push((self.r.u16()?, self.function()?));
        }
        let has_tla = self.bool()?;
        Some(ModuleInfo {
            env_names,
            env_flags,
            requests,
            imports,
            local_exports,
            indirect_exports,
            star_exports,
            functions,
            has_tla,
        })
    }
}

fn load(
    bytes: &[u8],
    atoms: &mut Atoms,
    source: &str,
) -> Option<(Rc<FunctionCode>, Option<ModuleInfo>)> {
    let table_at = bytes.len().checked_sub(4)?;
    let at = u32::from_le_bytes(bytes[table_at..].try_into().ok()?) as usize;
    let mut tr = Reader::new(bytes.get(at..table_at)?);
    let n = tr.u32()? as usize;
    let mut table = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let len = tr.u32()? as usize;
        let raw = tr.take(len.checked_mul(2)?)?;
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        table.push(atoms.intern(&units));
    }
    let mut l = Loader {
        r: Reader::new(bytes.get(..at)?),
        atoms: &table,
        script: Rc::new(crate::bytecode::Script {
            source: None,
            name: Rc::from(""),
            from_cache: true,
        }),
        bare: Rc::new(crate::bytecode::Script {
            source: None,
            name: Rc::from(""),
            from_cache: true,
        }),
    };
    if l.r.u32()? != VERSION {
        return None;
    }
    let module = l.bool()?;
    let name: Rc<str> = Rc::from(l.text()?);
    l.script = Rc::new(crate::bytecode::Script {
        source: Some(Rc::from(source)),
        name: name.clone(),
        from_cache: true,
    });
    l.bare = Rc::new(crate::bytecode::Script {
        source: None,
        name,
        from_cache: true,
    });
    let code = l.function()?;
    // A script or module body runs as it is: it cannot be a placeholder compiled on a call.
    if code.lazy.is_some() {
        return None;
    }
    let info = if module { Some(l.module_info()?) } else { None };
    // The environments the code reaches outside itself: none around a script, the module
    // environment (sized by the record) around a module.
    let needs = crate::bytecode::verify::ScopeCheck::default()
        .needs(&code)
        .ok()?
        .unwrap_or_default();
    let room = info
        .as_ref()
        .map_or(&[][..], |i| std::slice::from_ref(&i.env_flags));
    if needs.len() > room.len()
        || needs
            .iter()
            .zip(room)
            .any(|(&n, flags)| n as usize > flags.len())
    {
        return None;
    }
    l.r.done().then_some((code, info))
}

/// Loads a script serialized by [`serialize`], interning its names in `atoms`.
///
/// `source` must be the source text the code was compiled from. Returns `None` for malformed
/// bytes, module bytes, or bytes from another format version.
#[must_use]
pub fn deserialize(bytes: &[u8], atoms: &mut Atoms, source: &str) -> Option<Rc<FunctionCode>> {
    match load(bytes, atoms, source)? {
        (code, None) => Some(code),
        (_, Some(_)) => None,
    }
}

/// Loads a module serialized by [`serialize_module`] (see [`deserialize`]).
#[must_use]
pub fn deserialize_module(
    bytes: &[u8],
    atoms: &mut Atoms,
    source: &str,
) -> Option<(Rc<FunctionCode>, ModuleInfo)> {
    match load(bytes, atoms, source)? {
        (code, Some(info)) => Some((code, info)),
        (_, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Compiler;
    use crate::parser::{ParseOptions, parse};

    #[test]
    fn round_trips_through_a_fresh_atom_table() {
        let src = "var t = `a${1}b`; class A { #x = 1; get y() { return this.#x; } } \
                   function f(a, ...r) { try { return a + r.length + 10n; } catch { return /x/g; } } \
                   label: for (let i = 0; i < 3; i++) { if (i) break label; } f(1, 2, 3)";
        let arena = crate::arena::Arena::new();
        let program = parse(src, &arena, ParseOptions::default()).unwrap();
        let mut atoms = Atoms::new();
        let mut c = Compiler::new(&mut atoms, &arena, src, Rc::from(src), Rc::from("t.js"));
        let code = c.compile_program(&program).unwrap();
        drop(c);
        let bytes = serialize(&code, &atoms);
        let mut fresh = Atoms::new();
        fresh.intern_str("shift the atom numbering");
        let back = deserialize(&bytes, &mut fresh, src).unwrap();
        assert_eq!(serialize(&back, &fresh), bytes);
        assert_eq!(back.code, code.code);
        assert!(deserialize(&bytes[..bytes.len() - 1], &mut fresh, src).is_none());
    }

    #[test]
    fn modules_round_trip_with_their_records() {
        let src = "import d, { a as b } from './x.js'; export * from './y.js'; \
                   export { b as c }; export function f() { return d + b; } export const k = 1;";
        let arena = crate::arena::Arena::new();
        let program = parse(
            src,
            &arena,
            ParseOptions {
                module: true,
                ..ParseOptions::default()
            },
        )
        .unwrap();
        let mut atoms = Atoms::new();
        let mut c = Compiler::new(&mut atoms, &arena, src, Rc::from(src), Rc::from("m.js"));
        let (code, info) = c.compile_module(&program).unwrap();
        drop(c);
        let bytes = serialize_module(&code, &info, &atoms);
        let mut fresh = Atoms::new();
        let (back, back_info) = deserialize_module(&bytes, &mut fresh, src).unwrap();
        assert_eq!(serialize_module(&back, &back_info, &fresh), bytes);
        assert_eq!(back_info.requests, info.requests);
        assert!(deserialize(&bytes, &mut fresh, src).is_none());
    }
}
