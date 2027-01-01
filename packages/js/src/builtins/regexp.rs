//! `RegExp` and `RegExp.prototype`.

use std::rc::Rc;

use super::{arg, getter, make_ctor};
use crate::atoms::{names, symbols};
use crate::heap::StrUnits;
use crate::object::{Object, ObjectKind, Props, Slot};
use crate::regexp::{
    Captures, FlagSet, MatchError, Pattern, RegExpObject, Regex, parse_flags, pattern_bytes,
};
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, ShapeId, WEC, WRITABLE};
use crate::string::{ConstStr, JsStr};
use crate::value::{Gc, JsResult, PropertyKey, Val, Value};

/// What the `RegExp` fast paths check before skipping the observable steps of the `RegExp`
/// protocol (`Get(R, "exec")`, `Get(R, "flags")` and the flag getters, the species constructor,
/// `lastIndex` conversions): a `RegExp` object whose only own property is `lastIndex`, whose
/// prototype is the intrinsic `RegExp.prototype` with its original methods and getters, and a
/// `RegExp` constructor with its original `@@species` getter. Nothing a script can see differs
/// then.
/// [`RegExpFast`] without its compiled-pattern cache (a realm image's).
#[derive(Debug, Clone, Copy)]
pub struct RegExpFastImage {
    instance_shape: Option<ShapeId>,
    proto: [Option<(PropertyKey, Gc)>; GETTERS + 2],
    species: Option<Gc>,
}

#[derive(Debug, Default)]
pub struct RegExpFast {
    /// The current realm's, behind a pointer: entering another realm changes only that.
    pub(crate) realm: Box<RegExpRealm>,
    /// Compiled patterns by source, then pattern flags: a literal evaluated again (a regular
    /// expression literal in a function makes a new object per call) and `new RegExp` with a
    /// source seen before share the compiled pattern and its automata.
    compiled: std::collections::BTreeMap<Vec<u16>, Vec<(u8, Rc<Regex>)>>,
    /// The literals evaluated lately, by where their constants are (empty until the first): a
    /// literal evaluated again takes its pattern from here.
    literals: Vec<Option<(ConstStr, ConstStr, Rc<Pattern>)>>,
    /// The cache's share of the memory of the patterns in it (objects count theirs), as of
    /// the last collection.
    compiled_bytes: usize,
}

/// What the fast paths of a realm compare with.
#[derive(Debug, Default)]
pub struct RegExpRealm {
    /// The shape of a fresh `RegExp` object (only `lastIndex`, at slot 0).
    instance_shape: Option<ShapeId>,
    /// `RegExp.prototype` properties and the function each must still hold.
    proto: [Option<(PropertyKey, Gc)>; GETTERS + 2],
    /// The original `RegExp[@@species]` getter.
    species: Option<Gc>,
    /// Where the last full check found the functions above.
    places: std::cell::Cell<Option<Places>>,
}

/// The shapes `RegExp.prototype` and `RegExp` had when the functions the fast paths rely on
/// were found in them, and the slots those were in: shape ids are not reused, so while an
/// object keeps its shape, its properties are where they were and only the slots are compared.
#[derive(Debug, Clone, Copy)]
struct Places {
    proto: ShapeId,
    slots: [u32; GETTERS + 2],
    constructor: ShapeId,
    species: u32,
}

impl RegExpRealm {
    /// Marks the functions that [`is_pristine`] knows by their cells: one that a script removed
    /// must not give its cell to the function that replaces it.
    pub(crate) fn mark(&self, heap: &mut crate::heap::Heap) {
        let functions = self.proto.iter().flatten().map(|&(_, g)| g);
        for g in functions.chain(self.species) {
            heap.mark(g);
        }
    }
}

impl RegExpFast {
    /// The bytes the compiled-pattern cache held at the last collection.
    pub(crate) const fn compiled_bytes(&self) -> usize {
        self.compiled_bytes
    }

    /// Measures the compiled-pattern caches: their share of what the patterns in them take.
    pub(crate) fn measure_compiled(&mut self) {
        self.compiled_bytes = self
            .compiled
            .iter()
            .flat_map(|(source, patterns)| patterns.iter().map(move |(_, p)| (source, p)))
            .map(|(source, p)| 2 * source.len() + crate::regexp::shared_bytes(p, source.len()))
            .sum::<usize>()
            + self
                .literals
                .iter()
                .flatten()
                .map(|(_, _, pattern)| pattern.shared_bytes())
                .sum::<usize>();
    }

    /// Empties the compiled-pattern cache if it holds more than `most` bytes.
    pub(crate) fn trim_compiled(&mut self, most: usize) {
        self.measure_compiled();
        if self.compiled_bytes > most {
            self.compiled.clear();
            self.literals.clear();
            self.compiled_bytes = 0;
        }
    }

    /// The fast-path state without the compiled-pattern cache, as a realm image keeps it
    /// (compiled patterns and their automata stay with their runtime; a copy's `RegExp`
    /// objects compile theirs again).
    pub(crate) const fn image(&self) -> RegExpFastImage {
        RegExpFastImage {
            instance_shape: self.realm.instance_shape,
            proto: self.realm.proto,
            species: self.realm.species,
        }
    }

    /// The fast-path state a realm image kept, with an empty compiled-pattern cache.
    pub(crate) fn from_image(image: &RegExpFastImage) -> Self {
        Self {
            realm: Box::new(RegExpRealm {
                instance_shape: image.instance_shape,
                proto: image.proto,
                species: image.species,
                places: std::cell::Cell::default(),
            }),
            ..Self::default()
        }
    }

    /// The compiled form of `pattern`, shared with every pattern of its source and flags, or
    /// why it does not compile.
    fn compile(&mut self, pattern: &Pattern) -> Result<Rc<Regex>, String> {
        if let Some(regex) = pattern.compiled() {
            return Ok(regex.clone());
        }
        let bits = pattern_bits(pattern.flags());
        let known = self
            .compiled
            .get(pattern.units())
            .and_then(|v| v.iter().find(|(b, _)| *b == bits))
            .map(|(_, regex)| regex.clone());
        let regex = if let Some(regex) = known {
            regex
        } else {
            let regex = Rc::new(pattern.compile()?);
            crate::heap::external::note(pattern_bytes(StrUnits::Utf16(pattern.units())));
            if self.compiled.len() >= COMPILED_CACHE {
                self.compiled.clear();
            }
            self.compiled
                .entry(pattern.units().to_vec())
                .or_default()
                .push((bits, regex.clone()));
            regex
        };
        pattern.set_compiled(regex.clone());
        Ok(regex)
    }

    /// The pattern of a literal, and its flags. The parser has checked the literal, so the
    /// pattern compiles when it is first searched with (pages evaluate many literals they never
    /// use, most of all tables of a lexer's rules).
    fn literal(&mut self, source: &ConstStr, flags: &ConstStr) -> Result<Rc<Pattern>, String> {
        if self.literals.is_empty() {
            self.literals.resize(LITERALS, None);
        }
        let entry = &mut self.literals[source.address() / 32 % LITERALS];
        if let Some((s, f, pattern)) = entry
            && s.is_same(source)
            && f.is_same(flags)
        {
            return Ok(pattern.clone());
        }
        let pattern = Rc::new(Pattern::new(
            source.clone(),
            parse_flags(&String::from_utf16_lossy(flags.units()))?,
        ));
        *entry = Some((source.clone(), flags.clone(), pattern.clone()));
        Ok(pattern)
    }
}

/// The most sources whose compiled patterns are kept (the cache starts over when full).
const COMPILED_CACHE: usize = 256;
/// The places for literals evaluated lately.
const LITERALS: usize = 128;

/// The flags that change what a pattern compiles to, as bits.
const fn pattern_bits(fs: FlagSet) -> u8 {
    (fs.ignore_case as u8)
        | ((fs.multiline as u8) << 1)
        | ((fs.dot_all as u8) << 2)
        | ((fs.unicode as u8) << 3)
        | ((fs.unicode_sets as u8) << 4)
}

