//! Register-based bytecode.

use std::cell::Cell;
use std::rc::Rc;

use crate::ast::FunctionKind;
use crate::bigint::BigInt;
use crate::string::ConstStr;
use crate::value::Atom;

/// A template literal's string pieces, owned by the compiled code (the template object is
/// cached per site).
#[derive(Debug, Clone)]
pub struct TemplateStrings {
    /// Cooked values (`None` for invalid escapes in tagged templates).
    pub cooked: Vec<Option<Rc<[u16]>>>,
    /// Raw values.
    pub raw: Vec<Rc<[u16]>>,
}

/// A register index within a frame.
pub type Reg = u16;

/// Binary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Exp,
    Shl,
    Shr,
    UShr,
    BitAnd,
    BitOr,
    BitXor,
    Eq,
    NotEq,
    StrictEq,
    StrictNotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    In,
    InstanceOf,
}

/// Unary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum UnOp {
    Neg,
    Plus,
    Not,
    BitNot,
    Typeof,
    Inc,
    Dec,
    ToNumeric,
    ToPropertyKey,
    ToString,
    ToObject,
    /// `ToString(ToPrimitive(x))`: an operand of a `+` chain known to build a string.
    ToPrimString,
}

/// Error constructors for `ThrowError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum ErrorKind {
    Type,
    Reference,
    Syntax,
    Range,
}

/// Defines [`Instr`] together with its compact binary encoding (one tag byte, then each field
/// little endian), used by the code cache.
macro_rules! define_instrs {
    ($( $(#[$meta:meta])* $name:ident $({ $($field:ident : $ty:ty),* $(,)? })? ),* $(,)?) => {
        /// Instructions. Jump targets are absolute instruction indices.
        #[derive(Debug, Clone, Copy)]
        #[allow(missing_docs)]
        pub enum Instr {
            $( $(#[$meta])* $name $({ $($field: $ty),* })? ),*
        }

        impl Instr {
            /// Appends the instruction's encoding to `out`.
            #[allow(unused_assignments, clippy::too_many_lines)]
            pub(crate) fn encode(&self, out: &mut Vec<u8>) {
                let mut tag: u8 = 0;
                $(
                    if let Self::$name $({ $($field),* })? = self {
                        out.push(tag);
                        $( $( Field::put($field, out); )* )?
                        return;
                    }
                    tag += 1;
                )*
            }

            /// Decodes one instruction.
            #[allow(unused_assignments, clippy::too_many_lines)]
            pub(crate) fn decode(r: &mut Reader<'_>) -> Option<Self> {
                let t = r.u8()?;
                let mut tag: u8 = 0;
                $(
                    if t == tag {
                        return Some(Self::$name $({ $($field: Field::get(r)?),* })?);
                    }
                    tag += 1;
                )*
                None
            }
        }
    };
}

/// A little-endian byte reader for decoding cached code.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    pub(crate) fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(s)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    pub(crate) fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| {
            let mut a = [0; 8];
            a.copy_from_slice(b);
            u64::from_le_bytes(a)
        })
    }

    pub(crate) const fn done(&self) -> bool {
        self.at == self.bytes.len()
    }
}

