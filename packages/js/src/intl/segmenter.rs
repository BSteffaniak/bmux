//! `Intl.Segmenter`: UAX #29 grapheme cluster, word and sentence boundaries (Unicode 18.0,
//! tables in `segment_tables`), over UTF-16 strings.

use super::segment_tables as t;
use super::{IntlKind, options_object, plain_object, sv};
use crate::atoms::symbols;
use crate::builtins::arg;
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::shape::CONFIGURABLE;
use crate::string::JsStr;
use crate::value::{Gc, JsResult, Value};

/// The granularity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Granularity {
    /// Grapheme clusters.
    Grapheme,
    /// Words.
    Word,
    /// Sentences.
    Sentence,
}

/// `Intl.Segmenter` internal slots.
#[derive(Debug, Clone)]
pub struct Segmenter {
    locale: String,
    granularity: Granularity,
}

fn lookup(table: &[(u32, u32, u8)], c: u32) -> u8 {
    table
        .binary_search_by(|&(lo, hi, _)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .map_or(0, |i| table[i].2)
}

// Grapheme_Cluster_Break values (see the table header).
const G_CR: u8 = 1;
const G_LF: u8 = 2;
const G_CONTROL: u8 = 3;
const G_EXTEND: u8 = 4;
const G_ZWJ: u8 = 5;
const G_RI: u8 = 6;
const G_PREPEND: u8 = 7;
const G_SPACING: u8 = 8;
const G_L: u8 = 9;
const G_V: u8 = 10;
const G_T: u8 = 11;
const G_LV: u8 = 12;
const G_LVT: u8 = 13;
// InCB.
const I_LINKER: u8 = 1;
const I_CONSONANT: u8 = 2;
const I_EXTEND: u8 = 3;

fn ext_pict(c: u32) -> bool {
    lookup(t::EXTENDED_PICTOGRAPHIC, c) != 0
}

/// Code points of `units` with their UTF-16 offsets (lone surrogates kept as themselves).
fn code_points(units: &[u16]) -> (Vec<u32>, Vec<usize>) {
    let mut cps = Vec::with_capacity(units.len());
    let mut offs = Vec::with_capacity(units.len() + 1);
    let mut i = 0;
    while i < units.len() {
        let (c, n) =
            crate::string::code_point_at(units, i).unwrap_or_else(|| (u32::from(units[i]), 1));
        cps.push(c);
        offs.push(i);
        i += n;
    }
    offs.push(units.len());
    (cps, offs)
}

/// Whether there is a grapheme boundary between `cps[i - 1]` and `cps[i]`.
fn grapheme_break(cps: &[u32], i: usize) -> bool {
    let p = lookup(t::GRAPHEME_BREAK, cps[i - 1]);
    let n = lookup(t::GRAPHEME_BREAK, cps[i]);
    match (p, n) {
        (G_CR, G_LF) => return false,
        (G_CR | G_LF | G_CONTROL, _) | (_, G_CR | G_LF | G_CONTROL) => return true,
        (G_L, G_L | G_V | G_LV | G_LVT) | (G_LV | G_V, G_V | G_T) | (G_LVT | G_T, G_T) => {
            return false;
        }
        (_, G_EXTEND | G_ZWJ | G_SPACING) | (G_PREPEND, _) => return false,
        _ => {}
    }
    // GB9c (Unicode 18): Linker (Extend | Linker)* × Consonant, with extenders allowed
    // around the linkers.
    if lookup(t::INDIC_CONJUNCT_BREAK, cps[i]) == I_CONSONANT {
        let mut j = i;
        let mut linker = false;
        while j > 0 {
            match lookup(t::INDIC_CONJUNCT_BREAK, cps[j - 1]) {
                I_LINKER => linker = true,
                I_EXTEND => {}
                _ => break,
            }
            j -= 1;
        }
        if linker {
            return false;
        }
    }
    // GB11: ExtPict Extend* ZWJ × ExtPict.
    if p == G_ZWJ && ext_pict(cps[i]) {
        let mut j = i - 1;
        while j > 0 && lookup(t::GRAPHEME_BREAK, cps[j - 1]) == G_EXTEND {
            j -= 1;
        }
        if j > 0 && ext_pict(cps[j - 1]) {
            return false;
        }
    }
    // GB12/13: pairs of regional indicators.
    if p == G_RI && n == G_RI {
        let mut count = 0;
        let mut j = i;
        while j > 0 && lookup(t::GRAPHEME_BREAK, cps[j - 1]) == G_RI {
            count += 1;
            j -= 1;
        }
        return count % 2 == 0;
    }
    true
}

// Word_Break values.
const W_CR: u8 = 1;
const W_LF: u8 = 2;
const W_NEWLINE: u8 = 3;
const W_EXTEND: u8 = 4;
const W_ZWJ: u8 = 5;
const W_RI: u8 = 6;
const W_FORMAT: u8 = 7;
const W_KATAKANA: u8 = 8;
const W_HEBREW: u8 = 9;
const W_ALETTER: u8 = 10;
const W_SQUOTE: u8 = 11;
const W_DQUOTE: u8 = 12;
const W_MIDNUMLET: u8 = 13;
const W_MIDLETTER: u8 = 14;
const W_MIDNUM: u8 = 15;
const W_NUMERIC: u8 = 16;
const W_EXTENDNUMLET: u8 = 17;
const W_WSEGSPACE: u8 = 18;

fn wb(c: u32) -> u8 {
    lookup(t::WORD_BREAK, c)
}

const fn ignorable_w(v: u8) -> bool {
    matches!(v, W_EXTEND | W_FORMAT | W_ZWJ)
}

/// The previous non-ignorable index before `i` (WB4), and its property.
fn prev_w(cps: &[u32], i: usize) -> Option<(usize, u8)> {
    let mut j = i;
    while j > 0 {
        j -= 1;
        let v = wb(cps[j]);
        if !ignorable_w(v) {
            return Some((j, v));
        }
    }
    None
}

/// The next non-ignorable index from `i` (inclusive), and its property.
fn next_w(cps: &[u32], i: usize) -> Option<(usize, u8)> {
    let mut j = i;
    while j < cps.len() {
        let v = wb(cps[j]);
        if !ignorable_w(v) {
            return Some((j, v));
        }
        j += 1;
    }
    None
}

const fn ahletter(v: u8) -> bool {
    v == W_ALETTER || v == W_HEBREW
}

fn word_break(cps: &[u32], i: usize) -> bool {
    let p = wb(cps[i - 1]);
    let n = wb(cps[i]);
    // WB3 - WB3d.
    if p == W_CR && n == W_LF {
        return false;
    }
    if matches!(p, W_CR | W_LF | W_NEWLINE) || matches!(n, W_CR | W_LF | W_NEWLINE) {
        return true;
    }
    if p == W_ZWJ && ext_pict(cps[i]) {
        return false;
    }
    if p == W_WSEGSPACE && n == W_WSEGSPACE {
        return false;
    }
    // WB4.
    if ignorable_w(n) {
        return false;
    }
    let Some((pi, p)) = prev_w(cps, i) else {
        return true;
    };
    let after = next_w(cps, i + 1).map(|x| x.1);
    let before = prev_w(cps, pi).map(|x| x.1);
    // WB5 - WB7c.
    if ahletter(p) && ahletter(n) {
        return false;
    }
    if ahletter(p)
        && matches!(n, W_MIDLETTER | W_MIDNUMLET | W_SQUOTE)
        && after.is_some_and(ahletter)
    {
        return false;
    }
    if before.is_some_and(ahletter)
        && matches!(p, W_MIDLETTER | W_MIDNUMLET | W_SQUOTE)
        && ahletter(n)
    {
        return false;
    }
    if p == W_HEBREW && n == W_SQUOTE {
        return false;
    }
    if p == W_HEBREW && n == W_DQUOTE && after == Some(W_HEBREW) {
        return false;
    }
    if before == Some(W_HEBREW) && p == W_DQUOTE && n == W_HEBREW {
        return false;
    }
    // WB8 - WB12.
    let alnum = |v: u8| v == W_NUMERIC || ahletter(v);
    if alnum(p) && alnum(n) && (p == W_NUMERIC || n == W_NUMERIC) {
        return false;
    }
    if before == Some(W_NUMERIC) && matches!(p, W_MIDNUM | W_MIDNUMLET | W_SQUOTE) && n == W_NUMERIC
    {
        return false;
    }
    if p == W_NUMERIC && matches!(n, W_MIDNUM | W_MIDNUMLET | W_SQUOTE) && after == Some(W_NUMERIC)
    {
        return false;
    }
    // WB13 - WB13b.
    if p == W_KATAKANA && n == W_KATAKANA {
        return false;
    }
    if matches!(
        p,
        W_ALETTER | W_HEBREW | W_NUMERIC | W_KATAKANA | W_EXTENDNUMLET
    ) && n == W_EXTENDNUMLET
    {
        return false;
    }
    if p == W_EXTENDNUMLET && matches!(n, W_ALETTER | W_HEBREW | W_NUMERIC | W_KATAKANA) {
        return false;
    }
    // WB15/16: regional indicator pairs (ignoring Extend/Format/ZWJ).
    if p == W_RI && n == W_RI {
        let mut count = 0;
        let mut j = i;
        while let Some((k, v)) = prev_w(cps, j) {
            if v != W_RI {
                break;
            }
            count += 1;
            j = k;
        }
        return count % 2 == 0;
    }
    true
}

// Sentence_Break values.
const S_CR: u8 = 1;
const S_LF: u8 = 2;
const S_EXTEND: u8 = 3;
const S_SEP: u8 = 4;
const S_FORMAT: u8 = 5;
const S_SP: u8 = 6;
const S_LOWER: u8 = 7;
const S_UPPER: u8 = 8;
const S_OLETTER: u8 = 9;
const S_NUMERIC: u8 = 10;
const S_ATERM: u8 = 11;
const S_SCONTINUE: u8 = 12;
const S_STERM: u8 = 13;
const S_CLOSE: u8 = 14;

fn sb(c: u32) -> u8 {
    lookup(t::SENTENCE_BREAK, c)
}

#[allow(clippy::many_single_char_names)] // UAX #29's p, n, j, v, k.
fn sentence_break(cps: &[u32], i: usize) -> bool {
    let p0 = sb(cps[i - 1]);
    let n0 = sb(cps[i]);
    // SB3, SB4.
    if p0 == S_CR && n0 == S_LF {
        return false;
    }
    if matches!(p0, S_SEP | S_CR | S_LF) {
        return true;
    }
    // SB5.
    if matches!(n0, S_EXTEND | S_FORMAT) {
        return false;
    }
    // Skip Extend/Format backwards to get the logical previous properties.
    let skip = |k: usize| -> Option<(usize, u8)> {
        let mut j = k;
        while j > 0 {
            j -= 1;
            let v = sb(cps[j]);
            if !matches!(v, S_EXTEND | S_FORMAT) {
                return Some((j, v));
            }
        }
        None
    };
    let Some((pi, p)) = skip(i) else {
        return false;
    };
    let n = n0;
    // SB6 - SB8a over the sequence (STerm | ATerm) Close* Sp* before the break.
    // Walk back over Sp* and Close*.
    let mut j = pi;
    let mut v = p;
    let mut seen_sp = false;
    while v == S_SP {
        seen_sp = true;
        match skip(j) {
            Some((k, w)) => {
                j = k;
                v = w;
            }
            None => return false,
        }
    }
    let mut seen_close = false;
    while v == S_CLOSE {
        seen_close = true;
        match skip(j) {
            Some((k, w)) => {
                j = k;
                v = w;
            }
            None => break,
        }
    }
    let term = v;
    if term == S_ATERM {
        // SB6: ATerm × Numeric (no Close/Sp between).
        if !seen_sp && !seen_close && p == S_ATERM && n == S_NUMERIC {
            return false;
        }
        // SB7: (Upper | Lower) ATerm × Upper.
        if !seen_sp
            && !seen_close
            && p == S_ATERM
            && n == S_UPPER
            && let Some((_, w)) = skip(j)
            && matches!(w, S_UPPER | S_LOWER)
        {
            return false;
        }
        // SB8: ATerm Close* Sp* × (¬(OLetter | Upper | Lower | ParaSep | SATerm))* Lower.
        let mut k = i;
        while k < cps.len() {
            let w = sb(cps[k]);
            if matches!(
                w,
                S_OLETTER | S_UPPER | S_LOWER | S_SEP | S_CR | S_LF | S_STERM | S_ATERM
            ) {
                if w == S_LOWER {
                    return false;
                }
                break;
            }
            k += 1;
        }
    }
    if matches!(term, S_ATERM | S_STERM) {
        // SB8a.
        if matches!(n, S_SCONTINUE | S_STERM | S_ATERM) {
            return false;
        }
        // SB9, SB10.
        if !seen_sp && matches!(n, S_CLOSE | S_SP | S_SEP | S_CR | S_LF) {
            return false;
        }
        if matches!(n, S_SP | S_SEP | S_CR | S_LF) {
            return false;
        }
        // SB11.
        return true;
    }
    false
}

/// The bytes [`Segmenter::segment_at`] takes per code unit: UTF-16, code points, their offsets
/// and the boundaries.
const SEGMENT_ROOM: usize = 24;

impl Segmenter {
    /// Boundary offsets (UTF-16) of `units`, including 0 and the length.
    #[must_use]
    pub fn boundaries(&self, units: &[u16]) -> Vec<usize> {
        let (cps, offs) = code_points(units);
        let mut out = vec![0];
        for (i, &off) in offs.iter().enumerate().take(cps.len()).skip(1) {
            let b = match self.granularity {
                Granularity::Grapheme => grapheme_break(&cps, i),
                Granularity::Word => word_break(&cps, i),
                Granularity::Sentence => sentence_break(&cps, i),
            };
            if b {
                out.push(off);
            }
        }
        if !units.is_empty() {
            out.push(units.len());
        }
        out
    }

    /// The segment containing code unit `index`: (start, end).
    fn segment_at(&self, units: &[u16], index: usize) -> Option<(usize, usize)> {
        if index >= units.len() {
            return None;
        }
        let b = self.boundaries(units);
        let k = b.partition_point(|&x| x <= index);
        Some((b[k - 1], b[k]))
    }

    /// Whether a word segment is word-like (contains a letter, number or ideograph).
    fn word_like(units: &[u16]) -> bool {
        let (cps, _) = code_points(units);
        cps.iter().any(|&c| {
            matches!(wb(c), W_ALETTER | W_HEBREW | W_NUMERIC | W_KATAKANA)
                || matches!(
                    crate::unicode::general_category(c).as_bytes()[0],
                    b'L' | b'N'
                )
        })
    }
}

pub(super) fn install(rt: &mut Runtime, intl: Gc) {
    let (c, proto) = super::make_service(rt, intl, "Segmenter", 0, ctor);
    // Segmentation rules are the same for every language.
    rt.define_method(c, "supportedLocalesOf", 1, super::supported_locales_of_any);
    rt.intrinsics.intl_segmenter_prototype = proto;
    rt.define_method(proto, "segment", 1, segment);
    rt.define_method(proto, "resolvedOptions", 0, resolved_options);
    let op = rt.intrinsics.object_prototype;
    let segments = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.intl_segments_prototype = segments;
    rt.define_method(segments, "containing", 1, containing);
    rt.define_symbol_method(
        segments,
        symbols::ITERATOR,
        "[Symbol.iterator]",
        0,
        segments_iterator,
    );
    let ip = rt.intrinsics.iterator_prototype;
    let it = rt.new_object_with(Some(ip), ObjectKind::Ordinary);
    rt.intrinsics.intl_segment_iterator_prototype = it;
    rt.define_method(it, "next", 0, iterator_next);
    let tag_value = Value::string_in("Segmenter String Iterator", &mut rt.heap);
    rt.define_value(it, symbols::TO_STRING_TAG.into(), tag_value, CONFIGURABLE);
}

fn ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor Intl.Segmenter requires 'new'");
    };
    let requested = super::canonicalize_locale_list(rt, &arg(args, 0))?;
    let options = options_object(rt, &arg(args, 1))?;
    super::locale_matcher(rt, options)?;
    let r = super::resolve_locale_in(&requested, &[], &super::is_known_language);
    let g = super::string_option(
        rt,
        options,
        "granularity",
        &["grapheme", "word", "sentence"],
    )?;
    let granularity = match g.as_deref() {
        Some("word") => Granularity::Word,
        Some("sentence") => Granularity::Sentence,
        _ => Granularity::Grapheme,
    };
    let s = Segmenter {
        locale: r.locale,
        granularity,
    };
    let p = rt.intrinsics.intl_segmenter_prototype;
    Ok(Value::Object(super::new_service(
        rt,
        Some(nt),
        p,
        IntlKind::Segmenter(s),
    )?))
}

