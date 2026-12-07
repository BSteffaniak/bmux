//! OSC 8 hyperlinks painted into cells.
//!
//! A cell names its link by [`LinkKey`] in its style, a fixed hash of the link, so equal cells
//! stay equal from frame to frame and a frame's cells stay small. The URIs live beside the
//! cells, in the [`LinkTable`] a frame registers them in and a prepared presentation keeps:
//! encoders write a link from it (OSC 8) and frontends ask it what a cell links to
//! ([`crate::presentation::PreparedPresentation::link_at`]).

use std::collections::BTreeMap;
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
pub struct LinkTable(BTreeMap<LinkKey, Hyperlink>);

impl LinkTable {
    /// An empty table.
    #[must_use]
    pub const fn new() -> Self {
        Self(BTreeMap::new())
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
        match self.0.get(&key) {
            Some(held) if held.uri == uri && held.id.as_deref() == id => Some(key),
            Some(_) => None,
            None => {
                self.0.insert(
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
        self.0.get(&key)
    }

    /// Whether the table holds `key`.
    #[must_use]
    pub fn contains(&self, key: LinkKey) -> bool {
        self.0.contains_key(&key)
    }

    /// Links held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the table holds no link.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every link, by key.
    pub fn iter(&self) -> impl Iterator<Item = (LinkKey, &Hyperlink)> {
        self.0.iter().map(|(key, link)| (*key, link))
    }

    /// Add every link of `other` this table lacks.
    pub fn extend_from(&mut self, other: &Self) {
        for (key, link) in &other.0 {
            self.0.entry(*key).or_insert_with(|| link.clone());
        }
    }

    /// Drop every link `keep` declines.
    pub fn retain(&mut self, mut keep: impl FnMut(LinkKey) -> bool) {
        self.0.retain(|key, _| keep(*key));
    }
}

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
}