/// The accessors `RegExp.prototype` defines (`dotAll` through `unicodeSets`, with `flags` and
/// `source`).
const GETTERS: usize = 10;

/// The function a data or accessor slot holds.
fn slot_function(slot: &Slot) -> Option<Gc> {
    match slot {
        Slot::Data(v) => v.get().as_object(),
        Slot::Accessor { get, .. } => *get,
        Slot::LazyPrototype | Slot::LazyBuiltin(_) | Slot::LazyAccessor(_) => None,
    }
}

/// Records what [`pristine`] compares against: the prototype's `exec`, `constructor` and the
/// accessors defined under `getters` (no allocation, since every document's realm does this).
fn record_fast_paths(rt: &mut Runtime, getters: &[PropertyKey; GETTERS]) {
    let rp = rt.intrinsics.regexp_prototype;
    let keys = [names::EXEC.into(), names::CONSTRUCTOR.into()]
        .into_iter()
        .chain(getters.iter().copied());
    for (slot, k) in rt.regexp_fast.realm.proto.iter_mut().zip(keys) {
        *slot = rt
            .heap
            .obj(rp)
            .get_own(&rt.shapes, k)
            .and_then(|p| slot_function(&p.slot))
            .map(|g| (k, g));
    }
    rt.regexp_fast.realm.species = rt
        .heap
        .obj(rt.intrinsics.regexp)
        .get_own(&rt.shapes, symbols::SPECIES.into())
        .and_then(|p| slot_function(&p.slot));
}

/// Whether `r` has the shape of a fresh `RegExp` object (`lastIndex` a writable data property at
/// slot 0, nothing else).
fn fresh_shape(rt: &Runtime, r: Gc) -> bool {
    let o = rt.heap.obj(r);
    Some(o.shape_id()) == rt.regexp_fast.realm.instance_shape && matches!(o.props, Props::Shaped(_))
}

/// Whether the `RegExp` protocol is unobservable on `r` (see [`RegExpFast`]).
fn is_pristine(rt: &Runtime, r: Gc) -> bool {
    let o = rt.heap.obj(r);
    let rp = rt.intrinsics.regexp_prototype;
    if !matches!(o.kind, ObjectKind::RegExp(_)) || o.proto != Some(rp) || !fresh_shape(rt, r) {
        return false;
    }
    let fast = &rt.regexp_fast.realm;
    let proto = rt.heap.obj(rp);
    let constructor = rt.heap.obj(rt.intrinsics.regexp);
    if proto.proto != Some(rt.intrinsics.object_prototype) {
        return false;
    }
    let shaped = |o: &Object| matches!(o.props, Props::Shaped(_));
    if let Some(places) = fast.places.get()
        && places.proto == proto.shape_id()
        && places.constructor == constructor.shape_id()
        && shaped(proto)
        && shaped(constructor)
    {
        let holds = |o: &Object, at: u32, want: Option<Gc>| {
            want.is_some() && o.slot_at(at).as_ref().and_then(slot_function) == want
        };
        return holds(constructor, places.species, fast.species)
            && places
                .slots
                .iter()
                .zip(&fast.proto)
                .all(|(&at, entry)| holds(proto, at, entry.map(|(_, g)| g)));
    }
    let place = |o: &Object, key: PropertyKey, want: Gc| {
        let PropertyKey::Atom(key) = key else {
            return None;
        };
        let (at, p) = o.get_named(&rt.shapes, key)?;
        (slot_function(&p.slot) == Some(want)).then_some(at)
    };
    let mut slots = [0; GETTERS + 2];
    for (at, entry) in slots.iter_mut().zip(&fast.proto) {
        let Some(found) = entry.and_then(|(k, g)| place(proto, k, g)) else {
            return false;
        };
        *at = found;
    }
    let Some(species) = fast
        .species
        .and_then(|g| place(constructor, symbols::SPECIES.into(), g))
    else {
        return false;
    };
    // A dictionary's slots move without its shape changing.
    if shaped(proto) && shaped(constructor) {
        fast.places.set(Some(Places {
            proto: proto.shape_id(),
            slots,
            constructor: constructor.shape_id(),
            species,
        }));
    }
    true
}

/// `r`'s compiled pattern and flags when the `RegExp` protocol is unobservable on it (see
/// [`RegExpFast`]).
fn pristine(rt: &mut Runtime, r: Gc) -> Option<(Rc<Regex>, FlagSet)> {
    if !is_pristine(rt, r) {
        return None;
    }
    let ObjectKind::RegExp(d) = &rt.heap.obj(r).kind else {
        return None;
    };
    let fs = d.flag_set;
    if let Some(regex) = d.pattern.compiled() {
        return Some((regex.clone(), fs));
    }
    // A pattern that does not compile throws on the way that is not fast.
    let pattern = d.pattern.clone();
    let regex = rt.compile_regexp(&pattern).ok()?.ok()?;
    Some((regex, fs))
}

/// `lastIndex` as a length, read straight from the slot when it is a number on a fresh-shaped
/// `RegExp`.
fn last_index(rt: &mut Runtime, r: Gc) -> JsResult<u64> {
    if fresh_shape(rt, r)
        && let Some(Slot::Data(v)) = rt.heap.obj(r).slot_at(0)
        && let Value::Number(n) = v.get()
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        return Ok(if n.is_nan() || n <= 0.0 {
            0
        } else {
            n.min(9_007_199_254_740_991.0) as u64
        });
    }
    let li = rt.get(r, names::LAST_INDEX.into())?;
    rt.to_length(&li)
}

