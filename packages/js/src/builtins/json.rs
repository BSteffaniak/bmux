//! The `JSON` object.

use super::arg;
use super::object::is_array_value;
use crate::atoms::{names, symbols};
use crate::heap::Heap;
use crate::object::{ObjectKind, Slot};
use crate::runtime::Runtime;
use crate::runtime::refusals::shortened;
use crate::shape::{CONFIGURABLE, ENUMERABLE, ROOT, ShapeId, WEC, WRITABLE};
use crate::string::JsStr;
use crate::value::{Atom, Gc, JsResult, PropertyKey, Val, Value};

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let j = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let g = rt.intrinsics.global;
    let k = rt.atoms.key_str("JSON");
    rt.define_value(g, k, Value::Object(j), WRITABLE | CONFIGURABLE);
    rt.define_method(j, "parse", 2, parse);
    rt.define_method(j, "stringify", 3, stringify);
    let string_value = Value::string_in("JSON", &mut rt.heap);
    rt.define_value(j, symbols::TO_STRING_TAG.into(), string_value, CONFIGURABLE);
}

/// A unit of JSON text: one-byte (Latin-1) text is scanned as bytes, anything else as UTF-16.
trait Unit: Copy {
    fn get(self) -> u16;

    /// `units` widened onto the end of `out`.
    fn widen_into(units: &[Self], out: &mut Vec<u16>);

    /// A string cell holding `units` (`wide` is scratch space).
    fn alloc(units: &[Self], heap: &mut Heap, wide: &mut Vec<u16>) -> JsStr;

    /// Whether `units` spell `text`.
    fn same(units: &[Self], text: &[u16]) -> bool {
        units.len() == text.len() && units.iter().zip(text).all(|(a, b)| a.get() == *b)
    }
}

impl Unit for u8 {
    fn get(self) -> u16 {
        u16::from(self)
    }

    fn widen_into(units: &[Self], out: &mut Vec<u16>) {
        out.extend(units.iter().map(|&b| u16::from(b)));
    }

    fn alloc(units: &[Self], heap: &mut Heap, wide: &mut Vec<u16>) -> JsStr {
        wide.clear();
        Self::widen_into(units, wide);
        heap.alloc_str(wide)
    }
}

impl Unit for u16 {
    fn get(self) -> u16 {
        self
    }

    fn widen_into(units: &[Self], out: &mut Vec<u16>) {
        out.extend_from_slice(units);
    }

    fn alloc(units: &[Self], heap: &mut Heap, _: &mut Vec<u16>) -> JsStr {
        heap.alloc_str(units)
    }

    fn same(units: &[Self], text: &[u16]) -> bool {
        units == text
    }
}

/// Why text is not JSON. What it says of it is made from the text and the place where the parser
/// stopped, once it is known to be told ([`explain`]).
#[derive(Clone, Copy)]
enum Fail {
    /// Something else than a value starts here, or goes on here.
    Token,
    NameOrBrace,
    Name,
    Colon,
    CommaOrBrace,
    CommaOrBracket,
    UnfinishedString,
    ControlCharacter,
    Escape,
    UnicodeEscape,
    NoDigits,
    NoFraction,
    NoExponent,
    Trailing,
    Depth,
    /// It is not the text (see [`Parser::stopped`]).
    Stopped,
}

/// The most code units before and after the place of a failure in its message.
const AROUND: usize = 10;

/// What to say of a parse of `s` that failed at `at`, in the words of Node and Chromium.
#[cold]
fn explain<U: Unit>(s: &[U], at: usize, fail: Fail) -> Vec<u16> {
    let what = match fail {
        Fail::Token => match s.get(at).map(|c| c.get()) {
            None => return units_of("Unexpected end of JSON input"),
            Some(0x22) => "Unexpected string in JSON",
            Some(0x2D | 0x30..=0x39) => "Unexpected number in JSON",
            Some(c) => return unexpected(s, at, c),
        },
        Fail::NameOrBrace => "Expected property name or '}' in JSON",
        Fail::Name => "Expected double-quoted property name in JSON",
        Fail::Colon => "Expected ':' after property name in JSON",
        Fail::CommaOrBrace => "Expected ',' or '}' after property value in JSON",
        Fail::CommaOrBracket => "Expected ',' or ']' after array element in JSON",
        Fail::UnfinishedString => "Unterminated string in JSON",
        Fail::ControlCharacter => "Bad control character in string literal in JSON",
        Fail::Escape => "Bad escaped character in JSON",
        Fail::UnicodeEscape => "Bad Unicode escape in JSON",
        Fail::NoDigits => "No number after minus sign in JSON",
        Fail::NoFraction => "Unterminated fractional number in JSON",
        Fail::NoExponent => "Exponent part is missing a number in JSON",
        Fail::Trailing => "Unexpected non-whitespace character after JSON",
        Fail::Depth | Fail::Stopped => return units_of("JSON.parse: nesting too deep"),
    };
    // A line ends at a line feed, a carriage return or both.
    let (mut line, mut start) = (1, 0);
    for (i, c) in s[..at].iter().enumerate() {
        let c = c.get();
        if c == 0x0A || (c == 0x0D && s.get(i + 1).is_none_or(|next| next.get() != 0x0A)) {
            line += 1;
            start = i + 1;
        }
    }
    let column = at - start + 1;
    units_of(&format!(
        "{what} at position {at} (line {line} column {column})"
    ))
}

