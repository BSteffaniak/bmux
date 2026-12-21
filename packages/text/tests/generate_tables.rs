//! Generator for `src/tables/ucd.rs` from the vendored Unicode Character Database files in
//! `data/<VERSION>` (see [`VERSION`]).
//!
//! * `cargo test -p bmux_text --test generate_tables` checks the committed tables are fresh.
//! * `cargo test -p bmux_text --test generate_tables -- --ignored regenerate` rewrites them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The Unicode version of the vendored UCD files (the `data/` subdirectory name).
const VERSION: &str = "18.0.0";
const MAX: usize = 0x11_0000;
const LEAF_BITS: usize = 6;
const MID_BITS: usize = 6;

fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("data")
        .join(VERSION)
}

fn output_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tables/ucd.rs")
}

fn read(name: &str) -> String {
    std::fs::read_to_string(data_dir().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn parse_range(span: &str) -> (usize, usize) {
    let span = span.trim();
    let (lo, hi) = span.split_once("..").unwrap_or((span, span));
    (
        usize::from_str_radix(lo.trim(), 16).unwrap(),
        usize::from_str_radix(hi.trim(), 16).unwrap(),
    )
}

/// Data lines: `(lo, hi, fields)` with comments stripped.
fn records(text: &str) -> Vec<(usize, usize, Vec<String>)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let content = line.split('#').next().unwrap().trim();
        if content.is_empty() {
            continue;
        }
        let mut parts = content.split(';').map(str::trim);
        let (lo, hi) = parse_range(parts.next().unwrap());
        out.push((lo, hi, parts.map(ToOwned::to_owned).collect()));
    }
    out
}

/// `# @missing:` defaults, in file order.
fn missing(text: &str) -> Vec<(usize, usize, String)> {
    text.lines()
        .filter_map(|line| line.strip_prefix("# @missing:"))
        .map(|rest| {
            let mut parts = rest.split(';').map(str::trim);
            let (lo, hi) = parse_range(parts.next().unwrap());
            (lo, hi, parts.next_back().unwrap().to_owned())
        })
        .collect()
}

/// One property's value aliases: canonical order, alias -> index.
struct Values {
    names: Vec<(String, String)>,
    index: BTreeMap<String, u8>,
}

impl Values {
    fn parse(aliases: &str, property: &str) -> Self {
        let mut names = Vec::new();
        let mut index = BTreeMap::new();
        for line in aliases.lines() {
            if line.starts_with('#') || line.contains('|') {
                continue;
            }
            let fields: Vec<&str> = line
                .split('#')
                .next()
                .unwrap()
                .split(';')
                .map(str::trim)
                .collect();
            if fields.len() < 3 || fields[0] != property {
                continue;
            }
            let id = u8::try_from(names.len()).unwrap();
            for alias in &fields[1..] {
                if !alias.is_empty() {
                    index.insert((*alias).to_owned(), id);
                }
            }
            names.push((fields[1].to_owned(), fields[2].to_owned()));
        }
        Self { names, index }
    }

    fn id(&self, alias: &str) -> u8 {
        *self
            .index
            .get(alias)
            .unwrap_or_else(|| panic!("unknown value {alias}"))
    }
}

fn enumerated(file: &str, values: &Values) -> Vec<u8> {
    let text = read(file);
    let mut table = vec![0u8; MAX];
    for (lo, hi, value) in missing(&text) {
        table[lo..=hi].fill(values.id(&value));
    }
    for (lo, hi, fields) in records(&text) {
        table[lo..=hi].fill(values.id(&fields[0]));
    }
    table
}

fn binary(table: &mut [u8], file: &str, property: &str, bit: u8) {
    for (lo, hi, fields) in records(&read(file)) {
        if fields[0] == property {
            for value in &mut table[lo..=hi] {
                *value |= bit;
            }
        }
    }
}

struct Out(String);

