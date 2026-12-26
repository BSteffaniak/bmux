//! Hyperlinks a producer's cells belong to.
//!
//! A style names its link by [`RenderLinkKey`], a fixed hash of the link, so styles stay small
//! and `Copy`, and painting that links elsewhere compares as changed. The targets travel once,
//! beside the painting, in the surface's [`RenderLinks`]. A [`RenderLink`] only exists checked:
//! its scheme is one of [`RenderLink::SCHEMES`], it is bounded, and it holds nothing that could
//! end or forge a terminal sequence. Decoding checks too, so a link another process made up is
//! left out of the table and its cells show unlinked.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::paint::{RenderLayerItem, RenderOp, RenderStyle};

/// A link's key: the 32-bit FNV-1a hash of its identity, the bytes
///
/// - `0` without an `id`, or `1` and then the `id`,
/// - `0xff`,
/// - the URI,
///
/// with a hash of 0 becoming 1. `bmux_tui`'s link keys are the same numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RenderLinkKey(NonZeroU32);

impl RenderLinkKey {
    /// The key of the link to `uri` with `id` parameter `id`.
    #[must_use]
    pub fn of(uri: &str, id: Option<&str>) -> Self {
        const OFFSET: u32 = 0x811c_9dc5;
        const PRIME: u32 = 0x0100_0193;
        let marker: &[u8] = if id.is_some() { &[1] } else { &[0] };
        let hash = marker
            .iter()
            .chain(id.unwrap_or_default().as_bytes())
            .chain(&[0xff])
            .chain(uri.as_bytes())
            .fold(OFFSET, |hash, byte| {
                (hash ^ u32::from(*byte)).wrapping_mul(PRIME)
            });
        Self(NonZeroU32::new(hash).unwrap_or(NonZeroU32::MIN))
    }

    /// The key that is the number `key` ([`Self::get`]).
    #[must_use]
    pub const fn from_number(key: NonZeroU32) -> Self {
        Self(key)
    }

    /// The key as a number.
    #[must_use]
    pub const fn get(self) -> NonZeroU32 {
        self.0
    }
}

/// A checked hyperlink: where it leads, and the `id` joining its cells across rows.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct RenderLink {
    uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
}

impl RenderLink {
    /// The schemes a link may have.
    pub const SCHEMES: [&'static str; 4] = ["http", "https", "mailto", "file"];
    /// Longest URI, in bytes, as terminals bound it.
    pub const MAX_URI_BYTES: usize = 2083;
    /// Longest `id`, in bytes.
    pub const MAX_ID_BYTES: usize = 250;

    /// The link to `uri`, or `None` when it may not be shown: another scheme, too long, or
    /// holding control characters (or ones that reorder text, which would misstate the target).
    #[must_use]
    pub fn new(uri: impl Into<String>, id: Option<String>) -> Option<Self> {
        let uri = uri.into();
        let id = id.filter(|id| !id.is_empty());
        let (scheme, target) = uri.split_once(':')?;
        let allowed = !target.is_empty()
            && uri.len() <= Self::MAX_URI_BYTES
            && Self::SCHEMES
                .iter()
                .any(|known| known.eq_ignore_ascii_case(scheme))
            && !uri.chars().any(deceptive);
        let id_allowed = id.as_ref().is_none_or(|id| {
            id.len() <= Self::MAX_ID_BYTES
                && !id
                    .chars()
                    .any(|ch| deceptive(ch) || matches!(ch, ';' | ':'))
        });
        (allowed && id_allowed).then_some(Self { uri, id })
    }

    /// The target.
    #[must_use]
    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// The `id` joining the link's cells across rows and redraws.
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// The key styles name this link by.
    #[must_use]
    pub fn key(&self) -> RenderLinkKey {
        RenderLinkKey::of(&self.uri, self.id())
    }
}

/// A control character, or one that changes the direction text is shown in.
const fn deceptive(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The links a painting's styles name, by key.
///
/// On the wire it is the list of its links. Reading leaves out what [`RenderLink::new`] refuses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderLinks(BTreeMap<RenderLinkKey, RenderLink>);

impl RenderLinks {
    /// Most links one table holds.
    pub const MAX_LINKS: usize = 1024;

    /// An empty table.
    #[must_use]
    pub const fn new() -> Self {
        Self(BTreeMap::new())
    }

    /// Hold the link to `uri` with `id`, returning the key styles name it by
    /// ([`RenderStyle::linked`]), or `None` when it stays unlinked: [`RenderLink::new`] refuses
    /// it, the table is full, or its key names another link.
    pub fn insert(&mut self, uri: &str, id: Option<&str>) -> Option<RenderLinkKey> {
        self.hold(RenderLink::new(uri, id.map(str::to_owned))?)
    }

    /// Hold `link`, returning its key, or `None` when the table is full or the key names
    /// another link.
    pub fn hold(&mut self, link: RenderLink) -> Option<RenderLinkKey> {
        let key = link.key();
        if let Some(held) = self.0.get(&key) {
            return (*held == link).then_some(key);
        }
        if self.0.len() >= Self::MAX_LINKS {
            return None;
        }
        self.0.insert(key, link);
        Some(key)
    }

    /// Hold every link of `other`, returning the keys it could not ([`Self::hold`]). Painting
    /// that came with `other` must not name those here ([`RenderOp::unlink`]).
    #[must_use]
    pub fn join(&mut self, other: &Self) -> Vec<RenderLinkKey> {
        other
            .iter()
            .filter_map(|(key, link)| self.hold(link.clone()).is_none().then_some(key))
            .collect()
    }

    /// The link `key` names.
    #[must_use]
    pub fn get(&self, key: RenderLinkKey) -> Option<&RenderLink> {
        self.0.get(&key)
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
    pub fn iter(&self) -> impl Iterator<Item = (RenderLinkKey, &RenderLink)> {
        self.0.iter().map(|(key, link)| (*key, link))
    }

    /// The links `earlier` lacks, or holds another link under the key of.
    #[must_use]
    pub fn since(&self, earlier: &Self) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(key, link)| earlier.0.get(key) != Some(link))
                .map(|(key, link)| (*key, link.clone()))
                .collect(),
        )
    }

