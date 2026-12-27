//! Interned property names and symbols.

use std::collections::BTreeMap;

use crate::string::ConstStr;
use crate::value::{Atom, PropertyKey};

enum Entry {
    Str(ConstStr),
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
    pub const DISPOSE: Atom = Atom(BASE + 13);
    pub const ASYNC_DISPOSE: Atom = Atom(BASE + 14);

    /// (symbol, its description: `Symbol.` and its name as a property of `Symbol`).
    pub const ALL: &[(Atom, &str)] = &[
        (ASYNC_ITERATOR, "Symbol.asyncIterator"),
        (HAS_INSTANCE, "Symbol.hasInstance"),
        (IS_CONCAT_SPREADABLE, "Symbol.isConcatSpreadable"),
        (ITERATOR, "Symbol.iterator"),
        (MATCH, "Symbol.match"),
        (MATCH_ALL, "Symbol.matchAll"),
        (REPLACE, "Symbol.replace"),
        (SEARCH, "Symbol.search"),
        (SPECIES, "Symbol.species"),
        (SPLIT, "Symbol.split"),
        (TO_PRIMITIVE, "Symbol.toPrimitive"),
        (TO_STRING_TAG, "Symbol.toStringTag"),
        (UNSCOPABLES, "Symbol.unscopables"),
        (DISPOSE, "Symbol.dispose"),
        (ASYNC_DISPOSE, "Symbol.asyncDispose"),
    ];
}

/// A frozen prefix of an atom table that every runtime of a process can start from.
///
/// Made by [`Atoms::freeze`] and used by [`Atoms::with_base`]: its atoms have the same ids
/// everywhere, so code interning the same names finds them without allocating. Immutable and
/// shared across threads. Compact: every text is a range of one buffer, and the string atoms
/// are found through one open-addressed table of ids.
pub struct AtomBase {
    entries: Box<[BaseEntry]>,
    /// The texts of the string atoms and symbol descriptions.
    units: Box<[u16]>,
    /// String atoms by content (an [`Index`] like [`Atoms`]'s own, so one hash of a name looks
    /// it up in both).
    index: Index,
    registry: BTreeMap<Box<[u16]>, Atom>,
}

/// A range of [`AtomBase::units`].
#[derive(Clone, Copy)]
struct Text {
    start: u32,
    len: u32,
}

