//! Interned property names and symbols.

use std::collections::BTreeMap;

use crate::string::ConstStr;
use crate::value::{Atom, PropertyKey};

enum Entry {
    Str(ConstStr),
    /// A string atom of the frozen base, its string made on first use.
    Base(std::cell::OnceCell<ConstStr>),
    /// A collected runtime atom (ids are never reused).
    Free,
    Sym {
        description: Option<ConstStr>,
        registered: bool,
    },
}

macro_rules! well_known_atoms {
    ($($name:ident = $text:expr),* $(,)?) => {
        /// Atoms interned at startup, in this order.
        #[allow(missing_docs)]
        pub mod names {
            use crate::value::Atom;
            well_known_atoms!(@consts 0u32; $($name,)*);
        }
        const PREINTERNED: &[&str] = &[$($text),*];
    };
    (@consts $n:expr; $first:ident, $($rest:ident,)*) => {
        pub const $first: Atom = Atom($n);
        well_known_atoms!(@consts $n + 1u32; $($rest,)*);
    };
    (@consts $n:expr;) => {};
}

well_known_atoms! {
    EMPTY = "",
    LENGTH = "length",
    PROTOTYPE = "prototype",
    CONSTRUCTOR = "constructor",
    NAME = "name",
    MESSAGE = "message",
    CAUSE = "cause",
    ERRORS = "errors",
    STACK = "stack",
    VALUE = "value",
    DONE = "done",
    NEXT = "next",
    RETURN = "return",
    THROW = "throw",
    GET = "get",
    SET = "set",
    WRITABLE = "writable",
    ENUMERABLE = "enumerable",
    CONFIGURABLE = "configurable",
    TO_STRING = "toString",
    VALUE_OF = "valueOf",
    TO_JSON = "toJSON",
    THEN = "then",
    CALLEE = "callee",
    CALLER = "caller",
    ARGUMENTS = "arguments",
    UNDEFINED = "undefined",
    INDEX = "index",
    INPUT = "input",
    GROUPS = "groups",
    INDICES = "indices",
    LAST_INDEX = "lastIndex",
    FLAGS = "flags",
    SOURCE = "source",
    GLOBAL = "global",
    IGNORE_CASE = "ignoreCase",
    MULTILINE = "multiline",
    DOT_ALL = "dotAll",
    UNICODE = "unicode",
    UNICODE_SETS = "unicodeSets",
    STICKY = "sticky",
    HAS_INDICES = "hasIndices",
    EXEC = "exec",
    RAW = "raw",
    DEFAULT = "default",
    STATUS = "status",
    REASON = "reason",
    PROXY = "proxy",
    REVOKE = "revoke",
    RESOLVE = "resolve",
    JOIN = "join",
    ADD = "add",
    HAS = "has",
    KEYS = "keys",
    SIZE = "size",
    CONSTRUCT = "construct",
    APPLY = "apply",
    DEFINE_PROPERTY = "defineProperty",
    DELETE_PROPERTY = "deleteProperty",
    GET_OWN_PROPERTY_DESCRIPTOR = "getOwnPropertyDescriptor",
    GET_PROTOTYPE_OF = "getPrototypeOf",
    SET_PROTOTYPE_OF = "setPrototypeOf",
    IS_EXTENSIBLE = "isExtensible",
    PREVENT_EXTENSIONS = "preventExtensions",
    OWN_KEYS = "ownKeys",
    ANONYMOUS = "anonymous",
    STACK_TRACE_LIMIT = "stackTraceLimit",
    // Well-known symbols follow the strings; see `Atoms::new`.
}

/// Well-known symbols, interned right after the strings above.
#[allow(missing_docs)]
pub mod symbols {
    use super::PREINTERNED;
    use crate::value::Atom;