/// `Set(R, "lastIndex", n, true)`, straight into the slot on a fresh-shaped `RegExp`.
fn set_last_index(rt: &mut Runtime, r: Gc, n: usize) -> JsResult<()> {
    if fresh_shape(rt, r) {
        rt.heap.obj_mut(r).set_slot_at(0, Val::from(num(n)));
        return Ok(());
    }
    rt.put_v(&Value::Object(r), names::LAST_INDEX.into(), num(n), true)
}

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let rp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.regexp_prototype = rp;
    let r = make_ctor(rt, "RegExp", 2, regexp_ctor, rp);
    rt.intrinsics.regexp = r;
    getter(rt, r, symbols::SPECIES.into(), "[Symbol.species]", species);
    rt.define_method_eager(rp, "exec", 1, exec);
    rt.define_method_eager(rp, "test", 1, test);
    rt.define_method_eager(rp, "toString", 0, to_string);
    rt.define_method_eager(rp, "compile", 2, compile);
    let flag_getters: &[(&str, crate::object::NativeFnPtr)] = &[
        ("dotAll", get_dot_all),
        ("flags", get_flags),
        ("global", get_global),
        ("hasIndices", get_has_indices),
        ("ignoreCase", get_ignore_case),
        ("multiline", get_multiline),
        ("source", get_source),
        ("sticky", get_sticky),
        ("unicode", get_unicode),
        ("unicodeSets", get_unicode_sets),
    ];
    let mut getter_keys = [PropertyKey::Index(0); GETTERS];
    for ((n, f), slot) in flag_getters.iter().zip(getter_keys.iter_mut()) {
        let k = rt.atoms.key_str(n);
        getter(rt, rp, k, n, *f);
        *slot = k;
    }
    rt.define_symbol_method(rp, symbols::MATCH, "[Symbol.match]", 1, symbol_match);
    rt.define_symbol_method(
        rp,
        symbols::MATCH_ALL,
        "[Symbol.matchAll]",
        1,
        symbol_match_all,
    );
    rt.define_symbol_method(rp, symbols::REPLACE, "[Symbol.replace]", 2, symbol_replace);
    rt.define_symbol_method(rp, symbols::SEARCH, "[Symbol.search]", 1, symbol_search);
    rt.define_symbol_method(rp, symbols::SPLIT, "[Symbol.split]", 2, symbol_split);
    let ip = rt.intrinsics.iterator_prototype;
    let rsip = rt.new_object_with(Some(ip), ObjectKind::Ordinary);
    rt.intrinsics.regexp_string_iterator_prototype = rsip;
    rt.define_method(rsip, "next", 0, string_iterator_next);
    let string_value = Value::string_in("RegExp String Iterator", &mut rt.heap);
    rt.define_value(
        rsip,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
    record_fast_paths(rt, &getter_keys);
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn species(_: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(this.clone())
}

fn regexp_data(rt: &Runtime, v: &Value) -> Option<RegExpObject> {
    match v {
        Value::Object(g) => match &rt.heap.obj(*g).kind {
            ObjectKind::RegExp(d) => Some((**d).clone()),
            _ => None,
        },
        _ => None,
    }
}

impl Runtime {
    /// [`RegExpFast::compile`], when there is room for what the pattern may compile to.
    fn compile_regexp(&mut self, pattern: &Pattern) -> JsResult<Result<Rc<Regex>, String>> {
        if pattern.compiled().is_none() {
            let weight = pattern_bytes(StrUnits::Utf16(pattern.units()));
            if weight >= 1 << 16 {
                self.check_heap_room(weight)?;
            }
        }
        Ok(self.regexp_fast.compile(pattern))
    }

    fn regexp_initialize(&mut self, obj: Gc, p: &Value, f: &Value) -> JsResult<Value> {
        let source = if p.is_undefined() {
            JsStr::empty(&self.heap)
        } else {
            self.to_string(p)?
        };
        let flags = if f.is_undefined() {
            JsStr::empty(&self.heap)
        } else {
            self.to_string(f)?
        };
        let fs = match parse_flags(&flags.to_rust_string(&self.heap)) {
            Ok(fs) => fs,
            Err(m) => return self.syntax_error(&format!("Invalid regular expression flags: {m}")),
        };
        let pattern = self.heap.with_units(source, |units| {
            Pattern::new(ConstStr::from_slice(units), fs)
        });
        if let Err(m) = self.compile_regexp(&pattern)? {
            let source = source.to_rust_string(&self.heap);
            return self.syntax_error(&format!("Invalid regular expression: /{source}/: {m}"));
        }
        let regexp = Box::new(RegExpObject {
            source,
            flags,
            pattern: Rc::new(pattern),
            flag_set: fs,
        });
        crate::heap::external::note(regexp.heap_bytes());
        self.heap.obj_mut(obj).kind = ObjectKind::RegExp(regexp);
        self.put_v(
            &Value::Object(obj),
            names::LAST_INDEX.into(),
            Value::from(0),
            true,
        )?;
        Ok(Value::Object(obj))
    }

    fn regexp_alloc(&mut self, nt: Option<&Value>) -> JsResult<Gc> {
        let rp = self.intrinsics.regexp_prototype;
        let proto = self.proto_from_ctor(nt, rp)?;
        let g = self.new_object_with(Some(proto), ObjectKind::Ordinary);
        let fresh = self.heap.obj(g).shape_id();
        let shape = self.shapes.add(fresh, names::LAST_INDEX, WRITABLE);
        let last_index = Slot::Data(Val::from(Value::from(0)));
        self.heap.set_shaped_slots(g, &[last_index], shape);
        if proto == rp {
            // Shapes are collected when unused, so the latest fresh object's is the current one.
            self.regexp_fast.realm.instance_shape = Some(self.heap.obj(g).shape_id());
        }
        Ok(g)
    }

    /// Creates a regular expression object for a literal.
    pub(crate) fn regexp_create_literal(
        &mut self,
        source: &ConstStr,
        flags: &ConstStr,
    ) -> JsResult<Value> {
        let pattern = match self.regexp_fast.literal(source, flags) {
            Ok(pattern) => pattern,
            Err(m) => return self.syntax_error(&format!("Invalid regular expression flags: {m}")),
        };
        let g = self.regexp_alloc(None)?;
        let source = self.heap.alloc_str(source.units());
        let flags = match flags.units() {
            &[flag] => self.heap.unit_str(flag),
            units => self.heap.alloc_str(units),
        };
        let flag_set = pattern.flags();
        let regexp = Box::new(RegExpObject {
            source,
            flags,
            pattern,
            flag_set,
        });
        crate::heap::external::note(regexp.heap_bytes());
        self.heap.obj_mut(g).kind = ObjectKind::RegExp(regexp);
        Ok(Value::Object(g))
    }

    /// `RegExpCreate(P, F)`.
    pub(crate) fn regexp_create(&mut self, p: &Value, f: &Value) -> JsResult<Value> {
        let g = self.regexp_alloc(None)?;
        self.regexp_initialize(g, p, f)
    }
}

fn is_regexp(rt: &mut Runtime, v: &Value) -> JsResult<bool> {
    let Value::Object(g) = v else {
        return Ok(false);
    };
    let m = rt.get(*g, symbols::MATCH.into())?;
    if !m.is_undefined() {
        return Ok(m.truthy(&rt.heap));
    }
    Ok(matches!(rt.heap.obj(*g).kind, ObjectKind::RegExp(_)))
}

fn regexp_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let pattern = arg(args, 0);
    let flags = arg(args, 1);
    let pattern_is_regexp = is_regexp(rt, &pattern)?;
    let nt = if let Some(nt) = nt {
        nt.clone()
    } else {
        let me = Value::Object(rt.intrinsics.regexp);
        if pattern_is_regexp && flags.is_undefined() {
            let Value::Object(pg) = &pattern else {
                unreachable!()
            };
            let c = rt.get(*pg, names::CONSTRUCTOR.into())?;
            if c.strict_equals(&me, &rt.heap) {
                return Ok(pattern);
            }
        }
        me
    };
    let (p, f) = if let Some(d) = regexp_data(rt, &pattern) {
        (
            Value::String(d.source),
            if flags.is_undefined() {
                Value::String(d.flags)
            } else {
                flags
            },
        )
    } else if pattern_is_regexp {
        let Value::Object(pg) = &pattern else {
            unreachable!()
        };
        let src = rt.get(*pg, names::SOURCE.into())?;
        let f = if flags.is_undefined() {
            rt.get(*pg, names::FLAGS.into())?
        } else {
            flags
        };
        (src, f)
    } else {
        (pattern, flags)
    };
    let g = rt.regexp_alloc(Some(&nt))?;
    rt.regexp_initialize(g, &p, &f)
}

fn compile(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let Value::Object(g) = this else {
        return rt.type_error("RegExp.prototype.compile called on incompatible receiver");
    };
    if regexp_data(rt, this).is_none() {
        return rt.type_error("RegExp.prototype.compile called on incompatible receiver");
    }
    let (p, f) = if let Some(d) = regexp_data(rt, &arg(args, 0)) {
        if !arg(args, 1).is_undefined() {
            return rt.type_error("cannot supply flags when constructing one RegExp from another");
        }
        (Value::String(d.source), Value::String(d.flags))
    } else {
        (arg(args, 0), arg(args, 1))
    };
    rt.regexp_initialize(*g, &p, &f)
}

/// `AdvanceStringIndex`.
fn advance(s: JsStr, i: u64, unicode: bool, heap: &crate::heap::Heap) -> u64 {
    if !unicode {
        return i + 1;
    }
    let iu = usize::try_from(i).unwrap_or(usize::MAX);
    match s.code_point_at(iu, heap) {
        Some((_, n)) => i + n as u64,
        None => i + 1,
    }
}

#[allow(clippy::cast_precision_loss)]
const fn num(i: usize) -> Value {
    Value::Number(i as f64)
}

/// The matcher's steps (or sixteenths of the code units the automata read) after which one
/// search charges the step budget and checks the deadline and the heap bound: about 0.1 ms.
const SEARCH_STEPS: u64 = 1 << 14;

/// What a pattern's matcher had taken before a search.
struct Search {
    memory: usize,
    steps: u64,
}

impl Search {
    fn of(re: &Regex) -> Self {
        Self {
            memory: re.memory_usage(),
            steps: re.steps(),
        }
    }