/// An instruction field type with a fixed binary encoding.
pub(crate) trait Field: Sized {
    fn put(&self, out: &mut Vec<u8>);
    fn get(r: &mut Reader<'_>) -> Option<Self>;
}

impl Field for u8 {
    fn put(&self, out: &mut Vec<u8>) {
        out.push(*self);
    }
    fn get(r: &mut Reader<'_>) -> Option<Self> {
        r.u8()
    }
}

impl Field for bool {
    fn put(&self, out: &mut Vec<u8>) {
        out.push(u8::from(*self));
    }
    fn get(r: &mut Reader<'_>) -> Option<Self> {
        r.u8().map(|b| b != 0)
    }
}

impl Field for u16 {
    fn put(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }
    fn get(r: &mut Reader<'_>) -> Option<Self> {
        r.u16()
    }
}

impl Field for u32 {
    fn put(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }
    fn get(r: &mut Reader<'_>) -> Option<Self> {
        r.u32()
    }
}

impl Field for i32 {
    fn put(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }
    fn get(r: &mut Reader<'_>) -> Option<Self> {
        r.u32().map(u32::cast_signed)
    }
}

/// `Field` for a fieldless enum listed in `ALL` order.
macro_rules! enum_field {
    ($ty:ident, [$($v:ident),* $(,)?]) => {
        impl Field for $ty {
            fn put(&self, out: &mut Vec<u8>) {
                const ALL: &[$ty] = &[$($ty::$v),*];
                let i = ALL.iter().position(|x| x == self).unwrap_or(0);
                out.push(u8::try_from(i).unwrap_or(0));
            }
            fn get(r: &mut Reader<'_>) -> Option<Self> {
                const ALL: &[$ty] = &[$($ty::$v),*];
                ALL.get(usize::from(r.u8()?)).copied()
            }
        }
    };
}

enum_field!(
    BinOp,
    [
        Add,
        Sub,
        Mul,
        Div,
        Mod,
        Exp,
        Shl,
        Shr,
        UShr,
        BitAnd,
        BitOr,
        BitXor,
        Eq,
        NotEq,
        StrictEq,
        StrictNotEq,
        Lt,
        Gt,
        LtEq,
        GtEq,
        In,
        InstanceOf,
    ]
);
enum_field!(
    UnOp,
    [
        Neg,
        Plus,
        Not,
        BitNot,
        Typeof,
        Inc,
        Dec,
        ToNumeric,
        ToPropertyKey,
        ToString,
        ToObject,
        ToPrimString,
    ]
);
enum_field!(ErrorKind, [Type, Reference, Syntax, Range]);

define_instrs! {
    Nop,
    Mov {
        dst: Reg,
        src: Reg,
    },
    LoadUndef {
        dst: Reg,
    },
    LoadNull {
        dst: Reg,
    },
    LoadBool {
        dst: Reg,
        value: bool,
    },
    LoadInt {
        dst: Reg,
        value: i32,
    },
    LoadConst {
        dst: Reg,
        idx: u32,
    },
    LoadEmpty {
        dst: Reg,
    },
    LoadThis {
        dst: Reg,
    },
    LoadNewTarget {
        dst: Reg,
    },
    LoadCallee {
        dst: Reg,
    },
    LoadHome {
        dst: Reg,
    },
    LoadGlobalObject {
        dst: Reg,
    },
    /// Throws a `ReferenceError` naming `name` when `src` is empty (TDZ).
    CheckTdz {
        src: Reg,
        name: u32,
    },
    /// Throws when `this` is uninitialized in a derived constructor.
    CheckThis {
        src: Reg,
    },
    /// Throws when a derived constructor's `this` is already initialized.
    CheckThisUninit {
        src: Reg,
    },
    ThrowConstAssign {
        name: u32,
    },
    ThrowError {
        kind: ErrorKind,
        msg: u32,
    },

    GetEnv {
        dst: Reg,
        depth: u16,
        slot: u16,
    },
    SetEnv {
        depth: u16,
        slot: u16,
        src: Reg,
    },
    /// `names`: constant index of the slot names, `flags`: 1 = function variable scope.
    PushEnv {
        size: u16,
        names: u32,
        flags: u8,
    },
    PopEnv,
    /// Replaces the current environment with a fresh copy (per-iteration bindings).
    CopyEnv,
    PushWith {
        obj: Reg,
    },

    GetGlobal {
        dst: Reg,
        name: u32,
        ic: u32,
    },
    /// Like `GetGlobal` but yields `undefined` for unresolvable names (`typeof x`).
    GetGlobalTypeof {
        dst: Reg,
        name: u32,
    },
    SetGlobal {
        name: u32,
        src: Reg,
        ic: u32,
    },
    /// Initializes a global lexical binding.
    InitGlobalLex {
        name: u32,
        src: Reg,
    },
    /// Instantiates script-level declarations: constant index of the declaration list.
    DeclareGlobals {
        idx: u32,
    },
    GetName {
        dst: Reg,
        name: u32,
    },
    GetNameTypeof {
        dst: Reg,
        name: u32,
    },
    /// Resolves `name` for a call: `dst` = function, `dst + 1` = `this` (a `with` object or undefined).
    GetNameCall {
        dst: Reg,
        name: u32,
    },
    SetName {
        name: u32,
        src: Reg,
    },
    /// Initializes a binding found dynamically (eval-declared lexical / var).
    InitName {
        name: u32,
        src: Reg,
    },
    DeleteName {
        dst: Reg,
        name: u32,
    },
    /// Resolves `name` once for a read-modify-write: `dst` = the object environment's binding
    /// object holding it (a `with` object, eval variables or the global object), otherwise
    /// `undefined` (declarative bindings are not deletable, so later accesses resolve again).
    ResolveRef {
        dst: Reg,
        name: u32,
    },
    /// Reads `name` through a reference from `ResolveRef`.
    GetRef {
        dst: Reg,
        base: Reg,
        name: u32,
    },
    /// Writes `name` through a reference from `ResolveRef`.
    SetRef {
        base: Reg,
        name: u32,
        src: Reg,
    },
    /// Sloppy direct eval: declare `var name` in the caller's variable scope.
    EvalDeclareVar {
        name: u32,
        function: bool,
    },
    /// Sloppy direct eval: check `var name` can be declared (every check runs before the
    /// first declaration).
    EvalCheckVar {
        name: u32,
        function: bool,
    },

    Bin {
        op: BinOp,
        dst: Reg,
        a: Reg,
        b: Reg,
    },
    Un {
        op: UnOp,
        dst: Reg,
        src: Reg,
    },
    /// Concatenates the `count` strings in `src..src + count` into one string in `dst`.
    Concat {
        dst: Reg,
        src: Reg,
        count: u16,
    },

    Jmp {
        target: u32,
    },
    JmpTrue {
        cond: Reg,
        target: u32,
    },
    JmpFalse {
        cond: Reg,
        target: u32,
    },
    JmpNullish {
        src: Reg,
        target: u32,
    },
    JmpNotNullish {
        src: Reg,
        target: u32,
    },
    JmpUndefined {
        src: Reg,
        target: u32,
    },
    JmpNotUndefined {
        src: Reg,
        target: u32,
    },
    /// Jumps when `src` is strictly equal to `b` (switch dispatch).
    JmpStrictEq {
        a: Reg,
        b: Reg,
        target: u32,
    },
    /// Compares `a` and `b` with the relational or equality operator `op` and jumps when the
    /// result's truthiness equals `jump_if`.
    JmpCmp {
        op: BinOp,
        a: Reg,
        b: Reg,
        target: u32,
        jump_if: bool,
    },

    /// A new ordinary object with `slots` inline property slots (0 for the default).
    NewObject {
        dst: Reg,
        slots: u8,
    },
    /// A new array with room for `cap` elements (a literal's element count).
    NewArray {
        dst: Reg,
        cap: u16,
    },
    ArrayPush {
        arr: Reg,
        src: Reg,
    },
    ArrayPushHole {
        arr: Reg,
    },
    ArraySpread {
        arr: Reg,
        src: Reg,
    },
    GetProp {
        dst: Reg,
        obj: Reg,
        name: u32,
        ic: u32,
    },
    SetProp {
        obj: Reg,
        name: u32,
        src: Reg,
        ic: u32,
    },
    GetElem {
        dst: Reg,
        obj: Reg,
        key: Reg,
    },
    SetElem {
        obj: Reg,
        key: Reg,
        src: Reg,
    },
    DeleteProp {
        dst: Reg,
        obj: Reg,
        key: Reg,
    },
    /// `CreateDataPropertyOrThrow(obj, key, src)`.
    DefineField {
        obj: Reg,
        key: Reg,
        src: Reg,
    },
    /// Defines a method / getter / setter; `kind`: 0 method, 1 getter, 2 setter;
    /// `enumerable` for object literals.
    DefineMethod {
        obj: Reg,
        key: Reg,
        func: Reg,
        kind: u8,
        enumerable: bool,
    },
    SetFunctionName {
        func: Reg,
        name: Reg,
        prefix: u8,
    },
    /// Copies own enumerable properties of `src` to `dst`, skipping keys in the `excluded` array
    /// register (or none when `excluded == Reg::MAX`).
    CopyDataProps {
        dst: Reg,
        src: Reg,
        excluded: Reg,
    },
    SetProtoLiteral {
        obj: Reg,
        src: Reg,
    },
    /// `base` = the super base (from [`Instr::SuperBase`]), `base + 1` = `this`.
    GetSuper {
        dst: Reg,
        base: Reg,
        key: Reg,
    },
    SetSuper {
        base: Reg,
        key: Reg,
        src: Reg,
    },
    /// Replaces the home object in `dst` with its `[[Prototype]]` (`GetSuperBase`, taken once
    /// the key expression is evaluated and before the key is converted).
    SuperBase {
        dst: Reg,
    },
    GetPrivate {
        dst: Reg,
        obj: Reg,
        name: Reg,
    },
    SetPrivate {
        obj: Reg,
        name: Reg,
        src: Reg,
    },
    DefinePrivate {
        obj: Reg,
        name: Reg,
        src: Reg,
    },
    PrivateIn {
        dst: Reg,
        obj: Reg,
        name: Reg,
    },
    /// Creates a fresh private name (a unique symbol) described by constant `desc`.
    NewPrivateName {
        dst: Reg,
        desc: u32,
    },
    SetHome {
        func: Reg,
        home: Reg,
    },
    /// Adds a private method/accessor to the class constructor's instance list (kind 0 method,
    /// 1 getter, 2 setter), or for `is_static` directly to the constructor.
    AddPrivateMethod {
        ctor: Reg,
        name: Reg,
        func: Reg,
        kind: u8,
        is_static: bool,
    },
    NewRegExp {
        dst: Reg,
        idx: u32,
    },
    NewClosure {
        dst: Reg,
        idx: u32,
    },
    TemplateObject {
        dst: Reg,
        idx: u32,
    },
    /// Creates a class: `dst` = constructor, `dst + 1` = prototype. `heritage` is
    /// `Reg::MAX` without `extends`.
    CreateClass {
        dst: Reg,
        idx: u32,
        heritage: Reg,
    },
    /// Appends an instance field record to a class constructor (`init` is `Reg::MAX` when the
    /// field has no initializer).
    AddField {
        ctor: Reg,
        key: Reg,
        init: Reg,
        private: bool,
    },
    /// Runs the field initializer and private methods for `this` (constructor prologue).
    InitInstance,
    /// Initializes fields of `obj` from the derived constructor in `func` (after `super()`).
    InitFields {
        obj: Reg,
        func: Reg,
    },

    Call {
        dst: Reg,
        callee: Reg,
        this: Reg,
        args: Reg,
        argc: u16,
    },
    CallSpread {
        dst: Reg,
        callee: Reg,
        this: Reg,
        arr: Reg,
    },
    New {
        dst: Reg,
        callee: Reg,
        args: Reg,
        argc: u16,
    },
    NewSpread {
        dst: Reg,
        callee: Reg,
        arr: Reg,
    },
    /// `func` = active function, `func + 1` = `new.target`.
    SuperCall {
        dst: Reg,
        func: Reg,
        args: Reg,
        argc: u16,
    },
    SuperCallSpread {
        dst: Reg,
        func: Reg,
        arr: Reg,
    },
    /// Possible direct eval: `scope` is the constant index of the scope descriptor.
    CallEval {
        dst: Reg,
        callee: Reg,
        args: Reg,
        argc: u16,
        scope: u32,
    },
    CallEvalSpread {
        dst: Reg,
        callee: Reg,
        arr: Reg,
        scope: u32,
    },
    Return {
        src: Reg,
    },
    Throw {
        src: Reg,
    },

    /// `dst` = iterator, `dst + 1` = next method.
    GetIterator {
        dst: Reg,
        obj: Reg,
        is_async: bool,
    },
    /// Calls next; jumps to `done` when finished, else `dst` = value.
    IterNext {
        dst: Reg,
        iter: Reg,
        done: u32,
    },
    /// Calls next and stores the raw result object.
    IterNextRaw {
        dst: Reg,
        iter: Reg,
    },
    /// Reads `done` / `value` of a result object (throwing if not an object).
    IterResult {
        done: Reg,
        value: Reg,
        result: Reg,
    },
    IterDone {
        done: Reg,
        result: Reg,
    },
    IterValue {
        dst: Reg,
        result: Reg,
    },
    IterClose {
        iter: Reg,
    },
    /// Calls `iterator.return` if present (for abrupt completions; errors from it are
    /// suppressed when `quiet`).
    IterCloseQuiet {
        iter: Reg,
    },
    /// For `yield*`: calls `iter[method](value)`; `mode`: 0 next, 1 throw, 2 return. `dst`
    /// receives the result, `done` jumps when the method is missing (`throw`/`return`).
    IterCall {
        dst: Reg,
        iter: Reg,
        mode: u8,
        value: Reg,
        missing: u32,
    },
    ForInStart {
        dst: Reg,
        obj: Reg,
    },
    ForInNext {
        dst: Reg,
        iter: Reg,
        done: u32,
    },

    /// Suspends a freshly called generator (after parameter initialization).
    GeneratorStart,
    /// Yields `src`; on resume `dst` gets the sent value and `dst + 1` the resume mode
    /// (0 next, 1 throw, 2 return).
    Yield {
        dst: Reg,
        src: Reg,
    },
    /// `yield*` in a sync generator: yields the inner result object unchanged.
    YieldRaw {
        dst: Reg,
        src: Reg,
    },
    Await {
        dst: Reg,
        src: Reg,
    },
    /// Re-raises the resume completion stored by `Yield`: mode register `mode`, value `value`.
    ResumeDispatch {
        mode: Reg,
        value: Reg,
        ret_target: u32,
    },

    CreateArguments {
        dst: Reg,
        mapped: bool,
    },
    CreateRest {
        dst: Reg,
        from: u16,
    },
    Catch {
        dst: Reg,
    },
    Debugger,
    ImportMeta {
        dst: Reg,
    },
    DynamicImport {
        dst: Reg,
        src: Reg,
    },
    /// Reads a module import binding (constant index of the import record).
    GetImport {
        dst: Reg,
        idx: u32,
    },
}

impl Instr {
    /// The field holding an atom (a property or binding name), if any.
    pub(crate) const fn atom_field(&mut self) -> Option<&mut u32> {
        match self {
            Self::CheckTdz { name, .. }
            | Self::ThrowConstAssign { name }
            | Self::GetGlobal { name, .. }
            | Self::GetGlobalTypeof { name, .. }
            | Self::SetGlobal { name, .. }
            | Self::InitGlobalLex { name, .. }
            | Self::GetName { name, .. }
            | Self::GetNameTypeof { name, .. }
            | Self::GetNameCall { name, .. }
            | Self::SetName { name, .. }
            | Self::InitName { name, .. }
            | Self::DeleteName { name, .. }
            | Self::ResolveRef { name, .. }
            | Self::GetRef { name, .. }
            | Self::SetRef { name, .. }
            | Self::EvalDeclareVar { name, .. }
            | Self::EvalCheckVar { name, .. }
            | Self::GetProp { name, .. }
            | Self::SetProp { name, .. } => Some(name),
            _ => None,
        }
    }
}

/// Constants referenced by instructions.
/// What an inline cache entry caches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IcKind {
    /// Nothing yet.
    #[default]
    Empty,
    /// An own data property at `slot` of a shaped receiver.
    Own,
    /// A data property at `slot` of the prototype object `holder`.
    Proto,
    /// A getter at `slot` of `holder` (the receiver itself when `holder` is 0).
    Getter,
    /// Adding a property: the receiver moves to shape `holder` and the value goes to `slot`.
    Transition,
    /// A dictionary-mode slot of the global object (the key at `slot` is checked).
    GlobalDict,
    /// The property is on neither the receiver nor its prototypes.
    Absent,
    /// A global lexical binding (`let` / `const` / `class` of a script) at index `slot`.
    GlobalLex,
}

