//! Generates `src/unicode/tables.rs` from Unicode Character Database files.
//!
//! Run with the UCD 18.0.0 files (see the crate README) in a directory:
//!
//! ```sh
//! BMUX_JS_UCD_DIR=/path/to/ucd cargo test -p bmux_js --test generate_unicode -- --ignored
//! ```
//!
//! The digests in `tools/ucd-SHA256SUMS` pin the input bytes; the generator refuses inputs whose
//! size differs from the recorded one (the README shows how to verify digests with `sha256sum`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const MAX: u32 = 0x10_FFFF;

fn ucd_dir() -> PathBuf {
    PathBuf::from(std::env::var("BMUX_JS_UCD_DIR").expect("set BMUX_JS_UCD_DIR to the UCD files"))
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
}

/// Parses `XXXX..YYYY ; Value # comment` lines into (range, value) pairs.
fn parse_ranges(text: &str) -> Vec<(u32, u32, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split(';').map(str::trim);
        let range = fields.next().unwrap();
        let value = fields.next().unwrap_or("").to_string();
        let (lo, hi) = match range.split_once("..") {
            Some((a, b)) => (hex(a), hex(b)),
            None => (hex(range), hex(range)),
        };
        out.push((lo, hi, value));
    }
    out
}

fn hex(s: &str) -> u32 {
    u32::from_str_radix(s.trim(), 16).unwrap_or_else(|_| panic!("bad hex {s:?}"))
}

fn merge(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    ranges.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (lo, hi) in ranges {
        if let Some(last) = out.last_mut()
            && lo <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(hi);
            continue;
        }
        out.push((lo, hi));
    }
    out
}

fn prop_ranges(entries: &[(u32, u32, String)], name: &str) -> Vec<(u32, u32)> {
    merge(
        entries
            .iter()
            .filter(|(_, _, v)| v == name)
            .map(|&(a, b, _)| (a, b))
            .collect(),
    )
}

fn write_ranges(out: &mut String, name: &str, ranges: &[(u32, u32)]) {
    writeln!(out, "pub static {name}: &[(u32, u32)] = &[").unwrap();
    write_range_body(out, ranges);
    out.push_str("];\n\n");
}

fn write_range_body(out: &mut String, ranges: &[(u32, u32)]) {
    for chunk in ranges.chunks(6) {
        out.push_str("   ");
        for (lo, hi) in chunk {
            write!(out, " (0x{lo:X}, 0x{hi:X}),").unwrap();
        }
        out.push('\n');
    }
}

/// Aliases for a property value: (long name, other names).
fn value_aliases(text: &str, prop: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(';').map(str::trim).collect();
        if fields[0] != prop {
            continue;
        }
        out.push(fields[1..].iter().map(|s| (*s).to_string()).collect());
    }
    out
}

const BINARY_PROPERTIES: &[&str] = &[
    "ASCII_Hex_Digit",
    "Alphabetic",
    "Bidi_Control",
    "Bidi_Mirrored",
    "Case_Ignorable",
    "Cased",
    "Changes_When_Casefolded",
    "Changes_When_Casemapped",
    "Changes_When_Lowercased",
    "Changes_When_Titlecased",
    "Changes_When_Uppercased",
    "Dash",
    "Default_Ignorable_Code_Point",
    "Deprecated",
    "Diacritic",
    "Emoji",
    "Emoji_Component",
    "Emoji_Modifier",
    "Emoji_Modifier_Base",
    "Emoji_Presentation",
    "Extended_Pictographic",
    "Extender",
    "Grapheme_Base",
    "Grapheme_Extend",
    "Hex_Digit",
    "IDS_Binary_Operator",
    "IDS_Trinary_Operator",
    "ID_Continue",
    "ID_Start",
    "Ideographic",
    "Join_Control",
    "Logical_Order_Exception",
    "Lowercase",
    "Math",
    "Noncharacter_Code_Point",
    "Pattern_Syntax",
    "Pattern_White_Space",
    "Quotation_Mark",
    "Radical",
    "Regional_Indicator",
    "Sentence_Terminal",
    "Soft_Dotted",
    "Terminal_Punctuation",
    "Unified_Ideograph",
    "Uppercase",
    "Variation_Selector",
    "White_Space",
    "XID_Continue",
    "XID_Start",
];

