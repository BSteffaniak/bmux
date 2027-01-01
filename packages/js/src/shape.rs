//! Hidden classes: objects that gain the same properties in the same order share a shape, so a
//! property's slot index can be cached at each access site.

use std::cell::OnceCell;
use std::collections::BTreeMap;

use crate::value::Atom;

/// Property attribute bits.
pub type Attrs = u8;
/// `[[Writable]]`
pub const WRITABLE: Attrs = 1;
/// `[[Enumerable]]`
pub const ENUMERABLE: Attrs = 2;
/// `[[Configurable]]`
pub const CONFIGURABLE: Attrs = 4;
/// The property is an accessor.
pub const ACCESSOR: Attrs = 8;
/// The property is a private element, keyed by its private name.
///
/// It is never an own property key (key enumeration skips it), never enumerable or
/// configurable, and it can be added to a non-extensible object.
pub const PRIVATE: Attrs = 16;
/// Writable, enumerable and configurable data property.
pub const WEC: Attrs = WRITABLE | ENUMERABLE | CONFIGURABLE;

/// A shape identifier.
pub type ShapeId = u32;

/// The empty shape.
pub const ROOT: ShapeId = 0;

/// The empty shape of the objects whose writes a guard checks (`ObjectKind::Guarded`).
///
/// No other object has it or a shape that starts there, so what the caches know about writing to the
/// shapes of other objects never applies to these.
pub const GUARDED_ROOT: ShapeId = 1;

/// Whether `id` is an empty shape, where walks over the properties end.
const fn is_root(id: ShapeId) -> bool {
    id <= GUARDED_ROOT
}

/// Shapes with more properties than this build a lookup table instead of walking parents.
const LINEAR_LIMIT: u32 = 8;

/// Bits of a lookup-table entry holding the slot index (the attributes take the rest).
const SLOT_BITS: u32 = 24;
const SLOT_MASK: u32 = (1 << SLOT_BITS) - 1;

/// Lookups that walk a larger shape before it builds its table.
const TABLE_AFTER_WALKS: u8 = 4;

#[derive(Clone)]
struct Shape {
    parent: ShapeId,
    key: Atom,
    attrs: Attrs,
    /// Number of properties including this one (slot index = count - 1).
    count: u32,
    transitions: Transitions,
    /// The properties by key, sorted: (key, slot index | attributes << 24). A sorted slice
    /// costs 8 bytes a property, a tree map several times that, and every long transition chain
    /// builds one per shape looked up often.
    table: OnceCell<Box<[(u32, u32)]>>,
    /// Lookups answered by walking (the table is built only for shapes looked up often).
    walks: std::cell::Cell<u8>,
    /// Collected: no live object had this shape or a descendant at the last sweep.
    dead: bool,
}

/// A shape's outgoing transitions. Most shapes have at most one (objects built the same way
/// form chains), so a single transition is stored inline instead of in a map node.
#[allow(clippy::box_collection)] // Boxed so the common variants stay 16 bytes.
#[derive(Clone)]
enum Transitions {
    None,
    One(Atom, Attrs, ShapeId),
    Many(Box<BTreeMap<(Atom, Attrs), ShapeId>>),
}

impl Transitions {
    fn get(&self, key: Atom, attrs: Attrs) -> Option<ShapeId> {
        match self {
            Self::None => None,
            Self::One(k, a, next) => (*k == key && *a == attrs).then_some(*next),
            Self::Many(m) => m.get(&(key, attrs)).copied(),
        }
    }

    fn insert(&mut self, key: Atom, attrs: Attrs, next: ShapeId) {
        match self {
            Self::None => *self = Self::One(key, attrs, next),
            Self::One(k, a, n) => {
                let mut m = BTreeMap::new();
                m.insert((*k, *a), *n);
                m.insert((key, attrs), next);
                *self = Self::Many(Box::new(m));
            }
            Self::Many(m) => {
                m.insert((key, attrs), next);
            }
        }
    }

    fn retain(&mut self, keep: impl Fn(ShapeId) -> bool) {
        match self {
            Self::None => {}
            Self::One(_, _, next) => {
                if !keep(*next) {
                    *self = Self::None;
                }
            }
            Self::Many(m) => m.retain(|_, next| keep(*next)),
        }
    }
}

/// The shape tree.
#[derive(Clone)]
pub struct Shapes {
    shapes: Vec<Shape>,
    /// The prototype epoch (see [`Shapes::bump_epoch`]).
    epoch: std::cell::Cell<u32>,
}

impl Default for Shapes {
    fn default() -> Self {
        Self::new()
    }
}

