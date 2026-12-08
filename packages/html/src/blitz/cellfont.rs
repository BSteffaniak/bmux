//! A synthetic "cell font": a TrueType font with empty outlines whose advances
//! are terminal cell widths, so text shaping measures every grapheme in whole
//! cells taken from BMUX cell geometry, never from byte or character counts.
//!
//! * A format-13 cmap maps every Unicode scalar to a zero, narrow, or wide
//!   glyph by its BMUX scalar width.
//! * A format-14 table maps VS16 sequences that BMUX widens to the wide glyph.
//! * GSUB `ccmp` ligatures fold emoji ZWJ sequences, skin-tone modifiers, and
//!   regional-indicator flags into one wide glyph.
//!
//! With `font-size` equal to two cell widths, a narrow glyph (500/1000 em)
//! advances exactly one cell.

use std::sync::OnceLock;

/// The family name the user-agent stylesheet forces on every element.
pub const FAMILY: &str = "BmuxCell";
const UPEM: u16 = 1000;

const G_ZERO: u16 = 1;
const G_NARROW: u16 = 2;
const G_WIDE: u16 = 3;
const G_ZWJ: u16 = 4;
const G_MODIFIER: u16 = 5;
const G_REGIONAL: u16 = 6;
const NUM_GLYPHS: u16 = 7;
const ADVANCES: [u16; 7] = [500, 0, 500, 1000, 0, 1000, 500];

/// The font bytes, built once per process.
pub fn font() -> &'static [u8] {
    static FONT: OnceLock<Vec<u8>> = OnceLock::new();
    FONT.get_or_init(build)
}

fn glyph_for(cp: u32) -> u16 {
    if cp == 0x200D {
        return G_ZWJ;
    }
    if (0x1F3FB..=0x1F3FF).contains(&cp) {
        return G_MODIFIER;
    }
    if (0x1F1E6..=0x1F1FF).contains(&cp) {
        return G_REGIONAL;
    }
    let Some(ch) = char::from_u32(cp) else {
        return G_NARROW;
    };
    match bmux_cell_geometry::unicode_scalar_width(ch) {
        None | Some(0) => G_ZERO,
        Some(1) => G_NARROW,
        Some(_) => G_WIDE,
    }
}

fn u16_of(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn u32_of(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }
    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }
    fn i16(&mut self, value: i16) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }
    fn u24(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_be_bytes()[1..]);
    }
    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }
    fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }
}

fn head() -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(0x0001_0000);
    w.u32(0x0001_0000);
    w.u32(0);
    w.u32(0x5F0F_3CF5);
    w.u16(0b11);
    w.u16(UPEM);
    w.u64(0);
    w.u64(0);
    for value in [0, -200, 1000, 800] {
        w.i16(value);
    }
    w.u16(0);
    w.u16(8);
    w.i16(2);
    w.i16(0);
    w.i16(0);
    w.0
}

fn hhea() -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(0x0001_0000);
    for value in [800, -200, 0] {
        w.i16(value);
    }
    w.u16(1000);
    for value in [0, 0, 1000, 1, 0, 0, 0, 0, 0, 0, 0] {
        w.i16(value);
    }
    w.u16(NUM_GLYPHS);
    w.0
}

fn maxp() -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(0x0001_0000);
    w.u16(NUM_GLYPHS);
    for index in 0..13 {
        w.u16(if index == 4 { 2 } else { 0 });
    }
    w.0
}

fn hmtx() -> Vec<u8> {
    let mut w = Writer::default();
    for advance in ADVANCES {
        w.u16(advance);
        w.i16(0);
    }
    w.0
}

fn os2() -> Vec<u8> {
    let mut w = Writer::default();
    w.u16(4);
    w.i16(500);
    w.u16(400);
    w.u16(5);
    w.u16(0);
    for _ in 0..11 {
        w.i16(0);
    }
    for _ in 0..10 {
        w.u8(0);
    }
    for _ in 0..4 {
        w.u32(0xFFFF_FFFF);
    }
    w.0.extend_from_slice(b"BMUX");
    w.u16(0x40);
    w.u16(0x20);
    w.u16(0xFFFF);
    for value in [800, -200, 0] {
        w.i16(value);
    }
    w.u16(800);
    w.u16(200);
    w.u32(1);
    w.u32(0);
    w.i16(500);
    w.i16(700);
    w.u16(0);
    w.u16(32);
    w.u16(0);
    w.0
}