impl Out {
    fn array<T: std::fmt::Display>(&mut self, name: &str, ty: &str, values: &[T]) {
        writeln!(self.0, "static {name}: [{ty}; {}] = [", values.len()).unwrap();
        for chunk in values.chunks(20) {
            let line: Vec<String> = chunk.iter().map(ToString::to_string).collect();
            writeln!(self.0, "    {},", line.join(", ")).unwrap();
        }
        self.0.push_str("];\n");
    }

    /// Three-level trie: `top[cp >> 12]` -> mid block, `mid[..]` -> leaf block of 64 values.
    fn trie(&mut self, name: &str, table: &[u8]) {
        let leaf_len = 1 << LEAF_BITS;
        let mut leaves: Vec<u8> = Vec::new();
        let mut leaf_ids: BTreeMap<&[u8], u16> = BTreeMap::new();
        let mut mid_entries = Vec::new();
        for block in table.chunks(leaf_len) {
            let next = u16::try_from(leaf_ids.len()).unwrap();
            let id = *leaf_ids.entry(block).or_insert_with(|| {
                leaves.extend_from_slice(block);
                next
            });
            mid_entries.push(id);
        }
        let mid_len = 1 << MID_BITS;
        let mut mids: Vec<u16> = Vec::new();
        let mut mid_ids: BTreeMap<&[u16], u16> = BTreeMap::new();
        let mut top = Vec::new();
        for block in mid_entries.chunks(mid_len) {
            let next = u16::try_from(mid_ids.len()).unwrap();
            let id = *mid_ids.entry(block).or_insert_with(|| {
                mids.extend_from_slice(block);
                next
            });
            top.push(id);
        }
        writeln!(
            self.0,
            "pub static {name}: Trie = Trie {{ top: &{name}_TOP, mid: &{name}_MID, leaf: &{name}_LEAF }};"
        )
        .unwrap();
        self.array(&format!("{name}_TOP"), "u16", &top);
        self.array(&format!("{name}_MID"), "u16", &mids);
        self.array(&format!("{name}_LEAF"), "u8", &leaves);
        self.0.push('\n');
    }

    fn enumeration(&mut self, name: &str, doc: &str, values: &Values, long_idents: bool) {
        writeln!(self.0, "/// {doc}").unwrap();
        self.0.push_str(
            "#[allow(clippy::upper_case_acronyms)] // Variant names are the UCD value aliases.\n",
        );
        self.0
            .push_str("#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]\n");
        writeln!(self.0, "#[repr(u8)]\npub enum {name} {{").unwrap();
        for (i, (short, long)) in values.names.iter().enumerate() {
            let ident = if long_idents {
                ident(long)
            } else {
                short.clone()
            };
            writeln!(self.0, "    /// `{short}` (`{long}`).\n    {ident} = {i},").unwrap();
        }
        self.0.push_str("}\n\n");
        writeln!(self.0, "impl {name} {{").unwrap();
        writeln!(
            self.0,
            "    /// Every value, in table order.\n    pub const ALL: [Self; {}] = [",
            values.names.len()
        )
        .unwrap();
        for (short, long) in &values.names {
            let ident = if long_idents {
                ident(long)
            } else {
                short.clone()
            };
            writeln!(self.0, "        Self::{ident},").unwrap();
        }
        self.0.push_str("    ];\n\n");
        writeln!(
            self.0,
            "    /// The short UCD alias of this value.\n    #[must_use]\n    #[allow(clippy::too_many_lines)] // One arm per value.\n    pub const fn short_name(self) -> &'static str {{\n        match self {{"
        )
        .unwrap();
        for (short, long) in &values.names {
            let ident = if long_idents {
                ident(long)
            } else {
                short.clone()
            };
            writeln!(self.0, "            Self::{ident} => \"{short}\",").unwrap();
        }
        self.0.push_str("        }\n    }\n\n");
        self.0.push_str(
            "    /// Parse a short UCD alias.\n    #[must_use]\n    pub fn from_short_name(name: &str) -> Option<Self> {\n        Self::ALL.iter().copied().find(|v| v.short_name() == name)\n    }\n}\n\n",
        );
    }
}

