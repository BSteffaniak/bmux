//! Register-based bytecode.

use std::cell::{Cell, OnceCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crate::ast::FunctionKind;
use crate::bigint::BigInt;
use crate::string::ConstStr;
use crate::value::Atom;

/// A template literal's string pieces, owned by the compiled code (the template object is
/// cached per site).
#[derive(Debug, Clone)]
pub struct TemplateStrings {
    /// Cooked values (`None` for invalid escapes in tagged templates).
    pub cooked: Vec<Option<Arc<[u16]>>>,
    /// Raw values.
    pub raw: Vec<Arc<[u16]>>,
}
pub mod encode;
pub mod verify;

pub use verify::VerifyError;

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

/// The binary operators [`Instr::BinImm`] takes with a small integer as the right operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum ImmOp {
    Add,
    Sub,
    Mul,
    Mod,
    Shl,
    Shr,
    UShr,
    BitAnd,
    BitOr,
    BitXor,
    StrictEq,
    StrictNotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,
}

impl ImmOp {
    /// The operator as a [`BinOp`].
    #[must_use]
    pub const fn bin_op(self) -> BinOp {
        match self {
            Self::Add => BinOp::Add,
            Self::Sub => BinOp::Sub,
            Self::Mul => BinOp::Mul,
            Self::Mod => BinOp::Mod,
            Self::Shl => BinOp::Shl,
            Self::Shr => BinOp::Shr,
            Self::UShr => BinOp::UShr,
            Self::BitAnd => BinOp::BitAnd,
            Self::BitOr => BinOp::BitOr,
            Self::BitXor => BinOp::BitXor,
            Self::StrictEq => BinOp::StrictEq,
            Self::StrictNotEq => BinOp::StrictNotEq,
            Self::Lt => BinOp::Lt,
            Self::Gt => BinOp::Gt,
            Self::LtEq => BinOp::LtEq,
            Self::GtEq => BinOp::GtEq,
        }
    }

    /// The `ImmOp` for `op`, if it has one.
    #[must_use]
    pub const fn of(op: BinOp) -> Option<Self> {
        Some(match op {
            BinOp::Add => Self::Add,
            BinOp::Sub => Self::Sub,
            BinOp::Mul => Self::Mul,
            BinOp::Mod => Self::Mod,
            BinOp::Shl => Self::Shl,
            BinOp::Shr => Self::Shr,
            BinOp::UShr => Self::UShr,
            BinOp::BitAnd => Self::BitAnd,
            BinOp::BitOr => Self::BitOr,
            BinOp::BitXor => Self::BitXor,
            BinOp::StrictEq => Self::StrictEq,
            BinOp::StrictNotEq => Self::StrictNotEq,
            BinOp::Lt => Self::Lt,
            BinOp::Gt => Self::Gt,
            BinOp::LtEq => Self::LtEq,
            BinOp::GtEq => Self::GtEq,
            _ => return None,
        })
    }
}

/// A `typeof` result, in `runtime::ops::TYPEOF_NAMES` order (see [`Instr::JmpTypeof`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum TypeofKind {
    Undefined,
    Object,
    Boolean,
    Number,
    String,
    Symbol,
    Bigint,
    Function,
}