/// One inline cache entry.
///
/// Receiver checks are on `shape` (the receiver's shape + 1); entries that depend on the prototype chain also check the receiver's prototype (`proto`, a cell
/// index + 1, 0 for none) and the runtime's prototype epoch (`epoch`), which changes whenever
/// an object used as a prototype gains, loses or reconfigures a property or changes its own
/// prototype.
#[derive(Debug, Clone, Copy, Default)]
pub struct IcEntry {
    /// The kind.
    pub kind: IcKind,
    /// The receiver's shape + 1.
    pub shape: u32,
    /// The slot index.
    pub slot: u32,
    /// The holder cell index (prototype kinds) or the new shape (transitions).
    pub holder: u32,
    /// The receiver's prototype cell index + 1 (0 for none).
    pub proto: u32,
    /// The prototype epoch the entry was recorded in.
    pub epoch: u32,
}

/// An environment's binding names and flags, shared by every environment a scope creates.
#[derive(Debug)]
pub struct EnvLayout {
    /// Binding names, by slot.
    pub names: Rc<[Atom]>,
    /// Binding flags, by slot (bit 0 const, bit 1 lexical / TDZ).
    pub flags: Rc<[u8]>,
}

#[derive(Debug, Clone)]
pub enum Const {
    /// A number.
    Number(f64),
    /// A string.
    String(ConstStr),
    /// A `BigInt`.
    BigInt(Rc<BigInt>),
    /// A nested function.
    Function(Rc<FunctionCode>),
    /// Template strings (cached per site).
    Template(Rc<TemplateStrings>),
    /// A regular expression literal (pattern, flags).
    RegExp(ConstStr, ConstStr),
    /// Environment slot names and flags.
    Names(Rc<EnvLayout>),
    /// Script declarations for `DeclareGlobals`.
    Globals(Rc<GlobalDecls>),
    /// A scope descriptor for direct eval.
    Scope(Rc<ScopeDesc>),
    /// A class definition.
    Class(Rc<ClassDesc>),
    /// An import record: (module request index, import name or `None` for namespace).
    Import(u32, Option<Atom>),
}

