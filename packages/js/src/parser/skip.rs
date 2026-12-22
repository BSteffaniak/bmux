//! Skip data: what parsing a lazily compiled function again needs to know about the lazy
//! functions nested in it, kept as compact bytes instead of a tree of records.
//!
//! A parse writes one record per lazy function into its arena's skip buffer
//! ([`crate::arena::Arena::skip`]) when the function closes, after the records of the lazy
//! functions nested in it (postorder). A function's skip data is the range its nested
//! functions wrote, so its placeholder keeps a copy of those bytes only, and parsing it
//! again finds the records of its direct children by walking that range backwards and reads
//! one only when the parse reaches it.
//!
//! A record is a variable part (LEB128 numbers: offset, distances to the span's start and
//! end, the context bits, flags, kind, `length`, the binding name, the references) and a
//! fixed eight-byte trailer: the variable part's length and the nested records' length, both
//! little-endian `u32`s.

use crate::ast::FunctionKind;
use crate::bytecode::SourceName;

fn put(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        #[allow(clippy::cast_possible_truncation)] // The low seven bits.
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    #[allow(clippy::cast_possible_truncation)] // Below 0x80.
    out.push(v as u8);
}

fn len32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

const fn kind_byte(k: FunctionKind) -> u8 {
    match k {
        FunctionKind::Normal => 0,
        FunctionKind::Arrow => 1,
        FunctionKind::Method => 2,
        FunctionKind::Getter => 3,
        FunctionKind::Setter => 4,
        FunctionKind::ClassConstructor => 5,
        FunctionKind::DerivedConstructor => 6,
        FunctionKind::ClassInitializer => 7,
    }
}

const fn byte_kind(b: u8) -> Option<FunctionKind> {
    Some(match b {
        0 => FunctionKind::Normal,
        1 => FunctionKind::Arrow,
        2 => FunctionKind::Method,
        3 => FunctionKind::Getter,
        4 => FunctionKind::Setter,
        5 => FunctionKind::ClassConstructor,
        6 => FunctionKind::DerivedConstructor,
        7 => FunctionKind::ClassInitializer,
        _ => return None,
    })
}

/// A lazy function's header, as written to and read from a record.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // Independent syntactic flags.
pub struct Header<'n> {
    pub offset: u32,
    pub span: crate::lexer::Span,
    pub ctx: super::Ctx,
    pub is_async: bool,
    pub is_generator: bool,
    pub strict: bool,
    pub uses_arguments: bool,
    pub outer_static_block: bool,
    pub simple_params: bool,
    pub kind: FunctionKind,
    pub length: u32,
    /// The binding identifier: a range of the source, or text.
    pub name: Option<Name<'n>>,
}

/// A name in a record.
#[derive(Debug, Clone, Copy)]
pub enum Name<'n> {
    /// A range of the source.
    Source(u32, u32),
    /// Text the source does not spell as-is.
    Text(&'n str),
}

/// Appends the record of a function closing now: its nested functions' records are the
/// buffer from `nested` on. `refs` are its references (an index marker into `extra`).
pub fn write(
    buf: &mut Vec<u8>,
    nested: usize,
    h: &Header<'_>,
    refs: &[SourceName],
    extra: &[&str],
) {
    let desc = len32(buf.len().saturating_sub(nested));
    let start = buf.len();
    put(buf, h.offset);
    put(buf, h.offset.saturating_sub(h.span.start));
    put(buf, h.span.end.saturating_sub(h.offset));
    put(buf, u32::from(h.ctx.bits()));
    buf.push(
        u8::from(h.is_async)
            | u8::from(h.is_generator) << 1
            | u8::from(h.strict) << 2
            | u8::from(h.uses_arguments) << 3
            | u8::from(h.outer_static_block) << 4
            | u8::from(h.simple_params) << 5,
    );
    buf.push(kind_byte(h.kind));
    put(buf, h.length);
    match h.name {
        None => buf.push(0),
        Some(Name::Source(s, len)) => {
            buf.push(1);
            put(buf, s);
            put(buf, len);
        }
        Some(Name::Text(t)) => {
            buf.push(2);
            put(buf, len32(t.len()));
            buf.extend_from_slice(t.as_bytes());
        }
    }
    put(buf, len32(refs.len()));
    for r in refs {
        match r.start {
            u32::MAX => {
                put(buf, 0);
                put(buf, r.len);
            }
            s if s == u32::MAX - 1 => {
                let t = extra.get(r.len as usize).copied().unwrap_or("");
                put(buf, 1);
                put(buf, len32(t.len()));
                buf.extend_from_slice(t.as_bytes());
            }
            s => {
                put(buf, s.saturating_add(2));
                put(buf, r.len);
            }
        }
    }
    let var = len32(buf.len() - start);
    buf.extend_from_slice(&var.to_le_bytes());
    buf.extend_from_slice(&desc.to_le_bytes());
}