fn this_segmenter(rt: &mut Runtime, this: &Value, what: &str) -> JsResult<Segmenter> {
    super::this_slots(rt, this, what, |k| match k {
        IntlKind::Segmenter(s) => Some(s),
        _ => None,
    })
    .map(|(_, s)| s)
}

const fn granularity_name(g: Granularity) -> &'static str {
    match g {
        Granularity::Grapheme => "grapheme",
        Granularity::Word => "word",
        Granularity::Sentence => "sentence",
    }
}

fn resolved_options(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_segmenter(rt, this, "Intl.Segmenter.prototype.resolvedOptions")?;
    let fields = vec![
        ("locale", sv(rt, &s.locale)),
        ("granularity", sv(rt, granularity_name(s.granularity))),
    ];
    plain_object(rt, fields)
}

fn segment(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_segmenter(rt, this, "Intl.Segmenter.prototype.segment")?;
    let string = rt.to_string(&arg(args, 0))?;
    let p = rt.intrinsics.intl_segments_prototype;
    let o = rt.new_object_with(
        Some(p),
        ObjectKind::Intl(Box::new(super::IntlObject {
            kind: IntlKind::Segments(s, Value::String(string)),
            bound: None,
        })),
    );
    Ok(Value::Object(o))
}

/// `CreateSegmentDataObject`.
fn segment_data(
    rt: &mut Runtime,
    s: &Segmenter,
    string: JsStr,
    start: usize,
    end: usize,
) -> JsResult<Value> {
    let piece = string.slice(start, end, &mut rt.heap);
    let mut f = vec![
        ("segment", Value::String(piece)),
        (
            "index",
            Value::from(u32::try_from(start).unwrap_or(u32::MAX)),
        ),
        ("input", Value::String(string)),
    ];
    if s.granularity == Granularity::Word {
        f.push((
            "isWordLike",
            Value::Bool(Segmenter::word_like(piece.units(&rt.heap))),
        ));
    }
    plain_object(rt, f)
}