impl TypeofKind {
    /// The kind whose `typeof` string is `units`, if any.
    #[must_use]
    pub fn of_name(units: &[u16]) -> Option<Self> {
        const ALL: [(TypeofKind, &str); 8] = [
            (TypeofKind::Undefined, "undefined"),
            (TypeofKind::Object, "object"),
            (TypeofKind::Boolean, "boolean"),
            (TypeofKind::Number, "number"),
            (TypeofKind::String, "string"),
            (TypeofKind::Symbol, "symbol"),
            (TypeofKind::Bigint, "bigint"),
            (TypeofKind::Function, "function"),
        ];
        ALL.iter()
            .find(|(_, n)| {
                n.len() == units.len() && n.bytes().zip(units).all(|(b, &u)| u16::from(b) == u)
            })
            .map(|&(k, _)| k)
    }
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

/// A register operand that may be [`Reg::MAX`] for "none".
pub type OptReg = u16;
/// The first register of a block whose length another operand gives (checked with the
/// block, so it may equal the register count for an empty block).
pub type RegBlock = u16;
/// An environment slot: two bytes even in a narrow instruction (big scopes have hundreds of
/// bindings, and a slot alone should not make the instruction wide).
pub type Slot16 = u16;
/// A small signed immediate: two bytes even in a narrow instruction (bit masks such as `0xff`
/// should not make an instruction wide).
pub type Imm16 = i16;
/// A jump target: an instruction index while compiling, a byte offset in encoded code.
pub type Label = u32;
/// A property or binding name: an atom while compiling, an index into
/// [`FunctionCode::names`] in encoded code.
pub type NameIx = u32;
/// An index into [`FunctionCode::consts`].
pub type ConstIx = u32;
/// An inline cache site: a per-function site number while compiling, an index into the
/// function's feedback of the site's kind in encoded code.
pub type IcIx = u32;

/// A fieldless operand type with a small, dense index: folded into the opcode, or one byte.
pub(crate) trait Fold: Copy + Sized {
    /// The number of values.
    const COUNT: u8;
    /// The value's index.
    fn index(self) -> u8;
    /// The value at `i`.
    fn from_index(i: u8) -> Option<Self>;
}

/// `Fold` for a fieldless enum listed in `ALL` order.
macro_rules! fold_enum {
    ($ty:ident, [$($v:ident),* $(,)?]) => {
        impl Fold for $ty {
            #[allow(clippy::cast_possible_truncation)] // Fewer than 256 values.
            const COUNT: u8 = [$($ty::$v),*].len() as u8;
            // `ALL` lists the values in declaration order (a test checks it).
            fn index(self) -> u8 {
                self as u8
            }
            fn from_index(i: u8) -> Option<Self> {
                const ALL: &[$ty] = &[$($ty::$v),*];
                ALL.get(usize::from(i)).copied()
            }
        }
    };
}

fold_enum!(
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
fold_enum!(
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
fold_enum!(
    ImmOp,
    [
        Add,
        Sub,
        Mul,
        Mod,
        Shl,
        Shr,
        UShr,
        BitAnd,
        BitOr,
        BitXor,
        StrictEq,
        StrictNotEq,
        Lt,
        Gt,
        LtEq,
        GtEq,
    ]
);
fold_enum!(
    TypeofKind,
    [
        Undefined, Object, Boolean, Number, String, Symbol, Bigint, Function
    ]
);
fold_enum!(ErrorKind, [Type, Reference, Syntax, Range]);

impl Fold for bool {
    const COUNT: u8 = 2;
    fn index(self) -> u8 {
        u8::from(self)
    }
    fn from_index(i: u8) -> Option<Self> {
        match i {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

/// What an operand is, for the verifier and for rewriting operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OperandKind {
    /// A jump target.
    Label,
    /// A name.
    Name,
    /// A constant.
    Const,
    /// An inline cache site.
    Ic,
}

/// The width of an unsigned scaled operand.
pub(crate) const fn need_u(v: u32) -> usize {
    if v <= 0xFF {
        1
    } else if v <= 0xFFFF {
        2
    } else {
        4
    }
}

/// The width of a signed scaled operand.
pub(crate) const fn need_i(v: i32) -> usize {
    if v >= i8::MIN as i32 && v <= i8::MAX as i32 {
        1
    } else if v >= i16::MIN as i32 && v <= i16::MAX as i32 {
        2
    } else {
        4
    }
}

/// The byte at `at`. Trusted reads (`T`) skip the bounds check: they decode only verified
/// code, every instruction of which lies inside it (see [`Instr::decode_trusted`]).
#[inline(always)] // Measured: the dispatch loop's decoding must fold to constants.
#[allow(clippy::inline_always)]
fn byte<const T: bool>(b: &[u8], at: usize) -> Option<u8> {
    if T {
        debug_assert!(at < b.len());
        // SAFETY: only `decode_trusted` passes `T`, whose callers guarantee `at` is inside a
        // verified instruction.
        Some(unsafe { *b.get_unchecked(at) })
    } else {
        b.get(at).copied()
    }
}

#[inline(always)] // Measured: the dispatch loop's decoding must fold to constants.
#[allow(clippy::inline_always)]
fn get_u<const W: usize, const T: bool>(b: &[u8], p: &mut usize) -> Option<u32> {
    let at = *p;
    let v = match W {
        1 => u32::from(byte::<T>(b, at)?),
        2 => u32::from(u16::from_le_bytes([
            byte::<T>(b, at)?,
            byte::<T>(b, at + 1)?,
        ])),
        _ => u32::from_le_bytes([
            byte::<T>(b, at)?,
            byte::<T>(b, at + 1)?,
            byte::<T>(b, at + 2)?,
            byte::<T>(b, at + 3)?,
        ]),
    };
    *p = at + W;
    Some(v)
}

#[inline(always)] // Measured: the dispatch loop's decoding must fold to constants.
#[allow(clippy::inline_always)]
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // Sign extension.
fn get_i<const W: usize, const T: bool>(b: &[u8], p: &mut usize) -> Option<i32> {
    let v = get_u::<W, T>(b, p)?;
    Some(match W {
        1 => i32::from(v as u8 as i8),
        2 => i32::from(v as u16 as i16),
        _ => v as i32,
    })
}

/// Writes the low `W` bytes of `v` (little endian) at `buf[n..]`.
#[inline(always)] // Measured: the dispatch loop's decoding must fold to constants.
#[allow(clippy::inline_always)]
fn put_w<const W: usize>(v: u32, buf: &mut [u8; 32], n: usize) {
    buf[n..n + W].copy_from_slice(&v.to_le_bytes()[..W]);
}

/// Per-field code of [`define_instrs`], chosen by the field's type token (`[fold]` fields are
/// folded into the opcode and take no bytes).
macro_rules! op_field {
    (count [fold] $t:ident) => {
        <$t as Fold>::COUNT
    };
    (count [] $t:ident) => {
        1
    };

    (size [fold] $t:ident, $w:expr) => {
        0
    };
    (size [] u8, $w:expr) => {
        1
    };
    (size [] bool, $w:expr) => {
        1
    };
    (size [] Slot16, $w:expr) => {
        if $w == 1 { 2 } else { $w }
    };
    (size [] Imm16, $w:expr) => {
        if $w == 1 { 2 } else { $w }
    };
    (size [] ErrorKind, $w:expr) => {
        1
    };
    (size [] $t:ident, $w:expr) => {
        $w
    };

    (need [fold] $t:ident, $v:expr) => {
        1
    };
    (need [] u8, $v:expr) => {
        1
    };
    (need [] bool, $v:expr) => {
        1
    };
    (need [] Slot16, $v:expr) => {
        1
    };
    (need [] Imm16, $v:expr) => {
        1
    };
    (need [] ErrorKind, $v:expr) => {
        1
    };
    (need [] i32, $v:expr) => {
        need_i(*$v)
    };
    (need [] Label, $v:expr) => {
        need_i((*$v).cast_signed())
    };
    (need [] $t:ident, $v:expr) => {
        need_u(u32::from(*$v))
    };

    (fold [fold] $t:ident, $v:expr, $acc:ident, $mul:ident) => {
        $acc += u32::from(Fold::index(*$v)) * $mul;
        $mul *= u32::from(<$t as Fold>::COUNT);
    };
    (fold [] $t:ident, $v:expr, $acc:ident, $mul:ident) => {};

    (put [fold] $t:ident, $v:expr, $W:ident, $buf:ident, $n:ident) => {};
    (put [] u8, $v:expr, $W:ident, $buf:ident, $n:ident) => {{
        $buf[$n] = *$v;
        $n += 1;
    }};
    (put [] bool, $v:expr, $W:ident, $buf:ident, $n:ident) => {{
        $buf[$n] = u8::from(*$v);
        $n += 1;
    }};
    (put [] Slot16, $v:expr, $W:ident, $buf:ident, $n:ident) => {{
        if $W == 1 {
            put_w::<2>(u32::from(*$v), &mut $buf, $n);
            $n += 2;
        } else {
            put_w::<$W>(u32::from(*$v), &mut $buf, $n);
            $n += $W;
        }
    }};
    (put [] Imm16, $v:expr, $W:ident, $buf:ident, $n:ident) => {{
        if $W == 1 {
            put_w::<2>(i32::from(*$v).cast_unsigned(), &mut $buf, $n);
            $n += 2;
        } else {
            put_w::<$W>(i32::from(*$v).cast_unsigned(), &mut $buf, $n);
            $n += $W;
        }
    }};
    (put [] ErrorKind, $v:expr, $W:ident, $buf:ident, $n:ident) => {{
        $buf[$n] = Fold::index(*$v);
        $n += 1;
    }};
    (put [] i32, $v:expr, $W:ident, $buf:ident, $n:ident) => {{
        put_w::<$W>((*$v).cast_unsigned(), &mut $buf, $n);
        $n += $W;
    }};
    (put [] Label, $v:expr, $W:ident, $buf:ident, $n:ident) => {{
        put_w::<$W>(*$v, &mut $buf, $n);
        $n += $W;
    }};
    (put [] $t:ident, $v:expr, $W:ident, $buf:ident, $n:ident) => {{
        put_w::<$W>(u32::from(*$v), &mut $buf, $n);
        $n += $W;
    }};

    (get [fold] $t:ident, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {{
        let c = <$t as Fold>::COUNT;
        let x = <$t as Fold>::from_index($acc % c)?;
        $acc /= c;
        x
    }};
    (get [] u8, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {{
        let x = byte::<$T>($b, $p)?;
        $p += 1;
        x
    }};
    (get [] bool, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {{
        let x = byte::<$T>($b, $p)?;
        let x = if $T {
            x != 0
        } else {
            <bool as Fold>::from_index(x)?
        };
        $p += 1;
        x
    }};
    (get [] ErrorKind, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {{
        let x = <ErrorKind as Fold>::from_index(byte::<$T>($b, $p)?)?;
        $p += 1;
        x
    }};
    (get [] i32, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {
        get_i::<$W, $T>($b, &mut $p)?
    };
    (get [] Label, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {{
        let rel = get_i::<$W, $T>($b, &mut $p)?;
        u32::try_from($start).ok()?.checked_add_signed(rel)?
    }};
    (get [] Reg, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {
        u16::try_from(get_u::<$W, $T>($b, &mut $p)?).ok()?
    };
    (get [] OptReg, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {
        u16::try_from(get_u::<$W, $T>($b, &mut $p)?).ok()?
    };
    (get [] Slot16, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {
        if $W == 1 {
            u16::try_from(get_u::<2, $T>($b, &mut $p)?).ok()?
        } else {
            u16::try_from(get_u::<$W, $T>($b, &mut $p)?).ok()?
        }
    };
    (get [] Imm16, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {
        if $W == 1 {
            i16::try_from(get_i::<2, $T>($b, &mut $p)?).ok()?
        } else {
            i16::try_from(get_i::<$W, $T>($b, &mut $p)?).ok()?
        }
    };
    (get [] u16, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {
        u16::try_from(get_u::<$W, $T>($b, &mut $p)?).ok()?
    };
    (get [] RegBlock, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {
        u16::try_from(get_u::<$W, $T>($b, &mut $p)?).ok()?
    };
    (get [] $t:ident, $b:ident, $p:ident, $start:ident, $acc:ident, $W:ident, $T:ident) => {
        get_u::<$W, $T>($b, &mut $p)?
    };

    (visit_reg [] Reg, $v:expr, $f:ident) => {
        $f(*$v, false)
    };
    (visit_reg [] OptReg, $v:expr, $f:ident) => {
        $f(*$v, true)
    };
    (visit_reg [$($x:ident)?] $t:ident, $v:expr, $f:ident) => {};

    (visit32 [] Label, $v:expr, $f:ident) => {
        $f(OperandKind::Label, $v)
    };
    (visit32 [] NameIx, $v:expr, $f:ident) => {
        $f(OperandKind::Name, $v)
    };
    (visit32 [] ConstIx, $v:expr, $f:ident) => {
        $f(OperandKind::Const, $v)
    };
    (visit32 [] IcIx, $v:expr, $f:ident) => {
        $f(OperandKind::Ic, $v)
    };
    (visit32 [$($x:ident)?] $t:ident, $v:expr, $f:ident) => {};
}

/// Defines [`Instr`] together with its variable-length encoding.
///
/// An encoded instruction is an optional width prefix ([`op::WIDE`] or [`op::EXTRA_WIDE`]),
/// one opcode byte and its operands. Fields marked `@fold` (operators, flags) are folded into
/// the opcode, so `Bin { op: Add, .. }` has an opcode of its own. Registers, counts, indices,
/// immediates and jump targets (relative to the instruction's first byte, signed) take one
/// byte each, or two after `WIDE` and four after `EXTRA_WIDE`; `u8`, `bool` and `ErrorKind`
/// fields always take one byte.
macro_rules! define_instrs {
    ($( $(#[$meta:meta])* $name:ident $({ $( $(@$fold:ident)? $field:ident : $ty:ident ),* $(,)? })? ),* $(,)?) => {
        /// Instructions.
        ///
        /// While compiling, jump targets are instruction indices, names atoms and inline
        /// cache fields site numbers; decoded from encoded code they are byte offsets, name
        /// table indices and feedback indices.
        #[derive(Debug, Clone, Copy)]
        #[allow(missing_docs)]
        pub enum Instr {
            $( $(#[$meta])* $name $({ $($field: $ty),* })? ),*
        }

        /// The variants of [`Instr`], without fields.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        #[allow(missing_docs)]
        pub(crate) enum Variant {
            $( $name ),*
        }

        const VARIANTS: &[Variant] = &[$(Variant::$name),*];

        /// How many opcodes each variant takes (the product of its folded fields' counts).
        const FOLD_COUNTS: &[u8] = &[$( 1 $( $( * op_field!(count [$($fold)?] $ty) )* )? ),*];

        /// Opcode bytes: each variant's first opcode (a folded variant's operators follow it
        /// in [`Fold`] order).
        #[allow(non_upper_case_globals, missing_docs)]
        pub mod op {
            $( pub const $name: u8 = super::opcode_base(super::Variant::$name as usize); )*
            /// Prefix: the next instruction's scaled operands take two bytes.
            pub const WIDE: u8 = super::opcode_base(super::VARIANTS.len());
            /// Prefix: the next instruction's scaled operands take four bytes.
            pub const EXTRA_WIDE: u8 = WIDE + 1;
        }

        impl Instr {
            /// The variant.
            pub(crate) const fn variant(&self) -> Variant {
                match self {
                    $( Self::$name { .. } => Variant::$name ),*
                }
            }

            /// The operand width the instruction needs (1, 2 or 4).
            #[inline]
            #[allow(unused_mut, unused_variables)]
            pub(crate) fn width(&self) -> usize {
                match self {
                    $( Self::$name $({ $($field),* })? => {
                        let mut w = 1;
                        $( $( {
                            let n = op_field!(need [$($fold)?] $ty, $field);
                            if n > w {
                                w = n;
                            }
                        } )* )?
                        w
                    } ),*
                }
            }

            /// The encoded length at operand width `w`, prefix included.
            #[inline]
            #[allow(unused_variables)]
            pub(crate) const fn len_at(&self, w: usize) -> usize {
                let prefix = if w > 1 { 1 } else { 0 };
                prefix + 1 + match self {
                    $( Self::$name { .. } => 0 $( $( + op_field!(size [$($fold)?] $ty, w) )* )? ),*
                }
            }

            /// Appends the encoding at operand width `w` (at least [`Instr::width`]). Jump
            /// targets must already be relative to the instruction's first byte.
            #[inline]
            pub(crate) fn encode(&self, w: usize, out: &mut Vec<u8>) {
                match w {
                    1 => self.encode_w::<1>(out),
                    2 => self.encode_w::<2>(out),
                    _ => self.encode_w::<4>(out),
                }
            }

            #[inline]
            #[allow(
                unused_mut,
                unused_variables,
                unused_assignments,
                non_snake_case,
                clippy::cast_possible_truncation
            )]
            fn encode_w<const W: usize>(&self, out: &mut Vec<u8>) {
                let mut buf = [0u8; 32];
                let mut n = if W > 1 {
                    buf[0] = if W == 2 { op::WIDE } else { op::EXTRA_WIDE };
                    1
                } else {
                    0
                };
                match self {
                    $( Self::$name $({ $($field),* })? => {
                        let mut acc: u32 = 0;
                        let mut mul: u32 = 1;
                        $( $( op_field!(fold [$($fold)?] $ty, $field, acc, mul); )* )?
                        buf[n] = op::$name + acc as u8;
                        n += 1;
                        $( $( op_field!(put [$($fold)?] $ty, $field, W, buf, n); )* )?
                        out.extend_from_slice(&buf[..n]);
                    } ),*
                }
            }

            /// Decodes the instruction whose opcode `op` is at `at` with operand width `W`
            /// (`start` is its first byte, the prefix when there is one): the instruction, with
            /// absolute jump targets, and the offset after it.
            #[inline]
            pub(crate) fn decode_op<const W: usize>(
                op: u8,
                b: &[u8],
                at: usize,
                start: usize,
            ) -> Option<(Self, usize)> {
                Self::decode_inner::<W, false>(op, b, at, start)
            }

            /// [`Instr::decode_op`] without bounds checks, for the dispatch loop.
            ///
            /// # Safety
            ///
            /// `b` must be verified code (see [`verify`]) and `start` the first byte of one of
            /// its instructions, whose opcode `op` is at `at` and which has width `W`.
            #[cfg_attr(not(debug_assertions), inline(always))]
            pub(crate) unsafe fn decode_trusted<const W: usize>(
                op: u8,
                b: &[u8],
                at: usize,
                start: usize,
            ) -> Option<(Self, usize)> {
                Self::decode_inner::<W, true>(op, b, at, start)
            }

            /// The decoder; `T` skips bounds checks (only for [`Instr::decode_trusted`]).
            #[cfg_attr(not(debug_assertions), inline(always))]
            #[allow(unused_mut, unused_variables, unused_assignments, non_snake_case)]
            fn decode_inner<const W: usize, const T: bool>(
                op: u8,
                b: &[u8],
                at: usize,
                start: usize,
            ) -> Option<(Self, usize)> {
                let (v, fold) = OPS[usize::from(op)];
                let variant = *VARIANTS.get(usize::from(v))?;
                let mut p = at + 1;
                let mut acc = fold;
                match variant {
                    $( Variant::$name => {
                        let i = Self::$name $({ $( $field: op_field!(get [$($fold)?] $ty, b, p, start, acc, W, T) ),* })?;
                        Some((i, p))
                    } ),*
                }
            }

            /// Calls `f` with every register operand (`true` for one that may be
            /// `Reg::MAX`).
            #[allow(unused_variables)]
            pub(crate) fn for_each_reg(&self, mut f: impl FnMut(u16, bool)) {
                match self {
                    $( Self::$name $({ $($field),* })? => {
                        $( $(
                            op_field!(visit_reg [$($fold)?] $ty, $field, f);
                        )* )?
                    } ),*
                }
            }

            /// Calls `f` with every 32-bit index or jump target operand.
            #[allow(unused_variables)]
            pub(crate) fn for_each_index_mut(&mut self, mut f: impl FnMut(OperandKind, &mut u32)) {
                match self {
                    $( Self::$name $({ $($field),* })? => {
                        $( $(
                            op_field!(visit32 [$($fold)?] $ty, $field, f);
                        )* )?
                    } ),*
                }
            }
        }
    };
}

/// The opcode a variant's encodings start at.
#[allow(clippy::cast_possible_truncation)] // Asserted below to stay under 256.
const fn opcode_base(variant: usize) -> u8 {
    let mut s = 0usize;
    let mut k = 0;
    while k < variant {
        s += FOLD_COUNTS[k] as usize;
        k += 1;
    }
    s as u8
}

/// The variant index of the instruction at `pc` of `code` (past a width prefix); 0xFF for
/// a byte that is not an opcode.
#[cfg(feature = "script-profile")]
pub(crate) fn variant_index(code: &[u8], pc: usize) -> u8 {
    let mut op = code.get(pc).copied().unwrap_or(0xFF);
    if op == op::WIDE || op == op::EXTRA_WIDE {
        op = code.get(pc + 1).copied().unwrap_or(0xFF);
    }
    OPS[usize::from(op)].0
}

/// The name of variant `v` (see [`variant_index`]).
#[cfg(feature = "script-profile")]
pub(crate) fn variant_name(v: usize) -> String {
    VARIANTS
        .get(v)
        .map_or_else(|| "-".to_string(), |v| format!("{v:?}"))
}

const _: () = {
    let mut s = 0usize;
    let mut k = 0;
    while k < FOLD_COUNTS.len() {
        s += FOLD_COUNTS[k] as usize;
        k += 1;
    }
    assert!(s + 2 <= 256, "too many opcodes");
    assert!(VARIANTS.len() < 255);
};

/// Opcode byte to (variant index, folded index); variant 255 marks a byte that is not an
/// opcode (the prefixes included).
static OPS: [(u8, u8); 256] = {
    let mut t = [(0xFF_u8, 0_u8); 256];
    let mut i = 0;
    let mut base = 0usize;
    while i < FOLD_COUNTS.len() {
        let mut f = 0;
        while f < FOLD_COUNTS[i] {
            #[allow(clippy::cast_possible_truncation)]
            {
                t[base + f as usize] = (i as u8, f);
            }
            f += 1;
        }
        base += FOLD_COUNTS[i] as usize;
        i += 1;
    }
    t
};

/// Decodes the instruction at byte offset `pc` of `code`: the instruction and the offset
/// after it.
#[inline]
pub(crate) fn decode(code: &[u8], pc: usize) -> Option<(Instr, usize)> {
    match *code.get(pc)? {
        op::WIDE => Instr::decode_op::<2>(*code.get(pc + 1)?, code, pc + 1, pc),
        op::EXTRA_WIDE => Instr::decode_op::<4>(*code.get(pc + 1)?, code, pc + 1, pc),
        o => Instr::decode_op::<1>(o, code, pc, pc),
    }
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

    /// The next byte, not taken.
    pub(crate) fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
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

    /// The offset of the next byte.
    pub(crate) const fn at(&self) -> usize {
        self.at
    }
}

define_instrs! {
    /// A checkpoint of the dispatch loop in long straight-line code (charges the step
    /// budget; see `Runtime::exec`).
    Checkpoint,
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
        idx: ConstIx,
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
        name: NameIx,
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
        name: NameIx,
    },
    ThrowError {
        kind: ErrorKind,
        msg: ConstIx,
    },

    GetEnv {
        dst: Reg,
        depth: u16,
        slot: Slot16,
    },
    SetEnv {
        depth: u16,
        slot: Slot16,
        src: Reg,
    },
    /// `names`: constant index of the slot names, `flags`: 1 = function variable scope.
    PushEnv {
        size: u16,
        names: ConstIx,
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
        name: NameIx,
        ic: IcIx,
    },
    /// Like `GetGlobal` but yields `undefined` for unresolvable names (`typeof x`).
    GetGlobalTypeof {
        dst: Reg,
        name: NameIx,
    },
    SetGlobal {
        name: NameIx,
        src: Reg,
        ic: IcIx,
    },
    /// Initializes a global lexical binding.
    InitGlobalLex {
        name: NameIx,
        src: Reg,
    },
    /// Instantiates script-level declarations: constant index of the declaration list.
    DeclareGlobals {
        idx: ConstIx,
    },
    GetName {
        dst: Reg,
        name: NameIx,
    },
    GetNameTypeof {
        dst: Reg,
        name: NameIx,
    },
    /// Resolves `name` for a call: `dst` = function, `dst + 1` = `this` (a `with` object or undefined).
    GetNameCall {
        dst: Reg,
        name: NameIx,
    },
    SetName {
        name: NameIx,
        src: Reg,
    },
    /// Initializes a binding found dynamically (eval-declared lexical / var).
    InitName {
        name: NameIx,
        src: Reg,
    },
    DeleteName {
        dst: Reg,
        name: NameIx,
    },
    /// Resolves `name` once for a read-modify-write: `dst` = the object environment's binding
    /// object holding it (a `with` object, eval variables or the global object), otherwise
    /// `undefined` (declarative bindings are not deletable, so later accesses resolve again).
    ResolveRef {
        dst: Reg,
        name: NameIx,
    },
    /// Reads `name` through a reference from `ResolveRef`.
    GetRef {
        dst: Reg,
        base: Reg,
        name: NameIx,
    },
    /// Writes `name` through a reference from `ResolveRef`.
    SetRef {
        base: Reg,
        name: NameIx,
        src: Reg,
    },
    /// Sloppy direct eval: declare `var name` in the caller's variable scope.
    EvalDeclareVar {
        name: NameIx,
        function: bool,
    },
    /// Sloppy direct eval: check `var name` can be declared (every check runs before the
    /// first declaration).
    EvalCheckVar {
        name: NameIx,
        function: bool,
    },

    Bin {
        @fold op: BinOp,
        dst: Reg,
        a: Reg,
        b: Reg,
    },
    /// `Bin` with the small integer `imm` as the right operand.
    BinImm {
        @fold op: ImmOp,
        dst: Reg,
        a: Reg,
        imm: Imm16,
    },
    Un {
        @fold op: UnOp,
        dst: Reg,
        src: Reg,
    },
    /// Concatenates the `count` strings in `src..src + count` into one string in `dst`.
    Concat {
        dst: Reg,
        src: RegBlock,
        count: u16,
    },

    Jmp {
        target: Label,
    },
    JmpTrue {
        cond: Reg,
        target: Label,
    },
    JmpFalse {
        cond: Reg,
        target: Label,
    },
    JmpNullish {
        src: Reg,
        target: Label,
    },
    JmpNotNullish {
        src: Reg,
        target: Label,
    },
    JmpUndefined {
        src: Reg,
        target: Label,
    },
    JmpNotUndefined {
        src: Reg,
        target: Label,
    },
    /// Jumps when `src` is strictly equal to `b` (switch dispatch).
    JmpStrictEq {
        a: Reg,
        b: Reg,
        target: Label,
    },
    /// Jumps when `typeof src` is (or, with `jump_if` false, is not) `kind`: the fused
    /// `typeof x === "string"` test.
    JmpTypeof {
        src: Reg,
        @fold kind: TypeofKind,
        target: Label,
        @fold jump_if: bool,
    },
    /// Compares `a` and `b` with the relational or equality operator `op` and jumps when the
    /// result's truthiness equals `jump_if`.
    JmpCmp {
        @fold op: BinOp,
        a: Reg,
        b: Reg,
        target: Label,
        @fold jump_if: bool,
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
        name: NameIx,
        ic: IcIx,
    },
    /// `GetProp` of the frame's `this` (`this.name`, where `this` needs no check).
    GetThisProp {
        dst: Reg,
        name: NameIx,
        ic: IcIx,
    },
    SetProp {
        obj: Reg,
        name: NameIx,
        src: Reg,
        ic: IcIx,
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
    /// `CreateDataPropertyOrThrow(obj, name, src)` for an object literal's identifier or string
    /// key (not an array index), with an inline cache of the shape transition.
    DefineNamed {
        obj: Reg,
        name: NameIx,
        src: Reg,
        ic: IcIx,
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
        excluded: OptReg,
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
        desc: ConstIx,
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
        idx: ConstIx,
    },
    NewClosure {
        dst: Reg,
        idx: ConstIx,
    },
    TemplateObject {
        dst: Reg,
        idx: ConstIx,
    },
    /// Creates a class: `dst` = constructor, `dst + 1` = prototype. `heritage` is
    /// `Reg::MAX` without `extends`.
    CreateClass {
        dst: Reg,
        idx: ConstIx,
        heritage: OptReg,
    },
    /// Appends an instance field record to a class constructor (`init` is `Reg::MAX` when the
    /// field has no initializer).
    AddField {
        ctor: Reg,
        key: Reg,
        init: OptReg,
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
        args: RegBlock,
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
        args: RegBlock,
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
        args: RegBlock,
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
        args: RegBlock,
        argc: u16,
        scope: ConstIx,
    },
    CallEvalSpread {
        dst: Reg,
        callee: Reg,
        arr: Reg,
        scope: ConstIx,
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
        done: Label,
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
        missing: Label,
    },
    /// Adds what a `using` (or `await using`) declaration was given to the resources in
    /// `list` (undefined before the first one), throwing if it cannot be disposed of.
    AddResource {
        list: Reg,
        src: Reg,
        is_async: bool,
    },
    /// Disposes of the resources in `base + 2`, last one first, and jumps to `done`. `base`
    /// and `base + 1` hold the completion before it (1 and the error for a throw), and after
    /// it, changed if disposing threw. Stops with a value to wait for in `base + 3`, to be run
    /// again after that.
    DisposeNext {
        base: Reg,
        done: Label,
    },
    /// Waiting for a disposal of the resources in `list` threw `error`.
    DisposeFailed {
        list: Reg,
        error: Reg,
    },
    ForInStart {
        dst: Reg,
        obj: Reg,
    },
    ForInNext {
        dst: Reg,
        iter: Reg,
        done: Label,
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
        ret_target: Label,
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
    /// `options` is `src` itself if there are none.
    DynamicImport {
        dst: Reg,
        src: Reg,
        options: Reg,
    },
    /// Reads a module import binding (constant index of the import record).
    GetImport {
        dst: Reg,
        idx: u32,
    },
    /// Counts that this place is reached, by the counter `slot` (see [`crate::coverage`]).
    Count {
        slot: u32,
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
            | Self::GetThisProp { name, .. }
            | Self::SetProp { name, .. }
            | Self::DefineNamed { name, .. } => Some(name),
            _ => None,
        }
    }
}

/// What an inline cache entry caches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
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
    /// A setter at `slot` of `holder` (the receiver itself when `holder` is 0).
    Setter,
    /// Adding a property: the receiver moves to shape `holder` and the value goes to `slot`.
    Transition,
    /// A dictionary-mode slot of the global object (the key at `slot` is checked).
    GlobalDict,
    /// The property is on neither the receiver nor its prototypes.
    Absent,
    /// A global lexical binding (`let` / `const` / `class` of a script) at index `slot`.
    GlobalLex,
    /// A property at `slot` of the object that the global object of a context shows.
    Sandbox,
    /// A property at `slot` of the global object of a context, of a name that the object it
    /// shows does not have.
    Context,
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

/// One global name inline cache entry (see [`IcEntry`]; `epoch` is the global lexical
/// version).
#[derive(Debug, Clone, Copy, Default)]
pub struct GlobalIc {
    /// The kind ([`IcKind::Own`], [`IcKind::GlobalDict`], [`IcKind::GlobalLex`],
    /// [`IcKind::Sandbox`] or [`IcKind::Context`]).
    pub kind: IcKind,
    /// The global object's shape + 1 ([`IcKind::Own`]), that of the object it shows
    /// ([`IcKind::Sandbox`]) or the prototype epoch ([`IcKind::Context`]).
    pub shape: u32,
    /// The slot, or the global lexical binding's index.
    pub slot: u32,
    /// The global lexical version the entry was recorded in.
    pub epoch: u32,
}

/// A function's inline caches, allocated only once the function is warm.
///
/// One entry per property site, then one per global name site (global entries use the
/// kind, shape, slot and epoch fields), in one allocation made when the function is warm, so
/// code that runs once never pays for them. Until then sites record nothing, and every
/// would-be recording counts toward the warm-up budget (one more than the number of sites: a
/// function's second run allocates them, a run-once body whose loops hit no site twice never
/// does).
///
/// The entries are behind a thin pointer (their number is the sites'), which keeps the
/// [`FunctionCode`] every instantiated function has small.
#[derive(Debug, Default)]
pub struct Feedback {
    /// Property sites.
    props: Cell<u32>,
    /// Global name sites.
    globals: Cell<u32>,
    misses: Cell<u32>,
    /// `props + globals` entries once allocated (a `Box<[Cell<IcEntry>]>`'s pointer).
    entries: Cell<Option<std::ptr::NonNull<Cell<IcEntry>>>>,
}

impl Drop for Feedback {
    fn drop(&mut self) {
        if let Some(p) = self.entries.get() {
            // SAFETY: `entries` holds the pointer of a box of `props + globals` entries
            // (`allocate`), and the sizes never change once it is allocated.
            drop(unsafe {
                Box::from_raw(std::ptr::slice_from_raw_parts_mut(p.as_ptr(), self.len()))
            });
        }
    }
}

impl Feedback {
    /// Feedback for `props` property sites and `globals` global sites, not allocated yet.
    #[must_use]
    pub const fn new(props: u32, globals: u32) -> Self {
        Self {
            props: Cell::new(props),
            globals: Cell::new(globals),
            misses: Cell::new(0),
            entries: Cell::new(None),
        }
    }

    /// Property sites.
    #[must_use]
    pub const fn props(&self) -> u32 {
        self.props.get()
    }

    /// Global name sites.
    #[must_use]
    pub const fn globals(&self) -> u32 {
        self.globals.get()
    }

    /// The number of entries (sites).
    const fn len(&self) -> usize {
        self.props.get() as usize + self.globals.get() as usize
    }

    /// Sizes the caches for other code (a placeholder's instance taking its body): only
    /// before they are allocated.
    fn resize(&self, props: u32, globals: u32) {
        debug_assert!(
            self.entries.get().is_none(),
            "allocated caches keep their size"
        );
        if self.entries.get().is_none() {
            self.props.set(props);
            self.globals.set(globals);
        }
    }

    /// Whether the caches are allocated.
    #[must_use]
    pub const fn is_allocated(&self) -> bool {
        self.entries.get().is_some()
    }

    /// Bytes the allocated caches take.
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.slice().map_or(0, std::mem::size_of_val)
    }

    /// The allocated entries.
    #[inline]
    fn slice(&self) -> Option<&[Cell<IcEntry>]> {
        let p = self.entries.get()?;
        // SAFETY: `p` points to `len()` entries that live as long as `self` (see `Drop`).
        Some(unsafe { std::slice::from_raw_parts(p.as_ptr(), self.len()) })
    }

    /// Entry `at`, if allocated and in range.
    #[inline]
    fn entry(&self, at: usize, end: usize) -> Option<&Cell<IcEntry>> {
        let p = self.entries.get()?;
        if at >= end {
            return None;
        }
        // SAFETY: `end <= len()` (callers pass `props` or `len()`), so `at` is one of the
        // `len()` entries `p` points to, which live as long as `self`.
        Some(unsafe { &*p.as_ptr().add(at) })
    }

    /// Property site `i`'s entry (empty before allocation).
    #[inline]
    #[must_use]
    pub fn prop(&self, i: u32) -> IcEntry {
        self.entry(i as usize, self.props.get() as usize)
            .map_or_else(IcEntry::default, Cell::get)
    }

    /// Global site `i`'s entry (empty before allocation).
    #[inline]
    #[must_use]
    pub fn global(&self, i: u32) -> GlobalIc {
        let e = self
            .entry(self.props.get() as usize + i as usize, self.len())
            .map_or_else(IcEntry::default, Cell::get);
        GlobalIc {
            kind: e.kind,
            shape: e.shape,
            slot: e.slot,
            epoch: e.epoch,
        }
    }

    /// Records `e` for property site `i` once the function is warm.
    #[inline]
    pub fn set_prop(&self, i: u32, e: IcEntry) {
        if self.warm()
            && let Some(c) = self.entry(i as usize, self.props.get() as usize)
        {
            c.set(e);
        }
    }

    /// Records `e` for global site `i` once the function is warm.
    #[inline]
    pub fn set_global(&self, i: u32, e: GlobalIc) {
        let at = self.props.get() as usize + i as usize;
        if self.warm()
            && let Some(c) = self.entry(at, self.len())
        {
            c.set(IcEntry {
                kind: e.kind,
                shape: e.shape,
                slot: e.slot,
                epoch: e.epoch,
                ..IcEntry::default()
            });
        }
    }

    /// Whether the entries are allocated, allocating them when this recording ends the
    /// warm-up.
    #[inline]
    fn warm(&self) -> bool {
        self.entries.get().is_some() || self.allocate()
    }

    /// Counts a recording of the warm-up, allocating the entries when it ends it.
    #[cold]
    fn allocate(&self) -> bool {
        let m = self.misses.get() + 1;
        self.misses.set(m);
        if u64::from(m) <= self.len() as u64 {
            return false;
        }
        let e: Box<[Cell<IcEntry>]> = (0..self.len())
            .map(|_| Cell::new(IcEntry::default()))
            .collect();
        stats::note_feedback(std::mem::size_of_val(&*e));
        // A zero-length box's pointer is dangling but non-null, and `Drop` frees it as one.
        self.entries
            .set(std::ptr::NonNull::new(Box::into_raw(e).cast()));
        true
    }
}

/// Process-wide counters of compiled code, for measurement (`bmux_js::bytecode::stats`).
pub mod stats {
    use std::sync::atomic::{AtomicU64, Ordering};

    static FUNCTIONS: AtomicU64 = AtomicU64::new(0);
    static INSTRUCTIONS: AtomicU64 = AtomicU64::new(0);
    static CODE_BYTES: AtomicU64 = AtomicU64::new(0);
    static META_BYTES: AtomicU64 = AtomicU64::new(0);
    static FEEDBACK_BYTES: AtomicU64 = AtomicU64::new(0);
    static WIDE: AtomicU64 = AtomicU64::new(0);
    static PLACEHOLDERS: AtomicU64 = AtomicU64::new(0);
    static PLACEHOLDER_BYTES: AtomicU64 = AtomicU64::new(0);

    /// What the counters hold.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct CodeStats {
        /// Functions compiled (or loaded from a code cache).
        pub functions: u64,
        /// Their instructions.
        pub instructions: u64,
        /// Encoded instruction bytes.
        pub code_bytes: u64,
        /// Instructions with a width prefix.
        pub wide: u64,
        /// The rest of their compiled form: the function record, name table, constant
        /// table, exception handlers and source positions.
        pub meta_bytes: u64,
        /// Inline cache bytes allocated.
        pub feedback_bytes: u64,
        /// Placeholders of functions not compiled yet.
        pub placeholders: u64,
        /// Their bytes (the function record and the lazy compilation data).
        pub placeholder_bytes: u64,
    }

    pub(crate) fn note_function(instructions: usize, code: usize, wide: usize, meta: usize) {
        FUNCTIONS.fetch_add(1, Ordering::Relaxed);
        INSTRUCTIONS.fetch_add(instructions as u64, Ordering::Relaxed);
        CODE_BYTES.fetch_add(code as u64, Ordering::Relaxed);
        WIDE.fetch_add(wide as u64, Ordering::Relaxed);
        META_BYTES.fetch_add(meta as u64, Ordering::Relaxed);
    }

    pub(crate) fn note_placeholder(f: &super::Code) {
        PLACEHOLDERS.fetch_add(1, Ordering::Relaxed);
        let lazy = f.lazy.as_ref().map_or(0, |l| {
            std::mem::size_of::<super::LazyCode>()
                + l.outer.names.len() * std::mem::size_of::<(super::SourceName, super::OuterRef)>()
                + l.outer.extra.len() * std::mem::size_of::<std::sync::Arc<str>>()
                + l.outer.extra.iter().map(|n| n.len() + 16).sum::<usize>()
        });
        PLACEHOLDER_BYTES.fetch_add((f.meta_bytes() + lazy) as u64, Ordering::Relaxed);
    }

    pub(crate) fn note_feedback(bytes: usize) {
        FEEDBACK_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// The counters since the process started.
    #[must_use]
    pub fn read() -> CodeStats {
        CodeStats {
            functions: FUNCTIONS.load(Ordering::Relaxed),
            instructions: INSTRUCTIONS.load(Ordering::Relaxed),
            code_bytes: CODE_BYTES.load(Ordering::Relaxed),
            wide: WIDE.load(Ordering::Relaxed),
            meta_bytes: META_BYTES.load(Ordering::Relaxed),
            feedback_bytes: FEEDBACK_BYTES.load(Ordering::Relaxed),
            placeholders: PLACEHOLDERS.load(Ordering::Relaxed),
            placeholder_bytes: PLACEHOLDER_BYTES.load(Ordering::Relaxed),
        }
    }
}

/// An environment's binding names and flags, shared by every environment a scope creates.
#[derive(Debug)]
pub struct EnvLayout {
    /// Binding names, by slot.
    pub names: Arc<[Atom]>,
    /// Binding flags, by slot (bit 0 const, bit 1 lexical / TDZ).
    pub flags: Arc<[u8]>,
}

/// Constants referenced by instructions.
#[derive(Debug, Clone)]
pub enum Const {
    /// A number.
    Number(f64),
    /// A string.
    String(ConstStr),
    /// A `BigInt`.
    BigInt(Arc<BigInt>),
    /// A nested function.
    Function(Arc<Code>),
    /// Template strings (cached per site).
    Template(Arc<TemplateStrings>),
    /// A regular expression literal (pattern, flags).
    RegExp(ConstStr, ConstStr),
    /// Environment slot names and flags.
    Names(Arc<EnvLayout>),
    /// Script declarations for `DeclareGlobals`.
    Globals(Arc<GlobalDecls>),
    /// A scope descriptor for direct eval.
    Scope(Arc<ScopeDesc>),
    /// A class definition.
    Class(Arc<ClassDesc>),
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
    pub private_names: Vec<Arc<str>>,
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
    pub constructor: Arc<Code>,
    /// The class name.
    pub name: ConstStr,
    /// Whether it extends something.
    pub derived: bool,
}

/// An exception handler range.
#[derive(Debug, Clone, Copy)]
pub struct Handler {
    /// First covered instruction (an index while compiling, a byte offset when encoded).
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

/// A function's code as a runtime runs it.
///
/// That is the shared, immutable [`Code`] and what only this runtime has: inline caches, slack
/// tracking and its instances of the functions nested in it.
///
/// Closures and frames hold it (`Rc`, so calls never touch an atomic count); a runtime makes one
/// per function it runs (or names, see [`crate::runtime::code_paths`]), and the compiled code
/// behind it can serve every runtime of the process. It reads as its [`Code`] (`Deref`).
///
/// An instance of a placeholder takes the placeholder's body in place once this runtime
/// decodes or compiles it ([`FunctionCode::take_body`]): it then reads as the body, and every
/// closure of the function shares one instance either way. A closure of a function no call
/// ran yet need not have an instance at all (see [`crate::object::Closure`]).
#[derive(Debug)]
pub struct FunctionCode {
    /// The code: the function's own, or the body a placeholder took. Only
    /// [`FunctionCode::take_body`] writes it, once, keeping the placeholder's code alive in
    /// `placeholder`: a `&Code` read before stays valid. No reference to the `Arc` itself
    /// leaves this type.
    code: std::cell::UnsafeCell<Arc<Code>>,
    /// For a placeholder that took its body: the placeholder's code.
    placeholder: OnceCell<Arc<Code>>,
    /// The code's body (`None` for a placeholder), which `code` keeps alive: instructions and
    /// names are one load from a frame's code, as before code was shared.
    body: Cell<Option<std::ptr::NonNull<Body>>>,
    /// Copies of the code's fields calls read on every call (one load from a frame's code).
    mirror: Mirror,
    /// Inline caches, allocated once the function is warm.
    pub feedback: Feedback,
    /// Slack tracking for the objects this function makes as a constructor.
    pub slack: Slack,
    /// This runtime's instances of the functions in [`Code::consts`] (by constant index), made
    /// on first use: every closure of one function shares its caches.
    nested: OnceCell<Nested>,
    /// The realm the instance runs in, once it ran ([`FunctionCode::check_realm`]).
    #[cfg(debug_assertions)]
    realm: Cell<Option<u32>>,
}

/// The fields of a [`Code`] calls read, copied into its [`FunctionCode`] (they change when a
/// placeholder takes its body).
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // Copies of the code's independent flags.
struct Mirror {
    num_regs: Cell<u16>,
    param_regs: Cell<u16>,
    needs_args: Cell<bool>,
    kind: Cell<FunctionKind>,
    is_async: Cell<bool>,
    is_generator: Cell<bool>,
    strict: Cell<bool>,
    this_mode: Cell<ThisMode>,
    is_class_constructor: Cell<bool>,
    is_derived: Cell<bool>,
    is_placeholder: Cell<bool>,
}

impl Mirror {
    const fn of(code: &Code) -> Self {
        Self {
            num_regs: Cell::new(code.num_regs),
            param_regs: Cell::new(code.param_regs),
            needs_args: Cell::new(code.needs_args),
            kind: Cell::new(code.kind),
            is_async: Cell::new(code.is_async),
            is_generator: Cell::new(code.is_generator),
            strict: Cell::new(code.strict),
            this_mode: Cell::new(code.this_mode),
            is_class_constructor: Cell::new(code.is_class_constructor),
            is_derived: Cell::new(code.is_derived),
            is_placeholder: Cell::new(code.lazy.is_some()),
        }
    }

    fn set(&self, code: &Code) {
        self.num_regs.set(code.num_regs);
        self.param_regs.set(code.param_regs);
        self.needs_args.set(code.needs_args);
        self.kind.set(code.kind);
        self.is_async.set(code.is_async);
        self.is_generator.set(code.is_generator);
        self.strict.set(code.strict);
        self.this_mode.set(code.this_mode);
        self.is_class_constructor.set(code.is_class_constructor);
        self.is_derived.set(code.is_derived);
        self.is_placeholder.set(code.lazy.is_some());
    }
}

/// A slot for this runtime's instance of a nested function.
type NestedSlot = OnceCell<Rc<FunctionCode>>;

/// [`FunctionCode::nested`]'s slots: one per constant up to the last function, in one
/// allocation that starts with their number (a thin pointer keeps [`FunctionCode`] small).
#[derive(Debug)]
struct Nested(std::ptr::NonNull<usize>);

// A slot takes the place of a `usize` in the allocation, after the length.
const _: () = assert!(
    std::mem::align_of::<NestedSlot>() == std::mem::align_of::<usize>()
        && std::mem::size_of::<NestedSlot>() == std::mem::size_of::<usize>()
);

impl Nested {
    fn new(n: usize) -> Self {
        let words = Box::<[usize]>::new_uninit_slice(1 + n);
        let p = Box::into_raw(words).cast::<usize>();
        // SAFETY: the allocation holds `1 + n` words: the length, then `n` slots (a slot is a
        // word, see above), each written once here.
        unsafe {
            p.write(n);
            let slots = p.add(1).cast::<NestedSlot>();
            for i in 0..n {
                slots.add(i).write(OnceCell::new());
            }
            Self(std::ptr::NonNull::new_unchecked(p))
        }
    }

    const fn slots(&self) -> &[NestedSlot] {
        // SAFETY: `new` wrote the length and that many slots after it, alive until `drop`.
        unsafe {
            let n = self.0.read();
            std::slice::from_raw_parts(self.0.as_ptr().add(1).cast::<NestedSlot>(), n)
        }
    }
}

impl Drop for Nested {
    fn drop(&mut self) {
        // SAFETY: as in `slots`; the slots are dropped once, then the words `new` allocated
        // are freed as the box they came from.
        unsafe {
            let n = self.0.read();
            let slots = self.0.as_ptr().add(1).cast::<NestedSlot>();
            std::ptr::drop_in_place(std::ptr::slice_from_raw_parts_mut(slots, n));
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                self.0.as_ptr().cast::<std::mem::MaybeUninit<usize>>(),
                1 + n,
            )));
        }
    }
}

// Every instantiated function has one: it fits a 96-byte allocation with the `Rc` counts.
#[cfg(not(debug_assertions))]
const _: () = assert!(std::mem::size_of::<FunctionCode>() <= 80);

impl Drop for FunctionCode {
    fn drop(&mut self) {
        if let Some(count) = &self.script.instances {
            count.fetch_sub(self.live_instance_bytes(), Ordering::Relaxed);
        }
    }
}

impl std::ops::Deref for FunctionCode {
    type Target = Code;

    #[inline]
    fn deref(&self) -> &Code {
        // SAFETY: only `take_body` writes `code`, keeping the code it replaces alive in
        // `placeholder` (see `code`): the reference lives as long as `self`.
        unsafe { &*self.code.get() }
    }
}

impl FunctionCode {
    /// A runtime's instance of `code`.
    #[must_use]
    pub fn new(code: Arc<Code>) -> Rc<Self> {
        if let Some(count) = &code.script.instances {
            count.fetch_add(code.live_instance_bytes(), Ordering::Relaxed);
        }
        Rc::new(Self {
            feedback: Feedback::new(code.ic_props, code.ic_globals),
            body: Cell::new(code.body.as_deref().map(std::ptr::NonNull::from)),
            mirror: Mirror::of(&code),
            code: std::cell::UnsafeCell::new(code),
            placeholder: OnceCell::new(),
            slack: Slack::default(),
            nested: OnceCell::new(),
            #[cfg(debug_assertions)]
            realm: Cell::new(None),
        })
    }

    /// Asserts in debug builds that an instance runs in one realm only: its caches name globals
    /// by where they are in the tables of that realm, and its tagged templates have their objects
    /// from it. (The [`Code`] behind it may serve any number of realms.)
    #[inline]
    pub(crate) fn check_realm(&self, realm: u32) {
        #[cfg(debug_assertions)]
        {
            let ran_in = self.realm.replace(Some(realm));
            assert!(
                ran_in.is_none_or(|r| r == realm),
                "{:?} ran in realm {ran_in:?} and runs in {realm}",
                self.name
            );
        }
        #[cfg(not(debug_assertions))]
        let _ = realm;
    }

    /// Makes this instance of a placeholder run `body`, the placeholder's body this runtime
    /// decoded or compiled: it reads as `body` from now on. Does nothing for code that is not
    /// a placeholder (any more) or a `body` that is one.
    pub fn take_body(&self, body: Arc<Code>) {
        if !self.is_placeholder() || body.lazy.is_some() {
            return;
        }
        if let Some(count) = &self.script.instances {
            let more = body.live_instance_bytes() - self.live_instance_bytes();
            count.fetch_add(more, Ordering::Relaxed);
        }
        // A placeholder has no constants, so no nested instances, and never ran, so no caches.
        debug_assert!(self.nested.get().is_none() && !self.feedback.is_allocated());
        self.feedback.resize(body.ic_props, body.ic_globals);
        self.mirror.set(&body);
        self.body
            .set(body.body.as_deref().map(std::ptr::NonNull::from));
        // SAFETY: no reference to the `Arc` in `code` is alive (none leaves this type, and
        // none is held across this write); the code it held stays alive in `placeholder`, so
        // `&Code`s read before stay valid (see `Deref`).
        let placeholder = unsafe { std::ptr::replace(self.code.get(), body) };
        let _ = self.placeholder.set(placeholder);
    }

    /// For an instance of a placeholder that took its body: the placeholder's code.
    #[must_use]
    pub fn placeholder(&self) -> Option<&Code> {
        self.placeholder.get().map(|p| &**p)
    }

    /// The compiled code this instance runs for a placeholder: its body, once it took it
    /// ([`FunctionCode::take_body`]).
    #[must_use]
    pub fn taken_body(&self) -> Option<&Code> {
        self.placeholder.get().map(|_| &**self)
    }

    /// The body, read through the kept pointer.
    #[inline]
    fn body(&self) -> Option<&Body> {
        // SAFETY: `body` points into the `Box` of the body of the code in `code`, which this
        // instance keeps alive (and shared code never changes), so the body lives as long as
        // `self` at the same address.
        self.body.get().map(|b| unsafe { b.as_ref() })
    }

    /// The encoded instructions (empty for a placeholder); see [`Code::code`].
    #[inline]
    #[must_use]
    pub fn code(&self) -> &[u8] {
        self.body().map_or(&[], |b| &b.code)
    }

    /// The encoded instructions of code that is running; see [`Code::running_code`].
    ///
    /// # Safety
    ///
    /// The function is compiled (it has a body): every frame's code is.
    #[inline]
    #[must_use]
    pub unsafe fn running_code(&self) -> &[u8] {
        debug_assert!(self.body.get().is_some(), "a running function is compiled");
        // SAFETY: the caller guarantees the body exists; it lives as long as `self` (see
        // `body`).
        unsafe { &self.body.get().unwrap_unchecked().as_ref().code }
    }

    /// The names instructions refer to; see [`Code::names`].
    #[inline]
    #[must_use]
    pub fn names(&self) -> &[Atom] {
        self.body().map_or(&[], |b| &b.names)
    }

    /// Register count; see [`Code::num_regs`].
    #[inline]
    #[must_use]
    pub const fn num_regs(&self) -> u16 {
        self.mirror.num_regs.get()
    }

    /// Parameter registers; see [`Code::param_regs`].
    #[inline]
    #[must_use]
    pub const fn param_regs(&self) -> u16 {
        self.mirror.param_regs.get()
    }

    /// Whether frames keep their actual arguments; see [`Code::needs_args`].
    #[inline]
    #[must_use]
    pub const fn needs_args(&self) -> bool {
        self.mirror.needs_args.get()
    }

    /// See [`Code::kind`].
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> FunctionKind {
        self.mirror.kind.get()
    }

    /// See [`Code::is_async`].
    #[inline]
    #[must_use]
    pub const fn is_async(&self) -> bool {
        self.mirror.is_async.get()
    }

    /// See [`Code::is_generator`].
    #[inline]
    #[must_use]
    pub const fn is_generator(&self) -> bool {
        self.mirror.is_generator.get()
    }

    /// See [`Code::strict`].
    #[inline]
    #[must_use]
    pub const fn strict(&self) -> bool {
        self.mirror.strict.get()
    }

    /// See [`Code::this_mode`].
    #[inline]
    #[must_use]
    pub const fn this_mode(&self) -> ThisMode {
        self.mirror.this_mode.get()
    }

    /// See [`Code::is_class_constructor`].
    #[inline]
    #[must_use]
    pub const fn is_class_constructor(&self) -> bool {
        self.mirror.is_class_constructor.get()
    }

    /// See [`Code::is_derived`].
    #[inline]
    #[must_use]
    pub const fn is_derived(&self) -> bool {
        self.mirror.is_derived.get()
    }

    /// Whether the code is a placeholder ([`Code::lazy`] is `Some`): no call ran it in this
    /// runtime yet.
    #[inline]
    #[must_use]
    pub const fn is_placeholder(&self) -> bool {
        self.mirror.is_placeholder.get()
    }

    /// Whether this function can be called with `new`; see [`Code::is_constructor`].
    #[inline]
    #[must_use]
    pub const fn is_constructor(&self) -> bool {
        matches!(
            self.kind(),
            FunctionKind::Normal
                | FunctionKind::ClassConstructor
                | FunctionKind::DerivedConstructor
        ) && !self.is_async()
            && !self.is_generator()
    }

    /// The shared code (the body, once a placeholder took it).
    #[must_use]
    pub fn shared(&self) -> Arc<Code> {
        // SAFETY: see `Deref`; the `Arc` is cloned, not referenced past this call.
        Arc::clone(unsafe { &*self.code.get() })
    }

    /// The code the function constant `index` holds (a function or a class's constructor);
    /// `None` when the constant is neither.
    #[must_use]
    pub fn nested_code(&self, index: usize) -> Option<&Arc<Code>> {
        match self.consts.get(index)? {
            Const::Function(f) => Some(f),
            Const::Class(c) => Some(&c.constructor),
            _ => None,
        }
    }

    /// This runtime's instance of the function constant `index` holds (a function or a class's
    /// constructor), made on first use; `None` when the constant is neither.
    #[must_use]
    pub fn nested(&self, index: usize) -> Option<Rc<Self>> {
        let code = self.nested_code(index)?;
        // A slot per constant up to the last function.
        let slots = self.nested.get_or_init(|| {
            let n = self
                .consts
                .iter()
                .rposition(|c| matches!(c, Const::Function(_) | Const::Class(_)))
                .map_or(0, |i| i + 1);
            Nested::new(n)
        });
        Some(Rc::clone(
            slots
                .slots()
                .get(index)?
                .get_or_init(|| Self::new(Arc::clone(code))),
        ))
    }

    /// This runtime's instance of the function constant `index` holds, if one was made.
    #[must_use]
    pub fn nested_made(&self, index: usize) -> Option<&Rc<Self>> {
        self.nested.get()?.slots().get(index)?.get()
    }
}

/// Compiled function code, immutable once made and shared by every runtime that runs it (see
/// [`FunctionCode`] for what each runtime keeps of its own).
#[allow(clippy::struct_excessive_bools)] // Independent flags.
#[derive(Debug)]
pub struct Code {
    /// The function's name (may be empty).
    pub name: ConstStr,
    /// What only compiled code has (instructions, names, registers, handlers, positions);
    /// `None` for a function not compiled yet, so placeholders stay small. Plain data, so
    /// compiled bodies can be shared read-only (J5).
    pub body: Option<Box<Body>>,
    /// Constants.
    pub consts: Box<[Const]>,
    /// Number of formal parameters before the first default or rest (the `length`).
    pub length: u32,
    /// Register count (0 for a placeholder; kept here, not in the body, for calls).
    pub num_regs: u16,
    /// Number of parameter registers (copied from arguments on entry).
    pub param_regs: u16,
    /// Whether the frame must keep all actual arguments (arguments object / rest).
    pub needs_args: bool,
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
    /// Inline cache sites: property sites.
    pub ic_props: u32,
    /// Inline cache sites: global name sites.
    pub ic_globals: u32,
    /// The script or module the function belongs to (its source text and name).
    pub script: Arc<Script>,
    /// Byte range of this function in `source`.
    pub span: (u32, u32),
    /// Whether the function is a class constructor (`new` required).
    pub is_class_constructor: bool,
    /// Whether this is a derived class constructor.
    pub is_derived: bool,
    /// Whether the code is a module body.
    pub is_module: bool,
    /// For a function not compiled yet: how to parse and compile it on its first call.
    pub lazy: Option<Box<LazyCode>>,
}

/// The parts of a [`Code`] only compiled code has.
#[derive(Debug, Default, Clone)]
pub struct Body {
    /// The encoded instructions (see [`define_instrs`]); verified before they run. Shared:
    /// every runtime that loads the same code-cache bytes runs one copy (see
    /// [`crate::code_cache`]).
    pub code: std::sync::Arc<[u8]>,
    /// The names instructions refer to (their `NameIx` operands index it).
    pub names: Box<[Atom]>,
    /// Exception handlers and mapped-arguments parameter names, which most functions lack.
    pub extra: Option<Box<Extra>>,
    /// Source positions: (instruction byte offset, source byte offset), sparse and ascending.
    pub positions: Positions,
}

// Compiled code is plain data, so it can be shared between runtimes on any thread (J5).
const _: () = {
    const fn shareable<T: Send + Sync>() {}
    shareable::<Body>();
    shareable::<Code>();
};

impl Code {
    /// The encoded instructions (empty for a placeholder).
    #[inline]
    #[must_use]
    pub fn code(&self) -> &[u8] {
        self.body.as_ref().map_or(&[], |b| &b.code)
    }

    /// The encoded instructions of code that is running.
    ///
    /// # Safety
    ///
    /// The function is compiled (`body` is `Some`): every frame's code is, since a lazily
    /// compiled function is compiled before its frame is pushed.
    #[inline]
    #[must_use]
    pub unsafe fn running_code(&self) -> &[u8] {
        debug_assert!(self.body.is_some(), "a running function is compiled");
        // SAFETY: the caller guarantees the body exists.
        unsafe { &self.body.as_deref().unwrap_unchecked().code }
    }

    /// The names instructions refer to.
    #[inline]
    #[must_use]
    pub fn names(&self) -> &[Atom] {
        self.body.as_ref().map_or(&[], |b| &b.names)
    }

    /// Register count (0 for a placeholder).
    #[inline]
    #[must_use]
    pub const fn num_regs(&self) -> u16 {
        self.num_regs
    }

    /// Number of parameter registers.
    #[inline]
    #[must_use]
    pub const fn param_regs(&self) -> u16 {
        self.param_regs
    }

    /// Whether frames keep their actual arguments.
    #[inline]
    #[must_use]
    pub const fn needs_args(&self) -> bool {
        self.needs_args
    }

    /// Handlers and parameter names, when the function has any.
    #[inline]
    #[must_use]
    pub fn extra(&self) -> Option<&Extra> {
        self.body.as_ref().and_then(|b| b.extra.as_deref())
    }

    /// Source positions (`None` for a placeholder).
    #[inline]
    #[must_use]
    pub fn positions(&self) -> Option<&Positions> {
        self.body.as_ref().map(|b| &b.positions)
    }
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
    pub binding_name: Option<BindingName>,
    /// The binding identifier is the function's own binding (a named function expression).
    pub self_binding: bool,
    /// How the names it references from outside resolve.
    pub outer: OuterNames,
    /// Its nested lazy functions as skip data (taken when it is compiled; absent for code
    /// loaded from the code cache, which parses them again).
    pub skip: SkipData,
    /// The body, once there is one that others may use, too:
    ///
    /// * decoded from [`LazyCode::cached`], with what it was checked to need, for every runtime
    ///   that shares this code;
    /// * compiled from source in a script that keeps its bodies ([`Script::instances`]). (Else
    ///   one compiled from source is the instance's own, [`FunctionCode::take_body`].)
    pub decoded: OnceLock<(Arc<Code>, Option<Arc<crate::code_cache::Checked>>)>,
    /// The code's body in the code-cache bytes it was loaded from, decoded instead of compiled
    /// (the other fields are then unused).
    pub cached: Option<crate::code_cache::CachedBody>,
}

impl LazyCode {
    /// The body in the code-cache bytes, decoded by the first runtime that asks (`None` for a
    /// placeholder compiled from source, or bytes that do not decode).
    ///
    /// No lock is held while decoding: runtimes that race decode it each, the first stored is
    /// kept and the others are dropped, so a failed or panicking decode leaves the slot empty.
    #[must_use]
    pub fn decode(&self) -> Option<(&Arc<Code>, &Arc<crate::code_cache::Checked>)> {
        let checked = || {
            let (code, checked) = self.decoded.get()?;
            Some((code, checked.as_ref()?))
        };
        if let Some(d) = checked() {
            return Some(d);
        }
        let decoding = crate::probe::phase(crate::probe::Phase::LazyDecode);
        let decoded = self.cached.as_ref()?.decode();
        drop(decoding);
        let (code, needs) = decoded?;
        let _ = self.decoded.set((code, Some(needs)));
        checked()
    }
}

impl LazyCode {
    /// A placeholder for a body in code-cache bytes.
    #[must_use]
    pub fn cached(body: crate::code_cache::CachedBody) -> Self {
        Self {
            offset: 0,
            ctx: crate::parser::Ctx::default(),
            outer_static_block: false,
            binding_name: None,
            self_binding: false,
            outer: OuterNames::default(),
            skip: SkipData::default(),
            decoded: OnceLock::new(),
            cached: Some(body),
        }
    }
}

/// Hidden names a [`SourceName`] can stand for without pointing into the source.
pub const STATIC_NAMES: [&str; 5] = [
    crate::compiler::analysis::THIS,
    crate::compiler::analysis::NEW_TARGET,
    crate::compiler::analysis::HOME,
    crate::compiler::analysis::CALLEE,
    "arguments",
];

/// A function's binding identifier kept beyond its parse: a range of the source when the
/// source spells it as-is (no allocation), otherwise its decoded text (an escaped name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindingName {
    /// Byte range of the name in the script source.
    Source {
        /// Byte offset.
        start: u32,
        /// Byte length.
        len: u32,
    },
    /// The decoded text.
    Owned(Arc<str>),
}

impl BindingName {
    /// The name for `name`, a slice of `src` or decoded text.
    #[must_use]
    pub fn new(name: &str, src: &str) -> Self {
        let (base, p) = (src.as_ptr() as usize, name.as_ptr() as usize);
        if p >= base
            && p + name.len() <= base + src.len()
            && let (Ok(start), Ok(len)) = (u32::try_from(p - base), u32::try_from(name.len()))
        {
            return Self::Source { start, len };
        }
        Self::Owned(Arc::from(name))
    }

    /// The name as a slice of `src` (the script source), or its owned text in `arena`.
    #[must_use]
    pub fn in_parse<'a>(&self, src: &'a str, arena: &'a crate::arena::Arena) -> &'a str {
        match self {
            Self::Source { start, len } => src
                .get(*start as usize..*start as usize + *len as usize)
                .unwrap_or(""),
            Self::Owned(s) => arena.alloc_str(s),
        }
    }

    /// The text, read from `src` (the script source); empty when a range does not fit it.
    #[must_use]
    pub fn text<'r>(&'r self, src: &'r str) -> &'r str {
        match self {
            Self::Source { start, len } => src
                .get(*start as usize..*start as usize + *len as usize)
                .unwrap_or(""),
            Self::Owned(s) => s,
        }
    }
}

/// A name kept beyond its parse without a copy.
///
/// It is a range of the source text (which compiled code keeps), an index into
/// [`STATIC_NAMES`] (`start` is `u32::MAX`), or an index into a list of owned extras (`start` is
/// `u32::MAX - 1`, for names the source does not spell as-is).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceName {
    /// Byte offset, or a marker (see the type).
    pub start: u32,
    /// Byte length, or an index (see the type).
    pub len: u32,
}

impl SourceName {
    /// The text, read from `src` (the source the name was parsed from) or `extra`.
    #[must_use]
    pub fn text<'r>(self, src: &'r str, extra: &'r [Arc<str>]) -> &'r str {
        match self.start {
            u32::MAX => STATIC_NAMES.get(self.len as usize).copied().unwrap_or(""),
            s if s == u32::MAX - 1 => extra.get(self.len as usize).map_or("", |e| &**e),
            s => src
                .get(s as usize..s as usize + self.len as usize)
                .unwrap_or(""),
        }
    }
}

/// The resolution of names seen from inside a function compiled later.
#[derive(Debug, Clone, Default)]
pub struct OuterNames {
    /// Names that resolve to something other than `fallback`, sorted by their text.
    pub names: Box<[(SourceName, OuterRef)]>,
    /// Names in `names` the source does not spell as-is.
    pub extra: Box<[Arc<str>]>,
    /// How any other name resolves.
    pub fallback: OuterRef,
    /// An enclosing function is a derived constructor (`this` may be uninitialized).
    pub derived: bool,
}

impl OuterNames {
    /// The resolution of `name`; `src` is the function's source.
    #[must_use]
    pub fn get(&self, src: &str, name: &str) -> OuterRef {
        self.names
            .binary_search_by(|(a, _)| a.text(src, &self.extra).cmp(name))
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

impl Code {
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

/// Source positions, compactly: a byte stream of (byte offset delta, unsigned LEB128;
/// source offset delta, signed LEB128) pairs, ascending by byte offset.
#[derive(Debug, Clone, Default)]
pub struct Positions(std::sync::Arc<[u8]>);

impl Positions {
    /// Encodes `(code byte offset, source byte offset)` pairs, ascending by code offset.
    #[must_use]
    pub fn new(pairs: &[(u32, u32)]) -> Self {
        thread_local! {
            // Encoded into a reused buffer, so the result is one exact-size allocation.
            static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        BUF.with(|b| {
            let mut out = b.borrow_mut();
            out.clear();
            let (mut pc, mut at) = (0u32, 0i64);
            for &(p, a) in pairs {
                leb_u(u64::from(p.saturating_sub(pc)), &mut out);
                leb_i(i64::from(a) - at, &mut out);
                pc = p;
                at = i64::from(a);
            }
            let positions = Self(out.as_slice().into());
            if out.capacity() > 1 << 16 {
                *out = Vec::new();
            }
            positions
        })
    }

    /// The pairs.
    pub fn iter(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        let mut r = 0;
        let (mut pc, mut at) = (0u32, 0i64);
        std::iter::from_fn(move || {
            if r >= self.0.len() {
                return None;
            }
            let dp = read_leb_u(&self.0, &mut r)?;
            let da = read_leb_i(&self.0, &mut r)?;
            pc = pc.checked_add(u32::try_from(dp).ok()?)?;
            at = at.checked_add(da)?;
            Some((pc, u32::try_from(at).ok()?))
        })
    }

    /// The source offset recorded last at or before code offset `pc`.
    #[must_use]
    pub fn at(&self, pc: u32) -> Option<u32> {
        self.iter().take_while(|p| p.0 <= pc).last().map(|p| p.1)
    }

    /// The encoded bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    /// Positions from encoded bytes (`None` if they do not decode).
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let p = Self(bytes.into());
        let mut n = 0usize;
        let mut r = 0;
        while r < bytes.len() {
            read_leb_u(bytes, &mut r)?;
            read_leb_i(bytes, &mut r)?;
            n += 1;
        }
        (p.iter().count() == n).then_some(p)
    }
}

fn leb_u(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn leb_i(v: i64, out: &mut Vec<u8>) {
    // Zigzag.
    leb_u(((v << 1) ^ (v >> 63)).cast_unsigned(), out);
}

fn read_leb_u(b: &[u8], r: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let x = *b.get(*r)?;
        *r += 1;
        if shift >= 64 {
            return None;
        }
        v |= u64::from(x & 0x7F) << shift;
        if x & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
    }
}

fn read_leb_i(b: &[u8], r: &mut usize) -> Option<i64> {
    let u = read_leb_u(b, r)?;
    Some((u >> 1).cast_signed() ^ -((u & 1).cast_signed()))
}

/// The parts of compiled code most functions do not have.
#[derive(Debug, Clone, Default)]
pub struct Extra {
    /// Exception handlers (innermost first for nested ranges).
    pub handlers: Box<[Handler]>,
    /// Simple parameter names (for mapped arguments objects).
    pub param_names: Box<[Atom]>,
}

impl Extra {
    /// `Some` when there is anything to keep.
    #[must_use]
    pub fn new(handlers: Box<[Handler]>, param_names: Box<[Atom]>) -> Option<Box<Self>> {
        (!handlers.is_empty() || !param_names.is_empty()).then(|| {
            Box::new(Self {
                handlers,
                param_names,
            })
        })
    }
}

/// What every function of one script or module shares.
#[derive(Debug)]
pub struct Script {
    /// The source text (for `Function.prototype.toString`, positions and lazy compilation).
    pub source: Option<std::sync::Arc<str>>,
    /// The script or module name, for errors.
    pub name: Arc<str>,
    /// The code came from bytes (a code cache), so what is compiled later from its
    /// placeholders is verified before it runs (their recorded data may be damaged).
    pub from_cache: bool,
    /// `Some` for one that runs any number of times ([`crate::runtime::CompiledScript`]): bodies
    /// compiled when a function is first called stay with the code, for the next instance of it.
    /// Counts the bytes of its runtime's instances of the code of all such scripts.
    pub instances: Option<Arc<AtomicUsize>>,
    /// For a script or module loaded from shared code-cache bytes: what its own body (the
    /// top level) was checked to be, so writing it again carries that over.
    pub checked: OnceLock<std::sync::Arc<crate::code_cache::Checked>>,
    /// Where the text is from, if the host said more than the name.
    pub placement: Option<Arc<Placement>>,
    /// Its number among those that are counted, if it is ([`crate::coverage`]).
    pub counted: Option<u32>,
}

/// Where the text of a script is from, besides its name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Placement {
    /// The lines before the text, for stack traces.
    pub lines: i32,
    /// The columns before its first line.
    pub columns: i32,
    /// What the module loader gets as the referrer of `import()`, in place of the name.
    pub referrer: Option<Arc<str>>,
}

impl Script {
    /// A script that is compiled from its text.
    #[must_use]
    pub const fn of(source: Arc<str>, name: Arc<str>, placement: Option<Arc<Placement>>) -> Self {
        Self {
            source: Some(source),
            name,
            from_cache: false,
            instances: None,
            checked: OnceLock::new(),
            placement,
            counted: None,
        }
    }
}

impl Placement {
    /// Where a line and column of the text (counted from 1) are.
    pub(crate) fn position(&self, (line, column): (u32, u32)) -> (u32, u32) {
        let columns = if line == 1 { self.columns } else { 0 };
        (
            line.saturating_add_signed(self.lines).max(1),
            column.saturating_add_signed(columns).max(1),
        )
    }
}

impl Code {
    /// The source text of the function's script.
    #[must_use]
    pub fn source(&self) -> Option<&std::sync::Arc<str>> {
        self.script.source.as_ref()
    }

    /// The name of the function's script.
    #[must_use]
    pub fn script_name(&self) -> &Arc<str> {
        &self.script.name
    }

    /// Exception handlers (innermost first for nested ranges).
    #[must_use]
    pub fn handlers(&self) -> &[Handler] {
        self.extra().as_ref().map_or(&[], |e| &e.handlers)
    }

    /// Simple parameter names (for mapped arguments objects).
    #[must_use]
    pub fn param_names(&self) -> &[Atom] {
        self.extra().as_ref().map_or(&[], |e| &e.param_names)
    }
}

/// Records a freshly compiled function in [`stats`] (and, in debug builds, checks the
/// compiler's output with the verifier).
pub(crate) fn note_compiled(f: &Code, instructions: usize, wide: usize) {
    #[cfg(debug_assertions)]
    if let Err(e) =
        verify::verify(f).and_then(|()| verify::ScopeCheck::default().needs(f).map(drop))
    {
        panic!(
            "the compiler emitted {e} in {:?}:\n{}",
            f.name.to_rust_string(),
            encode::disassemble(f)
        );
    }
    // The verifier's one-pass environment needs, when it finds them, cover the full analysis's.
    #[cfg(debug_assertions)]
    if let Ok(Some(needs)) = verify::verify_with_needs(f) {
        assert!(
            verify::scope_needs(f).is_ok_and(|n| verify::covers(&needs, &n)),
            "one-pass needs of {:?}:\n{}",
            f.name.to_rust_string(),
            encode::disassemble(f)
        );
    }
    stats::note_function(instructions, f.code().len(), wide, f.meta_bytes());
}

impl Code {
    /// Bytes this function's compiled form takes besides its instruction bytes and
    /// feedback: the record itself and its tables (not nested functions).
    #[must_use]
    pub fn meta_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(self.names())
            + std::mem::size_of_val(&*self.consts)
            + self.extra().as_ref().map_or(0, |e| {
                std::mem::size_of::<Extra>()
                    + std::mem::size_of_val(&*e.handlers)
                    + std::mem::size_of_val(&*e.param_names)
            })
            + self.positions().map_or(0, |p| p.bytes().len())
    }
}

/// The counts in front of an `Arc`'s value.
pub(crate) const ARC: usize = 16;

/// What the allocator uses for an allocation of `n` bytes: a header word, rounded up to 16
/// bytes, at least 32 (as glibc's; other allocators round about as much).
#[must_use]
pub(crate) const fn allocated(n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let bytes = (n + 8).next_multiple_of(16);
    if bytes < 32 { 32 } else { bytes }
}

impl Code {
    /// [`Self::allocated_bytes`] and the instructions of this function and those nested in it.
    #[must_use]
    pub(crate) fn tree_bytes(&self) -> usize {
        let mut bytes = 0;
        let mut left = vec![self];
        while let Some(code) = left.pop() {
            // (Those of a script that runs any number of times count while they live.)
            if code.script.instances.is_none() {
                bytes += code.instance_bytes();
            }
            bytes += code.allocated_bytes()
                + code.code().len()
                + code.positions().map_or(0, |p| p.bytes().len());
            left.extend(code.consts.iter().filter_map(|c| match c {
                Const::Function(f) => Some(&**f),
                _ => None,
            }));
        }
        bytes
    }

    /// What a runtime's instance of this function takes once it runs, its inline caches
    /// allocated (nothing for a function not compiled yet: a closure makes do without one).
    fn instance_bytes(&self) -> usize {
        if self.lazy.is_some() {
            return 0;
        }
        let nested = self.consts.len() * size_of::<NestedSlot>();
        let sites = self.ic_props as usize + self.ic_globals as usize;
        let feedback = sites * size_of::<IcEntry>();
        allocated(ARC + size_of::<FunctionCode>()) + allocated(nested) + allocated(feedback)
    }

    /// What an instance takes, one of a function not compiled yet too.
    fn live_instance_bytes(&self) -> usize {
        self.instance_bytes()
            .max(allocated(ARC + size_of::<FunctionCode>()))
    }

    /// The bytes this function's own allocations take (its record, tables and constants;
    /// nested functions count their own, and instructions and positions, which loads of the
    /// same bytes share, count with what they were checked to be).
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        const fn slice<T>(s: &[T]) -> usize {
            allocated(std::mem::size_of_val(s))
        }
        const fn shared<T>(_: &Arc<T>) -> usize {
            allocated(ARC + std::mem::size_of::<T>())
        }
        let constant = |c: &Const| match c {
            Const::Number(_) | Const::Function(_) | Const::Import(..) => 0,
            Const::String(s) => s.allocated_bytes(),
            // (A digit or two: `BigInt` literals are rare.)
            Const::BigInt(b) => shared(b) + allocated(8),
            Const::Template(t) => {
                shared(t)
                    + slice(&t.cooked)
                    + slice(&t.raw)
                    + t.cooked
                        .iter()
                        .flatten()
                        .chain(&t.raw)
                        .map(|s| allocated(ARC + std::mem::size_of_val(&**s)))
                        .sum::<usize>()
            }
            Const::RegExp(pattern, flags) => pattern.allocated_bytes() + flags.allocated_bytes(),
            Const::Names(l) => {
                shared(l)
                    + allocated(ARC + std::mem::size_of_val(&*l.names))
                    + allocated(ARC + std::mem::size_of_val(&*l.flags))
            }
            Const::Globals(g) => {
                shared(g) + slice(&g.vars) + slice(&g.functions) + slice(&g.lexical)
            }
            Const::Scope(s) => {
                shared(s)
                    + slice(&s.private_names)
                    + s.private_names
                        .iter()
                        .map(|n| allocated(ARC + n.len()))
                        .sum::<usize>()
            }
            Const::Class(c) => shared(c) + c.name.allocated_bytes(),
        };
        allocated(ARC + std::mem::size_of::<Self>())
            + self.name.allocated_bytes()
            + slice(&self.consts)
            + self.consts.iter().map(constant).sum::<usize>()
            + self.body.as_ref().map_or(0, |b| {
                allocated(std::mem::size_of::<Body>())
                    + slice(&b.names)
                    + b.extra.as_ref().map_or(0, |e| {
                        allocated(std::mem::size_of::<Extra>())
                            + slice(&e.handlers)
                            + slice(&e.param_names)
                    })
            })
            + self.lazy.as_ref().map_or(0, |l| {
                allocated(std::mem::size_of::<LazyCode>())
                    + slice(&l.outer.names)
                    + slice(&l.outer.extra)
            })
    }
}

/// Skip data (see `parser::skip`): the records of a lazily compiled function's nested lazy
/// functions, taken once when it is compiled.
///
/// Behind a lock only so code is shareable: code compiled from source, the only code with skip
/// data, is its runtime's own.
#[derive(Default)]
pub struct SkipData(std::sync::Mutex<Option<Box<[u8]>>>);

impl SkipData {
    /// Skip data holding `bytes`.
    #[must_use]
    pub const fn new(bytes: Option<Box<[u8]>>) -> Self {
        Self(std::sync::Mutex::new(bytes))
    }

    /// Takes the bytes out (a compiled function frees them).
    pub fn take(&self) -> Option<Box<[u8]>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

impl std::fmt::Debug for SkipData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|b| b.len());
        write!(f, "SkipData({len:?} bytes)")
    }
}
