//! A counting bloom filter of ancestor identifiers for fast rejection of descendant selectors.

use super::parser::{Combinator, Compound, SimpleSelector};

const KEY_BITS: u32 = 12;
const KEY_MASK: u32 = (1 << KEY_BITS) - 1;
const SIZE: usize = 1 << KEY_BITS;

/// The hash of a type, id or class name, salted by kind.
#[must_use]
pub fn hash_name(kind: u8, name: &str) -> u32 {
    // FNV-1a, deterministic across platforms and runs.
    let mut hash: u32 = 0x811c_9dc5;
    for byte in std::iter::once(kind).chain(name.bytes()) {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    // Avoid zero, which marks an unused slot.
    hash.max(1)
}

/// The hash of an element's lowercase local name.
#[must_use]
pub fn type_hash(lower_name: &str) -> u32 {
    hash_name(b't', lower_name)
}

/// The hash of an id.
#[must_use]
pub fn id_hash(id: &str) -> u32 {
    hash_name(b'#', id)
}

/// The hash of a class.
#[must_use]
pub fn class_hash(class: &str) -> u32 {
    hash_name(b'.', class)
}

/// A counting bloom filter with 4096 eight-bit counters and two hash functions.
#[derive(Clone)]
pub struct BloomFilter {
    counters: Box<[u8; SIZE]>,
}

impl std::fmt::Debug for BloomFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BloomFilter").finish_non_exhaustive()
    }
}

impl Default for BloomFilter {
    fn default() -> Self {
        Self::new()
    }
}

const fn keys(hash: u32) -> (usize, usize) {
    ((hash & KEY_MASK) as usize, ((hash >> KEY_BITS) & KEY_MASK) as usize)
}

impl BloomFilter {
    /// An empty filter.
    #[must_use]
    pub fn new() -> Self {
        Self {
            counters: Box::new([0; SIZE]),
        }
    }

    /// Clears the filter.
    pub fn clear(&mut self) {
        self.counters.fill(0);
    }

    /// Adds a hash.
    pub fn insert_hash(&mut self, hash: u32) {
        let (a, b) = keys(hash);
        // Saturated counters stay saturated (they can then never be decremented to a false
        // negative).
        if self.counters[a] != u8::MAX {
            self.counters[a] += 1;
        }
        if self.counters[b] != u8::MAX {
            self.counters[b] += 1;
        }
    }

    /// Removes a hash previously inserted.
    pub fn remove_hash(&mut self, hash: u32) {
        let (a, b) = keys(hash);
        if self.counters[a] != u8::MAX && self.counters[a] != 0 {
            self.counters[a] -= 1;
        }
        if self.counters[b] != u8::MAX && self.counters[b] != 0 {
            self.counters[b] -= 1;
        }
    }

    /// Whether the hash may have been inserted (false means definitely not).
    #[must_use]
    pub fn might_contain_hash(&self, hash: u32) -> bool {
        let (a, b) = keys(hash);
        self.counters[a] != 0 && self.counters[b] != 0
    }

    /// Whether all non-zero hashes may be present.
    #[must_use]
    pub fn might_contain_all(&self, hashes: &[u32]) -> bool {
        hashes
            .iter()
            .all(|&hash| hash == 0 || self.might_contain_hash(hash))
    }
}

/// Collects up to four hashes from compounds that must match ancestors of the subject.
#[must_use]
pub fn ancestor_hashes(compounds: &[Compound]) -> [u32; 4] {
    let mut hashes = [0u32; 4];
    let mut count = 0;
    // Whether the compound being visited must be an ancestor of the subject.
    let mut is_ancestor = false;
    for (index, compound) in compounds.iter().enumerate() {
        if index > 0 && is_ancestor {
            for simple in &compound.simple {
                let hash = match simple {
                    SimpleSelector::Id(id) => id_hash(id),
                    SimpleSelector::Class(class) => class_hash(class),
                    SimpleSelector::Type { lower_name, .. } => type_hash(lower_name),
                    _ => continue,
                };
                if count < hashes.len() {
                    hashes[count] = hash;
                    count += 1;
                }
            }
        }
        match compound.combinator {
            Some(Combinator::Child | Combinator::Descendant) => is_ancestor = true,
            Some(Combinator::NextSibling | Combinator::SubsequentSibling) => {
                // A sibling of an ancestor is not an ancestor; a sibling of the subject is not
                // either.
                is_ancestor = false;
            }
            None => break,
        }
    }
    hashes
}