    #[allow(clippy::cast_possible_truncation)] // A few dozen pre-interned names.
    const BASE: u32 = PREINTERNED.len() as u32;
    pub const ASYNC_ITERATOR: Atom = Atom(BASE);
    pub const HAS_INSTANCE: Atom = Atom(BASE + 1);
    pub const IS_CONCAT_SPREADABLE: Atom = Atom(BASE + 2);
    pub const ITERATOR: Atom = Atom(BASE + 3);
    pub const MATCH: Atom = Atom(BASE + 4);
    pub const MATCH_ALL: Atom = Atom(BASE + 5);
    pub const REPLACE: Atom = Atom(BASE + 6);
    pub const SEARCH: Atom = Atom(BASE + 7);
    pub const SPECIES: Atom = Atom(BASE + 8);
    pub const SPLIT: Atom = Atom(BASE + 9);
    pub const TO_PRIMITIVE: Atom = Atom(BASE + 10);
    pub const TO_STRING_TAG: Atom = Atom(BASE + 11);
    pub const UNSCOPABLES: Atom = Atom(BASE + 12);

    /// (symbol, name after `Symbol.`).
    pub const ALL: &[(Atom, &str)] = &[
        (ASYNC_ITERATOR, "asyncIterator"),
        (HAS_INSTANCE, "hasInstance"),
        (IS_CONCAT_SPREADABLE, "isConcatSpreadable"),
        (ITERATOR, "iterator"),
        (MATCH, "match"),
        (MATCH_ALL, "matchAll"),
        (REPLACE, "replace"),
        (SEARCH, "search"),
        (SPECIES, "species"),
        (SPLIT, "split"),
        (TO_PRIMITIVE, "toPrimitive"),
        (TO_STRING_TAG, "toStringTag"),
        (UNSCOPABLES, "unscopables"),
    ];
}

/// A frozen prefix of an atom table that every runtime of a process can start from.
///
/// Made by [`Atoms::freeze`] and used by [`Atoms::with_base`]: its atoms have the same ids
/// everywhere, so code interning the same names finds them without allocating. Immutable and
/// shared across threads.
pub struct AtomBase {
    entries: Box<[BaseEntry]>,
    /// String atoms by content (hashed like [`Atoms`]'s own map).
    map: std::collections::HashMap<Box<[u16]>, Atom, UnitsHashBuilder>,
    registry: BTreeMap<Box<[u16]>, Atom>,
}

enum BaseEntry {
    Str(Box<[u16]>),
    Free,
    Sym {
        description: Option<Box<[u16]>>,
        registered: bool,
    },
}

impl AtomBase {
    /// Number of atoms.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether it has no atoms.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The atom table.
pub struct Atoms {
    entries: Vec<Entry>,
    /// The frozen prefix this table started from, if any.
    base: Option<std::sync::Arc<AtomBase>>,
    /// String atoms first interned from runtime strings (computed keys, JSON keys) and never
    /// used by compiled code or the host: collected when no live object has them as a key.
    collectable: Vec<bool>,
    /// Interned strings by content. A hash map, not a `BTreeMap`: every computed property
    /// key and parsed JSON key is looked up here, and ordered lookups cost one full string
    /// comparison per tree level (a tenth of some page profiles).
    map: std::collections::HashMap<ConstStr, Atom, UnitsHashBuilder>,
    registry: BTreeMap<Box<[u16]>, Atom>,
    /// The `malloc` bytes of the string atoms interned here (estimated; see
    /// [`Atoms::heap_bytes`]).
    bytes: usize,
    /// The string cell of each string atom that has been used as a value (raw handles, 0 for
    /// none): an atom's cell is its interned string in the heap, a root while the atom lives.
    cells: Vec<u32>,
}

/// The estimated `malloc` bytes of one string atom of `units` code units: its string (one
/// allocation of at least 64 bytes), its entry and its index slot.
const fn atom_bytes(units: usize) -> usize {
    let text = if units * 2 + 24 > 64 {
        units * 2 + 24
    } else {
        64
    };
    text + std::mem::size_of::<Entry>() + 2 * std::mem::size_of::<(ConstStr, Atom)>() + 5
}

/// A fast, deterministic hasher for UTF-16 keys (FNV-1a over the code units, then a final
/// mix): atom keys are short and not attacker-chosen in a way that matters for a per-page table.
#[derive(Clone, Copy, Default)]
pub struct UnitsHasher(u64);

impl std::hash::Hasher for UnitsHasher {
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^ (h >> 33)
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut h = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        for &b in bytes {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = h;
    }