/// The message for the character `c` at `at` that no value starts or goes on with: it shows the
/// text, or what is around the place when there is more.
fn unexpected<U: Unit>(s: &[U], at: usize, c: u16) -> Vec<u16> {
    let mut out = Vec::new();
    let no_json = ["undefined", "NaN", "Infinity", "[object Object]"];
    if !no_json.iter().any(|text| U::same(s, &units_of(text))) {
        push_ascii(&mut out, "Unexpected token '");
        out.push(c);
        push_ascii(&mut out, "', ");
    }
    let (from, to) = if s.len() <= 2 * AROUND {
        (0, s.len())
    } else {
        (at.saturating_sub(AROUND), s.len().min(at + AROUND))
    };
    if s.len() > 2 * AROUND && at >= AROUND {
        push_ascii(&mut out, "...");
    }
    push_ascii(&mut out, "\"");
    U::widen_into(&s[from..to], &mut out);
    push_ascii(&mut out, "\"");
    if to < s.len() {
        push_ascii(&mut out, "...");
    }
    push_ascii(&mut out, " is not valid JSON");
    out
}

fn units_of(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// Where a scanned string's text is: a run of the source with no escapes, or the parser's
/// scratch buffer.
#[derive(Clone, Copy)]
enum Piece {
    Raw(usize, usize),
    Scratch,
}

/// A property key resolved for the object being built: its key, and the shape the object
/// moves to when the key is a new name the shape tree already knows how to add.
struct ResolvedKey {
    key: PropertyKey,
    next: Option<ShapeId>,
}

struct Parser<'a, U> {
    s: &'a [U],
    i: usize,
    /// Text of strings with escapes.
    scratch: Vec<u16>,
    /// Scratch for widening one-byte text.
    wide: Vec<u16>,
    /// Scratch for number text.
    num: String,
    /// What was allocated since the last collection when the parse started: the rest is the
    /// parse's, which nothing collects (and so nothing measures) until it ends.
    before: usize,
    /// The bytes of the long arrays under way, whose elements are not in the heap yet.
    lists: usize,
    /// What ended the parse, when it was not the text (a limit).
    stopped: Option<crate::Throw>,
    /// The first key of the last object and the shape it led to (objects in a JSON document
    /// mostly repeat the same keys, and after the first key the shape's single transition
    /// predicts the next).
    first: Option<(Atom, ShapeId)>,
}

