//! OSC 8 hyperlinks painted into cells.
//!
//! A cell names its link by [`LinkKey`] in its style, a fixed hash of the link, so equal cells
//! stay equal from frame to frame and a frame's cells stay small. The URIs live beside the
//! cells, in the [`LinkTable`] a frame registers them in and a prepared presentation keeps:
//! encoders write a link from it (OSC 8) and frontends ask it what a cell links to
//! ([`crate::presentation::PreparedPresentation::link_at`]).

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

/// A hyperlink's key: a fixed hash (32-bit FNV-1a) of its `id` parameter and URI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LinkKey(NonZeroU32);

impl LinkKey {
    /// The key of the link to `uri` with `id` parameter `id`.
    #[must_use]
    pub fn of(uri: &str, id: Option<&str>) -> Self {
        const OFFSET: u32 = 0x811c_9dc5;
        const PRIME: u32 = 0x0100_0193;
        let mut hash = OFFSET;
        let mut feed = |byte: u8| {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(PRIME);
        };
        match id {
            None => feed(0),
            Some(id) => {
                feed(1);
                id.bytes().for_each(&mut feed);
            }
        }
        feed(0xff);
        uri.bytes().for_each(&mut feed);
        Self(NonZeroU32::new(hash).unwrap_or(NonZeroU32::MIN))
    }

    /// The key that is the number `key` ([`Self::get`]).
    #[must_use]
    pub const fn from_number(key: NonZeroU32) -> Self {
        Self(key)
    }

    /// The key as a number.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// An OSC 8 hyperlink: its target and `id` parameter.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Hyperlink {
    /// The target.
    pub uri: String,
    /// The `id` parameter, joining a link's cells across lines and redraws.
    pub id: Option<String>,
}

impl Hyperlink {
    /// This link's key.
    #[must_use]
    pub fn key(&self) -> LinkKey {
        LinkKey::of(&self.uri, self.id.as_deref())
    }

    /// Write the OSC 8 sequence opening this link (`ST`-terminated). Bytes a terminal would
    /// end the sequence at (controls) are never written: such a link was never stored.
    ///
    /// # Errors
    /// Returns what writing returns.
    pub fn write_open(&self, writer: &mut impl std::io::Write) -> std::io::Result<()> {
        writer.write_all(b"\x1b]8;")?;
        if let Some(id) = &self.id {
            writer.write_all(b"id=")?;
            writer.write_all(id.as_bytes())?;
        }
        writer.write_all(b";")?;
        writer.write_all(self.uri.as_bytes())?;
        writer.write_all(b"\x1b\\")
    }

    /// The OSC 8 sequence closing the open link.
    pub const CLOSE: &'static [u8] = b"\x1b]8;;\x1b\\";
}

/// Hyperlinks by key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkTable {
    links: BTreeMap<LinkKey, Hyperlink>,
    /// Keys that named two links at once: cells name neither, since which one a cell meant is
    /// not known.
    ambiguous: BTreeSet<LinkKey>,
}