    /// Accounts for a search that read `read` code units: the memory its matcher gained, and
    /// its time (nothing interrupts a search itself). A failed one ends in a `RangeError`.
    #[inline]
    fn done(
        self,
        rt: &mut Runtime,
        re: &Regex,
        read: usize,
        found: Result<Option<Captures>, MatchError>,
    ) -> JsResult<Option<Captures>> {
        let memory = re.memory_usage();
        if memory > self.memory {
            crate::heap::external::note(memory - self.memory);
        }
        let steps = re.steps() - self.steps + (read / 16) as u64;
        if steps >= SEARCH_STEPS || found.is_err() {
            rt.native_bound(steps, 0)?;
        }
        found.or_else(|MatchError::TooComplex| rt.range_error("regular expression is too complex"))
    }
}

/// The matching half of `RegExpBuiltinExec`: reads and updates `lastIndex` and finds the match.
fn exec_raw(
    rt: &mut Runtime,
    r: Gc,
    re: &Regex,
    fs: FlagSet,
    s: JsStr,
) -> JsResult<Option<Captures>> {
    // Every loop over a string's matches comes by here.
    rt.native_tick()?;
    let mut last_index = last_index(rt, r)?;
    let global_or_sticky = fs.global || fs.sticky;
    if !global_or_sticky {
        last_index = 0;
    }
    // The search moves on from `lastIndex` by itself (by code points in Unicode mode, starting
    // at the pair when `lastIndex` is inside one); a sticky search stays there. One-byte
    // strings are searched as they are.
    let units = rt.heap.str_units(s);
    let found = if last_index > units.len() as u64 {
        None
    } else {
        let start = usize::try_from(last_index).unwrap_or(usize::MAX);
        let search = Search::of(re);
        let found = match units {
            crate::heap::StrUnits::Latin1(bytes) => re.exec_latin1(bytes, start, fs.sticky),
            crate::heap::StrUnits::Utf16(units) => re.exec_utf16(units, start, fs.sticky),
        };
        let read = units_read(&found, start, units.len());
        search.done(rt, re, read, found)?
    };
    if global_or_sticky {
        let end = found.as_ref().and_then(|c| c[0]).map_or(0, |(_, e)| e);
        set_last_index(rt, r, end)?;
    }
    Ok(found)
}

/// The code units a search from `start` read, about: to the end of the match, or all of them.
fn units_read(found: &Result<Option<Captures>, MatchError>, start: usize, len: usize) -> usize {
    match found {
        Ok(Some(caps)) => caps[0].map_or(0, |(_, end)| end.saturating_sub(start)),
        _ => len - start,
    }
}

/// Each group name once, in order, with the group of that name that took part (duplicate names
/// sit in different alternatives, so at most one did).
fn named_groups<'a>(
    names: &'a [Option<String>],
    caps: &[Option<(usize, usize)>],
) -> Vec<(&'a str, Option<usize>)> {
    let mut out: Vec<(&str, Option<usize>)> = Vec::new();
    for (i, n) in names.iter().enumerate() {
        let Some(n) = n.as_deref() else { continue };
        let took_part = caps.get(i + 1).copied().flatten().map(|_| i + 1);
        match out.iter_mut().find(|(m, _)| *m == n) {
            Some(entry) => entry.1 = entry.1.or(took_part),
            None => out.push((n, took_part)),
        }
    }
    out
}

/// The `groups` object of a match (undefined when the pattern has no named groups).
fn groups_object(rt: &mut Runtime, re: &Regex, s: JsStr, caps: &Captures) -> JsResult<Value> {
    let names = re.group_names();
    if !names.iter().any(Option::is_some) {
        return Ok(Value::Undefined);
    }
    let g = rt.new_object_with(None, ObjectKind::Ordinary);
    for (n, group) in named_groups(names, caps) {
        let v = match group.and_then(|i| caps[i]) {
            Some((x, y)) => Value::String(s.slice(x, y, &mut rt.heap)),
            None => Value::Undefined,
        };
        let k = rt.atoms.key_str(n);
        rt.create_data_property_or_throw(g, k, v)?;
    }
    Ok(Value::Object(g))
}

/// A match's captures as strings (undefined for groups that did not take part), group 0 first.
fn capture_values(s: JsStr, caps: &Captures, heap: &mut crate::heap::Heap) -> Vec<Value> {
    caps.iter()
        .map(|c| match c {
            Some((a, b)) => Value::String(s.slice(*a, *b, heap)),
            None => Value::Undefined,
        })
        .collect()
}

/// The result array of a match: the captures, then `index`, `input` and `groups` as data
/// properties (built in one step with their shape, which is what defining them in order gives).
fn match_array(rt: &mut Runtime, re: &Regex, s: JsStr, caps: &Captures) -> JsResult<Gc> {
    let (ms, _) = caps[0].unwrap_or((0, 0));
    let groups = groups_object(rt, re, s, caps)?;
    let values = capture_values(s, caps, &mut rt.heap);
    let a = rt.new_array(values);
    let mut shape = rt.heap.obj(a).shape_id();
    for key in [names::INDEX, names::INPUT, names::GROUPS] {
        shape = rt.shapes.add(shape, key, WEC);
    }
    rt.heap.set_shaped_slots(
        a,
        &[
            Slot::Data(Val::from(num(ms))),
            Slot::Data(Val::from(Value::String(s))),
            Slot::Data(Val::from(groups)),
        ],
        shape,
    );
    Ok(a)
}

/// `RegExpBuiltinExec`.
fn builtin_exec(rt: &mut Runtime, r: Gc, s: JsStr) -> JsResult<Value> {
    let (re, fs) = regexp_parts(rt, r)?;
    exec_with(rt, r, &re, fs, s)
}

/// `RegExpBuiltinExec`, given the object's pattern.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn exec_with(rt: &mut Runtime, r: Gc, re: &Regex, fs: FlagSet, s: JsStr) -> JsResult<Value> {
    let Some(caps) = exec_raw(rt, r, re, fs, s)? else {
        return Ok(Value::Null);
    };
    let a = match_array(rt, re, s, &caps)?;
    if fs.has_indices {
        let mut pairs = Vec::new();
        for c in &caps {
            pairs.push(match c {
                Some((x, y)) => Value::Object(rt.new_array(vec![num(*x), num(*y)])),
                None => Value::Undefined,
            });
        }
        let ia = rt.new_array(pairs.clone());
        let names = re.group_names();
        let ig = if names.iter().any(Option::is_some) {
            let g = rt.new_object_with(None, ObjectKind::Ordinary);
            for (n, group) in named_groups(names, &caps) {
                let v = group.map_or(Value::Undefined, |i| pairs[i].clone());
                let k = rt.atoms.key_str(n);
                rt.create_data_property_or_throw(g, k, v)?;
            }
            Value::Object(g)
        } else {
            Value::Undefined
        };
        rt.create_data_property_or_throw(ia, names::GROUPS.into(), ig)?;
        rt.create_data_property_or_throw(a, names::INDICES.into(), Value::Object(ia))?;
    }
    Ok(Value::Object(a))
}

/// A `RegExp` object's compiled pattern and flags.
fn regexp_parts(rt: &mut Runtime, r: Gc) -> JsResult<(Rc<Regex>, FlagSet)> {
    let ObjectKind::RegExp(d) = &rt.heap.obj(r).kind else {
        return rt.type_error("RegExp exec called on incompatible receiver");
    };
    let fs = d.flag_set;
    if let Some(regex) = d.pattern.compiled() {
        return Ok((regex.clone(), fs));
    }
    let pattern = d.pattern.clone();
    match rt.compile_regexp(&pattern)? {
        Ok(regex) => Ok((regex, fs)),
        Err(m) => rt.syntax_error(&format!("Invalid regular expression: {m}")),
    }
}

/// `RegExpExec`.
fn regexp_exec(rt: &mut Runtime, r: Gc, s: JsStr) -> JsResult<Value> {
    let exec = rt.get(r, names::EXEC.into())?;
    if rt.is_callable(&exec) {
        let res = rt.call(&exec, &Value::Object(r), &[Value::String(s)])?;
        if !res.is_object() && !matches!(res, Value::Null) {
            return rt.type_error("exec result must be an object or null");
        }
        return Ok(res);
    }
    builtin_exec(rt, r, s)
}