/// Script-level declarations.
#[derive(Debug, Clone, Default)]
pub struct GlobalDecls {
    /// `var` names.
    pub vars: Vec<Atom>,
    /// Function declaration names (closures stored separately by the script code).
    pub functions: Vec<Atom>,
    /// Lexical names: (name, `is_const`).
    pub lexical: Vec<(Atom, bool)>,
    /// Whether this is eval code (configurable bindings).
    pub eval: bool,
}

/// What direct eval needs from the calling context.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // Independent flags.
pub struct ScopeDesc {
    /// Caller is strict.
    pub strict: bool,
    /// Caller allows `new.target`.
    pub new_target: bool,
    /// Caller allows `super.x`.
    pub super_property: bool,
    /// Caller allows `super()`.
    pub super_call: bool,
    /// Caller is a class field initializer.
    pub class_field: bool,
    /// The caller's `this` lives in an environment slot named `%this`.
    pub this_in_env: bool,
    /// Private names visible to the caller.
    pub private_names: Vec<Rc<str>>,
    /// Number of runtime environments between the caller's current env and its function's
    /// variable scope (unused for global code).
    pub in_function: bool,
    /// The eval call is in a non-arrow function's parameter list, where eval code may not
    /// declare `arguments`.
    pub in_params: bool,
    /// The eval call is in an arrow function's parameter list (eval code may not redeclare
    /// its parameters either).
    pub in_arrow_params: bool,
}