fn ident(long: &str) -> String {
    long.replace('_', "")
}

fn char_lit(cp: u32) -> String {
    format!("'\\u{{{cp:04X}}}'")
}

fn str_lit(cps: &[u32]) -> String {
    let mut s = String::from("\"");
    for cp in cps {
        write!(s, "\\u{{{cp:04X}}}").unwrap();
    }
    s.push('"');
    s
}

fn hex_list(field: &str) -> Vec<u32> {
    field
        .split_whitespace()
        .map(|h| u32::from_str_radix(h, 16).unwrap())
        .collect()
}

#[allow(clippy::too_many_lines)] // One linear pass over every table the crate ships.
fn generate() -> String {
    let aliases = read("PropertyValueAliases.txt");
    let lb = Values::parse(&aliases, "lb");
    let ea = Values::parse(&aliases, "ea");
    let bc = Values::parse(&aliases, "bc");
    let gc = Values::parse(&aliases, "gc");
    let sc = Values::parse(&aliases, "sc");
    let wb = Values::parse(&aliases, "WB");
    let vo = Values::parse(&aliases, "vo");

    let mut out = Out(String::new());
    write!(
        out.0,
        "// Generated by tests/generate_tables.rs from Unicode {VERSION} (data/{VERSION}). Do not edit.\n\
         // Unicode data license: data/{VERSION}/LICENSE.txt.\n\n\
         use super::Trie;\n\n\
         /// The Unicode version of these tables.\n\
         pub const UNICODE_VERSION: &str = \"{VERSION}\";\n\n",
    )
    .unwrap();
    out.enumeration(
        "LineBreak",
        "UAX #14 `Line_Break` property value.",
        &lb,
        false,
    );
    out.enumeration(
        "EastAsianWidth",
        "UAX #11 `East_Asian_Width` property value.",
        &ea,
        false,
    );
    out.enumeration(
        "BidiClass",
        "UAX #9 `Bidi_Class` property value.",
        &bc,
        false,
    );
    out.enumeration(
        "GeneralCategory",
        "`General_Category` property value.",
        &gc,
        false,
    );
    out.enumeration("Script", "UAX #24 `Script` property value.", &sc, true);
    out.enumeration(
        "WordBreak",
        "UAX #29 `Word_Break` property value.",
        &wb,
        true,
    );
    out.enumeration(
        "VerticalOrientation",
        "UAX #50 `Vertical_Orientation` property value.",
        &vo,
        false,
    );

    out.trie("LINE_BREAK", &enumerated("LineBreak.txt", &lb));
    out.trie("EAST_ASIAN_WIDTH", &enumerated("EastAsianWidth.txt", &ea));
    out.trie("BIDI_CLASS", &enumerated("DerivedBidiClass.txt", &bc));
    out.trie(
        "GENERAL_CATEGORY",
        &enumerated("DerivedGeneralCategory.txt", &gc),
    );
    out.trie("SCRIPT", &enumerated("Scripts.txt", &sc));
    out.trie("WORD_BREAK", &enumerated("WordBreakProperty.txt", &wb));
    out.trie(
        "VERTICAL_ORIENTATION",
        &enumerated("VerticalOrientation.txt", &vo),
    );

    // Emoji properties.
    let mut emoji = vec![0u8; MAX];
    for (i, property) in [
        "Emoji",
        "Emoji_Presentation",
        "Emoji_Modifier",
        "Emoji_Modifier_Base",
        "Emoji_Component",
        "Extended_Pictographic",
    ]
    .iter()
    .enumerate()
    {
        binary(&mut emoji, "emoji-data.txt", property, 1 << i);
    }
    out.trie("EMOJI", &emoji);

    // Miscellaneous binary properties used by case mapping, shaping and white space handling.
    let unicode_data = read("UnicodeData.txt");
    let mut flags = vec![0u8; MAX];
    binary(&mut flags, "DerivedCoreProperties.txt", "Cased", 1);
    binary(&mut flags, "DerivedCoreProperties.txt", "Case_Ignorable", 2);
    binary(&mut flags, "PropList.txt", "Soft_Dotted", 4);
    binary(
        &mut flags,
        "DerivedCoreProperties.txt",
        "Default_Ignorable_Code_Point",
        32,
    );
    binary(&mut flags, "PropList.txt", "White_Space", 64);
    binary(&mut flags, "DerivedCoreProperties.txt", "Alphabetic", 128);
    let mut ranges_start = None;
    for line in unicode_data.lines() {
        let f: Vec<&str> = line.split(';').collect();
        let cp = usize::from_str_radix(f[0], 16).unwrap();
        let ccc: u32 = f[3].parse().unwrap();
        let bits = match ccc {
            0 => 0,
            230 => 8 | 16,
            _ => 8,
        };
        if f[1].ends_with(", First>") {
            ranges_start = Some(cp);
            continue;
        }
        let lo = if f[1].ends_with(", Last>") {
            ranges_start.take().unwrap()
        } else {
            cp
        };
        for value in &mut flags[lo..=cp] {
            *value |= bits;
        }
    }
    out.trie("FLAGS", &flags);

    // Bidi brackets and mirroring.
    out.0
        .push_str("/// `(bracket, pair, is_open)` sorted by code point.\n");
    out.0
        .push_str("pub static BIDI_BRACKETS: &[(char, char, bool)] = &[\n");
    for (lo, _, fields) in records(&read("BidiBrackets.txt")) {
        let pair = u32::from_str_radix(&fields[0], 16).unwrap();
        writeln!(
            out.0,
            "    ({}, {}, {}),",
            char_lit(u32::try_from(lo).unwrap()),
            char_lit(pair),
            fields[1] == "o"
        )
        .unwrap();
    }
    out.0.push_str("];\n\n");
    out.0
        .push_str("/// `Bidi_Mirroring_Glyph` pairs sorted by code point.\n");
    out.0
        .push_str("pub static BIDI_MIRRORING: &[(char, char)] = &[\n");
    for (lo, _, fields) in records(&read("BidiMirroring.txt")) {
        let pair = u32::from_str_radix(&fields[0], 16).unwrap();
        writeln!(
            out.0,
            "    ({}, {}),",
            char_lit(u32::try_from(lo).unwrap()),
            char_lit(pair)
        )
        .unwrap();
    }
    out.0.push_str("];\n\n");

    // Script extensions.
    let mut sets: Vec<Vec<String>> = Vec::new();
    let mut ext_ranges: Vec<(usize, usize, usize)> = Vec::new();
    for (lo, hi, fields) in records(&read("ScriptExtensions.txt")) {
        let set: Vec<String> = fields[0]
            .split_whitespace()
            .map(|s| ident(&sc.names[usize::from(sc.id(s))].1))
            .collect();
        let id = sets.iter().position(|s| *s == set).unwrap_or_else(|| {
            sets.push(set);
            sets.len() - 1
        });
        ext_ranges.push((lo, hi, id));
    }
    ext_ranges.sort_unstable();
    out.0.push_str("/// Distinct `Script_Extensions` sets.\n");
    out.0
        .push_str("pub static SCRIPT_SETS: &[&[Script]] = &[\n");
    for set in &sets {
        let items: Vec<String> = set.iter().map(|s| format!("Script::{s}")).collect();
        writeln!(out.0, "    &[{}],", items.join(", ")).unwrap();
    }
    out.0.push_str("];\n\n");
    out.0.push_str(
        "/// `(first, last, set)` code point ranges with explicit `Script_Extensions`.\n",
    );
    out.0
        .push_str("pub static SCRIPT_EXTENSIONS: &[(u32, u32, u16)] = &[\n");
    for (lo, hi, id) in &ext_ranges {
        writeln!(out.0, "    (0x{lo:04X}, 0x{hi:04X}, {id}),").unwrap();
    }
    out.0.push_str("];\n\n");

    // Simple case mappings and full-width mappings from UnicodeData.txt.
    let mut simple: BTreeMap<u32, [u32; 3]> = BTreeMap::new();
    let mut wide: BTreeMap<u32, u32> = BTreeMap::new();
    for line in unicode_data.lines() {
        let f: Vec<&str> = line.split(';').collect();
        let cp = u32::from_str_radix(f[0], 16).unwrap();
        let get = |i: usize| {
            if f[i].is_empty() {
                cp
            } else {
                u32::from_str_radix(f[i], 16).unwrap()
            }
        };
        let (upper, lower) = (get(12), get(13));
        let title = if f[14].is_empty() { upper } else { get(14) };
        if upper != cp || lower != cp || title != cp {
            simple.insert(cp, [upper, lower, title]);
        }
        if let Some(target) = f[5].strip_prefix("<wide> ") {
            let target = hex_list(target);
            if target.len() == 1 {
                wide.entry(target[0]).or_insert(cp);
            }
        }
        if let Some(target) = f[5].strip_prefix("<narrow> ") {
            let target = hex_list(target);
            if target.len() == 1 {
                wide.entry(cp).or_insert(target[0]);
            }
        }
    }
    out.0
        .push_str("/// `(code point, upper, lower, title)` simple case mappings.\n");
    out.0
        .push_str("pub static SIMPLE_CASE: &[(char, char, char, char)] = &[\n");
    for (cp, [u, l, t]) in &simple {
        writeln!(
            out.0,
            "    ({}, {}, {}, {}),",
            char_lit(*cp),
            char_lit(*u),
            char_lit(*l),
            char_lit(*t)
        )
        .unwrap();
    }
    out.0.push_str("];\n\n");

    // Unconditional SpecialCasing entries.
    out.0
        .push_str("/// `(code point, lower, title, upper)` unconditional full case mappings.\n");
    out.0
        .push_str("pub static SPECIAL_CASE: &[(char, &str, &str, &str)] = &[\n");
    let mut special = BTreeSet::new();
    for line in read("SpecialCasing.txt").lines() {
        let content = line.split('#').next().unwrap().trim();
        if content.is_empty() {
            continue;
        }
        let f: Vec<&str> = content.split(';').map(str::trim).collect();
        if f.len() > 4 && !f[4].is_empty() {
            continue; // Conditional mappings are implemented in `case.rs`.
        }
        let cp = u32::from_str_radix(f[0], 16).unwrap();
        special.insert((
            cp,
            str_lit(&hex_list(f[1])),
            str_lit(&hex_list(f[2])),
            str_lit(&hex_list(f[3])),
        ));
    }
    for (cp, lower, title, upper) in special {
        writeln!(out.0, "    ({}, {lower}, {title}, {upper}),", char_lit(cp)).unwrap();
    }
    out.0.push_str("];\n\n");

    out.0.push_str(
        "/// `(code point, full-width form)` from `<wide>` and `<narrow>` decompositions.\n",
    );
    out.0
        .push_str("pub static FULL_WIDTH: &[(char, char)] = &[\n");
    for (from, to) in &wide {
        writeln!(out.0, "    ({}, {}),", char_lit(*from), char_lit(*to)).unwrap();
    }
    out.0.push_str("];\n");
    out.0
}

#[test]
fn tables_are_fresh() {
    let generated = generate();
    let committed = std::fs::read_to_string(output_path()).unwrap_or_default();
    assert!(
        generated == committed,
        "src/tables/ucd.rs is stale; run `cargo test -p bmux_text --test generate_tables -- --ignored regenerate`"
    );
}

#[test]
#[ignore = "rewrites src/tables/ucd.rs"]
fn regenerate() {
    std::fs::write(output_path(), generate()).unwrap();
}