    /// Drop the links `ops` do not name.
    pub fn retain_named<'a>(&mut self, ops: impl IntoIterator<Item = &'a RenderOp>) {
        if self.is_empty() {
            return;
        }
        let mut named = BTreeSet::new();
        for op in ops {
            op.each_style(|style| named.extend(style.link));
        }
        self.0.retain(|key, _| named.contains(key));
    }

    /// Unlink what in `ops` names a link the table lacks, so it can never show another
    /// producer's link of that key.
    pub fn unlink_missing<'a>(&self, ops: impl IntoIterator<Item = &'a mut RenderOp>) {
        for op in ops {
            op.unlink(|key| !self.0.contains_key(&key));
        }
    }

    /// Bytes the table retains.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.0.values().fold(0, |bytes, link| {
            bytes
                + std::mem::size_of::<(RenderLinkKey, RenderLink)>()
                + link.uri.len()
                + link.id.as_ref().map_or(0, String::len)
        })
    }
}

impl Serialize for RenderLinks {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.values())
    }
}

impl<'de> Deserialize<'de> for RenderLinks {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// A link as another process wrote it.
        #[derive(Deserialize)]
        struct Unchecked {
            uri: String,
            #[serde(default)]
            id: Option<String>,
        }
        let mut links = Self::new();
        for Unchecked { uri, id } in Vec::<Unchecked>::deserialize(deserializer)? {
            if let Some(link) = RenderLink::new(uri, id) {
                links.hold(link);
            }
        }
        Ok(links)
    }
}

impl RenderOp {
    /// Show `see` every style the operation paints with.
    pub fn each_style(&self, mut see: impl FnMut(&RenderStyle)) {
        match self {
            Self::TextRun { style, .. }
            | Self::ClearRect { style, .. }
            | Self::EraseRowSegment { style, .. }
            | Self::FillRect { style, .. }
            | Self::Border { style, .. } => see(style),
            Self::StyledText { spans, .. } => spans.iter().for_each(|span| see(&span.style)),
            Self::CellGrid { rows, .. } => {
                rows.iter().flatten().for_each(|cell| see(&cell.style));
            }
            Self::Cells(block) => block.cells.iter().for_each(|cell| see(&cell.style)),
        }
    }