    fn write_u16(&mut self, n: u16) {
        let h = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        self.0 = (h ^ u64::from(n)).wrapping_mul(0x0100_0000_01b3);
    }

    fn write_usize(&mut self, n: usize) {
        let h = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        self.0 = (h ^ n as u64).wrapping_mul(0x0100_0000_01b3);
    }
}

/// Builds [`UnitsHasher`]s.
pub type UnitsHashBuilder = std::hash::BuildHasherDefault<UnitsHasher>;

impl Default for Atoms {
    fn default() -> Self {
        Self::new()
    }
}

/// Parses a canonical array index (`0 ..= 2^32 - 2`).
#[must_use]
pub fn array_index(units: &[u16]) -> Option<u32> {
    if units.is_empty() || units.len() > 10 {
        return None;
    }
    if units[0] == u16::from(b'0') {
        return (units.len() == 1).then_some(0);
    }
    let mut v: u64 = 0;
    for &u in units {
        if !(u16::from(b'0')..=u16::from(b'9')).contains(&u) {
            return None;
        }
        v = v * 10 + u64::from(u - u16::from(b'0'));
    }
    if v < 0xFFFF_FFFF {
        u32::try_from(v).ok()
    } else {
        None
    }
}

impl Atoms {
    /// Creates the table with the pre-interned names and well-known symbols.
    #[must_use]
    pub fn new() -> Self {
        let mut a = Self {
            entries: Vec::new(),
            base: None,
            collectable: Vec::new(),
            map: std::collections::HashMap::default(),
            registry: BTreeMap::new(),
            bytes: 0,
            cells: Vec::new(),
        };
        for s in PREINTERNED {
            a.intern_str(s);
        }
        for (_, name) in symbols::ALL {
            a.new_symbol(Some(ConstStr::from(format!("Symbol.{name}"))));
        }
        a
    }

    /// A table starting from `base` (the ids `base` has, then this table's own).
    #[must_use]
    pub fn with_base(base: std::sync::Arc<AtomBase>) -> Self {
        let entries = base
            .entries
            .iter()
            .map(|e| match e {
                BaseEntry::Str(_) => Entry::Base(std::cell::OnceCell::new()),
                BaseEntry::Free => Entry::Free,
                BaseEntry::Sym {
                    description,
                    registered,
                } => Entry::Sym {
                    description: description.as_deref().map(ConstStr::from_slice),
                    registered: *registered,
                },
            })
            .collect::<Vec<_>>();
        Self {
            collectable: vec![false; entries.len()],
            entries,
            map: std::collections::HashMap::default(),
            registry: base.registry.clone(),
            bytes: 0,
            cells: Vec::new(),
            base: Some(base),
        }
    }