/// Where a nested function's record is.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// Its offset (where parsing reaches it).
    pub offset: u32,
    /// Its variable part.
    var: (u32, u32),
    /// Its own nested functions' records (its skip data).
    pub nested: (u32, u32),
}

fn le32(buf: &[u8], at: usize) -> Option<u32> {
    let b = buf.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// The records at the top level of `range` of `buf`, by offset. `None` when the bytes are
/// damaged.
pub fn index(buf: &[u8], range: (u32, u32), out: &mut Vec<Entry>) -> Option<()> {
    out.clear();
    let start = range.0 as usize;
    let mut at = range.1 as usize;
    if at > buf.len() || start > at {
        return None;
    }
    while at > start {
        let trailer = at.checked_sub(8)?;
        let var_len = le32(buf, trailer)? as usize;
        let desc_len = le32(buf, trailer + 4)? as usize;
        let var = trailer.checked_sub(var_len)?;
        let nested = var.checked_sub(desc_len)?;
        if nested < start {
            return None;
        }
        let mut r = Reader {
            bytes: buf.get(var..trailer)?,
            at: 0,
        };
        out.push(Entry {
            offset: r.u32()?,
            var: (len32(var), len32(trailer)),
            nested: (len32(nested), len32(var)),
        });
        at = nested;
    }
    out.reverse();
    // Offsets ascend in source order (a binary search finds them).
    out.windows(2)
        .all(|w| w[0].offset < w[1].offset)
        .then_some(())
}

struct Reader<'b> {
    bytes: &'b [u8],
    at: usize,
}

impl<'b> Reader<'b> {
    fn u8(&mut self) -> Option<u8> {
        let b = *self.bytes.get(self.at)?;
        self.at += 1;
        Some(b)
    }

    fn u32(&mut self) -> Option<u32> {
        let mut v: u32 = 0;
        for i in 0..5 {
            let b = self.u8()?;
            v |= u32::from(b & 0x7f).checked_shl(7 * i)?;
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }

    fn text(&mut self) -> Option<&'b str> {
        let n = self.u32()? as usize;
        let end = self.at.checked_add(n)?;
        let s = self.bytes.get(self.at..end)?;
        self.at = end;
        std::str::from_utf8(s).ok()
    }
}

/// Reads the record at `e` of `buf` (made from parsing `src`): its header, with its
/// references in `refs` and the texts of extra names passed to `text` (which keeps them and
/// returns their index). `None` when the bytes are damaged.
pub fn read<'b>(
    buf: &'b [u8],
    e: Entry,
    src: &str,
    refs: &mut Vec<SourceName>,
    mut text: impl FnMut(&str) -> u32,
) -> Option<Header<'b>> {
    let mut r = Reader {
        bytes: buf.get(e.var.0 as usize..e.var.1 as usize)?,
        at: 0,
    };
    let in_src = |s: u32, len: u32| {
        s.checked_add(len)
            .is_some_and(|e| src.get(s as usize..e as usize).is_some())
    };
    let offset = r.u32()?;
    let span =
        crate::lexer::Span::new(offset.checked_sub(r.u32()?)?, offset.checked_add(r.u32()?)?);
    let ctx = super::Ctx::from_bits(u16::try_from(r.u32()?).ok()?);
    let flags = r.u8()?;
    let kind = byte_kind(r.u8()?)?;
    let length = r.u32()?;
    let name = match r.u8()? {
        0 => None,
        1 => {
            let (s, len) = (r.u32()?, r.u32()?);
            in_src(s, len).then_some(())?;
            Some(Name::Source(s, len))
        }
        2 => Some(Name::Text(r.text()?)),
        _ => return None,
    };
    let count = r.u32()?;
    refs.clear();
    for _ in 0..count {
        refs.push(match r.u32()? {
            0 => {
                let i = r.u32()?;
                ((i as usize) < crate::bytecode::STATIC_NAMES.len()).then_some(())?;
                SourceName {
                    start: u32::MAX,
                    len: i,
                }
            }
            1 => SourceName {
                start: u32::MAX - 1,
                len: text(r.text()?),
            },
            s => {
                let (s, len) = (s - 2, r.u32()?);
                in_src(s, len).then_some(())?;
                SourceName { start: s, len }
            }
        });
    }
    Some(Header {
        offset,
        span,
        ctx,
        is_async: flags & 1 != 0,
        is_generator: flags & 2 != 0,
        strict: flags & 4 != 0,
        uses_arguments: flags & 8 != 0,
        outer_static_block: flags & 16 != 0,
        simple_params: flags & 32 != 0,
        kind,
        length,
        name,
    })
}