fn containing(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (s, string) = super::this_slots(rt, this, "%Segments.prototype%.containing", |k| match k {
        IntlKind::Segments(s, v) => Some((s, v)),
        _ => None,
    })
    .map(|(_, x)| x)?;
    let Value::String(string) = string else {
        return Ok(Value::Undefined);
    };
    let n = rt.to_integer(&arg(args, 0))?;
    #[allow(clippy::cast_precision_loss)] // String lengths are far below 2^52.
    let len = string.len(&rt.heap) as f64;
    if n < 0.0 || n >= len {
        return Ok(Value::Undefined);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Range-checked.
    let index = n as usize;
    rt.text_room(string, SEGMENT_ROOM)?;
    match s.segment_at(string.units(&rt.heap), index) {
        Some((a, b)) => segment_data(rt, &s, string, a, b),
        None => Ok(Value::Undefined),
    }
}

fn segments_iterator(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (s, string) =
        super::this_slots(rt, this, "%Segments.prototype%[@@iterator]", |k| match k {
            IntlKind::Segments(s, v) => Some((s, v)),
            _ => None,
        })
        .map(|(_, x)| x)?;
    let p = rt.intrinsics.intl_segment_iterator_prototype;
    let o = rt.new_object_with(
        Some(p),
        ObjectKind::Intl(Box::new(super::IntlObject {
            kind: IntlKind::SegmentIterator(s, string, 0),
            bound: None,
        })),
    );
    Ok(Value::Object(o))
}

#[allow(clippy::many_single_char_names)] // g, s, a, b, d.
fn iterator_next(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (g, (s, string, pos)) =
        super::this_slots(rt, this, "%SegmentIterator.prototype%.next", |k| match k {
            IntlKind::SegmentIterator(s, v, p) => Some((s, v, p)),
            _ => None,
        })?;
    let Value::String(text) = &string else {
        return Ok(rt.iter_result(Value::Undefined, true));
    };
    if pos >= text.len(&rt.heap) {
        return Ok(rt.iter_result(Value::Undefined, true));
    }
    rt.text_room(*text, SEGMENT_ROOM)?;
    let Some((a, b)) = s.segment_at(text.units(&rt.heap), pos) else {
        return Ok(rt.iter_result(Value::Undefined, true));
    };
    super::set_slots(
        rt,
        g,
        IntlKind::SegmentIterator(s.clone(), string.clone(), b),
    );
    let d = segment_data(rt, &s, *text, a, b)?;
    Ok(rt.iter_result(d, false))
}