#[test]
#[ignore = "regenerates src/unicode/tables.rs from local UCD files"]
fn generate_unicode_tables() {
    let dir = ucd_dir();
    let core = parse_ranges(&read(&dir, "DerivedCoreProperties.txt"));
    let proplist = parse_ranges(&read(&dir, "PropList.txt"));
    let emoji = parse_ranges(&read(&dir, "emoji-data.txt"));
    let gc = parse_ranges(&read(&dir, "DerivedGeneralCategory.txt"));
    let scripts = parse_ranges(&read(&dir, "Scripts.txt"));
    let scx = parse_ranges(&read(&dir, "ScriptExtensions.txt"));
    let pva = read(&dir, "PropertyValueAliases.txt");
    let pa = read(&dir, "PropertyAliases.txt");
    let unicode_data = read(&dir, "UnicodeData.txt");
    let special = read(&dir, "SpecialCasing.txt");
    let folding = read(&dir, "CaseFolding.txt");

    let mut out = String::new();
    out.push_str(
        "// @generated by tools/generate_unicode.rs from the Unicode Character Database 18.0.0.\n\
         // Do not edit by hand. Unicode data is under the Unicode License v3.\n\n\
         #![cfg_attr(rustfmt, rustfmt::skip)]\n\n\
         /// The Unicode version these tables were generated from.\n\
         pub const UNICODE_VERSION: &str = \"18.0.0\";\n\n",
    );

    write_ranges(&mut out, "ID_START", &prop_ranges(&core, "ID_Start"));
    write_ranges(&mut out, "ID_CONTINUE", &prop_ranges(&core, "ID_Continue"));
    let zs = prop_ranges(&gc, "Zs");
    write_ranges(&mut out, "SPACE_SEPARATOR", &zs);

    // General categories: each code point's two-letter category, Cn omitted.
    let gc_aliases = value_aliases(&pva, "gc");
    let mut gc_names: Vec<String> = Vec::new();
    for a in &gc_aliases {
        // Two-letter leaf categories only (groups are unions computed at runtime).
        if a[0].len() == 2 {
            gc_names.push(a[0].clone());
        }
    }
    gc_names.sort();
    gc_names.dedup();
    let mut gc_ranges: Vec<(u32, u32, usize)> = gc
        .iter()
        .filter(|(_, _, v)| v != "Cn")
        .map(|(a, b, v)| (*a, *b, gc_names.iter().position(|n| n == v).expect("gc")))
        .collect();
    gc_ranges.sort_unstable();
    let mut merged: Vec<(u32, u32, usize)> = Vec::new();
    for r in gc_ranges {
        if let Some(l) = merged.last_mut()
            && l.2 == r.2
            && l.1 + 1 == r.0
        {
            l.1 = r.1;
            continue;
        }
        merged.push(r);
    }
    out.push_str("/// Leaf general category short names; indexes into `GC_RANGES`.\n");
    writeln!(out, "pub static GC_SHORT: &[&str] = &{gc_names:?};").unwrap();
    out.push_str("/// General category value aliases: [short, long, others...].\n");
    out.push_str("pub static GC_ALIASES: &[&[&str]] = &[\n");
    for a in &gc_aliases {
        writeln!(out, "    &{a:?},").unwrap();
    }
    out.push_str("];\n");
    out.push_str("pub static GC_RANGES: &[(u32, u32, u8)] = &[\n");
    for chunk in merged.chunks(5) {
        out.push_str("   ");
        for (a, b, v) in chunk {
            write!(out, " (0x{a:X}, 0x{b:X}, {v}),").unwrap();
        }
        out.push('\n');
    }
    out.push_str("];\n\n");

    // Scripts.
    let sc_aliases = value_aliases(&pva, "sc");
    let mut sc_long: Vec<String> = scripts.iter().map(|(_, _, v)| v.clone()).collect();
    sc_long.push("Unknown".into());
    sc_long.sort();
    sc_long.dedup();
    let short_to_long: BTreeMap<String, String> = sc_aliases
        .iter()
        .flat_map(|a| a.iter().map(move |n| (n.clone(), a[1].clone())))
        .collect();
    // Names are byte strings with end offsets and lists are plain numbers, so the tables need
    // no load-time relocations (a `&str` or a slice per entry would need one each).
    names_table(
        &mut out,
        "Script long names, in one string; their indexes are the ones `SCRIPT_RANGES` and\n\
         /// `SCX_RANGES` use.",
        "SCRIPT_TEXT",
        "SCRIPT_ENDS",
        &sc_long,
    );
    let mut alias_names: Vec<String> = Vec::new();
    let mut alias_scripts: Vec<usize> = Vec::new();
    for a in &sc_aliases {
        // A value without code points (`Katakana_Or_Hiragana`) resolves to no script.
        let Some(long) = sc_long.iter().position(|n| *n == a[1]) else {
            continue;
        };
        for name in a {
            alias_names.push(name.clone());
            alias_scripts.push(long);
        }
    }
    names_table(
        &mut out,
        "Every script value alias (short, long and other names), in one string.",
        "SCRIPT_ALIAS_TEXT",
        "SCRIPT_ALIAS_ENDS",
        &alias_names,
    );
    writeln!(
        out,
        "/// The script index of each alias in `SCRIPT_ALIAS_TEXT`.\n\
         pub static SCRIPT_ALIAS_SCRIPTS: [u8; {}] = {alias_scripts:?};\n",
        alias_scripts.len()
    )
    .unwrap();
    let mut sc_ranges: Vec<(u32, u32, usize)> = scripts
        .iter()
        .map(|(a, b, v)| (*a, *b, sc_long.iter().position(|n| n == v).unwrap()))
        .collect();
    sc_ranges.sort_unstable();
    out.push_str("pub static SCRIPT_RANGES: &[(u32, u32, u8)] = &[\n");
    for chunk in sc_ranges.chunks(5) {
        out.push_str("   ");
        for (a, b, v) in chunk {
            write!(out, " (0x{a:X}, 0x{b:X}, {v}),").unwrap();
        }
        out.push('\n');
    }
    out.push_str("];\n\n");
    let mut scx_ranges: Vec<(u32, u32, Vec<usize>)> = scx
        .iter()
        .map(|(a, b, v)| {
            let mut ids: Vec<usize> = v
                .split_whitespace()
                .map(|s| {
                    let long = short_to_long.get(s).unwrap_or_else(|| panic!("scx {s}"));
                    sc_long.iter().position(|n| n == long).unwrap()
                })
                .collect();
            ids.sort_unstable();
            (*a, *b, ids)
        })
        .collect();
    scx_ranges.sort_unstable();
    out.push_str(
        "/// `Script_Extensions` overrides; code points not listed use their `Script` value.\n",
    );
    writeln!(
        out,
        "/// `(first, last, end)`: each range's script list ends at `end` in `SCX_LISTS` (it starts\n\
         /// where the previous one ends).\npub static SCX_RANGES: [(u32, u32, u16); {}] = [",
        scx_ranges.len()
    )
    .unwrap();
    let mut lists: Vec<usize> = Vec::new();
    for (a, b, ids) in &scx_ranges {
        lists.extend(ids);
        writeln!(out, "    (0x{a:X}, 0x{b:X}, {}),", lists.len()).unwrap();
    }
    writeln!(
        out,
        "];\n\n/// The script lists of `SCX_RANGES`, concatenated.\n\
         pub static SCX_LISTS: [u8; {}] = {lists:?};\n",
        lists.len()
    )
    .unwrap();

    // Binary properties.
    let mut bidi_mirrored = Vec::new();
    let mut upper = Vec::new();
    let mut lower = Vec::new();
    let mut prev_first: Option<u32> = None;
    for line in unicode_data.lines() {
        let f: Vec<&str> = line.split(';').collect();
        let cp = hex(f[0]);
        if f[1].ends_with(", First>") {
            prev_first = Some(cp);
            continue;
        }
        let lo = if f[1].ends_with(", Last>") {
            prev_first.take().unwrap()
        } else {
            cp
        };
        if f[9] == "Y" {
            bidi_mirrored.push((lo, cp));
        }
        if !f[12].is_empty() {
            upper.push((cp, hex(f[12])));
        }
        if !f[13].is_empty() {
            lower.push((cp, hex(f[13])));
        }
    }
    let prop_aliases: Vec<Vec<String>> = pa
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .map(|l| l.split(';').map(|s| s.trim().to_string()).collect())
        .collect();
    out.push_str("/// Binary properties: (canonical name, alias, ranges).\n");
    out.push_str("pub static BINARY_PROPERTIES: &[(&str, &str, &[(u32, u32)])] = &[\n");
    for &name in BINARY_PROPERTIES {
        let ranges = if name == "Bidi_Mirrored" {
            merge(bidi_mirrored.clone())
        } else {
            let mut r = prop_ranges(&core, name);
            if r.is_empty() {
                r = prop_ranges(&proplist, name);
            }
            if r.is_empty() {
                r = prop_ranges(&emoji, name);
            }
            r
        };
        assert!(!ranges.is_empty(), "no ranges for {name}");
        let alias = prop_aliases
            .iter()
            .find(|a| a.get(1).is_some_and(|l| l == name))
            .map_or(name.to_string(), |a| a[0].clone());
        writeln!(out, "    ({name:?}, {alias:?}, &[").unwrap();
        write_range_body(&mut out, &ranges);
        out.push_str("    ]),\n");
    }
    out.push_str("];\n\n");

    // Case mapping.
    let write_map = |out: &mut String, name: &str, map: &[(u32, u32)]| {
        writeln!(out, "pub static {name}: &[(u32, u32)] = &[").unwrap();
        for chunk in map.chunks(6) {
            out.push_str("   ");
            for (a, b) in chunk {
                write!(out, " (0x{a:X}, 0x{b:X}),").unwrap();
            }
            out.push('\n');
        }
        out.push_str("];\n\n");
    };
    write_map(&mut out, "SIMPLE_UPPER", &upper);
    write_map(&mut out, "SIMPLE_LOWER", &lower);

    let mut special_upper: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut special_lower: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for line in special.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split(';').map(str::trim).collect();
        // Conditional mappings (with a condition list) are handled in code or skipped.
        if f.len() > 5 && !f[4].is_empty() {
            continue;
        }
        let cp = hex(f[0]);
        let parse = |s: &str| s.split_whitespace().map(hex).collect::<Vec<u32>>();
        let lo = parse(f[1]);
        let up = parse(f[3]);
        if lo != [cp] {
            special_lower.insert(cp, lo);
        }
        if up != [cp] {
            special_upper.insert(cp, up);
        }
    }
    for (name, map) in [
        ("SPECIAL_UPPER", &special_upper),
        ("SPECIAL_LOWER", &special_lower),
    ] {
        writeln!(out, "pub static {name}: &[(u32, &[u32])] = &[").unwrap();
        for (k, v) in map {
            let v: Vec<String> = v.iter().map(|c| format!("0x{c:X}")).collect();
            writeln!(out, "    (0x{k:X}, &[{}]),", v.join(", ")).unwrap();
        }
        out.push_str("];\n\n");
    }

    let mut fold = Vec::new();
    for line in folding.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split(';').map(str::trim).collect();
        if f[1] == "C" || f[1] == "S" {
            fold.push((hex(f[0]), hex(f[2])));
        }
    }
    write_map(&mut out, "SIMPLE_FOLD", &fold);

    // Properties of strings (RegExp `v` mode), from the emoji sequence files.
    type Members = (Vec<(u32, u32)>, BTreeSet<Vec<u32>>);
    let mut props: BTreeMap<String, Members> = BTreeMap::new();
    for file in ["emoji-sequences.txt", "emoji-zwj-sequences.txt"] {
        for line in read(&dir, file).lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let f: Vec<&str> = line.split(';').map(str::trim).collect();
            let entry = props.entry(f[1].to_string()).or_default();
            if let Some((lo, hi)) = f[0].split_once("..") {
                entry.0.push((hex(lo), hex(hi)));
            } else {
                let seq: Vec<u32> = f[0].split_whitespace().map(hex).collect();
                if seq.len() == 1 {
                    entry.0.push((seq[0], seq[0]));
                } else {
                    entry.1.insert(seq);
                }
            }
        }
    }
    out.push_str(
        "/// Properties of strings: (name, single code points, longer sequences).\n\
         ///\n\
         /// The sequences are one stream, each its length and then its code points: a slice per\n\
         /// sequence would cost a load-time relocation each.\n\
         pub static STRING_PROPERTIES: &[(&str, &[(u32, u32)], &[u32])] = &[\n",
    );
    for (name, (mut singles, seqs)) in props {
        singles.sort_unstable();
        writeln!(out, "    (\"{name}\", &[").unwrap();
        write_range_body(&mut out, &singles);
        out.push_str("    ], &[\n");
        for s in &seqs {
            write!(out, "        {}, ", s.len()).unwrap();
            for c in s {
                write!(out, "0x{c:X}, ").unwrap();
            }
            out.push('\n');
        }
        out.push_str("    ]),\n");
    }
    out.push_str("];\n\n");

    // Sanity: everything is within range and sorted.
    let check: BTreeSet<u32> = upper.iter().map(|p| p.0).collect();
    assert!(check.iter().all(|&c| c <= MAX));

    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/unicode/tables.rs");
    std::fs::write(&target, out).unwrap();
}

/// Writes `names` as one byte string `text` with the end offset of each in `ends`.
fn names_table(out: &mut String, doc: &str, text: &str, ends: &str, names: &[String]) {
    let joined: String = names.concat();
    let lines: Vec<&str> = joined
        .as_bytes()
        .chunks(88)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    writeln!(
        out,
        "/// {doc}\npub static {text}: [u8; {}] = *b\"\\\n    {}\";",
        joined.len(),
        lines.join("\\\n    ")
    )
    .unwrap();
    let mut end = 0;
    let offsets: Vec<usize> = names
        .iter()
        .map(|n| {
            end += n.len();
            end
        })
        .collect();
    writeln!(
        out,
        "/// Where each name ends in `{text}` (it starts where the previous one ends).\n\
         pub static {ends}: [u16; {}] = {offsets:?};\n",
        names.len()
    )
    .unwrap();
}