#[cfg(test)]
mod tests {
    use crate::arena::Arena;
    use crate::ast::Stmt;
    use crate::parser::{LazyHeader, ParseOptions, parse, reparse_function};

    const SRC: &str = "function outer(a, b = 1) { var x = a; \
        function inner(c) { return () => c + x + \\u0079 + arguments.length; } \
        const f = async function* named() { yield x; }; \
        return [inner, f, (d) => { function deep() { return d; } return deep; }]; }";

    /// The outer function's header and skip data from a first parse.
    fn first_parse() -> (LazyHeader, Vec<u8>) {
        let arena = Arena::new();
        let program = parse(
            SRC,
            &arena,
            ParseOptions {
                lazy: true,
                ..ParseOptions::default()
            },
        )
        .unwrap();
        let Stmt::Function(f) = program.body[0] else {
            panic!("a function declaration");
        };
        let lazy = f.lazy.expect("lazy");
        let header = LazyHeader {
            name: lazy
                .name
                .map(|n| crate::bytecode::BindingName::new(n.0, SRC)),
            kind: lazy.kind,
            is_async: lazy.is_async,
            is_generator: lazy.is_generator,
            span: lazy.span,
            offset: lazy.offset,
            ctx: lazy.ctx,
            outer_static_block: lazy.outer_static_block,
        };
        let bytes = arena.skip_copy(lazy.skip).expect("nested lazy functions");
        (header, bytes.into_vec())
    }

    /// The tree a parse again of the outer function makes (nested functions as lazy records).
    fn nested(header: &LazyHeader, skip: Option<Vec<u8>>) -> Option<String> {
        let arena = Arena::new();
        arena.set_skip(skip.map(Vec::into_boxed_slice));
        let f = reparse_function(SRC, &arena, header).ok()?;
        Some(format!("{f:?}"))
    }

    #[test]
    fn skipping_finds_what_parsing_finds() {
        let (header, bytes) = first_parse();
        let mut entries = Vec::new();
        let len = super::len32(bytes.len());
        super::index(&bytes, (0, len), &mut entries).unwrap();
        // `inner`, `named` and the arrow (whose `deep` is nested in it).
        assert_eq!(entries.len(), 3);
        assert_eq!(nested(&header, Some(bytes)), nested(&header, None));
    }

    #[test]
    fn damaged_skip_data_parses_or_fails_but_never_panics() {
        let (header, bytes) = first_parse();
        let mut refs = Vec::new();
        let mut entries = Vec::new();
        let mut check = |b: Vec<u8>| {
            let len = super::len32(b.len());
            if super::index(&b, (0, len), &mut entries).is_some() {
                for &e in &entries {
                    let _ = super::read(&b, e, SRC, &mut refs, |_| 0);
                }
            }
            let _ = nested(&header, Some(b));
        };
        for cut in 0..bytes.len() {
            check(bytes[..cut].to_vec());
        }
        for i in 0..bytes.len() {
            for flip in [0x01_u8, 0x80, 0xff] {
                let mut b = bytes.clone();
                b[i] ^= flip;
                check(b);
            }
        }
    }
}