enum BaseEntry {
    Str(Text),
    Free,
    Sym {
        description: Option<Text>,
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

    fn text(&self, t: Text) -> &[u16] {
        self.units
            .get(t.start as usize..t.start as usize + t.len as usize)
            .unwrap_or(&[])
    }

    /// The text of string atom `i`.
    fn string(&self, i: usize) -> Option<&[u16]> {
        match self.entries.get(i)? {
            BaseEntry::Str(t) => Some(self.text(*t)),
            _ => None,
        }
    }

    /// The string atom whose text is `units` (hashed `hash`, see [`units_hash`]).
    fn find(&self, units: &[u16], hash: u32) -> Option<Atom> {
        self.index
            .find(hash, |id| self.string(id as usize) == Some(units))
            .map(Atom)
    }

    /// A base of `entries` over `units`, indexing its string atoms.
    fn new(entries: Vec<BaseEntry>, units: Vec<u16>, registry: BTreeMap<Box<[u16]>, Atom>) -> Self {
        let mut base = Self {
            entries: entries.into_boxed_slice(),
            units: units.into_boxed_slice(),
            index: Index::default(),
            registry,
        };
        let mut index = Index::default();
        for (id, e) in base.entries.iter().enumerate() {
            if let BaseEntry::Str(t) = e {
                // Each text once (a table never interns one twice).
                index.insert(
                    units_hash(base.text(*t)),
                    u32::try_from(id).unwrap_or(u32::MAX),
                );
            }
        }
        base.index = index;
        base
    }
}

/// An atom of a table's own, as a realm image keeps it ([`Atoms::own_image`]).
#[derive(Debug, Clone)]
pub(crate) enum OwnAtom {
    /// A string atom.
    Str {
        units: Box<[u16]>,
        collectable: bool,
    },
    /// A symbol.
    Sym {
        description: Option<Box<[u16]>>,
        registered: bool,
    },
    /// A collected atom (its id is never reused).
    Free,
}

/// The atom table.
pub struct Atoms {
    /// This table's own atoms, after the base's ids (`entries[j]` is atom `base_len + j`).
    entries: Vec<Entry>,
    /// The frozen prefix this table started from, if any.
    base: Option<std::sync::Arc<AtomBase>>,
    /// The number of ids the base has (0 without one).
    base_len: u32,
    /// The strings (and symbol descriptions) of base atoms, each made on first use; the
    /// table of them only once one is.
    base_strings: std::cell::OnceCell<Box<[std::cell::OnceCell<ConstStr>]>>,
    /// Per own atom (as `entries`): string atoms first interned from runtime strings (computed keys, JSON keys) and never
    /// used by compiled code or the host: collected when no live object has them as a key.
    collectable: Vec<bool>,
    /// This table's own string atoms by content (see [`Index`]): hashed, not a `BTreeMap`,
    /// since every computed property key and parsed JSON key is looked up here, and ordered
    /// lookups cost one full string comparison per tree level (a tenth of some page profiles).
    index: Index,
    registry: BTreeMap<Box<[u16]>, Atom>,
    /// The `malloc` bytes of the string atoms interned here (estimated; see
    /// [`Atoms::heap_bytes`]).
    bytes: usize,
    /// The string cell of each string atom that has been used as a value (raw handles, 0 for
    /// none): an atom's cell is its interned string in the heap, a root while the atom lives.
    cells: Vec<u32>,
}

/// The estimated `malloc` bytes of one string atom of `units` code units: its string (one
/// allocation of at least 64 bytes), its entry and its index slots (at most 3/4 full, and
/// doubling).
const fn atom_bytes(units: usize) -> usize {
    let text = if units * 2 + 24 > 64 {
        units * 2 + 24
    } else {
        64
    };
    text + std::mem::size_of::<Entry>() + 3 * std::mem::size_of::<u64>() + 1
}

/// The index of a table's own string atoms by content: an open-addressed table of
/// `(hash, atom id + 1)` pairs packed into a `u64` (0 for an empty slot), linear probing, at
/// most 3/4 full, deleting by backward shift (no tombstones).
///
/// Not a `BTreeMap` (see [`Atoms`]'s `index`), and not a `HashMap<ConstStr, Atom>` either: that
/// took 16 bytes and a control byte a bucket at about half load, 136 KiB for react-todomvc's
/// 4.4 K atoms, held twice while it grew. Here a slot is 8 bytes and keeps the hash, so a
/// probe compares strings only on a matching hash and growing never rehashes a string.
#[derive(Default)]
struct Index {
    slots: Vec<u64>,
    len: usize,
}

/// The hash of an atom's code units.
pub(crate) fn units_hash(units: &[u16]) -> u32 {
    use std::hash::Hasher as _;
    let mut h = UnitsHasher::default();
    for &u in units {
        h.write_u16(u);
    }
    #[allow(clippy::cast_possible_truncation)] // The low half of a mixed hash.
    let h = h.finish() as u32;
    h
}

impl Index {
    const fn mask(&self) -> usize {
        self.slots.len().wrapping_sub(1)
    }

    const fn slot(hash: u32, id: u32) -> u64 {
        ((hash as u64) << 32) | (id as u64 + 1)
    }

    /// The atom hashed `hash` for which `equal` holds.
    fn find(&self, hash: u32, mut equal: impl FnMut(u32) -> bool) -> Option<u32> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.mask();
        let mut i = hash as usize & mask;
        loop {
            let slot = self.slots[i];
            if slot == 0 {
                return None;
            }
            #[allow(clippy::cast_possible_truncation)] // The packed halves.
            let (h, id) = ((slot >> 32) as u32, (slot as u32) - 1);
            if h == hash && equal(id) {
                return Some(id);
            }
            i = (i + 1) & mask;
        }
    }