impl LinkTable {
    /// An empty table.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            links: BTreeMap::new(),
            ambiguous: BTreeSet::new(),
        }
    }

    /// Longest URI a table keeps, in bytes, as terminals bound it.
    pub const MAX_URI_BYTES: usize = 2083;
    /// Longest `id` a table keeps, in bytes.
    pub const MAX_ID_BYTES: usize = 250;

    /// Keep the link to `uri` with `id`, returning its key, or `None` when the link cannot be
    /// written (empty, too long, or holding control characters) or its key already names
    /// another link (it is then shown unlinked rather than as that link).
    pub fn insert(&mut self, uri: &str, id: Option<&str>) -> Option<LinkKey> {
        let id = id.filter(|id| !id.is_empty() && id.len() <= Self::MAX_ID_BYTES);
        if uri.is_empty()
            || uri.len() > Self::MAX_URI_BYTES
            || uri
                .chars()
                .chain(id.unwrap_or_default().chars())
                .any(char::is_control)
            || id.is_some_and(|id| id.contains([';', ':']))
        {
            return None;
        }
        let key = LinkKey::of(uri, id);
        if self.ambiguous.contains(&key) {
            return None;
        }
        match self.links.get(&key) {
            Some(held) if held.uri == uri && held.id.as_deref() == id => Some(key),
            Some(_) => None,
            None => {
                self.links.insert(
                    key,
                    Hyperlink {
                        uri: uri.to_owned(),
                        id: id.map(str::to_owned),
                    },
                );
                Some(key)
            }
        }
    }

    /// The link `key` names.
    #[must_use]
    pub fn get(&self, key: LinkKey) -> Option<&Hyperlink> {
        self.links.get(&key)
    }

    /// Whether the table holds `key`.
    #[must_use]
    pub fn contains(&self, key: LinkKey) -> bool {
        self.links.contains_key(&key)
    }

    /// Links held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.links.len()
    }

    /// Whether the table holds no link.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }

    /// Every link, by key.
    pub fn iter(&self) -> impl Iterator<Item = (LinkKey, &Hyperlink)> {
        self.links.iter().map(|(key, link)| (*key, link))
    }

    /// Whether adding `other`'s links would change nothing.
    #[must_use]
    pub(crate) fn covers(&self, other: &Self) -> bool {
        other.ambiguous.is_subset(&self.ambiguous)
            && other.links.iter().all(|(key, link)| {
                self.links.get(key) == Some(link) || self.ambiguous.contains(key)
            })
    }

    /// Add every link of `other` this table lacks. A key that names another link in `other`
    /// than here names none from then on: cells of either would show the other's target.
    pub fn extend_from(&mut self, other: &Self) {
        self.ambiguous.extend(&other.ambiguous);
        for (key, link) in &other.links {
            if self.links.entry(*key).or_insert_with(|| link.clone()) != link {
                self.ambiguous.insert(*key);
            }
        }
        for key in &self.ambiguous {
            self.links.remove(key);
        }
    }

    /// Whether a key names two links, and so neither.
    #[must_use]
    pub(crate) fn is_ambiguous(&self) -> bool {
        !self.ambiguous.is_empty()
    }

    /// Every key held, those naming two links included.
    pub(crate) fn keys(&self) -> impl Iterator<Item = LinkKey> {
        self.links.keys().chain(&self.ambiguous).copied()
    }

    /// Drop every link `keep` declines.
    pub fn retain(&mut self, mut keep: impl FnMut(LinkKey) -> bool) {
        self.links.retain(|key, _| keep(*key));
        self.ambiguous.retain(|key| keep(*key));
    }
}

/// Two URIs with one key.
#[cfg(test)]
pub(crate) const COLLIDING: (&str, &str) =
    ("https://example.com/1122789", "https://example.com/1339192");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_key_links_and_refuse_collisions_and_controls() {
        let mut table = LinkTable::default();
        let key = table.insert("https://a", Some("x")).unwrap();
        assert_eq!(key, LinkKey::of("https://a", Some("x")));
        assert_eq!(table.insert("https://a", Some("x")), Some(key));
        assert_ne!(table.insert("https://a", None), Some(key));
        assert_eq!(table.insert("https://a\x1b]", None), None);
        assert_eq!(table.insert("", None), None);
        let mut out = Vec::new();
        table.get(key).unwrap().write_open(&mut out).unwrap();
        assert_eq!(out, b"\x1b]8;id=x;https://a\x1b\\");
    }

    /// Two links of one key (found by search; anyone can make one) never show each other's
    /// target, whichever was painted first.
    #[test]
    fn a_key_two_links_share_names_neither() {
        let (first, second) = COLLIDING;
        let key = LinkKey::of(first, None);
        let table = |uri: &str| {
            let mut table = LinkTable::new();
            table.insert(uri, None).unwrap();
            table
        };
        let mut merged = table(first);
        assert!(merged.covers(&table(first)));
        assert!(!merged.covers(&table(second)));
        merged.extend_from(&table(second));
        assert_eq!(merged.get(key), None);
        assert_eq!(merged.insert(first, None), None);
        // Frames that go on painting either change nothing, until no cell names the key.
        assert!(merged.covers(&table(first)) && merged.covers(&table(second)));
        merged.extend_from(&table(second));
        assert_eq!(merged.get(key), None);
        merged.retain(|_| false);
        assert_eq!(merged.insert(second, None), Some(key));
    }
}