impl<U: Unit> Parser<'_, U> {
    fn ws(&mut self) {
        while let Some(&c) = self.s.get(self.i) {
            let c = c.get();
            if c == 0x20 || c == 0x09 || c == 0x0A || c == 0x0D {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u16> {
        self.s.get(self.i).map(|c| c.get())
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(u16::from(c)) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn lit(&mut self, word: &str) -> bool {
        let w = word.as_bytes();
        let ok = self.s.len() - self.i >= w.len()
            && self.s[self.i..self.i + w.len()]
                .iter()
                .zip(w)
                .all(|(a, b)| a.get() == u16::from(*b));
        if ok {
            self.i += w.len();
        }
        ok
    }

    /// Goes to where a word that starts like `true`, `false` or `null` is none of them.
    #[cold]
    fn pass_start_of_word(&mut self) {
        for word in ["true", "false", "null"] {
            let same = self.s[self.i..]
                .iter()
                .zip(word.bytes())
                .take_while(|(a, b)| a.get() == u16::from(*b))
                .count();
            if same > 0 {
                self.i += same;
                return;
            }
        }
    }

    /// Scans a string after its opening quote.
    fn string(&mut self) -> Result<Piece, Fail> {
        let start = self.i;
        while let Some(&c) = self.s.get(self.i) {
            let c = c.get();
            if c == 0x22 {
                self.i += 1;
                return Ok(Piece::Raw(start, self.i - 1));
            }
            if c == 0x5C || c < 0x20 {
                break;
            }
            self.i += 1;
        }
        self.scratch.clear();
        U::widen_into(&self.s[start..self.i], &mut self.scratch);
        loop {
            let Some(c) = self.peek() else {
                return Err(Fail::UnfinishedString);
            };
            self.i += 1;
            match c {
                0x22 => return Ok(Piece::Scratch),
                0x5C => {
                    let Some(e) = self.peek() else {
                        return Err(Fail::Token);
                    };
                    self.i += 1;
                    let ch = match u8::try_from(e).unwrap_or(0) {
                        b'"' => 0x22,
                        b'\\' => 0x5C,
                        b'/' => 0x2F,
                        b'b' => 0x08,
                        b'f' => 0x0C,
                        b'n' => 0x0A,
                        b'r' => 0x0D,
                        b't' => 0x09,
                        b'u' => {
                            let mut v = 0u16;
                            for _ in 0..4 {
                                let d = self
                                    .peek()
                                    .and_then(|c| char::from_u32(u32::from(c)))
                                    .and_then(|c| c.to_digit(16))
                                    .ok_or(Fail::UnicodeEscape)?;
                                self.i += 1;
                                v = v * 16 + u16::try_from(d).unwrap_or(0);
                            }
                            v
                        }
                        _ => {
                            self.i -= 1;
                            // So it is told there, too.
                            let is_wide = e > 0xFF;
                            return Err(if is_wide { Fail::Token } else { Fail::Escape });
                        }
                    };
                    self.scratch.push(ch);
                }
                c if c < 0x20 => {
                    self.i -= 1;
                    return Err(Fail::ControlCharacter);
                }
                c => self.scratch.push(c),
            }
        }
    }

    /// The string value of a scanned piece.
    fn alloc(&mut self, rt: &mut Runtime, p: Piece) -> JsStr {
        match p {
            Piece::Raw(a, b) => U::alloc(&self.s[a..b], &mut rt.heap, &mut self.wide),
            Piece::Scratch => rt.heap.alloc_str(&self.scratch),
        }
    }

    /// Resolves the key `p` for an object currently of shape `cur` (`None` when it is not
    /// being built through shapes): a key the shape tree predicts is matched by comparing its
    /// text, without hashing or interning.
    fn key(&mut self, rt: &mut Runtime, p: Piece, cur: Option<ShapeId>) -> ResolvedKey {
        let fits = cur.filter(|&s| rt.shapes.count(s) < 64);
        if let Some(s) = fits {
            let predicted = if s == ROOT {
                self.first
            } else {
                rt.shapes
                    .single_transition(s)
                    .and_then(|(a, attrs, next)| (attrs == WEC).then_some((a, next)))
            };
            if let Some((a, next)) = predicted
                && let Some(text) = rt.atoms.string(a)
            {
                let same = match p {
                    Piece::Raw(x, y) => U::same(&self.s[x..y], text.units()),
                    Piece::Scratch => self.scratch == text.units(),
                };
                if same {
                    return ResolvedKey {
                        key: PropertyKey::Atom(a),
                        next: Some(next),
                    };
                }
            }
        }
        let key = match p {
            Piece::Raw(x, y) => {
                self.wide.clear();
                U::widen_into(&self.s[x..y], &mut self.wide);
                rt.atoms.key_units(&self.wide)
            }
            Piece::Scratch => rt.atoms.key_units(&self.scratch),
        };
        let next = match (fits, key) {
            (Some(s), PropertyKey::Atom(a)) => rt.shapes.transition(s, a, WEC).or_else(|| {
                (s == ROOT || rt.shapes.lookup(s, a).is_none()).then(|| rt.shapes.add(s, a, WEC))
            }),
            _ => None,
        };
        if fits == Some(ROOT)
            && let (PropertyKey::Atom(a), Some(n)) = (key, next)
        {
            self.first = Some((a, n));
        }
        ResolvedKey { key, next }
    }

    fn number(&mut self) -> Result<f64, Fail> {
        let start = self.i;
        let neg = self.eat(b'-');
        let digits = self.i;
        match self.peek() {
            Some(0x30) => {
                self.i += 1;
                if self.peek().is_some_and(|c| (0x30..=0x39).contains(&c)) {
                    return Err(Fail::Token);
                }
            }
            Some(c) if (0x31..=0x39).contains(&c) => {
                while self.peek().is_some_and(|c| (0x30..=0x39).contains(&c)) {
                    self.i += 1;
                }
            }
            _ => return Err(Fail::NoDigits),
        }
        let int_end = self.i;
        if self.eat(b'.') {
            let d = self.i;
            while self.peek().is_some_and(|c| (0x30..=0x39).contains(&c)) {
                self.i += 1;
            }
            if self.i == d {
                return Err(Fail::NoFraction);
            }
        }
        if self.peek() == Some(0x65) || self.peek() == Some(0x45) {
            self.i += 1;
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            let d = self.i;
            while self.peek().is_some_and(|c| (0x30..=0x39).contains(&c)) {
                self.i += 1;
            }
            if self.i == d {
                return Err(Fail::NoExponent);
            }
        }
        // Integers of up to 15 digits are exact in a double.
        if self.i == int_end && int_end - digits <= 15 {
            let v = self.s[digits..int_end]
                .iter()
                .fold(0u64, |v, c| v * 10 + u64::from(c.get() - 0x30));
            #[allow(clippy::cast_precision_loss)] // Below 10^15 < 2^53: exact.
            let v = v as f64;
            return Ok(if neg { -v } else { v });
        }
        self.num.clear();
        self.num.extend(
            self.s[start..self.i]
                .iter()
                .map(|c| char::from(u8::try_from(c.get()).unwrap_or(b'0'))),
        );
        Ok(self.num.strip_prefix('-').map_or_else(
            || crate::number::parse_decimal(&self.num),
            |rest| -crate::number::parse_decimal(rest),
        ))
    }

    fn object(&mut self, rt: &mut Runtime, depth: u32) -> Result<Value, Fail> {
        let o = rt.new_object();
        self.ws();
        if self.eat(b'}') {
            return Ok(Value::Object(o));
        }
        // Properties go straight into slots while every key is a new name with a known
        // transition; the object takes the slots and the shape at the end. Any other key
        // (an index, a duplicate, too many) hands the rest to ordinary definition.
        let mut shape = Some(ROOT);
        let mut slots: Vec<Slot> = Vec::new();
        loop {
            self.ws();
            if !self.eat(b'"') {
                let is_first = matches!(shape, Some(ROOT));
                return Err(if is_first {
                    Fail::NameOrBrace
                } else {
                    Fail::Name
                });
            }
            let k = self.string()?;
            self.ws();
            if !self.eat(b':') {
                return Err(Fail::Colon);
            }
            let r = self.key(rt, k, shape);
            let v = self.value(rt, depth + 1)?;
            if let (Some(_), Some(next)) = (shape, r.next) {
                slots.push(Slot::Data(Val::from(v)));
                shape = Some(next);
            } else {
                if let Some(s) = shape.take() {
                    settle(rt, o, s, &slots);
                    slots.clear();
                }
                rt.define_value(o, r.key, v, WEC);
            }
            self.ws();
            if self.eat(b',') {
                continue;
            }
            if self.eat(b'}') {
                if let Some(s) = shape {
                    settle(rt, o, s, &slots);
                }
                return Ok(Value::Object(o));
            }
            return Err(Fail::CommaOrBrace);
        }
    }

    fn value(&mut self, rt: &mut Runtime, depth: u32) -> Result<Value, Fail> {
        if depth > 5000 {
            return Err(Fail::Depth);
        }
        let built = rt.heap.allocated_since_gc().saturating_sub(self.before) + self.lists;
        if let Err(limit) = rt.native_tick_building(built) {
            self.stopped = Some(limit);
            return Err(Fail::Stopped);
        }
        self.ws();
        let Some(c) = self.peek() else {
            return Err(Fail::Token);
        };
        match u8::try_from(c).unwrap_or(0) {
            b'{' => {
                self.i += 1;
                self.object(rt, depth)
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.eat(b']') {
                    return Ok(Value::Object(rt.new_array(items)));
                }
                let mut counted = 0;
                loop {
                    let item = self.value(rt, depth + 1)?;
                    if items.len() == items.capacity() && items.len() >= 1024 {
                        // It is copied to twice its size, and then to the heap.
                        self.lists -= counted;
                        counted = 3 * items.len() * size_of::<Value>();
                        self.lists += counted;
                    }
                    items.push(item);
                    self.ws();
                    if self.eat(b',') {
                        continue;
                    }
                    if self.eat(b']') {
                        self.lists -= counted;
                        return Ok(Value::Object(rt.new_array(items)));
                    }
                    return Err(Fail::CommaOrBracket);
                }
            }
            b'"' => {
                self.i += 1;
                let p = self.string()?;
                Ok(Value::String(self.alloc(rt, p)))
            }
            b't' if self.lit("true") => Ok(Value::Bool(true)),
            b'f' if self.lit("false") => Ok(Value::Bool(false)),
            b'n' if self.lit("null") => Ok(Value::Null),
            b'-' | b'0'..=b'9' => Ok(Value::Number(self.number()?)),
            _ => {
                self.pass_start_of_word();
                Err(Fail::Token)
            }
        }
    }

    /// Parses the whole text: a value, or what is wrong with the text.
    fn document(&mut self, rt: &mut Runtime) -> JsResult<Result<Value, Vec<u16>>> {
        self.before = rt.heap.allocated_since_gc();
        let v = self.value(rt, 0);
        if let Some(limit) = self.stopped.take() {
            return Err(limit);
        }
        let fail = match v {
            Ok(v) => {
                self.ws();
                if self.i == self.s.len() {
                    return Ok(Ok(v));
                }
                Fail::Trailing
            }
            Err(fail) => fail,
        };
        Ok(Err(explain(self.s, self.i, fail)))
    }
}

/// Gives the fresh object `o` (still shapeless) the shape `shape` describing `slots`.
fn settle(rt: &mut Runtime, o: Gc, shape: ShapeId, slots: &[Slot]) {
    if shape == ROOT {
        return;
    }
    rt.heap.set_shaped_slots(o, slots, shape);
}

fn parse(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let text = rt.to_string(&arg(args, 0))?;
    // The values take more than the text does: collect garbage first when they may not fit,
    // since nothing is collected while they are built.
    let len = text.len(&rt.heap);
    if len >= 4096 {
        rt.make_room(len * 8);
    }
    let units = text.units(&rt.heap);
    let parsed = if units.iter().all(|&c| c < 0x100) {
        let bytes: Vec<u8> = units
            .iter()
            .map(|&c| u8::try_from(c).unwrap_or(0))
            .collect();
        new_parser(&bytes).document(rt)?
    } else {
        let units = units.to_vec();
        new_parser(&units).document(rt)?
    };
    let v = match parsed {
        Ok(v) => v,
        Err(message) => return rt.syntax_error_of_units(&message),
    };
    let reviver = arg(args, 1);
    if rt.is_callable(&reviver) {
        let root = rt.new_object();
        rt.create_data_property_or_throw(root, names::EMPTY.into(), v)?;
        return internalize(rt, root, names::EMPTY.into(), &reviver);
    }
    Ok(v)
}

const fn new_parser<U>(s: &[U]) -> Parser<'_, U> {
    Parser {
        s,
        i: 0,
        scratch: Vec::new(),
        wide: Vec::new(),
        num: String::new(),
        before: 0,
        lists: 0,
        stopped: None,
        first: None,
    }
}

/// The enumerable string keys of an ordinary object in property order, each with its slot
/// index when it is a named property of the object's current shape (`u32::MAX` for
/// elements); `None` for objects whose keys need the generic algorithm.
pub fn plain_keys(rt: &Runtime, g: Gc) -> Option<(ShapeId, Vec<(PropertyKey, u32)>)> {
    let o = rt.heap.obj(g);
    if g == rt.intrinsics.global || !matches!(o.kind, ObjectKind::Ordinary) {
        return None;
    }
    let shape = o.shape()?;
    let mut out = Vec::new();
    for i in o.element_keys() {
        if o.get_element(i)?.attrs & ENUMERABLE != 0 {
            out.push((PropertyKey::Index(i), u32::MAX));
        }
    }
    // Private elements are symbol-keyed and not enumerable: skipped with the symbols.
    for (slot, (a, attrs)) in rt.shapes.keys(shape).into_iter().enumerate() {
        if attrs & ENUMERABLE != 0 && !rt.atoms.is_symbol(a) {
            out.push((
                PropertyKey::Atom(a),
                u32::try_from(slot).unwrap_or(u32::MAX),
            ));
        }
    }
    Some((shape, out))
}

fn internalize(rt: &mut Runtime, holder: Gc, key: PropertyKey, reviver: &Value) -> JsResult<Value> {
    let val = rt.get(holder, key)?;
    if let Value::Object(o) = val {
        if is_array_value(rt, &val)? {
            let len = rt.length_of_array_like(o)?;
            for i in 0..len {
                rt.native_tick()?;
                let k = crate::runtime::ops::index_key(i, &mut rt.atoms);
                let nv = internalize(rt, o, k, reviver)?;
                if nv.is_undefined() {
                    rt.delete(o, k)?;
                } else {
                    rt.create_data_property(o, k, nv)?;
                }
            }
        } else {
            // EnumerableOwnProperties: the key list is fixed before any reviver call.
            let keys = if let Some((_, ks)) = plain_keys(rt, o) {
                ks.into_iter().map(|(k, _)| k).collect()
            } else {
                let mut keys = Vec::new();
                for k in rt.own_property_keys(o)? {
                    if !rt.key_is_symbol(k)
                        && rt
                            .get_own_property(o, k)?
                            .is_some_and(|d| d.enumerable == Some(true))
                    {
                        keys.push(k);
                    }
                }
                keys
            };
            for k in keys {
                let nv = internalize(rt, o, k, reviver)?;
                if nv.is_undefined() {
                    rt.delete(o, k)?;
                } else {
                    rt.create_data_property(o, k, nv)?;
                }
            }
        }
    }
    let kv = rt.key_to_value(key);
    rt.call(reviver, &Value::Object(holder), &[kv, val])
}

struct Stringifier {
    replacer: Option<Value>,
    allow: Option<Vec<PropertyKey>>,
    gap: Vec<u16>,
    indent: Vec<u16>,
    stack: Vec<Gc>,
    /// The key under which each object of `stack` was found.
    path: Vec<PropertyKey>,
    /// The length of the text when it last checked the heap bound.
    checked: usize,
    /// Prototypes known (in the recorded prototype epoch) to have no `toJSON` anywhere on
    /// their chain.
    no_to_json: Vec<(Gc, u32)>,
}

/// `QuoteJSONString`.
pub fn quote(s: JsStr, out: &mut Vec<u16>, heap: &crate::heap::Heap) {
    heap.with_units(s, |u| quote_units(u, out));
}

/// The most code units [`quote_units`] makes of the unit `c`.
const fn quoted_len(c: u16) -> usize {
    match c {
        0x22 | 0x5C => 2,
        0..0x20 | 0xD800..=0xDFFF => 6,
        _ => 1,
    }
}

/// `QuoteJSONString` of UTF-16 text: runs that need no escape are copied whole.
fn quote_units(u: &[u16], out: &mut Vec<u16>) {
    out.reserve(u.len() + 2);
    out.push(0x22);
    let mut run = 0;
    let mut i = 0;
    while i < u.len() {
        let c = u[i];
        if c >= 0x20 && c != 0x22 && c != 0x5C && !(0xD800..=0xDFFF).contains(&c) {
            i += 1;
            continue;
        }
        out.extend_from_slice(&u[run..i]);
        match c {
            0x08 => out.extend_from_slice(&[0x5C, u16::from(b'b')]),
            0x09 => out.extend_from_slice(&[0x5C, u16::from(b't')]),
            0x0A => out.extend_from_slice(&[0x5C, u16::from(b'n')]),
            0x0C => out.extend_from_slice(&[0x5C, u16::from(b'f')]),
            0x0D => out.extend_from_slice(&[0x5C, u16::from(b'r')]),
            0x22 | 0x5C => out.extend_from_slice(&[0x5C, c]),
            0xD800..=0xDBFF if u.get(i + 1).is_some_and(|n| (0xDC00..=0xDFFF).contains(n)) => {
                out.extend_from_slice(&u[i..i + 2]);
                i += 1;
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(&[0x5C, u16::from(b'u')]);
                for shift in [12, 8, 4, 0] {
                    out.push(u16::from(HEX[usize::from((c >> shift) & 0xF)]));
                }
            }
        }
        i += 1;
        run = i;
    }
    out.extend_from_slice(&u[run..]);
    out.push(0x22);
}

/// Appends ASCII text.
fn push_ascii(out: &mut Vec<u16>, text: &str) {
    out.extend(text.bytes().map(u16::from));
}

/// Appends the decimal digits of `n`.
fn push_u64(out: &mut Vec<u16>, mut n: u64) {
    let mut buf = [0u16; 20];
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = u16::from(b'0') + u16::try_from(n % 10).unwrap_or(0);
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[at..]);
}

/// Appends a finite number as `Number::toString` spells it.
fn push_number(out: &mut Vec<u16>, n: f64) {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        if n < 0.0 {
            out.push(u16::from(b'-'));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // |n| < 10^15.
        push_u64(out, n.abs() as u64);
    } else {
        push_ascii(out, &crate::number::number_to_string(n));
    }
}

impl Stringifier {
    fn property(
        &mut self,
        rt: &mut Runtime,
        holder: Gc,
        key: PropertyKey,
        out: &mut Vec<u16>,
    ) -> JsResult<bool> {
        let v = rt.get(holder, key)?;
        self.serialize(rt, holder, key, v, out)
    }

    /// Whether `toJSON` is certainly absent from the plain object or array `g` and its
    /// prototype chain (`false` when unsure).
    fn lacks_to_json(&mut self, rt: &Runtime, g: Gc) -> bool {
        let plain = |o: &crate::object::Object| {
            matches!(o.kind, ObjectKind::Ordinary | ObjectKind::Array { .. })
                && o.get_named(&rt.shapes, names::TO_JSON).is_none()
        };
        let o = rt.heap.obj(g);
        if g == rt.intrinsics.global || !plain(o) {
            return false;
        }
        let Some(p) = o.proto else {
            return true;
        };
        let epoch = rt.shapes.epoch();
        if self.no_to_json.contains(&(p, epoch)) {
            return true;
        }
        let mut cur = Some(p);
        while let Some(c) = cur {
            let po = rt.heap.obj(c);
            if c == rt.intrinsics.global || !plain(po) {
                return false;
            }
            cur = po.proto;
        }
        self.no_to_json.push((p, epoch));
        true
    }

    /// `SerializeJSONProperty` of the value `v` read from `holder[key]`.
    fn serialize(
        &mut self,
        rt: &mut Runtime,
        holder: Gc,
        key: PropertyKey,
        mut v: Value,
        out: &mut Vec<u16>,
    ) -> JsResult<bool> {
        let skip_to_json = matches!(v, Value::Object(g) if self.lacks_to_json(rt, g));
        if !skip_to_json && matches!(v, Value::Object(_) | Value::BigInt(_)) {
            let f = rt.get_v(&v, names::TO_JSON.into())?;
            if rt.is_callable(&f) {
                let kv = rt.key_to_value(key);
                v = rt.call(&f, &v, &[kv])?;
            }
        }
        if let Some(r) = &self.replacer {
            let kv = rt.key_to_value(key);
            v = rt.call(r, &Value::Object(holder), &[kv, v])?;
        }
        if let Value::Object(g) = v {
            match &rt.heap.obj(g).kind {
                ObjectKind::Number(_) => v = Value::Number(rt.to_number(&v)?),
                ObjectKind::String(_) => v = Value::String(rt.to_string(&v)?),
                ObjectKind::Boolean(b) => v = Value::Bool(*b),
                ObjectKind::BigInt(b) => v = Value::BigInt(*b),
                _ => {}
            }
        }
        match &v {
            Value::Null => push_ascii(out, "null"),
            Value::Bool(b) => push_ascii(out, if *b { "true" } else { "false" }),
            Value::String(s) => {
                if s.len(&rt.heap) >= crate::runtime::LONG_TEXT {
                    let quoted = rt.heap.str_units(*s).iter().map(quoted_len).sum::<usize>();
                    rt.check_heap_room(4 * (out.len() + quoted))?;
                }
                quote(*s, out, &rt.heap);
                rt.building(out.len(), &mut self.checked)?;
            }
            Value::Number(n) => {
                if n.is_finite() {
                    push_number(out, *n);
                } else {
                    push_ascii(out, "null");
                }
            }
            Value::BigInt(_) => return rt.type_error("Do not know how to serialize a BigInt"),
            Value::Object(g) if !rt.is_callable(&v) => {
                if is_array_value(rt, &v)? {
                    self.array(rt, *g, key, out)?;
                } else {
                    self.object(rt, *g, key, out)?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn enter(&mut self, rt: &mut Runtime, g: Gc, key: PropertyKey) -> JsResult<()> {
        if let Some(start) = self.stack.iter().position(|&above| above == g) {
            return self.refuse_circle(rt, start, key);
        }
        if self.stack.len() > 5000 {
            return rt.range_error("Maximum call stack size exceeded");
        }
        self.stack.push(g);
        self.path.push(key);
        Ok(())
    }

    /// The error of an object that is in itself: at `start` in the stack, and again under `key`
    /// of the last one there. It shows the way round, in the words of Node and Chromium.
    #[cold]
    fn refuse_circle<T>(&self, rt: &mut Runtime, start: usize, key: PropertyKey) -> JsResult<T> {
        /// The most objects shown after the first; the ones left out are before the last.
        const SHOWN: usize = 3;
        let circle = &self.stack[start..];
        let name = rt.class_name(circle[0]);
        let mut message = format!(
            "Converting circular structure to JSON\n    --> starting at object with constructor '{name}'"
        );
        for at in 1..circle.len() {
            if circle.len() - 1 > SHOWN && at >= SHOWN && at + 1 < circle.len() {
                if at == SHOWN {
                    message.push_str("\n    |     ...");
                }
                continue;
            }
            let step = step_text(rt, circle[at - 1], self.path[start + at]);
            let name = rt.class_name(circle[at]);
            message.push_str("\n    |     ");
            message.push_str(&step);
            message.push_str(" -> object with constructor '");
            message.push_str(&name);
            message.push('\'');
        }
        let step = step_text(rt, circle[circle.len() - 1], key);
        message.push_str("\n    --- ");
        message.push_str(&step);
        message.push_str(" closes the circle");
        rt.type_error(&message)
    }

    /// Starts an item of an object or array on its own line when pretty-printing.
    fn open_item(&self, out: &mut Vec<u16>, first: bool) {
        if !first {
            out.push(u16::from(b','));
        }
        if !self.gap.is_empty() {
            out.push(0x0A);
            out.extend_from_slice(&self.indent);
        }
    }

    fn object(
        &mut self,
        rt: &mut Runtime,
        g: Gc,
        key: PropertyKey,
        out: &mut Vec<u16>,
    ) -> JsResult<()> {
        self.enter(rt, g, key)?;
        let stepback = self.indent.len();
        self.indent.extend_from_slice(&self.gap.clone());
        // Plain objects take their keys (and slots) from their shape; the slots are read
        // directly while the object keeps that shape.
        let (shape, keys) = if let Some(a) = &self.allow {
            (None, a.iter().map(|&k| (k, u32::MAX)).collect())
        } else if let Some((shape, ks)) = plain_keys(rt, g) {
            (Some(shape), ks)
        } else {
            let mut ks = Vec::new();
            for k in rt.own_property_keys(g)? {
                if rt.key_is_symbol(k) {
                    continue;
                }
                if rt
                    .get_own_property(g, k)?
                    .is_some_and(|d| d.enumerable == Some(true))
                {
                    ks.push((k, u32::MAX));
                }
            }
            (None, ks)
        };
        out.push(u16::from(b'{'));
        let mut any = false;
        for (k, slot) in keys {
            let mark = out.len();
            self.open_item(out, !any);
            match k {
                PropertyKey::Atom(a) => match rt.atoms.string(a) {
                    Some(text) => {
                        quote_units(text.units(), out);
                        rt.building(out.len(), &mut self.checked)?;
                    }
                    None => continue,
                },
                PropertyKey::Index(i) => {
                    out.push(0x22);
                    push_u64(out, u64::from(i));
                    out.push(0x22);
                }
            }
            out.push(u16::from(b':'));
            if !self.gap.is_empty() {
                out.push(u16::from(b' '));
            }
            let o = rt.heap.obj(g);
            let direct = match o.slot_at(slot) {
                Some(Slot::Data(v)) if shape.is_some() && o.shape() == shape => Some(v.get()),
                _ => None,
            };
            let v = match direct {
                Some(v) => v,
                None => rt.get(g, k)?,
            };
            if self.serialize(rt, g, k, v, out)? {
                any = true;
            } else {
                out.truncate(mark);
            }
        }
        if any && !self.gap.is_empty() {
            out.push(0x0A);
            out.extend_from_slice(&self.indent[..stepback]);
        }
        out.push(u16::from(b'}'));
        self.stack.pop();
        self.path.pop();
        self.indent.truncate(stepback);
        Ok(())
    }

    fn array(
        &mut self,
        rt: &mut Runtime,
        g: Gc,
        key: PropertyKey,
        out: &mut Vec<u16>,
    ) -> JsResult<()> {
        self.enter(rt, g, key)?;
        let stepback = self.indent.len();
        self.indent.extend_from_slice(&self.gap.clone());
        let len = rt.length_of_array_like(g)?;
        out.push(u16::from(b'['));
        for i in 0..len {
            rt.native_tick_building(out.len() * 4)?;
            self.open_item(out, i == 0);
            // Dense elements of a real array are read directly; holes and anything else go
            // through [[Get]].
            let o = rt.heap.obj(g);
            let direct = match (&o.kind, u32::try_from(i)) {
                (ObjectKind::Array { .. }, Ok(i)) => o.get_element(i).and_then(|p| match p.slot {
                    Slot::Data(v) => Some(v.get()),
                    _ => None,
                }),
                _ => None,
            };
            let k = crate::runtime::ops::index_key(i, &mut rt.atoms);
            let v = match direct {
                Some(v) => v,
                None => rt.get(g, k)?,
            };
            if !self.serialize(rt, g, k, v, out)? {
                push_ascii(out, "null");
            }
        }
        if len > 0 && !self.gap.is_empty() {
            out.push(0x0A);
            out.extend_from_slice(&self.indent[..stepback]);
        }
        out.push(u16::from(b']'));
        self.stack.pop();
        self.path.pop();
        self.indent.truncate(stepback);
        Ok(())
    }
}

/// The way from `holder` to what it has under `key`, for a message.
fn step_text(rt: &Runtime, holder: Gc, key: PropertyKey) -> String {
    let is_array = matches!(rt.heap.obj(holder).kind, ObjectKind::Array { .. });
    match key {
        PropertyKey::Index(i) if is_array => format!("index {i}"),
        PropertyKey::Atom(names::EMPTY) => "<anonymous>".to_string(),
        _ => format!("property '{}'", shortened(rt.key_name(key))),
    }
}

fn stringify(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let value = arg(args, 0);
    let replacer = arg(args, 1);
    let mut space = arg(args, 2);
    let mut st = Stringifier {
        replacer: None,
        allow: None,
        gap: Vec::new(),
        indent: Vec::new(),
        stack: Vec::new(),
        path: Vec::new(),
        checked: 0,
        no_to_json: Vec::new(),
    };
    if rt.is_callable(&replacer) {
        st.replacer = Some(replacer.clone());
    } else if is_array_value(rt, &replacer)? {
        let Value::Object(r) = replacer else {
            unreachable!()
        };
        let len = rt.length_of_array_like(r)?;
        let mut list: Vec<PropertyKey> = Vec::new();
        for i in 0..len {
            rt.native_tick()?;
            let k = crate::runtime::ops::index_key(i, &mut rt.atoms);
            let v = rt.get(r, k)?;
            let item = match &v {
                Value::String(_) | Value::Number(_) => Some(rt.to_string(&v)?),
                Value::Object(g)
                    if matches!(
                        rt.heap.obj(*g).kind,
                        ObjectKind::String(_) | ObjectKind::Number(_)
                    ) =>
                {
                    Some(rt.to_string(&v)?)
                }
                _ => None,
            };
            if let Some(s) = item {
                let k = rt.key_js(s);
                if !list.contains(&k) {
                    list.push(k);
                }
            }
        }
        st.allow = Some(list);
    }
    if let Value::Object(g) = space {
        match &rt.heap.obj(g).kind {
            ObjectKind::Number(_) => space = Value::Number(rt.to_number(&space)?),
            ObjectKind::String(_) => space = Value::String(rt.to_string(&space)?),
            _ => {}
        }
    }
    match &space {
        Value::Number(n) => {
            let n = crate::number::to_integer_or_infinity(*n).clamp(0.0, 10.0);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                st.gap = vec![u16::from(b' '); n as usize];
            }
        }
        Value::String(s) => st.gap = s.units(&rt.heap)[..s.len(&rt.heap).min(10)].to_vec(),
        _ => {}
    }
    let wrapper = rt.new_object();
    rt.create_data_property_or_throw(wrapper, names::EMPTY.into(), value)?;
    let mut out = Vec::new();
    if st.property(rt, wrapper, names::EMPTY.into(), &mut out)? {
        Ok(Value::String(JsStr::from_units(out, &mut rt.heap)))
    } else {
        Ok(Value::Undefined)
    }
}