/// Class creation data.
#[derive(Debug, Clone)]
pub struct ClassDesc {
    /// The constructor code.
    pub constructor: Rc<FunctionCode>,
    /// The class name.
    pub name: ConstStr,
    /// Whether it extends something.
    pub derived: bool,
}

/// An exception handler range.
#[derive(Debug, Clone, Copy)]
pub struct Handler {
    /// First covered instruction.
    pub start: u32,
    /// One past the last covered instruction.
    pub end: u32,
    /// Handler entry.
    pub target: u32,
    /// Environment depth to restore.
    pub env_depth: u16,
}

/// How `this` is bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThisMode {
    /// Arrow functions.
    Lexical,
    /// Strict functions.
    Strict,
    /// Sloppy functions (coerce `this`).
    Sloppy,
}

/// Compiled function code.
#[allow(clippy::struct_excessive_bools)] // Independent flags.
#[derive(Debug)]
pub struct FunctionCode {
    /// The function's name (may be empty).
    pub name: ConstStr,
    /// Instructions.
    pub instrs: Vec<Instr>,
    /// Constants.
    pub consts: Vec<Const>,
    /// Register count.
    pub num_regs: u16,
    /// Number of formal parameters before the first default or rest (the `length`).
    pub length: u32,
    /// Number of parameter registers (copied from arguments on entry).
    pub param_regs: u16,
    /// Kind.
    pub kind: FunctionKind,
    /// `async`.
    pub is_async: bool,
    /// Generator.
    pub is_generator: bool,
    /// Strict code.
    pub strict: bool,
    /// `this` binding mode.
    pub this_mode: ThisMode,
    /// Exception handlers (innermost first for nested ranges).
    pub handlers: Vec<Handler>,
    /// Inline cache entries, one per property or global access site.
    pub ics: Box<[Cell<IcEntry>]>,
    /// Source text for `Function.prototype.toString`.
    pub source: Option<Rc<str>>,
    /// Byte range of this function in `source`.
    pub span: (u32, u32),
    /// Whether the frame must keep all actual arguments (arguments object / rest).
    pub needs_args: bool,
    /// The script or module name, for errors.
    pub script_name: Rc<str>,
    /// Whether the function is a class constructor (`new` required).
    pub is_class_constructor: bool,
    /// Whether this is a derived class constructor.
    pub is_derived: bool,
    /// Whether the code is a module body.
    pub is_module: bool,
    /// Source positions: (instruction index, byte offset), sparse and ascending.
    pub positions: Vec<(u32, u32)>,
    /// Simple parameter names (for mapped arguments objects).
    pub param_names: Vec<Atom>,
    /// For a function not compiled yet: how to parse and compile it on its first call.
    pub lazy: Option<Box<LazyCode>>,
    /// Slack tracking for the objects this function makes as a constructor.
    pub slack: Slack,
}