    /// Let `change` change every style the operation paints with.
    pub fn each_style_mut(&mut self, mut change: impl FnMut(&mut RenderStyle)) {
        match self {
            Self::TextRun { style, .. }
            | Self::ClearRect { style, .. }
            | Self::EraseRowSegment { style, .. }
            | Self::FillRect { style, .. }
            | Self::Border { style, .. } => change(style),
            Self::StyledText { spans, .. } => {
                for span in spans {
                    change(&mut span.style);
                }
            }
            Self::CellGrid { rows, .. } => rows
                .iter_mut()
                .flatten()
                .for_each(|cell| change(&mut cell.style)),
            Self::Cells(block) => block
                .cells
                .iter_mut()
                .for_each(|cell| change(&mut cell.style)),
        }
    }

    /// Unlink the cells of links `refused` says.
    pub fn unlink(&mut self, refused: impl Fn(RenderLinkKey) -> bool) {
        self.each_style_mut(|style| {
            if style.link.is_some_and(&refused) {
                style.link = None;
            }
        });
    }
}

impl RenderLayerItem {
    /// The operation the item paints, if it is one.
    #[must_use]
    pub const fn as_op(&self) -> Option<&RenderOp> {
        match self {
            Self::Op(op) => Some(op),
            _ => None,
        }
    }

    /// The operation the item paints, if it is one, to change.
    pub const fn as_op_mut(&mut self) -> Option<&mut RenderOp> {
        match self {
            Self::Op(op) => Some(op),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bounded_links_of_known_schemes_without_controls_exist() {
        for uri in [
            "https://example.com/a?b=c#d",
            "HTTP://example.com",
            "mailto:a@example.com",
            "file:///tmp/a",
        ] {
            assert!(RenderLink::new(uri, None).is_some(), "{uri}");
        }
        let long = format!("https://{}", "a".repeat(RenderLink::MAX_URI_BYTES));
        for uri in [
            "",
            "example.com",
            "https:",
            "javascript:alert(1)",
            "ssh://host",
            " https://example.com",
            "https://a\x1b\\\x1b]52;c;aGk=\x07",
            "https://a\x07",
            "https://a\nb",
            "https://a\u{9c}b",
            "https://a\u{202e}moc.b",
            &long,
        ] {
            assert_eq!(RenderLink::new(uri, None), None, "{uri:?}");
        }
        for id in ["a;b", "a:b", "a\x1b", &"a".repeat(251)] {
            assert_eq!(
                RenderLink::new("https://a", Some(id.to_owned())),
                None,
                "{id:?}"
            );
        }
        assert_eq!(
            RenderLink::new("https://a", Some(String::new())),
            RenderLink::new("https://a", None)
        );
    }

    #[test]
    fn a_table_is_bounded_and_reads_only_checked_links() {
        let mut links = RenderLinks::new();
        for index in 0..RenderLinks::MAX_LINKS {
            assert!(links.insert(&format!("https://a/{index}"), None).is_some());
        }
        assert_eq!(links.insert("https://b", None), None);
        assert!(links.insert("https://a/0", None).is_some(), "held already");

        let read: RenderLinks = serde_json::from_str(
            r#"[{"uri":"https://a","id":"x"},{"uri":"https://b\u001b\\"},{"uri":"evil:c"}]"#,
        )
        .unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(
            serde_json::to_string(&read).unwrap(),
            r#"[{"uri":"https://a","id":"x"}]"#
        );
    }

    #[test]
    fn a_link_replacing_another_of_its_key_is_new() {
        let table = |uri| {
            let mut links = RenderLinks::new();
            links.insert(uri, None).unwrap();
            links
        };
        let (old, new) = (
            table("https://example.com/1122789"),
            table("https://example.com/1339192"),
        );
        assert!(old.0.keys().eq(new.0.keys()), "one key");
        assert!(old.since(&old).is_empty());
        assert_eq!(new.since(&old), new);
    }

    #[test]
    fn painting_keeps_only_links_its_table_holds() {
        let mut links = RenderLinks::new();
        let kept = links.insert("https://kept", None).unwrap();
        links.insert("https://unnamed", None).unwrap();
        let missing = RenderLinkKey::of("https://missing", None);
        let mut ops = [
            RenderOp::text_run(0, 0, "a", RenderStyle::new().linked(Some(kept))),
            RenderOp::text_run(0, 1, "b", RenderStyle::new().linked(Some(missing))),
        ];
        links.unlink_missing(&mut ops);
        links.retain_named(&ops);
        assert_eq!(links.len(), 1);
        assert_eq!(ops[1], RenderOp::text_run(0, 1, "b", RenderStyle::new()));
    }
}
