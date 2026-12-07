//! OSC 8 hyperlinks a palette's styles refer to.
//!
//! A style names its link by [`LinkId`], a fixed hash of the link, so cells stay a style id and
//! a link's cells survive reflow, scrollback and erasure the way their styles do. The palette
//! keeps each link a style it holds refers to; a style carried to another palette without its
//! link (a cell copied on its own) resolves to no link, never to another one.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;

/// Longest URI kept, in bytes, as VTE bounds it: a longer one opens no link.
pub const MAX_LINK_URI_BYTES: usize = 2083;
/// Longest `id=` parameter kept, in bytes: a longer one is dropped, keeping the URI.
pub const MAX_LINK_ID_BYTES: usize = 250;

/// A hyperlink's identity: a fixed hash (FNV-1a) of its `id` parameter and URI, the same in every
/// process and on every platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LinkId(NonZeroU64);

impl LinkId {
    /// The identity of the link to `uri` with `id` parameter `id`.
    #[must_use]
    pub fn of(uri: &str, id: Option<&str>) -> Self {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0100_0000_01b3;
        let mut hash = OFFSET;
        let mut feed = |byte: u8| {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(PRIME);
        };
        // A tag keeps `id` absent apart from `id` empty, and the separator (never in a URI's
        // first byte position after it) keeps `("a", "bc")` apart from `("ab", "c")`.
        match id {
            None => feed(0),
            Some(id) => {
                feed(1);
                id.bytes().for_each(&mut feed);
            }
        }
        feed(0xff);
        uri.bytes().for_each(&mut feed);
        Self(NonZeroU64::new(hash).unwrap_or(NonZeroU64::MIN))
    }

    /// The identity as a number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// An OSC 8 hyperlink: `ESC ] 8 ; id=ID ; URI ST`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Hyperlink {
    /// The target.
    pub uri: String,
    /// The `id` parameter, joining a link's cells across lines and redraws.
    #[serde(default)]
    pub id: Option<String>,
}

impl Hyperlink {
    /// This link's identity.
    #[must_use]
    pub fn link_id(&self) -> LinkId {
        LinkId::of(&self.uri, self.id.as_deref())
    }

    /// The link an OSC 8 sequence opens from its parameters (`key=value` pairs separated by
    /// `:`) and URI, or `None` when it closes the open link (an empty URI) or names one too
    /// long to keep.
    #[must_use]
    pub fn from_osc8(params: &[u8], uri: &[u8]) -> Option<Self> {
        // A control byte could end the sequence where the link is written again: no link.
        if uri.is_empty() || uri.len() > MAX_LINK_URI_BYTES || uri.iter().any(u8::is_ascii_control)
        {
            return None;
        }
        let uri = std::str::from_utf8(uri).ok()?.to_owned();
        let id = params
            .split(|byte| *byte == b':')
            .find_map(|pair| pair.strip_prefix(b"id="))
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= MAX_LINK_ID_BYTES
                    && !id.iter().any(u8::is_ascii_control)
            })
            .and_then(|id| std::str::from_utf8(id).ok())
            .map(str::to_owned);
        Some(Self { uri, id })
    }

    /// The OSC 8 sequence opening this link, `ST`-terminated.
    pub fn write_open(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"\x1b]8;");
        if let Some(id) = &self.id {
            out.extend_from_slice(b"id=");
            out.extend_from_slice(id.as_bytes());
        }
        out.push(b';');
        out.extend_from_slice(self.uri.as_bytes());
        out.extend_from_slice(b"\x1b\\");
    }

    /// The OSC 8 sequence closing any open link, `ST`-terminated.
    pub const CLOSE: &'static [u8] = b"\x1b]8;;\x1b\\";
}

/// Hyperlinks by identity, shared by clones until one changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Vec<Hyperlink>", into = "Vec<Hyperlink>")]
pub(crate) struct LinkTable(Arc<BTreeMap<LinkId, Hyperlink>>);

impl From<Vec<Hyperlink>> for LinkTable {
    fn from(links: Vec<Hyperlink>) -> Self {
        Self(Arc::new(
            links
                .into_iter()
                .map(|link| (link.link_id(), link))
                .collect(),
        ))
    }
}

impl From<LinkTable> for Vec<Hyperlink> {
    fn from(table: LinkTable) -> Self {
        table.0.values().cloned().collect()
    }
}

impl LinkTable {
    pub(crate) fn get(&self, id: LinkId) -> Option<&Hyperlink> {
        self.0.get(&id)
    }

    pub(crate) fn contains(&self, id: LinkId) -> bool {
        self.0.contains_key(&id)
    }

    /// Keep `link`, returning its identity.
    pub(crate) fn insert(&mut self, link: Hyperlink) -> LinkId {
        let id = link.link_id();
        if !self.0.contains_key(&id) {
            Arc::make_mut(&mut self.0).insert(id, link);
        }
        id
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Hyperlink> {
        self.0.values()
    }

    /// Drop every link `keep` declines.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(LinkId) -> bool) {
        if self.0.keys().any(|id| !keep(*id)) {
            Arc::make_mut(&mut self.0).retain(|id, _| keep(*id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_ids_are_fixed_and_separate_id_from_uri() {
        assert_eq!(
            LinkId::of("https://example.com", None),
            LinkId::of("https://example.com", None)
        );
        assert_ne!(
            LinkId::of("https://example.com", None),
            LinkId::of("https://example.com", Some(""))
        );
        assert_ne!(LinkId::of("bc", Some("a")), LinkId::of("c", Some("ab")));
        assert_eq!(LinkId::of("", None).get(), 0x0831_c907_b4ea_2b60);
    }

    #[test]
    fn osc8_parameters_parse_the_id_and_bound_lengths() {
        let link = Hyperlink::from_osc8(b"foo=bar:id=x1", b"https://a").unwrap();
        assert_eq!(link.uri, "https://a");
        assert_eq!(link.id.as_deref(), Some("x1"));
        assert_eq!(Hyperlink::from_osc8(b"", b""), None);
        let long = vec![b'a'; MAX_LINK_URI_BYTES + 1];
        assert_eq!(Hyperlink::from_osc8(b"", &long), None);
        let mut out = Vec::new();
        link.write_open(&mut out);
        assert_eq!(out, b"\x1b]8;id=x1;https://a\x1b\\");
    }

    #[test]
    fn tables_serialize_as_lists_and_share_until_changed() {
        let mut table = LinkTable::default();
        let id = table.insert(Hyperlink {
            uri: "https://a".into(),
            id: None,
        });
        let shared = table.clone();
        assert_eq!(table.insert(shared.get(id).unwrap().clone()), id);
        assert!(Arc::ptr_eq(&table.0, &shared.0));
        let wire = serde_json::to_string(&table).unwrap();
        assert_eq!(wire, r#"[{"uri":"https://a","id":null}]"#);
        assert_eq!(serde_json::from_str::<LinkTable>(&wire).unwrap(), table);
        table.retain(|_| false);
        assert!(table.is_empty());
        assert_eq!(shared.len(), 1);
    }
}