/// Slack tracking: how many inline property slots to give the objects a constructor makes,
/// learned from the size its previous instance reached (V8's in-object slack tracking, kept
/// to the last instance).
#[derive(Debug, Default)]
pub struct Slack {
    /// The previous instance's raw cell handle (0 for none; it may have died since, which the
    /// heap detects).
    pub last: Cell<u32>,
    /// Inline slots for the next instance (0 until learned).
    pub slots: Cell<u8>,
}

/// A function compiled on its first call (see [`crate::ast::LazyFunction`]).
#[derive(Debug)]
pub struct LazyCode {
    /// Byte offset where parsing starts again.
    pub offset: u32,
    /// The parser context around the function.
    pub(crate) ctx: crate::parser::Ctx,
    /// The enclosing context is a class static block.
    pub outer_static_block: bool,
    /// The binding identifier, if any.
    pub binding_name: Option<Rc<str>>,
    /// The binding identifier is the function's own binding (a named function expression).
    pub self_binding: bool,
    /// How the names it references from outside resolve.
    pub outer: OuterNames,
    /// Its nested lazy functions from the first parse (dropped once compiled).
    pub inner: std::cell::RefCell<Vec<crate::parser::LazyChild>>,
    /// The compiled code, once compiled.
    pub compiled: std::cell::OnceCell<Rc<FunctionCode>>,
}