fn this_regexp_object(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<Gc> {
    match this {
        Value::Object(g) => Ok(*g),
        _ => rt.type_error(&format!(
            "RegExp.prototype.{method} called on incompatible receiver"
        )),
    }
}

fn exec(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let r = match this {
        Value::Object(g) if matches!(rt.heap.obj(*g).kind, ObjectKind::RegExp(_)) => *g,
        _ => return rt.type_error("RegExp.prototype.exec called on incompatible receiver"),
    };
    let s = rt.to_string(&arg(args, 0))?;
    builtin_exec(rt, r, s)
}

fn test(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "test")?;
    let s = rt.to_string(&arg(args, 0))?;
    if let Some((re, fs)) = pristine(rt, r) {
        return Ok(Value::Bool(exec_raw(rt, r, &re, fs, s)?.is_some()));
    }
    Ok(Value::Bool(!matches!(regexp_exec(rt, r, s)?, Value::Null)))
}

fn to_string(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "toString")?;
    let p = rt.get(r, names::SOURCE.into())?;
    let p = rt.to_string(&p)?;
    let f = rt.get(r, names::FLAGS.into())?;
    let f = rt.to_string(&f)?;
    Ok(Value::String(
        JsStr::from_text("/", &mut rt.heap)
            .concat(p, &mut rt.heap)
            .concat(JsStr::from_text("/", &mut rt.heap), &mut rt.heap)
            .concat(f, &mut rt.heap),
    ))
}

fn flag_getter(
    rt: &mut Runtime,
    this: &Value,
    pick: fn(&crate::regexp::FlagSet) -> bool,
    name: &str,
) -> JsResult<Value> {
    if let Some(d) = regexp_data(rt, this) {
        return Ok(Value::Bool(pick(&d.flag_set)));
    }
    if this.as_object() == Some(rt.intrinsics.regexp_prototype) {
        return Ok(Value::Undefined);
    }
    rt.type_error(&format!(
        "RegExp.prototype.{name} getter called on incompatible receiver"
    ))
}

macro_rules! flag_fn {
    ($fn:ident, $field:ident, $name:expr) => {
        fn $fn(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
            flag_getter(rt, this, |f| f.$field, $name)
        }
    };
}

flag_fn!(get_dot_all, dot_all, "dotAll");
flag_fn!(get_global, global, "global");
flag_fn!(get_has_indices, has_indices, "hasIndices");
flag_fn!(get_ignore_case, ignore_case, "ignoreCase");
flag_fn!(get_multiline, multiline, "multiline");
flag_fn!(get_sticky, sticky, "sticky");
flag_fn!(get_unicode, unicode, "unicode");
flag_fn!(get_unicode_sets, unicode_sets, "unicodeSets");

/// The `flags` string of a set of flags, in the order `RegExp.prototype.flags` produces.
fn flags_text(fs: FlagSet) -> ([u8; 8], usize) {
    let mut out = [0; 8];
    let mut n = 0;
    for (on, c) in [
        (fs.has_indices, b'd'),
        (fs.global, b'g'),
        (fs.ignore_case, b'i'),
        (fs.multiline, b'm'),
        (fs.dot_all, b's'),
        (fs.unicode, b'u'),
        (fs.unicode_sets, b'v'),
        (fs.sticky, b'y'),
    ] {
        if on {
            out[n] = c;
            n += 1;
        }
    }
    (out, n)
}

/// The `flags` string of a `RegExp` whose protocol is unobservable (see [`pristine`]): every
/// flag getter is the original, which reads the internal flags, so reading them runs nothing
/// observable.
fn pristine_flags(rt: &mut Runtime, r: Gc) -> Option<JsStr> {
    let fs = match &rt.heap.obj(r).kind {
        ObjectKind::RegExp(d) if is_pristine(rt, r) => d.flag_set,
        _ => return None,
    };
    let (text, n) = flags_text(fs);
    let text = std::str::from_utf8(&text[..n]).unwrap_or_default();
    Some(JsStr::from_text(text, &mut rt.heap))
}

fn get_flags(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "flags")?;
    if let Some(s) = pristine_flags(rt, r) {
        return Ok(Value::String(s));
    }
    let mut out = String::new();
    for (name, c) in [
        ("hasIndices", 'd'),
        ("global", 'g'),
        ("ignoreCase", 'i'),
        ("multiline", 'm'),
        ("dotAll", 's'),
        ("unicode", 'u'),
        ("unicodeSets", 'v'),
        ("sticky", 'y'),
    ] {
        let k = rt.atoms.key_str(name);
        if rt.get(r, k)?.truthy(&rt.heap) {
            out.push(c);
        }
    }
    Ok(Value::string_in(&out, &mut rt.heap))
}

pub fn escape_source(s: JsStr, heap: &mut crate::heap::Heap) -> JsStr {
    let escaped = escape_units(s.units(heap));
    JsStr::from_units(escaped, heap)
}