    /// The table as a frozen base for other tables ([`Atoms::with_base`]); collectable atoms
    /// are left out (their ids stay unused).
    #[must_use]
    pub fn freeze(&self) -> AtomBase {
        let mut map = std::collections::HashMap::default();
        let entries = self
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let atom = Atom(u32::try_from(i).unwrap_or(u32::MAX));
                let text: Option<Box<[u16]>> = match e {
                    Entry::Str(s) if !self.collectable[i] => Some(s.units().into()),
                    Entry::Base(_) => self.base.as_ref().and_then(|b| match &b.entries[i] {
                        BaseEntry::Str(units) => Some(units.clone()),
                        _ => None,
                    }),
                    Entry::Sym {
                        description,
                        registered,
                    } => {
                        return BaseEntry::Sym {
                            description: description.as_ref().map(|d| d.units().into()),
                            registered: *registered,
                        };
                    }
                    _ => None,
                };
                text.map_or(BaseEntry::Free, |units| {
                    map.insert(units.clone(), atom);
                    BaseEntry::Str(units)
                })
            })
            .collect();
        AtomBase {
            entries,
            map,
            registry: self.registry.clone(),
        }
    }

    /// The base's atom for `units`, if it has one.
    fn in_base(&self, units: &[u16]) -> Option<Atom> {
        self.base.as_ref().and_then(|b| b.map.get(units).copied())
    }

    /// The string of base atom `a`.
    fn base_string(&self, a: Atom) -> ConstStr {
        match self.base.as_ref().and_then(|b| b.entries.get(a.0 as usize)) {
            Some(BaseEntry::Str(units)) => ConstStr::from_slice(units),
            _ => ConstStr::from_slice(&[]),
        }
    }

    /// Interns UTF-16 text as a string atom.
    pub fn intern(&mut self, units: &[u16]) -> Atom {
        if let Some(a) = self.in_base(units) {
            return a;
        }
        if let Some(&a) = self.map.get(units) {
            self.pin(a);
            return a;
        }
        let atom = Atom(u32::try_from(self.entries.len()).unwrap_or(u32::MAX));
        let s = ConstStr::from_slice(units);
        self.entries.push(Entry::Str(s.clone()));
        self.collectable.push(false);
        self.bytes += atom_bytes(units.len());
        self.map.insert(s, atom);
        atom
    }

    /// Interns a compile-time string as a string atom, keeping `s` itself as the atom's
    /// string when the text is new (no copy).
    pub fn intern_const(&mut self, s: &ConstStr) -> Atom {
        if let Some(a) = self.in_base(s.units()) {
            // The base atom's string, made on first use, can be `s` itself (no copy).
            if let Some(Entry::Base(cell)) = self.entries.get(a.0 as usize) {
                let _ = cell.set(s.clone());
            }
            return a;
        }
        if let Some(&a) = self.map.get(s.units()) {
            self.pin(a);
            return a;
        }
        let atom = Atom(u32::try_from(self.entries.len()).unwrap_or(u32::MAX));
        self.entries.push(Entry::Str(s.clone()));
        self.collectable.push(false);
        self.bytes += atom_bytes(s.units().len());
        self.map.insert(s.clone(), atom);
        atom
    }

    fn pin(&mut self, a: Atom) {
        if let Some(c) = self.collectable.get_mut(a.0 as usize) {
            *c = false;
        }
    }

    /// Interns the text of a runtime string.
    /// New atoms made here are collectable (see [`Atoms::sweep`]) until compiled code or the
    /// host interns the same text with [`Atoms::intern`].
    pub fn intern_collectable(&mut self, units: &[u16]) -> Atom {
        if let Some(a) = self.in_base(units) {
            return a;
        }
        if let Some(a) = self.map.get(units) {
            return *a;
        }
        let atom = Atom(u32::try_from(self.entries.len()).unwrap_or(u32::MAX));
        let s = ConstStr::from_slice(units);
        self.entries.push(Entry::Str(s.clone()));
        self.collectable.push(true);
        self.bytes += atom_bytes(units.len());
        self.map.insert(s, atom);
        atom
    }

    /// The string cell of an atom, if one was made.
    #[must_use]
    pub fn cell(&self, a: Atom) -> Option<crate::value::Gc> {
        self.cells
            .get(a.0 as usize)
            .filter(|raw| **raw != 0)
            .map(|raw| crate::value::Gc::from_raw(*raw))
    }

    /// Records the string cell of an atom.
    pub fn set_cell(&mut self, a: Atom, cell: crate::value::Gc) {
        let i = a.0 as usize;
        if self.cells.len() <= i {
            self.cells.resize(i + 1, 0);
        }
        self.cells[i] = cell.raw();
    }

    /// Every atom string cell (collection roots).
    pub fn cells(&self) -> impl Iterator<Item = crate::value::Gc> + '_ {
        self.cells
            .iter()
            .filter(|raw| **raw != 0)
            .map(|raw| crate::value::Gc::from_raw(*raw))
    }

    /// Frees collectable string atoms whose `marks` entry is false (indexed by atom id).
    /// Returns how many were freed. Freed ids are never handed out again, so an id that
    /// escaped marking can never come to name a different string.
    /// The `malloc` bytes of the string atoms interned since the table started (estimated:
    /// the strings, their entries and their index slots), which count against the heap bound.
    #[must_use]
    pub const fn heap_bytes(&self) -> usize {
        self.bytes
    }

    pub fn sweep(&mut self, marks: &[bool]) -> usize {
        let mut freed = 0;
        for (i, c) in self.collectable.iter_mut().enumerate() {
            if *c && !marks.get(i).copied().unwrap_or(true) {
                if let Entry::Str(s) = std::mem::replace(&mut self.entries[i], Entry::Free) {
                    self.map.remove(s.units());
                    self.bytes = self.bytes.saturating_sub(atom_bytes(s.units().len()));
                }
                if let Some(cell) = self.cells.get_mut(i) {
                    *cell = 0;
                }
                *c = false;
                freed += 1;
            }
        }
        freed
    }

    /// Number of atoms not freed.
    #[must_use]
    pub fn live_len(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| !matches!(e, Entry::Free))
            .count()
    }

    /// Whether any atom is collectable (so a sweep can free something).
    #[must_use]
    pub fn has_collectable(&self) -> bool {
        self.collectable.iter().any(|c| *c)
    }

    /// Interns Rust text.
    pub fn intern_str(&mut self, s: &str) -> Atom {
        with_units(s, |units| self.intern(units))
    }

    /// A property key for the text of a runtime string: an index when canonical, otherwise a
    /// (collectable) atom.
    pub fn key_units(&mut self, units: &[u16]) -> PropertyKey {
        array_index(units).map_or_else(
            || PropertyKey::Atom(self.intern_collectable(units)),
            PropertyKey::Index,
        )
    }

    /// A property key for Rust text.
    pub fn key_str(&mut self, s: &str) -> PropertyKey {
        with_units(s, |units| {
            array_index(units)
                .map_or_else(|| PropertyKey::Atom(self.intern(units)), PropertyKey::Index)
        })
    }

    /// Creates a new unique symbol.
    pub fn new_symbol(&mut self, description: Option<ConstStr>) -> Atom {
        let atom = Atom(u32::try_from(self.entries.len()).unwrap_or(u32::MAX));
        self.entries.push(Entry::Sym {
            description,
            registered: false,
        });
        self.collectable.push(false);
        atom
    }

    /// `Symbol.for(key)`.
    pub fn symbol_for(&mut self, key: &ConstStr) -> Atom {
        if let Some(a) = self.registry.get(key.units()) {
            return *a;
        }
        let atom = Atom(u32::try_from(self.entries.len()).unwrap_or(u32::MAX));
        self.entries.push(Entry::Sym {
            description: Some(key.clone()),
            registered: true,
        });
        self.collectable.push(false);
        self.registry.insert(key.units().into(), atom);
        atom
    }

    /// `Symbol.keyFor(sym)`.
    #[must_use]
    pub fn key_for(&self, sym: Atom) -> Option<ConstStr> {
        match self.entries.get(sym.0 as usize) {
            Some(Entry::Sym {
                description,
                registered: true,
            }) => description.clone(),
            _ => None,
        }
    }

    /// Whether the atom is a symbol.
    #[must_use]
    pub fn is_symbol(&self, a: Atom) -> bool {
        matches!(self.entries.get(a.0 as usize), Some(Entry::Sym { .. }))
    }

    /// Whether the symbol is registered (`Symbol.for`).
    #[must_use]
    pub fn is_registered(&self, a: Atom) -> bool {
        matches!(
            self.entries.get(a.0 as usize),
            Some(Entry::Sym {
                registered: true,
                ..
            })
        )
    }

    /// The string of a string atom.
    #[must_use]
    pub fn string(&self, a: Atom) -> Option<&ConstStr> {
        match self.entries.get(a.0 as usize) {
            Some(Entry::Str(s)) => Some(s),
            Some(Entry::Base(cell)) => Some(cell.get_or_init(|| self.base_string(a))),
            _ => None,
        }
    }

    /// The description of a symbol atom.
    #[must_use]
    pub fn description(&self, a: Atom) -> Option<&ConstStr> {
        match self.entries.get(a.0 as usize) {
            Some(Entry::Sym { description, .. }) => description.as_ref(),
            _ => None,
        }
    }

    /// Display text for debugging.
    #[must_use]
    pub fn debug_name(&self, a: Atom) -> String {
        match self.entries.get(a.0 as usize) {
            Some(Entry::Str(s)) => s.to_rust_string(),
            Some(Entry::Base(_)) => self
                .string(a)
                .map(ConstStr::to_rust_string)
                .unwrap_or_default(),
            Some(Entry::Sym { description, .. }) => format!(
                "Symbol({})",
                description
                    .as_ref()
                    .map(ConstStr::to_rust_string)
                    .unwrap_or_default()
            ),
            Some(Entry::Free) | None => String::new(),
        }
    }

    /// Number of atoms.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether empty (never, after construction).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Calls `f` with `s` as UTF-16, converted on the stack when it is short (names usually are).