fn post() -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(0x0003_0000);
    w.u32(0);
    w.i16(0);
    w.i16(0);
    w.u32(1);
    for _ in 0..4 {
        w.u32(0);
    }
    w.0
}

fn name() -> Vec<u8> {
    let entries: [(u16, &str); 4] = [(1, FAMILY), (2, "Regular"), (4, FAMILY), (6, FAMILY)];
    let mut strings = Vec::new();
    let mut w = Writer::default();
    w.u16(0);
    w.u16(u16_of(entries.len()));
    w.u16(u16_of(6 + 12 * entries.len()));
    for (id, text) in entries {
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        w.u16(3);
        w.u16(1);
        w.u16(0x409);
        w.u16(id);
        w.u16(u16_of(bytes.len()));
        w.u16(u16_of(strings.len()));
        strings.extend(bytes);
    }
    w.0.extend(strings);
    w.0
}

/// Scalars BMUX widens to two cells when followed by U+FE0F. Emoji
/// presentation selectors only occur in these ranges.
fn vs16_bases() -> Vec<u32> {
    let ranges = [0x0000..0x0100, 0x2000..0x3300, 0x1_F000..0x1_FB00];
    let mut bases = Vec::new();
    for cp in ranges.into_iter().flatten() {
        let Some(ch) = char::from_u32(cp) else {
            continue;
        };
        if glyph_for(cp) != G_NARROW {
            continue;
        }
        let sequence: String = [ch, '\u{FE0F}'].into_iter().collect();
        if bmux_cell_geometry::graphemes(&sequence).count() == 1
            && bmux_cell_geometry::grapheme_width(&sequence) == 2
        {
            bases.push(cp);
        }
    }
    bases
}

fn cmap() -> Vec<u8> {
    let mut groups: Vec<(u32, u32, u16)> = Vec::new();
    for cp in 0..=0x10_FFFF_u32 {
        if (0xD800..=0xDFFF).contains(&cp) {
            continue;
        }
        let glyph = glyph_for(cp);
        match groups.last_mut() {
            Some(last) if last.2 == glyph && last.1 + 1 == cp => last.1 = cp,
            _ => groups.push((cp, cp, glyph)),
        }
    }
    let mut f13 = Writer::default();
    f13.u16(13);
    f13.u16(0);
    f13.u32(u32_of(16 + 12 * groups.len()));
    f13.u32(0);
    f13.u32(u32_of(groups.len()));
    for (start, end, glyph) in &groups {
        f13.u32(*start);
        f13.u32(*end);
        f13.u32(u32::from(*glyph));
    }

    let bases = vs16_bases();
    let mut f14 = Writer::default();
    f14.u16(14);
    f14.u32(u32_of(10 + 11 + 4 + 5 * bases.len()));
    f14.u32(1);
    f14.u24(0xFE0F);
    f14.u32(0);
    f14.u32(10 + 11);
    f14.u32(u32_of(bases.len()));
    for base in &bases {
        f14.u24(*base);
        f14.u16(G_WIDE);
    }

    let mut w = Writer::default();
    w.u16(0);
    w.u16(2);
    let offset13 = 4 + 8 * 2;
    // Encoding records sorted by (platform, encoding): (0, 5) before (3, 10).
    w.u16(0);
    w.u16(5);
    w.u32(offset13 + u32_of(f13.0.len()));
    w.u16(3);
    w.u16(10);
    w.u32(offset13);
    w.0.extend(f13.0);
    w.0.extend(f14.0);
    w.0
}

fn ligature_lookup(first: u16, ligatures: &[Vec<u16>]) -> Vec<u8> {
    let mut st = Writer::default();
    st.u16(1);
    let coverage_at = st.0.len();
    st.u16(0);
    st.u16(1);
    let set_at = st.0.len();
    st.u16(0);
    let coverage = u16_of(st.0.len());
    st.u16(1);
    st.u16(1);
    st.u16(first);
    let set = u16_of(st.0.len());
    let set_start = st.0.len();
    st.u16(u16_of(ligatures.len()));
    let offsets_at = st.0.len();
    for _ in ligatures {
        st.u16(0);
    }
    for (index, components) in ligatures.iter().enumerate() {
        let offset = u16_of(st.0.len() - set_start);
        st.0[offsets_at + index * 2..offsets_at + index * 2 + 2]
            .copy_from_slice(&offset.to_be_bytes());
        st.u16(G_WIDE);
        st.u16(u16_of(components.len() + 1));
        for component in components {
            st.u16(*component);
        }
    }
    st.0[coverage_at..coverage_at + 2].copy_from_slice(&coverage.to_be_bytes());
    st.0[set_at..set_at + 2].copy_from_slice(&set.to_be_bytes());
    let mut lookup = Writer::default();
    lookup.u16(4);
    lookup.u16(0);
    lookup.u16(1);
    lookup.u16(8);
    lookup.0.extend(st.0);
    lookup.0
}