/// The same for the units of a string.
pub fn escape_units(u: &[u16]) -> Vec<u16> {
    if u.is_empty() {
        return "(?:)".encode_utf16().collect();
    }
    let mut out = Vec::new();
    let mut in_class = false;
    let mut i = 0;
    while i < u.len() {
        let c = u[i];
        match c {
            0x5C => {
                out.push(c);
                if let Some(&n) = u.get(i + 1) {
                    out.push(n);
                    i += 1;
                }
            }
            0x5B => {
                in_class = true;
                out.push(c);
            }
            0x5D => {
                in_class = false;
                out.push(c);
            }
            0x2F if !in_class => out.extend("\\/".encode_utf16()),
            0x0A => out.extend("\\n".encode_utf16()),
            0x0D => out.extend("\\r".encode_utf16()),
            0x2028 => out.extend("\\u2028".encode_utf16()),
            0x2029 => out.extend("\\u2029".encode_utf16()),
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

fn get_source(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if let Some(d) = regexp_data(rt, this) {
        return Ok(Value::String(escape_source(d.source, &mut rt.heap)));
    }
    if this.as_object() == Some(rt.intrinsics.regexp_prototype) {
        return Ok(Value::string_in("(?:)", &mut rt.heap));
    }
    rt.type_error("RegExp.prototype.source getter called on incompatible receiver")
}

fn flags_of(rt: &mut Runtime, r: Gc) -> JsResult<JsStr> {
    // `Get(R, "flags")` on a pristine `RegExp` runs the original getter, whose result the
    // internal flags give directly.
    if let Some(s) = pristine_flags(rt, r) {
        return Ok(s);
    }
    let f = rt.get(r, names::FLAGS.into())?;
    rt.to_string(&f)
}

fn has_flag(f: JsStr, c: u8, heap: &crate::heap::Heap) -> bool {
    heap.str_units(f).iter().any(|u| u == u16::from(c))
}

fn bump_last_index(rt: &mut Runtime, r: Gc, s: JsStr, unicode: bool) -> JsResult<()> {
    let li = rt.get(r, names::LAST_INDEX.into())?;
    let li = rt.to_length(&li)?;
    #[allow(clippy::cast_precision_loss)]
    let next = Value::Number(advance(s, li, unicode, &rt.heap) as f64);
    rt.put_v(&Value::Object(r), names::LAST_INDEX.into(), next, true)
}

fn symbol_match(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "[Symbol.match]")?;
    let s = rt.to_string(&arg(args, 0))?;
    if let Some((re, fs)) = pristine(rt, r) {
        if !fs.global {
            return exec_with(rt, r, &re, fs, s);
        }
        set_last_index(rt, r, 0)?;
        let mut matches = Vec::new();
        while let Some(caps) = exec_raw(rt, r, &re, fs, s)? {
            let (a, b) = caps[0].unwrap_or((0, 0));
            if a == b {
                let li = last_index(rt, r)?;
                let next = advance(s, li, fs.unicode_mode(), &rt.heap);
                set_last_index(rt, r, usize::try_from(next).unwrap_or(usize::MAX))?;
            }
            rt.native_tick_building(matches.capacity() * size_of::<Value>())?;
            matches.push(Value::String(s.slice(a, b, &mut rt.heap)));
        }
        return Ok(if matches.is_empty() {
            Value::Null
        } else {
            Value::Object(rt.new_array(matches))
        });
    }
    let flags = flags_of(rt, r)?;
    if !has_flag(flags, b'g', &rt.heap) {
        return regexp_exec(rt, r, s);
    }
    let full_unicode = has_flag(flags, b'u', &rt.heap) || has_flag(flags, b'v', &rt.heap);
    rt.put_v(
        &Value::Object(r),
        names::LAST_INDEX.into(),
        Value::from(0),
        true,
    )?;
    let mut matches = Vec::new();
    loop {
        let res = regexp_exec(rt, r, s)?;
        let Value::Object(rg) = res else {
            return Ok(if matches.is_empty() {
                Value::Null
            } else {
                Value::Object(rt.new_array(matches))
            });
        };
        let m = rt.get(rg, PropertyKey::Index(0))?;
        let ms = rt.to_string(&m)?;
        if ms.is_empty(&rt.heap) {
            bump_last_index(rt, r, s, full_unicode)?;
        }
        rt.native_tick_building(matches.capacity() * size_of::<Value>())?;
        matches.push(Value::String(ms));
    }
}

fn symbol_match_all(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "[Symbol.matchAll]")?;
    let s = rt.to_string(&arg(args, 0))?;
    let default = rt.intrinsics.regexp;
    let c = rt.species_constructor(r, default)?;
    let flags = flags_of(rt, r)?;
    let matcher = rt.construct(&c, &[Value::Object(r), Value::String(flags)], None)?;
    let li = rt.get(r, names::LAST_INDEX.into())?;
    let li = rt.to_length(&li)?;
    #[allow(clippy::cast_precision_loss)]
    rt.put_v(
        &matcher,
        names::LAST_INDEX.into(),
        Value::Number(li as f64),
        true,
    )?;
    let global = has_flag(flags, b'g', &rt.heap);
    let unicode = has_flag(flags, b'u', &rt.heap) || has_flag(flags, b'v', &rt.heap);
    let p = rt.intrinsics.regexp_string_iterator_prototype;
    Ok(Value::Object(rt.new_object_with(
        Some(p),
        ObjectKind::RegExpStringIterator(Box::new(crate::object::RegExpStringIteratorData {
            regexp: matcher,
            string: s,
            global,
            unicode,
            done: false,
        })),
    )))
}

fn string_iterator_next(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let Value::Object(it) = this else {
        return rt.type_error("not a RegExp String Iterator");
    };
    let it = *it;
    let (r, s, global, unicode, done) = match &rt.heap.obj(it).kind {
        ObjectKind::RegExpStringIterator(d) => {
            (d.regexp.clone(), d.string, d.global, d.unicode, d.done)
        }
        _ => return rt.type_error("not a RegExp String Iterator"),
    };
    if done {
        return Ok(rt.iter_result(Value::Undefined, true));
    }
    let Value::Object(rg) = r else {
        return Ok(rt.iter_result(Value::Undefined, true));
    };
    let set_done = |rt: &mut Runtime| {
        if let ObjectKind::RegExpStringIterator(d) = &mut rt.heap.obj_mut(it).kind {
            d.done = true;
        }
    };
    let res = regexp_exec(rt, rg, s)?;
    let Value::Object(m) = res else {
        set_done(rt);
        return Ok(rt.iter_result(Value::Undefined, true));
    };
    if !global {
        set_done(rt);
        return Ok(rt.iter_result(res, false));
    }
    let first = rt.get(m, PropertyKey::Index(0))?;
    let ms = rt.to_string(&first)?;
    if ms.is_empty(&rt.heap) {
        bump_last_index(rt, rg, s, unicode)?;
    }
    Ok(rt.iter_result(res, false))
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn symbol_replace(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "[Symbol.replace]")?;
    let s = rt.to_string(&arg(args, 0))?;
    let mut replace_value = arg(args, 1);
    let functional = rt.is_callable(&replace_value);
    if !functional {
        replace_value = Value::String(rt.to_string(&replace_value)?);
    }
    if let Some((re, fs)) = pristine(rt, r) {
        return replace_fast(rt, r, &re, fs, s, &replace_value, functional);
    }
    let flags = flags_of(rt, r)?;
    let global = has_flag(flags, b'g', &rt.heap);
    let full_unicode = has_flag(flags, b'u', &rt.heap) || has_flag(flags, b'v', &rt.heap);
    if global {
        rt.put_v(
            &Value::Object(r),
            names::LAST_INDEX.into(),
            Value::from(0),
            true,
        )?;
    }
    let mut results = Vec::new();
    loop {
        let res = regexp_exec(rt, r, s)?;
        let Value::Object(rg) = res else { break };
        results.push(rg);
        if !global {
            break;
        }
        let m = rt.get(rg, PropertyKey::Index(0))?;
        let ms = rt.to_string(&m)?;
        if ms.is_empty(&rt.heap) {
            bump_last_index(rt, r, s, full_unicode)?;
        }
    }
    let mut acc: Vec<u16> = Vec::new();
    let mut checked = 0;
    let mut next_pos = 0usize;
    for res in results {
        let ncap = rt.length_of_array_like(res)?.saturating_sub(1);
        let m = rt.get(res, PropertyKey::Index(0))?;
        let matched = rt.to_string(&m)?;
        let pos_v = rt.get(res, names::INDEX.into())?;
        let pos = rt.to_integer(&pos_v)?;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let position = pos.max(0.0).min(s.len(&rt.heap) as f64) as usize;
        let mut captures = Vec::new();
        for n in 1..=ncap {
            let k = crate::runtime::ops::index_key(n, &mut rt.atoms);
            let c = rt.get(res, k)?;
            captures.push(if c.is_undefined() {
                c
            } else {
                Value::String(rt.to_string(&c)?)
            });
        }
        let named = rt.get(res, names::GROUPS.into())?;
        let replacement = if functional {
            let mut call_args = vec![Value::String(matched)];
            call_args.extend(captures.iter().cloned());
            call_args.push(num(position));
            call_args.push(Value::String(s));
            if !named.is_undefined() {
                call_args.push(named);
            }
            let v = rt.call(&replace_value, &Value::Undefined, &call_args)?;
            rt.to_string(&v)?
        } else {
            let named = if named.is_undefined() {
                named
            } else {
                Value::Object(rt.to_object(&named)?)
            };
            let Value::String(template) = &replace_value else {
                unreachable!()
            };
            let template = *template;
            super::string::get_substitution(rt, matched, s, position, &captures, &named, template)?
        };
        if position >= next_pos {
            rt.heap.extend_units(s, next_pos, position, &mut acc);
            replacement.append_to(&mut acc, &rt.heap);
            rt.building(acc.len(), &mut checked)?;
            next_pos = position + matched.len(&rt.heap);
        }
    }
    if next_pos < s.len(&rt.heap) {
        rt.heap.extend_units(s, next_pos, usize::MAX, &mut acc);
    }
    Ok(Value::String(JsStr::from_units(acc, &mut rt.heap)))
}

/// Whether what is put in place of matches in `s` is `text` as it is, and both are strings of
/// one-byte code units.
fn is_plain(rt: &Runtime, s: JsStr, text: JsStr) -> bool {
    use crate::heap::StrUnits::Latin1;
    matches!(rt.heap.str_units(s), Latin1(_))
        && matches!(rt.heap.str_units(text), Latin1(text) if !text.contains(&b'$'))
}

/// [`replace_fast`] for such strings: nothing is made of the matches.
fn replace_plain(
    rt: &mut Runtime,
    r: Gc,
    re: &Regex,
    fs: FlagSet,
    s: JsStr,
    text: JsStr,
) -> JsResult<Value> {
    use crate::heap::StrUnits::Latin1;
    if fs.global {
        set_last_index(rt, r, 0)?;
    }
    let mut out: Vec<u8> = Vec::new();
    let (mut checked, mut copied) = (0, 0);
    let mut is_same = true;
    while let Some(caps) = exec_raw(rt, r, re, fs, s)? {
        let (from, to) = caps[0].unwrap_or((0, 0));
        if let (Latin1(s), Latin1(text)) = (rt.heap.str_units(s), rt.heap.str_units(text)) {
            if is_same {
                out.reserve_exact(s.len() + text.len());
            }
            // (Matches come in order, and do not overlap.)
            out.extend_from_slice(&s[copied..from]);
            out.extend_from_slice(text);
        }
        (is_same, copied) = (false, to);
        rt.building(out.len(), &mut checked)?;
        if !fs.global {
            break;
        }
        if from == to {
            let next = advance(s, last_index(rt, r)?, fs.unicode_mode(), &rt.heap);
            set_last_index(rt, r, usize::try_from(next).unwrap_or(usize::MAX))?;
        }
    }
    if is_same {
        return Ok(Value::String(s));
    }
    if let Latin1(s) = rt.heap.str_units(s) {
        out.extend_from_slice(&s[copied..]);
    }
    Ok(Value::String(rt.heap.alloc_latin1(&out)))
}

/// `RegExp.prototype[@@replace]` on a pristine `RegExp`: the same matches, replacements and
/// `lastIndex` updates, without the result objects.
#[allow(clippy::too_many_arguments)] // The method's state, passed on.
fn replace_fast(
    rt: &mut Runtime,
    r: Gc,
    re: &Regex,
    fs: FlagSet,
    s: JsStr,
    replace_value: &Value,
    functional: bool,
) -> JsResult<Value> {
    if !functional
        && let Value::String(text) = replace_value
        && is_plain(rt, s, *text)
    {
        return replace_plain(rt, r, re, fs, s, *text);
    }
    if fs.global {
        set_last_index(rt, r, 0)?;
    }
    let mut results: Vec<Captures> = Vec::new();
    let (mut held, mut checked) = (0, 0);
    while let Some(caps) = exec_raw(rt, r, re, fs, s)? {
        let (a, b) = caps[0].unwrap_or((0, 0));
        held += size_of::<Captures>() + caps.len() * size_of_val(&caps[0]);
        results.push(caps);
        rt.building(held / 2, &mut checked)?;
        if !fs.global {
            break;
        }
        if a == b {
            let li = last_index(rt, r)?;
            let next = advance(s, li, fs.unicode_mode(), &rt.heap);
            set_last_index(rt, r, usize::try_from(next).unwrap_or(usize::MAX))?;
        }
    }
    if results.is_empty() {
        return Ok(Value::String(s));
    }
    let mut acc: Vec<u16> = Vec::new();
    let mut checked = 0;
    let mut next_pos = 0usize;
    for caps in results {
        let (position, end) = caps[0].unwrap_or((0, 0));
        let mut values = capture_values(s, &caps, &mut rt.heap);
        let matched = match values.remove(0) {
            Value::String(m) => m,
            _ => JsStr::empty(&rt.heap),
        };
        let named = groups_object(rt, re, s, &caps)?;
        let replacement = if functional {
            let mut call_args = Vec::with_capacity(values.len() + 4);
            call_args.push(Value::String(matched));
            call_args.extend(values);
            call_args.push(num(position));
            call_args.push(Value::String(s));
            if !named.is_undefined() {
                call_args.push(named);
            }
            let v = rt.call(replace_value, &Value::Undefined, &call_args)?;
            rt.to_string(&v)?
        } else {
            let Value::String(template) = replace_value else {
                unreachable!()
            };
            if rt
                .heap
                .str_units(*template)
                .iter()
                .any(|u| u == u16::from(b'$'))
            {
                super::string::get_substitution(
                    rt, matched, s, position, &values, &named, *template,
                )?
            } else {
                *template
            }
        };
        if position >= next_pos {
            rt.heap.extend_units(s, next_pos, position, &mut acc);
            replacement.append_to(&mut acc, &rt.heap);
            rt.building(acc.len(), &mut checked)?;
            next_pos = end;
        }
    }
    if next_pos < s.len(&rt.heap) {
        rt.heap.extend_units(s, next_pos, usize::MAX, &mut acc);
    }
    Ok(Value::String(JsStr::from_units(acc, &mut rt.heap)))
}

fn symbol_search(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "[Symbol.search]")?;
    let s = rt.to_string(&arg(args, 0))?;
    let prev = rt.get(r, names::LAST_INDEX.into())?;
    if !prev.same_value(&Value::from(0), &rt.heap) {
        rt.put_v(
            &Value::Object(r),
            names::LAST_INDEX.into(),
            Value::from(0),
            true,
        )?;
    }
    let res = regexp_exec(rt, r, s)?;
    let cur = rt.get(r, names::LAST_INDEX.into())?;
    if !cur.same_value(&prev, &rt.heap) {
        rt.put_v(&Value::Object(r), names::LAST_INDEX.into(), prev, true)?;
    }
    match res {
        Value::Object(g) => rt.get(g, names::INDEX.into()),
        _ => Ok(Value::Number(-1.0)),
    }
}