impl Shapes {
    /// Creates the tree with the empty root shapes.
    #[must_use]
    pub fn new() -> Self {
        let root = Shape {
            parent: ROOT,
            key: Atom(u32::MAX),
            attrs: 0,
            count: 0,
            transitions: Transitions::None,
            table: OnceCell::new(),
            walks: std::cell::Cell::new(0),
            dead: false,
        };
        Self {
            shapes: vec![root.clone(), root],
            epoch: std::cell::Cell::new(1),
        }
    }

    /// The prototype epoch: inline cache entries that depend on the prototype chain are
    /// valid only within the epoch they were recorded in.
    #[must_use]
    pub const fn epoch(&self) -> u32 {
        self.epoch.get()
    }

    /// Starts a new prototype epoch (an object used as a prototype changed its property
    /// layout or its own prototype).
    pub fn bump_epoch(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1).max(1));
    }

    /// Number of properties in a shape.
    #[must_use]
    pub fn count(&self, id: ShapeId) -> u32 {
        self.shapes[id as usize].count
    }

    /// Finds a property: (slot index, attributes).
    #[must_use]
    pub fn lookup(&self, id: ShapeId, key: Atom) -> Option<(u32, Attrs)> {
        let s = &self.shapes[id as usize];
        // Shapes passed through while an object gains properties are looked up once or twice;
        // a table for each would cost memory quadratic in the property count.
        let walk = s.count <= LINEAR_LIMIT
            || (s.table.get().is_none() && s.walks.get() < TABLE_AFTER_WALKS && {
                s.walks.set(s.walks.get() + 1);
                true
            });
        if walk {
            let mut cur = id;
            while !is_root(cur) {
                let s = &self.shapes[cur as usize];
                if s.key == key {
                    return Some((s.count - 1, s.attrs));
                }
                cur = s.parent;
            }
            return None;
        }
        let table = s.table.get_or_init(|| {
            let mut t = Vec::with_capacity(s.count as usize);
            let mut cur = id;
            while !is_root(cur) {
                let s = &self.shapes[cur as usize];
                t.push((s.key.0, (s.count - 1) | u32::from(s.attrs) << SLOT_BITS));
                cur = s.parent;
            }
            // Stable: the entry nearest this shape comes first among equal keys and is kept.
            t.sort_by_key(|e| e.0);
            t.dedup_by_key(|e| e.0);
            t.into_boxed_slice()
        });
        let i = table.binary_search_by_key(&key.0, |e| e.0).ok()?;
        let packed = table[i].1;
        #[allow(clippy::cast_possible_truncation)] // The attributes are the top eight bits.
        Some((packed & SLOT_MASK, (packed >> SLOT_BITS) as Attrs))
    }

    /// The shape after adding `key` with `attrs` (cached transition).
    pub fn add(&mut self, id: ShapeId, key: Atom, attrs: Attrs) -> ShapeId {
        if let Some(next) = self.shapes[id as usize].transitions.get(key, attrs) {
            return next;
        }
        let next = ShapeId::try_from(self.shapes.len()).unwrap_or(ShapeId::MAX);
        // Ids from `ShapeId::MAX - 1` up are reserved (the lookup cache's prototype-chain
        // entries use one); a table that large would need hundreds of gigabytes.
        debug_assert!(next < ShapeId::MAX - 1, "shape ids exhausted");
        let count = self.shapes[id as usize].count + 1;
        self.shapes.push(Shape {
            parent: id,
            key,
            attrs,
            count,
            transitions: Transitions::None,
            table: OnceCell::new(),
            walks: std::cell::Cell::new(0),
            dead: false,
        });
        self.shapes[id as usize]
            .transitions
            .insert(key, attrs, next);
        next
    }

    /// The cached transition adding `key` with `attrs` to `id`, if one was made. A key reached
    /// through a transition is never already in `id` (transitions are only made for new keys).
    #[must_use]
    pub fn transition(&self, id: ShapeId, key: Atom, attrs: Attrs) -> Option<ShapeId> {
        self.shapes[id as usize].transitions.get(key, attrs)
    }

    /// The only transition out of `id`, when it has exactly one: what the next object built
    /// the same way will most likely add (JSON.parse predicts keys with it).
    #[must_use]
    pub fn single_transition(&self, id: ShapeId) -> Option<(Atom, Attrs, ShapeId)> {
        match self.shapes[id as usize].transitions {
            Transitions::One(key, attrs, next) => Some((key, attrs, next)),
            _ => None,
        }
    }

    /// The parent shape (the shape before the last property was added).
    #[must_use]
    pub fn parent(&self, id: ShapeId) -> ShapeId {
        self.shapes[id as usize].parent
    }

    /// The last property added in this shape.
    #[must_use]
    pub fn last_key(&self, id: ShapeId) -> Option<Atom> {
        (!is_root(id)).then(|| self.shapes[id as usize].key)
    }

    /// All properties in insertion order: (key, attributes); slot index = position.
    #[must_use]
    pub fn keys(&self, id: ShapeId) -> Vec<(Atom, Attrs)> {
        let mut out = Vec::with_capacity(self.shapes[id as usize].count as usize);
        let mut cur = id;
        while !is_root(cur) {
            let s = &self.shapes[cur as usize];
            out.push((s.key, s.attrs));
            cur = s.parent;
        }
        out.reverse();
        out
    }

    /// Whether the attributes of one of the properties are what `is_one` says.
    pub fn any(&self, id: ShapeId, is_one: impl Fn(Attrs) -> bool) -> bool {
        let mut cur = id;
        while !is_root(cur) {
            let s = &self.shapes[cur as usize];
            if is_one(s.attrs) {
                return true;
            }
            cur = s.parent;
        }
        false
    }

    /// Marks `id` and its ancestors in `marks` (indexed by shape id) and calls `key` for the
    /// key of each newly marked shape.
    pub fn mark_chain(&self, id: ShapeId, marks: &mut [bool], mut key: impl FnMut(Atom)) {
        let mut cur = id;
        while !is_root(cur) {
            let i = cur as usize;
            if i >= marks.len() || marks[i] {
                return;
            }
            marks[i] = true;
            let s = &self.shapes[i];
            key(s.key);
            cur = s.parent;
        }
    }

    /// Frees shapes not in `marks`: their transition and lookup tables are dropped and live
    /// shapes forget transitions to them. Ids are never reused, so inline caches that still
    /// name a freed shape simply never match again. Returns the number freed.
    pub fn sweep(&mut self, marks: &[bool]) -> usize {
        let mut freed = 0;
        for i in GUARDED_ROOT as usize + 1..self.shapes.len() {
            if !marks.get(i).copied().unwrap_or(true) && !self.shapes[i].dead {
                let s = &mut self.shapes[i];
                s.dead = true;
                s.transitions = Transitions::None;
                s.table = OnceCell::new();
                freed += 1;
            }
        }
        if freed > 0 {
            let dead: Vec<bool> = self.shapes.iter().map(|s| s.dead).collect();
            for s in self.shapes.iter_mut().filter(|s| !s.dead) {
                s.transitions.retain(|next| !dead[next as usize]);
            }
        }
        freed
    }

    /// Number of shapes not freed.
    #[must_use]
    pub fn live_len(&self) -> usize {
        self.shapes.iter().filter(|s| !s.dead).count()
    }

    /// Whether `id` is a live shape.
    #[must_use]
    pub fn is_live(&self, id: ShapeId) -> bool {
        self.shapes.get(id as usize).is_some_and(|s| !s.dead)
    }

    /// Number of shapes allocated.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.shapes.len()
    }

    /// Whether only the roots exist.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.shapes.len() <= GUARDED_ROOT as usize + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions_are_shared() {
        let mut s = Shapes::new();
        let a = s.add(ROOT, Atom(1), WEC);
        let b = s.add(a, Atom(2), WEC);
        assert_eq!(s.add(ROOT, Atom(1), WEC), a);
        assert_eq!(s.lookup(b, Atom(1)), Some((0, WEC)));
        assert_eq!(s.lookup(b, Atom(2)), Some((1, WEC)));
        assert_eq!(s.lookup(b, Atom(3)), None);
        let mut cur = ROOT;
        for i in 0..20 {
            cur = s.add(cur, Atom(100 + i), WEC);
        }
        assert_eq!(s.lookup(cur, Atom(105)), Some((5, WEC)));
        assert_eq!(s.keys(b), vec![(Atom(1), WEC), (Atom(2), WEC)]);
        // The other root starts shapes of its own.
        let guarded = s.add(GUARDED_ROOT, Atom(1), WEC);
        assert_ne!(guarded, a);
        assert_eq!(s.lookup(guarded, Atom(1)), Some((0, WEC)));
        assert_eq!(s.lookup(guarded, Atom(2)), None);
        assert_eq!(s.keys(guarded), vec![(Atom(1), WEC)]);
        assert_eq!(s.keys(GUARDED_ROOT), vec![]);
        let marks = vec![false; s.len()];
        s.sweep(&marks);
        assert!(s.is_live(GUARDED_ROOT) && !s.is_live(guarded));
    }
}