/// GSUB with feature `ccmp`: lookups that fold emoji sequences into one wide
/// glyph.
fn gsub() -> Vec<u8> {
    let mut lookups: Vec<(u16, Vec<Vec<u16>>)> = vec![(G_WIDE, vec![vec![G_MODIFIER]])];
    for _ in 0..4 {
        lookups.push((G_WIDE, vec![vec![G_ZWJ, G_WIDE]]));
    }
    lookups.push((G_REGIONAL, vec![vec![G_REGIONAL]]));
    let bodies: Vec<Vec<u8>> = lookups
        .iter()
        .map(|(first, ligatures)| ligature_lookup(*first, ligatures))
        .collect();

    let mut lookup_list = Writer::default();
    lookup_list.u16(u16_of(bodies.len()));
    let mut offset = 2 + 2 * bodies.len();
    for body in &bodies {
        lookup_list.u16(u16_of(offset));
        offset += body.len();
    }
    for body in bodies {
        lookup_list.0.extend(body);
    }

    let mut feature_list = Writer::default();
    feature_list.u16(1);
    feature_list.0.extend_from_slice(b"ccmp");
    feature_list.u16(8);
    feature_list.u16(0);
    feature_list.u16(u16_of(lookups.len()));
    for index in 0..lookups.len() {
        feature_list.u16(u16_of(index));
    }

    let mut script_list = Writer::default();
    script_list.u16(1);
    script_list.0.extend_from_slice(b"DFLT");
    script_list.u16(8);
    script_list.u16(4);
    script_list.u16(0);
    script_list.u16(0);
    script_list.u16(0xFFFF);
    script_list.u16(1);
    script_list.u16(0);

    let mut w = Writer::default();
    w.u32(0x0001_0000);
    let scripts = 10u16;
    let features = scripts + u16_of(script_list.0.len());
    let lookups_at = features + u16_of(feature_list.0.len());
    w.u16(scripts);
    w.u16(features);
    w.u16(lookups_at);
    w.0.extend(script_list.0);
    w.0.extend(feature_list.0);
    w.0.extend(lookup_list.0);
    w.0
}

/// Assemble the font.
fn build() -> Vec<u8> {
    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"GSUB", gsub()),
        (*b"OS/2", os2()),
        (*b"cmap", cmap()),
        (*b"glyf", Vec::new()),
        (*b"head", head()),
        (*b"hhea", hhea()),
        (*b"hmtx", hmtx()),
        (*b"loca", vec![0; (usize::from(NUM_GLYPHS) + 1) * 2]),
        (*b"maxp", maxp()),
        (*b"name", name()),
        (*b"post", post()),
    ];
    tables.sort_by_key(|a| a.0);
    let count = u16_of(tables.len());
    let mut w = Writer::default();
    w.u32(0x0001_0000);
    w.u16(count);
    let selector = 15 - u16_of(count.leading_zeros() as usize);
    w.u16(16 << selector);
    w.u16(selector);
    w.u16(count * 16 - (16 << selector));
    let directory = 12 + 16 * u32::from(count);
    let mut body = Vec::new();
    for (tag, data) in &tables {
        w.0.extend_from_slice(tag);
        let checksum = data.chunks(4).fold(0u32, |acc, chunk| {
            let mut word = [0u8; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            acc.wrapping_add(u32::from_be_bytes(word))
        });
        w.u32(checksum);
        w.u32(directory + u32_of(body.len()));
        w.u32(u32_of(data.len()));
        body.extend_from_slice(data);
        while body.len() % 4 != 0 {
            body.push(0);
        }
    }
    w.0.extend(body);
    w.0
}