/// `RegExp.prototype[@@split]` on a pristine `RegExp`: the splitter the specification constructs
/// is the same pattern with `y`, tried at each position in turn; searching forward for the
/// leftmost match finds the same matches without the trials.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn split_fast(
    rt: &mut Runtime,
    re: &Regex,
    fs: FlagSet,
    s: JsStr,
    limit: &Value,
) -> JsResult<Value> {
    let lim = if limit.is_undefined() {
        u32::MAX
    } else {
        rt.to_uint32(limit)?
    };
    let mut out = Vec::new();
    if lim == 0 {
        return Ok(Value::Object(rt.new_array(out)));
    }
    // A copy, since the loop allocates (the string's own form: one-byte stays one-byte).
    rt.text_room(s, 2)?;
    let (narrow, wide): (Vec<u8>, Vec<u16>) = match rt.heap.str_units(s) {
        crate::heap::StrUnits::Latin1(b) => (b.to_vec(), Vec::new()),
        crate::heap::StrUnits::Utf16(u) => (Vec::new(), u.to_vec()),
    };
    let size = rt.heap.str_len(s);
    let exec = |rt: &mut Runtime, at: usize, sticky: bool| -> JsResult<Option<Captures>> {
        let search = Search::of(re);
        let found = if wide.is_empty() {
            re.exec_latin1(&narrow, at, sticky)
        } else {
            re.exec_utf16(&wide, at, sticky)
        };
        let read = units_read(&found, at, size);
        search.done(rt, re, read, found)
    };
    if size == 0 {
        if exec(rt, 0, true)?.is_none() {
            out.push(Value::String(s));
        }
        return Ok(Value::Object(rt.new_array(out)));
    }
    let unicode = fs.unicode_mode();
    let (mut p, mut q) = (0usize, 0usize);
    while q < size {
        let Some(caps) = exec(rt, q, false)? else {
            break;
        };
        let (start, end) = caps[0].unwrap_or((0, 0));
        if start >= size {
            break;
        }
        // The specification's trial at `start` succeeds here; trials before it failed.
        q = start;
        rt.native_tick_building(out.capacity() * size_of::<Value>())?;
        let e = end.min(size);
        if e == p {
            q = usize::try_from(advance(s, q as u64, unicode, &rt.heap)).unwrap_or(usize::MAX);
            continue;
        }
        out.push(Value::String(s.slice(p, q, &mut rt.heap)));
        if out.len() as u64 == u64::from(lim) {
            return Ok(Value::Object(rt.new_array(out)));
        }
        p = e;
        for c in &caps[1..] {
            out.push(match c {
                Some((a, b)) => Value::String(s.slice(*a, *b, &mut rt.heap)),
                None => Value::Undefined,
            });
            if out.len() as u64 == u64::from(lim) {
                return Ok(Value::Object(rt.new_array(out)));
            }
        }
        q = p;
    }
    out.push(Value::String(s.slice(p, size, &mut rt.heap)));
    Ok(Value::Object(rt.new_array(out)))
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn symbol_split(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = this_regexp_object(rt, this, "[Symbol.split]")?;
    let s = rt.to_string(&arg(args, 0))?;
    if let Some((re, fs)) = pristine(rt, r) {
        return split_fast(rt, &re, fs, s, &arg(args, 1));
    }
    let default = rt.intrinsics.regexp;
    let c = rt.species_constructor(r, default)?;
    let flags = flags_of(rt, r)?;
    let unicode = has_flag(flags, b'u', &rt.heap) || has_flag(flags, b'v', &rt.heap);
    let new_flags = if has_flag(flags, b'y', &rt.heap) {
        flags
    } else {
        flags.concat(JsStr::from_text("y", &mut rt.heap), &mut rt.heap)
    };
    let splitter = rt.construct(&c, &[Value::Object(r), Value::String(new_flags)], None)?;
    let Value::Object(sp) = splitter else {
        return rt.type_error("splitter is not an object");
    };
    let lim_v = arg(args, 1);
    let lim = if lim_v.is_undefined() {
        u32::MAX
    } else {
        rt.to_uint32(&lim_v)?
    };
    let mut out = Vec::new();
    if lim == 0 {
        return Ok(Value::Object(rt.new_array(out)));
    }
    let size = s.len(&rt.heap) as u64;
    if size == 0 {
        let z = regexp_exec(rt, sp, s)?;
        if matches!(z, Value::Null) {
            out.push(Value::String(s));
        }
        return Ok(Value::Object(rt.new_array(out)));
    }
    let mut p: u64 = 0;
    let mut q = p;
    while q < size {
        #[allow(clippy::cast_precision_loss)]
        rt.put_v(
            &Value::Object(sp),
            names::LAST_INDEX.into(),
            Value::Number(q as f64),
            true,
        )?;
        let z = regexp_exec(rt, sp, s)?;
        let Value::Object(zg) = z else {
            q = advance(s, q, unicode, &rt.heap);
            continue;
        };
        let e_v = rt.get(sp, names::LAST_INDEX.into())?;
        let e = rt.to_length(&e_v)?.min(size);
        if e == p {
            q = advance(s, q, unicode, &rt.heap);
            continue;
        }
        let (pu, qu) = (
            usize::try_from(p).unwrap_or(0),
            usize::try_from(q).unwrap_or(0),
        );
        out.push(Value::String(s.slice(pu, qu, &mut rt.heap)));
        if out.len() as u64 == u64::from(lim) {
            return Ok(Value::Object(rt.new_array(out)));
        }
        p = e;
        let ncap = rt.length_of_array_like(zg)?.saturating_sub(1);
        for i in 1..=ncap {
            let k = crate::runtime::ops::index_key(i, &mut rt.atoms);
            out.push(rt.get(zg, k)?);
            if out.len() as u64 == u64::from(lim) {
                return Ok(Value::Object(rt.new_array(out)));
            }
        }
        q = p;
    }
    out.push(Value::String(s.slice(
        usize::try_from(p).unwrap_or(0),
        s.len(&rt.heap),
        &mut rt.heap,
    )));
    Ok(Value::Object(rt.new_array(out)))
}

#[cfg(test)]
mod tests {
    use crate::runtime::{Runtime, RuntimeOptions};

    /// A regular expression literal in a function makes a new object per call; they must share
    /// one compiled pattern (compiling per call made a markdown renderer ten times slower).
    #[test]
    fn literals_share_their_compiled_pattern() {
        let mut rt = Runtime::new(RuntimeOptions::default());
        let v = rt
            .eval_script(
                "function f(s) { return s.replace(/\\*\\*([^*]+)\\*\\*/g, '<b>$1</b>'); }
                 var out = ''; for (var i = 0; i < 2000; i++) out = f('a **b** c ' + i);
                 var r = [/x+/i, /x+/i, new RegExp('x+', 'i'), new RegExp('x+', 'ig')];
                 out",
                "t.js",
            )
            .unwrap();
        assert_eq!(rt.display_value(&v), "a <b>b</b> c 1999");
        let compiled = &rt.regexp_fast.compiled;
        assert_eq!(compiled.len(), 2, "one entry per source");
        assert!(
            compiled.values().all(|v| v.len() == 1),
            "`g` does not change the pattern"
        );
    }

    /// Pages evaluate many literals they never search with (a lexer's table of rules): those
    /// are not compiled, and none is compiled twice.
    #[test]
    fn literals_compile_when_first_searched_with() {
        let mut rt = Runtime::new(RuntimeOptions::default());
        let mut compiled = |source: &str| {
            let v = rt.eval_script(source, "t.js").unwrap();
            (rt.display_value(&v), rt.regexp_fast.compiled.len())
        };
        assert_eq!(
            compiled("var rules = [/^a/, /^(b)/, /(?=c)c/y]; String(rules[1])"),
            ("/^(b)/".into(), 0)
        );
        assert_eq!(compiled("rules[1].flags + rules[2].flags"), ("y".into(), 0));
        assert_eq!(compiled("rules[1].exec('b')[1]"), ("b".into(), 1));
        assert_eq!(compiled("'c'.match(rules[2])[0]"), ("c".into(), 2));
        assert_eq!(
            compiled("new RegExp(rules[0]).test('a')"),
            ("true".into(), 3)
        );
        assert_eq!(compiled("rules[0].test('b')"), ("false".into(), 3));
    }

    /// The remembered places of the original functions are dropped with the shape they were
    /// found in, and each function is compared every time.
    #[test]
    fn pristine_checks_see_every_change() {
        let mut rt = Runtime::new(RuntimeOptions::default());
        rt.eval_script("var re = /a/g; 'a'.match(re)", "t.js")
            .unwrap();
        let pristine = |rt: &mut Runtime, source: &str| {
            rt.eval_script(source, "t.js").unwrap();
            let v = rt.eval_script("re", "t.js").unwrap();
            super::is_pristine(rt, v.as_object().unwrap())
        };
        assert!(pristine(&mut rt, ""));
        assert!(rt.regexp_fast.realm.places.get().is_some());
        // Each change with what undoes it; none changes a shape unless it adds a property.
        for (change, undo) in [
            (
                "var exec = RegExp.prototype.exec; RegExp.prototype.exec = () => null",
                "RegExp.prototype.exec = exec",
            ),
            (
                "RegExp.prototype.constructor = Object",
                "RegExp.prototype.constructor = RegExp",
            ),
            (
                "var g = Object.getOwnPropertyDescriptor(RegExp.prototype, 'global');
                 Object.defineProperty(RegExp.prototype, 'global', { get() { return false } })",
                "Object.defineProperty(RegExp.prototype, 'global', g)",
            ),
            (
                "var s = Object.getOwnPropertyDescriptor(RegExp, Symbol.species);
                 Object.defineProperty(RegExp, Symbol.species, { get() { return Array } })",
                "Object.defineProperty(RegExp, Symbol.species, s)",
            ),
            (
                "Object.setPrototypeOf(RegExp.prototype, {})",
                "Object.setPrototypeOf(RegExp.prototype, Object.prototype)",
            ),
            ("re.exec = 1", "delete re.exec; re = /a/g"),
        ] {
            assert!(!pristine(&mut rt, change), "{change}");
            assert!(!pristine(&mut rt, ""), "{change}");
            assert!(pristine(&mut rt, undo), "{undo}");
        }
        // More properties move nothing; a dictionary is looked up each time.
        assert!(pristine(
            &mut rt,
            "RegExp.prototype.extra = 1; RegExp.more = 2"
        ));
        assert!(pristine(
            &mut rt,
            "for (var i = 0; i < 100; i++) RegExp.prototype['p' + i] = i"
        ));
        assert!(!pristine(&mut rt, "RegExp.prototype.exec = () => null"));
        assert!(pristine(&mut rt, "RegExp.prototype.exec = exec"));
        assert!(!pristine(&mut rt, "delete RegExp.prototype.exec"));
    }
}