    /// Adds atom `id`, hashed `hash` (not in the index yet).
    fn insert(&mut self, hash: u32, id: u32) {
        if (self.len + 1) * 4 > self.slots.len() * 3 {
            self.grow();
        }
        let mask = self.mask();
        let mut i = hash as usize & mask;
        while self.slots[i] != 0 {
            i = (i + 1) & mask;
        }
        self.slots[i] = Self::slot(hash, id);
        self.len += 1;
    }

    fn grow(&mut self) {
        let cap = (self.slots.len() * 2).max(64);
        let old = std::mem::replace(&mut self.slots, vec![0; cap]);
        let mask = cap - 1;
        for slot in old.into_iter().filter(|s| *s != 0) {
            let mut i = (slot >> 32) as usize & mask;
            while self.slots[i] != 0 {
                i = (i + 1) & mask;
            }
            self.slots[i] = slot;
        }
    }

    /// Removes atom `id`, hashed `hash` (in the index).
    fn remove(&mut self, hash: u32, id: u32) {
        let mask = self.mask();
        let target = Self::slot(hash, id);
        let mut hole = hash as usize & mask;
        while self.slots[hole] != target {
            hole = (hole + 1) & mask;
        }
        // Backward shift: a later slot of the run moves into the hole unless its home position
        // lies after the hole (cyclically), so every probe still reaches it.
        let mut j = hole;
        loop {
            j = (j + 1) & mask;
            let slot = self.slots[j];
            if slot == 0 {
                break;
            }
            let ideal = (slot >> 32) as usize & mask;
            if (j.wrapping_sub(ideal) & mask) >= (j.wrapping_sub(hole) & mask) {
                self.slots[hole] = slot;
                hole = j;
            }
        }
        self.slots[hole] = 0;
        self.len -= 1;
    }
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
        /// What the names of the built-ins grow to one by one.
        const BUILT_IN: usize = 512;
        let mut a = Self {
            entries: Vec::with_capacity(BUILT_IN),
            base: None,
            base_len: 0,
            base_strings: std::cell::OnceCell::new(),
            collectable: Vec::with_capacity(BUILT_IN),
            index: Index {
                slots: vec![0; 2 * BUILT_IN],
                len: 0,
            },
            registry: BTreeMap::new(),
            bytes: 0,
            cells: Vec::new(),
        };
        for s in PREINTERNED {
            a.intern_str(s);
        }
        for (_, description) in symbols::ALL {
            a.new_symbol(Some(with_units(description, ConstStr::from_slice)));
        }
        a
    }

    /// A table starting from `base` (the ids `base` has, then this table's own). Nothing is
    /// made per base atom: the base answers for its ids, and their strings are made on first
    /// use.
    #[must_use]
    pub fn with_base(base: std::sync::Arc<AtomBase>) -> Self {
        Self {
            entries: Vec::new(),
            base_len: u32::try_from(base.len()).unwrap_or(u32::MAX),
            base_strings: std::cell::OnceCell::new(),
            collectable: Vec::new(),
            index: Index::default(),
            registry: base.registry.clone(),
            bytes: 0,
            cells: Vec::new(),
            base: Some(base),
        }
    }

    /// The base's entry for `a`, when `a` is a base atom.
    fn base_entry(&self, a: Atom) -> Option<&BaseEntry> {
        if a.0 < self.base_len {
            self.base.as_ref()?.entries.get(a.0 as usize)
        } else {
            None
        }
    }

    /// This table's own entry for `a`, when `a` is not a base atom.
    fn own_entry(&self, a: Atom) -> Option<&Entry> {
        self.entries.get(a.0.checked_sub(self.base_len)? as usize)
    }

    /// The id the next atom gets.
    fn next_id(&self) -> u32 {
        self.base_len
            .saturating_add(u32::try_from(self.entries.len()).unwrap_or(u32::MAX))
    }

    /// The string (or symbol description) of base atom `a`, made on first use.
    fn base_cell(&self, a: Atom) -> Option<&std::cell::OnceCell<ConstStr>> {
        let cells = self.base_strings.get_or_init(|| {
            (0..self.base_len)
                .map(|_| std::cell::OnceCell::new())
                .collect()
        });
        cells.get(a.0 as usize)
    }

    /// The table as a frozen base for other tables ([`Atoms::with_base`]); collectable atoms
    /// are left out (their ids stay unused).
    #[must_use]
    pub fn freeze(&self) -> AtomBase {
        let mut entries: Vec<BaseEntry> = Vec::with_capacity(self.len());
        let mut units: Vec<u16> = Vec::new();
        let mut keep = |text: &[u16]| {
            let start = u32::try_from(units.len()).unwrap_or(u32::MAX);
            units.extend_from_slice(text);
            Text {
                start,
                len: u32::try_from(text.len()).unwrap_or(0),
            }
        };
        if let Some(base) = &self.base {
            for e in base.entries.iter().take(self.base_len as usize) {
                entries.push(match e {
                    BaseEntry::Str(t) => BaseEntry::Str(keep(base.text(*t))),
                    BaseEntry::Free => BaseEntry::Free,
                    BaseEntry::Sym {
                        description,
                        registered,
                    } => BaseEntry::Sym {
                        description: description.map(|t| keep(base.text(t))),
                        registered: *registered,
                    },
                });
            }
        }
        for (j, e) in self.entries.iter().enumerate() {
            entries.push(match e {
                Entry::Str(s) if !self.collectable[j] => BaseEntry::Str(keep(s.units())),
                Entry::Sym {
                    description,
                    registered,
                } => BaseEntry::Sym {
                    description: description.as_ref().map(|d| keep(d.units())),
                    registered: *registered,
                },
                _ => BaseEntry::Free,
            });
        }
        AtomBase::new(entries, units, self.registry.clone())
    }

    /// The base's atom for `units` (hashed `hash`), if it has one.
    fn in_base(&self, units: &[u16], hash: u32) -> Option<Atom> {
        self.base.as_ref().and_then(|b| b.find(units, hash))
    }

    /// This table's own string atom for `units` (hashed `hash`), if it has one.
    fn own(&self, units: &[u16], hash: u32) -> Option<Atom> {
        self.index
            .find(
                hash,
                |id| matches!(self.own_entry(Atom(id)), Some(Entry::Str(s)) if s.units() == units),
            )
            .map(Atom)
    }

    /// Adds a new string atom.
    fn push_str(&mut self, s: ConstStr, hash: u32, collectable: bool) -> Atom {
        let id = self.next_id();
        self.bytes += atom_bytes(s.units().len());
        self.entries.push(Entry::Str(s));
        self.collectable.push(collectable);
        self.index.insert(hash, id);
        Atom(id)
    }

    /// Interns UTF-16 text as a string atom.
    pub fn intern(&mut self, units: &[u16]) -> Atom {
        let hash = units_hash(units);
        if let Some(a) = self.in_base(units, hash) {
            return a;
        }
        if let Some(a) = self.own(units, hash) {
            self.pin(a);
            return a;
        }
        self.push_str(ConstStr::from_slice(units), hash, false)
    }

    /// The atom of the ASCII name `name`, if anything has interned it.
    pub(crate) fn known(&self, name: &str) -> Option<Atom> {
        let units: Vec<u16> = name.bytes().map(u16::from).collect();
        let hash = units_hash(&units);
        self.in_base(&units, hash)
            .or_else(|| self.own(&units, hash))
    }

    /// Interns a compile-time string as a string atom, keeping `s` itself as the atom's
    /// string when the text is new (no copy).
    pub fn intern_const(&mut self, s: &ConstStr) -> Atom {
        let hash = units_hash(s.units());
        if let Some(a) = self.in_base(s.units(), hash) {
            // The base atom's string, made on first use, can be `s` itself (no copy).
            if let Some(cell) = self.base_cell(a) {
                let _ = cell.set(s.clone());
            }
            return a;
        }
        if let Some(a) = self.own(s.units(), hash) {
            self.pin(a);
            return a;
        }
        self.push_str(s.clone(), hash, false)
    }

    fn pin(&mut self, a: Atom) {
        if let Some(j) = a.0.checked_sub(self.base_len)
            && let Some(c) = self.collectable.get_mut(j as usize)
        {
            *c = false;
        }
    }

    /// Interns the text of a runtime string.
    /// New atoms made here are collectable (see [`Atoms::sweep`]) until compiled code or the
    /// host interns the same text with [`Atoms::intern`].
    pub fn intern_collectable(&mut self, units: &[u16]) -> Atom {
        self.intern_collectable_hashed(units, units_hash(units))
    }

    /// [`Atoms::intern_collectable`] with the text's hash already known (a string cell
    /// caches it), so the text is hashed once however often it is interned.
    pub(crate) fn intern_collectable_hashed(&mut self, units: &[u16], hash: u32) -> Atom {
        debug_assert_eq!(hash, units_hash(units));
        if let Some(a) = self.in_base(units, hash) {
            return a;
        }
        if let Some(a) = self.own(units, hash) {
            return a;
        }
        self.push_str(ConstStr::from_slice(units), hash, true)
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

    /// The table of atom string cells, by atom (raw handles, 0 for none), as a realm image
    /// keeps it.
    pub(crate) fn cell_table(&self) -> &[u32] {
        &self.cells
    }

    /// Starts the table of atom string cells as a realm image kept it (its cells are the
    /// image's).
    pub(crate) fn set_cell_table(&mut self, cells: &[u32]) {
        self.cells = cells.to_vec();
    }

    /// This table's own atoms (after its base's), as a realm image keeps them: their texts as
    /// plain code units, so the image is shared across threads.
    pub(crate) fn own_image(&self) -> Vec<OwnAtom> {
        self.entries
            .iter()
            .zip(&self.collectable)
            .map(|(e, &collectable)| match e {
                Entry::Str(s) => OwnAtom::Str {
                    units: s.units().into(),
                    collectable,
                },
                Entry::Sym {
                    description,
                    registered,
                } => OwnAtom::Sym {
                    description: description.as_ref().map(|d| d.units().into()),
                    registered: *registered,
                },
                Entry::Free => OwnAtom::Free,
            })
            .collect()
    }

    /// Adds a realm image's own atoms ([`Atoms::own_image`]) to this table, which has none of
    /// its own yet, so they get the ids they had.
    pub(crate) fn push_own_image(&mut self, own: &[OwnAtom]) {
        debug_assert!(
            self.entries.is_empty(),
            "a table with none of its own atoms"
        );
        for a in own {
            match a {
                OwnAtom::Str { units, collectable } => {
                    self.push_str(ConstStr::from_slice(units), units_hash(units), *collectable);
                }
                OwnAtom::Sym {
                    description,
                    registered,
                } => {
                    let atom = Atom(self.next_id());
                    self.entries.push(Entry::Sym {
                        description: description.as_deref().map(ConstStr::from_slice),
                        registered: *registered,
                    });
                    self.collectable.push(false);
                    if *registered && let Some(key) = description {
                        self.registry.insert(key.clone(), atom);
                    }
                }
                OwnAtom::Free => {
                    self.entries.push(Entry::Free);
                    self.collectable.push(false);
                }
            }
        }
    }

    /// The base this table started from.
    pub(crate) const fn base(&self) -> Option<&std::sync::Arc<AtomBase>> {
        self.base.as_ref()
    }

    /// Every atom string cell (collection roots).
    pub fn cells(&self) -> impl Iterator<Item = crate::value::Gc> + '_ {
        self.cells
            .iter()
            .filter(|raw| **raw != 0)
            .map(|raw| crate::value::Gc::from_raw(*raw))
    }

    /// The `malloc` bytes of the string atoms interned since the table started (estimated:
    /// the strings, their entries and their index slots), which count against the heap bound.
    #[must_use]
    pub const fn heap_bytes(&self) -> usize {
        self.bytes
    }

    /// Frees collectable string atoms whose `marks` entry is false (indexed by atom id).
    /// Returns how many were freed. Freed ids are never handed out again, so an id that
    /// escaped marking can never come to name a different string. Base atoms are never
    /// collectable.
    pub fn sweep(&mut self, marks: &[bool]) -> usize {
        let mut freed = 0;
        let base_len = self.base_len as usize;
        for (j, c) in self.collectable.iter_mut().enumerate() {
            let i = base_len + j;
            if *c && !marks.get(i).copied().unwrap_or(true) {
                if let Entry::Str(s) = std::mem::replace(&mut self.entries[j], Entry::Free) {
                    #[allow(clippy::cast_possible_truncation)] // Atom ids are 32-bit.
                    self.index.remove(units_hash(s.units()), i as u32);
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
        let base = self.base.as_ref().map_or(0, |b| {
            b.entries
                .iter()
                .take(self.base_len as usize)
                .filter(|e| !matches!(e, BaseEntry::Free))
                .count()
        });
        base + self
            .entries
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
        let atom = Atom(self.next_id());
        self.bytes += atom_bytes(description.as_ref().map_or(0, |d| d.units().len()));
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
        let atom = Atom(self.next_id());
        // The registry keeps a copy of the text, and an entry.
        self.bytes += atom_bytes(key.units().len())
            + 2 * key.units().len()
            + crate::heap::external::btree_entry::<Box<[u16]>, Atom>();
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
        if self.is_registered(sym) {
            self.description(sym).cloned()
        } else {
            None
        }
    }

    /// Whether the atom is a symbol.
    #[must_use]
    pub fn is_symbol(&self, a: Atom) -> bool {
        matches!(self.base_entry(a), Some(BaseEntry::Sym { .. }))
            || matches!(self.own_entry(a), Some(Entry::Sym { .. }))
    }

    /// Whether the symbol is registered (`Symbol.for`).
    #[must_use]
    pub fn is_registered(&self, a: Atom) -> bool {
        matches!(
            self.base_entry(a),
            Some(BaseEntry::Sym {
                registered: true,
                ..
            })
        ) || matches!(
            self.own_entry(a),
            Some(Entry::Sym {
                registered: true,
                ..
            })
        )
    }

    /// The text of a string atom (a base atom's from the base, without making its string).
    #[must_use]
    pub fn units(&self, a: Atom) -> Option<&[u16]> {
        if a.0 < self.base_len {
            let base = self.base.as_ref()?;
            return match self.base_entry(a)? {
                BaseEntry::Str(t) => Some(base.text(*t)),
                _ => None,
            };
        }
        match self.own_entry(a) {
            Some(Entry::Str(s)) => Some(s.units()),
            _ => None,
        }
    }

    /// The string of a string atom.
    #[must_use]
    pub fn string(&self, a: Atom) -> Option<&ConstStr> {
        if a.0 < self.base_len {
            let units = self.units(a)?;
            return Some(
                self.base_cell(a)?
                    .get_or_init(|| ConstStr::from_slice(units)),
            );
        }
        match self.own_entry(a) {
            Some(Entry::Str(s)) => Some(s),
            _ => None,
        }
    }

    /// The description of a symbol atom.
    #[must_use]
    pub fn description(&self, a: Atom) -> Option<&ConstStr> {
        if a.0 < self.base_len {
            let BaseEntry::Sym {
                description: Some(t),
                ..
            } = self.base_entry(a)?
            else {
                return None;
            };
            let units = self.base.as_ref()?.text(*t);
            return Some(
                self.base_cell(a)?
                    .get_or_init(|| ConstStr::from_slice(units)),
            );
        }
        match self.own_entry(a) {
            Some(Entry::Sym { description, .. }) => description.as_ref(),
            _ => None,
        }
    }

    /// Display text for debugging.
    #[must_use]
    pub fn debug_name(&self, a: Atom) -> String {
        let text = |s: Option<&ConstStr>| s.map_or_default(ConstStr::to_rust_string);
        if self.is_symbol(a) {
            format!("Symbol({})", text(self.description(a)))
        } else {
            text(self.string(a))
        }
    }

    /// Number of atoms.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.base_len as usize + self.entries.len()
    }

    /// Whether empty (never, after construction).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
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
    fn a_table_started_from_a_base_answers_for_its_ids() {
        let mut first = Atoms::new();
        let x = first.intern_str("zqxBaseName");
        let reg = first.symbol_for(&ConstStr::from("zqxKey"));
        let gone = first.intern_collectable(&[u16::from(b'q'), u16::from(b'z')]);
        let base = std::sync::Arc::new(first.freeze());
        let mut a = Atoms::with_base(std::sync::Arc::clone(&base));
        assert_eq!(a.len(), base.len());
        // Strings, symbols and their descriptions come from the base.
        assert_eq!(a.string(x).unwrap().to_rust_string(), "zqxBaseName");
        assert!(a.is_symbol(symbols::ITERATOR));
        assert_eq!(
            a.description(symbols::ITERATOR).unwrap().to_rust_string(),
            "Symbol.iterator"
        );
        assert_eq!(a.debug_name(symbols::ITERATOR), "Symbol(Symbol.iterator)");
        assert!(a.is_registered(reg));
        assert_eq!(a.key_for(reg).unwrap().to_rust_string(), "zqxKey");
        assert_eq!(a.symbol_for(&ConstStr::from("zqxKey")), reg);
        // A collectable atom was left out of the base: its id names nothing.
        assert!(a.string(gone).is_none());
        // New atoms follow the base's ids, and freezing again keeps every id.
        let y = a.intern_str("zqxOwnName");
        assert_eq!(y.0 as usize, base.len());
        // One left out (the collectable atom), one added.
        assert_eq!(a.live_len(), first.live_len());
        let again = Atoms::with_base(std::sync::Arc::new(a.freeze()));
        assert_eq!(again.string(y).unwrap().to_rust_string(), "zqxOwnName");
        assert_eq!(again.string(x).unwrap().to_rust_string(), "zqxBaseName");
    }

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

    #[test]
    fn index_survives_growth_and_sweeps() {
        let mut a = Atoms::new();
        let units = |i: usize| format!("k{i}").encode_utf16().collect::<Vec<u16>>();
        let ids: Vec<Atom> = (0..5000).map(|i| a.intern_collectable(&units(i))).collect();
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(a.intern_collectable(&units(i)), *id);
        }
        // Free every other one (backward-shift deletion must keep the rest reachable).
        let mut marks = vec![true; a.len()];
        for id in ids.iter().step_by(2) {
            marks[id.0 as usize] = false;
        }
        assert_eq!(a.sweep(&marks), 2500);
        for (i, id) in ids.iter().enumerate() {
            if i % 2 == 1 {
                assert_eq!(a.intern_collectable(&units(i)), *id, "kept atom {i}");
                assert_eq!(a.string(*id).unwrap().units(), &units(i)[..]);
            }
        }
        let again = a.intern_collectable(&units(0));
        assert_ne!(again, ids[0], "a freed id is not reused");
        assert_eq!(a.intern_str("length"), names::LENGTH);
        // A base made from the table finds the same names (collectable ones are left out,
        // so pin one first).
        assert_eq!(a.intern(&units(1)), ids[1]);
        let base = std::sync::Arc::new(a.freeze());
        let mut b = Atoms::with_base(base);
        assert_eq!(b.intern(&units(1)), ids[1]);
        assert_eq!(b.intern_str("length"), names::LENGTH);
    }
}
