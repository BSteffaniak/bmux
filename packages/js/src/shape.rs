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
/// Writable, enumerable and configurable data property.
pub const WEC: Attrs = WRITABLE | ENUMERABLE | CONFIGURABLE;

/// A shape identifier.
pub type ShapeId = u32;

/// The empty shape.
pub const ROOT: ShapeId = 0;

/// Shapes with more properties than this build a lookup table instead of walking parents.
const LINEAR_LIMIT: u32 = 8;

struct Shape {
    parent: ShapeId,
    key: Atom,
    attrs: Attrs,
    /// Number of properties including this one (slot index = count - 1).
    count: u32,
    transitions: BTreeMap<(Atom, Attrs), ShapeId>,
    table: OnceCell<BTreeMap<Atom, (u32, Attrs)>>,
}

/// The shape tree.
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
    /// Creates the tree with the empty root shape.
    #[must_use]
    pub fn new() -> Self {
        Self {
            shapes: vec![Shape {
                parent: ROOT,
                key: Atom(u32::MAX),
                attrs: 0,
                count: 0,
                transitions: BTreeMap::new(),
                table: OnceCell::new(),
            }],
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
        if s.count <= LINEAR_LIMIT {
            let mut cur = id;
            while cur != ROOT {
                let s = &self.shapes[cur as usize];
                if s.key == key {
                    return Some((s.count - 1, s.attrs));
                }
                cur = s.parent;
            }
            return None;
        }
        s.table
            .get_or_init(|| {
                let mut t = BTreeMap::new();
                let mut cur = id;
                while cur != ROOT {
                    let s = &self.shapes[cur as usize];
                    t.entry(s.key).or_insert((s.count - 1, s.attrs));
                    cur = s.parent;
                }
                t
            })
            .get(&key)
            .copied()
    }

    /// The shape after adding `key` with `attrs` (cached transition).
    pub fn add(&mut self, id: ShapeId, key: Atom, attrs: Attrs) -> ShapeId {
        if let Some(&next) = self.shapes[id as usize].transitions.get(&(key, attrs)) {
            return next;
        }
        let next = ShapeId::try_from(self.shapes.len()).unwrap_or(ShapeId::MAX);
        let count = self.shapes[id as usize].count + 1;
        self.shapes.push(Shape {
            parent: id,
            key,
            attrs,
            count,
            transitions: BTreeMap::new(),
            table: OnceCell::new(),
        });
        self.shapes[id as usize]
            .transitions
            .insert((key, attrs), next);
        next
    }

    /// The parent shape (the shape before the last property was added).
    #[must_use]
    pub fn parent(&self, id: ShapeId) -> ShapeId {
        self.shapes[id as usize].parent
    }

    /// The last property added in this shape.
    #[must_use]
    pub fn last_key(&self, id: ShapeId) -> Option<Atom> {
        (id != ROOT).then(|| self.shapes[id as usize].key)
    }

    /// All properties in insertion order: (key, attributes); slot index = position.
    #[must_use]
    pub fn keys(&self, id: ShapeId) -> Vec<(Atom, Attrs)> {
        let mut out = Vec::with_capacity(self.shapes[id as usize].count as usize);
        let mut cur = id;
        while cur != ROOT {
            let s = &self.shapes[cur as usize];
            out.push((s.key, s.attrs));
            cur = s.parent;
        }
        out.reverse();
        out
    }

    /// Number of shapes allocated.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.shapes.len()
    }

    /// Whether only the root exists.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.shapes.len() <= 1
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
    }
}