fn with_units<R>(s: &str, f: impl FnOnce(&[u16]) -> R) -> R {
    if s.len() <= 64 {
        let mut buf = [0_u16; 64];
        let mut n = 0;
        for u in s.encode_utf16() {
            buf[n] = u;
            n += 1;
        }
        return f(&buf[..n]);
    }
    let units: Vec<u16> = s.encode_utf16().collect();
    f(&units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_time_names_find_the_base() {
        let mut first = Atoms::new();
        let x = first.intern_str("zqxBaseName");
        let base = std::sync::Arc::new(first.freeze());
        let mut a = Atoms::with_base(base);
        // A compile-time constant gets the base's atom, not a second one with the same text.
        let s = ConstStr::from("zqxBaseName");
        assert_eq!(a.intern_const(&s), x);
        assert_eq!(a.intern_str("zqxBaseName"), x);
        assert_eq!(a.intern_collectable(s.units()), x);
        // Its string is the constant itself, not a copy.
        assert_eq!(a.string(x).unwrap().units().as_ptr(), s.units().as_ptr());
        let len = a.len();
        assert_eq!(a.intern_const(&ConstStr::from("zqxBaseName")), x);
        assert_eq!(a.len(), len);
    }

    #[test]
    fn interning() {
        let mut a = Atoms::new();
        assert_eq!(a.intern_str("length"), names::LENGTH);
        assert_eq!(a.intern_str("anonymous"), names::ANONYMOUS);
        assert!(a.is_symbol(symbols::ITERATOR));
        assert_eq!(
            a.description(symbols::ITERATOR).unwrap().to_rust_string(),
            "Symbol.iterator"
        );
        assert_eq!(a.key_str("42"), PropertyKey::Index(42));
        assert!(matches!(a.key_str("042"), PropertyKey::Atom(_)));
        assert!(matches!(a.key_str("4294967295"), PropertyKey::Atom(_)));
        let s = a.symbol_for(&ConstStr::from("k"));
        assert_eq!(a.symbol_for(&ConstStr::from("k")), s);
        assert_eq!(a.key_for(s).unwrap().to_rust_string(), "k");
    }
}