/// The resolution of names seen from inside a function compiled later.
#[derive(Debug, Clone, Default)]
pub struct OuterNames {
    /// Names that resolve to something other than `fallback`, sorted.
    pub names: Vec<(Rc<str>, OuterRef)>,
    /// How any other name resolves.
    pub fallback: OuterRef,
    /// An enclosing function is a derived constructor (`this` may be uninitialized).
    pub derived: bool,
}

impl OuterNames {
    /// The resolution of `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> OuterRef {
        self.names
            .binary_search_by(|(a, _)| (**a).cmp(name))
            .map_or(self.fallback, |i| self.names[i].1)
    }
}

/// Where an outer name lives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OuterRef {
    /// A global (or unresolved) name.
    #[default]
    Global,
    /// Looked up dynamically (`with`, sloppy direct `eval`).
    Dynamic,
    /// A module import binding.
    Import(u32),
    /// An environment slot `depth` environments out from the function's closure.
    Env {
        /// Environment hops.
        depth: u16,
        /// Slot.
        slot: u16,
        /// The binding kind.
        kind: crate::compiler::BindKind,
    },
}

impl FunctionCode {
    /// Whether this function can be called with `new`.
    #[must_use]
    pub const fn is_constructor(&self) -> bool {
        matches!(
            self.kind,
            FunctionKind::Normal
                | FunctionKind::ClassConstructor
                | FunctionKind::DerivedConstructor
        ) && !self.is_async
            && !self.is_generator
    }
}
