//! Reading values.

use super::{DATA_VIEW, FLAGS, IS_RESIZABLE, TRACKS_LENGTH, VERSION, VIEWS, tag};
use crate::atoms::names;
use crate::bigint::BigInt;
use crate::heap::Elements;
use crate::object::{MapKey, ObjectKind, Slot, TaKind, TypedArrayData, ViewData};
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, ROOT, ShapeId, WEC, WRITABLE};
use crate::string::JsBigInt;
use crate::value::{Atom, Gc, JsResult, PropertyKey, Throw, Val, Value};

/// What a [`Reader`] asks its host.
pub trait Receiver {
    /// Reads an object of the host.
    ///
    /// # Errors
    ///
    /// * It cannot be read.
    fn read(&mut self, rt: &mut Runtime, reader: &mut Reader) -> JsResult<Value>;

    /// The `ArrayBuffer` that is number `id`.
    ///
    /// # Errors
    ///
    /// * There is no room for it.
    fn given(&mut self, _: &mut Runtime, _: u32) -> JsResult<Option<Value>> {
        Ok(None)
    }

    /// The `SharedArrayBuffer` that is number `id`.
    ///
    /// # Errors
    ///
    /// * There is no room for it.
    fn shared(&mut self, _: &mut Runtime, _: &mut Reader, _: u32) -> JsResult<Option<Value>> {
        Ok(None)
    }
}

/// The kind of a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// A typed array.
    Array(TaKind),
    /// A `DataView`.
    Data,
}

impl View {
    /// The bytes of an element.
    #[must_use]
    pub const fn size(self) -> usize {
        match self {
            Self::Array(kind) => kind.size(),
            Self::Data => 1,
        }
    }
}

impl Runtime {
    /// A view of `length` elements of `buffer` from byte `offset` on, or of all from there on
    /// however long it is; with another prototype if there is `proto`. `None` if they are not
    /// there, or not where such elements can be.
    pub fn new_view(
        &mut self,
        view: View,
        buffer: &Value,
        (offset, length): (usize, Option<usize>),
        proto: Option<&Value>,
    ) -> Option<Value> {
        let Value::Object(buffer) = *buffer else {
            return None;
        };
        let end = offset.checked_add(length.unwrap_or(0).checked_mul(view.size())?)?;
        if end > self.buffer(buffer)?.len() || offset % view.size() != 0 {
            return None;
        }
        let (own, kind) = match view {
            View::Array(kind) => (
                self.intrinsics.typed_arrays[kind.index()].1,
                ObjectKind::TypedArray(Box::new(TypedArrayData {
                    kind,
                    buffer,
                    offset,
                    length,
                })),
            ),
            View::Data => (
                self.intrinsics.data_view_prototype,
                ObjectKind::DataView(Box::new(ViewData {
                    buffer,
                    offset,
                    length,
                })),
            ),
        };
        let proto = proto.and_then(Value::as_object).unwrap_or(own);
        Some(Value::Object(self.new_object_with(Some(proto), kind)))
    }
}

/// The name of the property that is read next.
#[derive(Clone, Copy)]
struct Key {
    key: PropertyKey,
    /// The shape of the object with it, if it can get its properties at once.
    next: Option<ShapeId>,
}

/// What is being read.
enum Open {
    /// An object, whose values since `slots` wait to become the properties of `shape`.
    Properties {
        object: Gc,
        shape: Option<ShapeId>,
        slots: usize,
        key: Key,
        count: u32,
        end: u8,
        length: Option<u32>,
    },
    /// An array, whose elements since `items` wait.
    Elements {
        object: Gc,
        items: usize,
        left: u32,
        length: u32,
    },
    Map {
        object: Gc,
        key: Option<Value>,
        count: u32,
    },
    Set {
        object: Gc,
        count: u32,
    },
    /// An error, of which only the cause and the end are missing.
    Error {
        id: usize,
        proto: Gc,
        message: Option<Value>,
        stack: Option<Value>,
        cause: Option<Value>,
    },
}

/// All that is being read, the outermost first.
#[derive(Default)]
struct Stack {
    open: Vec<Open>,
    /// How many of these, the first ones, stand a collection (see [`Reader::hold`]).
    held: usize,
}

/// Reads values from bytes that a [`super::Writer`] wrote, or V8.
#[derive(Default)]
pub struct Reader {
    bytes: Vec<u8>,
    /// Where the next byte is.
    at: usize,
    /// Where the last one was.
    end: usize,
    version: u32,
    /// All objects that were read, by their numbers; nothing for those that are not complete and
    /// cannot be shown.
    objects: Vec<Option<Value>>,
    slots: Vec<Slot>,
    items: Vec<Value>,
    wide: Vec<u16>,
    /// The first name of the last object, and the shape it led to: many objects have the same.
    first: Option<(Atom, ShapeId)>,
    /// How many bytes were held when the bound of the memory was looked at.
    checked: usize,
}

fn damaged(rt: &mut Runtime) -> Throw {
    let message = "Unable to deserialize cloned data.";
    Throw::Value(rt.new_error("Error", message))
}

/// Something that is not as it must be.
struct Damaged;

type Part<T> = Result<T, Damaged>;

impl Reader {
    /// One that reads `part` of the bytes that [`Self::lend`] gives it.
    #[must_use]
    pub fn new(part: std::ops::Range<usize>) -> Self {
        Self {
            at: part.start,
            end: part.end,
            ..Self::default()
        }
    }

    /// One that reads all of `bytes`.
    #[must_use]
    pub fn of(bytes: Vec<u8>) -> Self {
        let mut reader = Self::new(0..bytes.len());
        reader.version = VERSION;
        reader.lend(bytes);
        reader
    }

    /// Gives it the bytes to read, until [`Self::give_back`]. Without them, or with fewer than
    /// before, it finds an end where they are missing.
    pub fn lend(&mut self, bytes: Vec<u8>) {
        self.bytes = bytes;
    }

    /// Takes the bytes out.
    #[must_use]
    pub fn give_back(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }

    /// Where the next byte is.
    #[must_use]
    pub const fn at(&self) -> usize {
        self.at
    }

    /// What is there to read.
    fn there(&self) -> &[u8] {
        let end = self.end.min(self.bytes.len());
        &self.bytes[..end]
    }

    /// The version of the format, after [`Self::header`].
    #[must_use]
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// The objects that were read, but for the first `from`. They have to stay alive as long as
    /// the reader is used, and [`Self::value`] roots them only for the native function that
    /// calls it.
    pub fn objects(&self, from: usize) -> impl Iterator<Item = Value> + '_ {
        self.objects.iter().skip(from).flatten().cloned()
    }

    /// How many objects were read.
    #[must_use]
    pub const fn count(&self) -> usize {
        self.objects.len()
    }

    /// Reads the start of the format. Whether it is one that can be read.
    pub fn header(&mut self) -> bool {
        if self.there().get(self.at) != Some(&tag::VERSION) || self.at + 1 >= self.there().len() {
            return false;
        }
        self.at += 1;
        let Some(version) = self.varint() else {
            return false;
        };
        self.version = version;
        version <= VERSION
    }

    /// Reads a number of seven bits a byte.
    pub fn varint(&mut self) -> Option<u32> {
        let mut number = 0;
        let mut shift = 0;
        loop {
            let byte = self.byte().ok()?;
            if shift < 32 {
                number |= u32::from(byte & 127) << shift;
            }
            if byte < 128 {
                return Some(number);
            }
            shift += 7;
        }
    }

    /// The same for a longer one.
    pub fn varint64(&mut self) -> Option<u64> {
        let mut number = 0;
        let mut shift = 0;
        loop {
            let byte = self.byte().ok()?;
            if shift < 64 {
                number |= u64::from(byte & 127) << shift;
            }
            if byte < 128 {
                return Some(number);
            }
            shift += 7;
        }
    }

    /// Reads a number of eight bytes.
    pub fn double(&mut self) -> Option<f64> {
        let at = self.skip(8)?;
        let bytes = self.bytes[at..at + 8].try_into().ok()?;
        let number = f64::from_le_bytes(bytes);
        // Others than this one are none that the engine knows.
        Some(if number.is_nan() { f64::NAN } else { number })
    }

    /// Where the next `length` bytes are, which count as read.
    pub fn skip(&mut self, length: usize) -> Option<usize> {
        let at = self.at;
        if length > self.there().len().saturating_sub(at) {
            return None;
        }
        self.at = at + length;
        Some(at)
    }

    fn byte(&mut self) -> Part<u8> {
        let byte = *self.there().get(self.at).ok_or(Damaged)?;
        self.at += 1;
        Ok(byte)
    }

    fn number(&mut self) -> Part<u32> {
        self.varint().ok_or(Damaged)
    }

    fn length(&mut self) -> Part<usize> {
        self.number().map(|length| length as usize)
    }

    fn part(&mut self, length: usize) -> Part<&[u8]> {
        let at = self.skip(length).ok_or(Damaged)?;
        Ok(&self.bytes[at..at + length])
    }

    /// The next tag, after what V8 only pads with or has for checks of its own.
    fn peek(&mut self) -> Option<u8> {
        loop {
            match *self.there().get(self.at)? {
                tag::PADDING => self.at += 1,
                tag::CHECKED_COUNT => {
                    self.at += 1;
                    self.varint()?;
                }
                tag => return Some(tag),
            }
        }
    }

    /// Whether `end` is next, which counts as read.
    fn ends(&mut self, end: u8) -> Part<bool> {
        let is_there = self.peek().ok_or(Damaged)? == end;
        self.at += usize::from(is_there);
        Ok(is_there)
    }

    /// Reads a value, with all that is in it. A native function has to call this, and what the
    /// [`Receiver`] calls may read from the same reader.
    ///
    /// # Errors
    ///
    /// * The bytes are none of a value, or there is no room for it.
    pub fn value(&mut self, rt: &mut Runtime, host: &mut dyn Receiver) -> JsResult<Value> {
        let (slots, items) = (self.slots.len(), self.items.len());
        // Names may have gone since the last time.
        self.first = None;
        // Nothing is collected while values are read, so there has to be room for them.
        let left = self.there().len().saturating_sub(self.at);
        if left >= 4096 {
            rt.make_room(left.min(1 << 20) * 4);
        }
        let read = self.all(rt, host);
        self.slots.truncate(slots);
        self.items.truncate(items);
        read
    }

    fn all(&mut self, rt: &mut Runtime, host: &mut dyn Receiver) -> JsResult<Value> {
        let mut stack = Stack::default();
        let mut value = self.start(rt, host, &mut stack)?;
        loop {
            stack.held = stack.held.min(stack.open.len().saturating_sub(1));
            let Some(top) = stack.open.last_mut() else {
                return Ok(value.unwrap_or_default());
            };
            rt.native_tick()?;
            if let Some(value) = value.take() {
                self.put(rt, top, value);
            }
            match self.goes_on(rt, top) {
                Err(Damaged) => return Err(damaged(rt)),
                Ok(true) => value = self.start(rt, host, &mut stack)?,
                Ok(false) => {
                    value = stack.open.pop().map(|top| self.finish(rt, top));
                }
            }
            let held = self.items.capacity() * size_of::<Value>()
                + self.slots.capacity() * size_of::<Slot>()
                + self.objects.capacity() * size_of::<Option<Value>>()
                + stack.open.capacity() * size_of::<Open>();
            if held > self.checked + (32 << 10) {
                self.checked = held;
                rt.check_heap_room(held)?;
            }
        }
    }

    /// Adds a value to what is being read.
    fn put(&mut self, rt: &mut Runtime, open: &mut Open, value: Value) {
        match open {
            Open::Properties {
                object,
                shape,
                key,
                slots,
                count,
                ..
            } => {
                *count += 1;
                if key.next.is_some() && shape.is_some() {
                    self.slots.push(Slot::Data(Val::from(value)));
                    *shape = key.next;
                    return;
                }
                if matches!(key.key, PropertyKey::Atom(_))
                    && let Some(shape) = shape.take()
                {
                    self.settle(rt, *object, shape, *slots);
                }
                rt.define_value(*object, key.key, value, WEC);
            }
            Open::Elements { left, .. } => {
                *left -= 1;
                self.items.push(value);
            }
            Open::Map { object, key, count } => {
                *count += 1;
                match key.take() {
                    None => *key = Some(value),
                    Some(key) => insert(rt, *object, key, value),
                }
            }
            Open::Set { object, count } => {
                *count += 1;
                insert(rt, *object, value.clone(), value);
            }
            Open::Error { cause, .. } => *cause = Some(value),
        }
    }

    /// Makes what is being read stand a collection of garbage, which the scripts of a [`Receiver`]
    /// lead to. The values have a root (all that native code makes has one while it runs), but
    /// names and shapes live only as long as an object has them, so the objects get theirs.
    fn hold(&mut self, rt: &mut Runtime, stack: &mut Stack) {
        // (Values of the innermost are the last ones.)
        for open in stack.open[stack.held..].iter_mut().rev() {
            if let Open::Properties {
                object,
                shape,
                key,
                slots,
                ..
            } = open
            {
                if let Some(shape) = shape.take() {
                    self.settle(rt, *object, shape, *slots);
                }
                if matches!(key.key, PropertyKey::Atom(_)) {
                    rt.define_value(*object, key.key, Value::Undefined, WEC);
                }
            }
        }
        stack.held = stack.open.len();
    }

    /// Gives `object` what waits for it.
    fn settle(&mut self, rt: &mut Runtime, object: Gc, shape: ShapeId, slots: usize) {
        if shape != ROOT {
            rt.heap
                .set_shaped_slots(object, &self.slots[slots..], shape);
        }
        self.slots.truncate(slots);
    }

    /// Reads up to the next value of what is being read, or its end. Whether a value is next.
    fn goes_on(&mut self, rt: &mut Runtime, open: &mut Open) -> Part<bool> {
        match open {
            Open::Properties {
                object,
                shape,
                key,
                count,
                end,
                length,
                ..
            } => {
                if self.ends(*end)? {
                    if self.number()? != *count {
                        return Err(Damaged);
                    }
                    if let Some(length) = *length
                        && self.number()? != length
                    {
                        return Err(Damaged);
                    }
                    return Ok(false);
                }
                *key = self.key(rt, *shape)?;
                let is_new = match key.key {
                    PropertyKey::Index(index) => rt.heap.obj(*object).get_element(index).is_none(),
                    // (One that leads on is new.)
                    PropertyKey::Atom(name) => {
                        key.next.is_some()
                            || shape.map_or_else(
                                || rt.heap.obj(*object).get_named(&rt.shapes, name).is_none(),
                                |shape| rt.shapes.lookup(shape, name).is_none(),
                            )
                    }
                };
                if is_new { Ok(true) } else { Err(Damaged) }
            }
            Open::Elements {
                object,
                items,
                left,
                length,
            } => {
                while *left > 0 {
                    if self.peek() != Some(tag::HOLE) {
                        return Ok(true);
                    }
                    self.at += 1;
                    self.items.push(Value::Empty);
                    *left -= 1;
                }
                if *length > 0 {
                    let elements = Elements::from_values(self.items.split_off(*items));
                    let array = rt.heap.obj_mut(*object);
                    array.elements = elements;
                    if let ObjectKind::Array { length: own, .. } = &mut array.kind {
                        *own = *length;
                    }
                }
                *open = Open::Properties {
                    object: *object,
                    shape: Some(ROOT),
                    slots: self.slots.len(),
                    key: NO_KEY,
                    count: 0,
                    end: tag::DENSE_END,
                    length: Some(*length),
                };
                self.goes_on(rt, open)
            }
            Open::Map { key, count, .. } => {
                if key.is_some() || !self.ends(tag::MAP_END)? {
                    return Ok(true);
                }
                if self.number()? == *count {
                    Ok(false)
                } else {
                    Err(Damaged)
                }
            }
            Open::Set { count, .. } => {
                if !self.ends(tag::SET_END)? {
                    return Ok(true);
                }
                if self.number()? == *count {
                    Ok(false)
                } else {
                    Err(Damaged)
                }
            }
            Open::Error { cause, .. } => {
                // V8 reads the tags of an error as numbers.
                match low(self.number()?) {
                    tag::ERROR_CAUSE if cause.is_none() => Ok(true),
                    tag::ERROR_END => Ok(false),
                    _ => Err(Damaged),
                }
            }
        }
    }

    /// The value that was read, after its end.
    fn finish(&mut self, rt: &mut Runtime, open: Open) -> Value {
        let object = match open {
            Open::Properties {
                object,
                shape,
                slots,
                ..
            } => {
                if let Some(shape) = shape {
                    self.settle(rt, object, shape, slots);
                }
                object
            }
            Open::Elements { object, .. } | Open::Map { object, .. } | Open::Set { object, .. } => {
                object
            }
            Open::Error {
                id,
                proto,
                message,
                stack,
                cause,
            } => {
                let error = rt.new_object_with(Some(proto), ObjectKind::Error(None));
                let hidden = WRITABLE | CONFIGURABLE;
                let stack_key = rt.key("stack");
                let has_stack = stack.is_some();
                for (key, value) in [
                    (names::MESSAGE.into(), message),
                    (stack_key, stack),
                    (names::CAUSE.into(), cause),
                ] {
                    if let Some(value) = value {
                        rt.define_value(error, key, value, hidden);
                    }
                }
                if !has_stack {
                    rt.define_value(error, stack_key, Value::Undefined, hidden);
                }
                self.objects[id] = Some(Value::Object(error));
                error
            }
        };
        Value::Object(object)
    }

    /// Reads the name of a property of an object of `shape`. One that the shape leads to is not
    /// looked up.
    fn key(&mut self, rt: &mut Runtime, shape: Option<ShapeId>) -> Part<Key> {
        let fits = shape.filter(|shape| rt.shapes.count(*shape) < 64);
        let key = match self.peek().ok_or(Damaged)? {
            tag::LATIN1 => {
                self.at += 1;
                let length = self.length()?;
                let at = self.skip(length).ok_or(Damaged)?;
                let text = &self.bytes[at..at + length];
                let foreseen = fits.and_then(|shape| {
                    if shape == ROOT {
                        return self.first;
                    }
                    let (name, attrs, next) = rt.shapes.single_transition(shape)?;
                    (attrs == WEC).then_some((name, next))
                });
                if let Some((name, next)) = foreseen
                    && let Some(units) = rt.atoms.units(name)
                    && units.len() == text.len()
                    && units.iter().zip(text).all(|(a, b)| *a == u16::from(*b))
                {
                    return Ok(Key {
                        key: PropertyKey::Atom(name),
                        next: Some(next),
                    });
                }
                self.wide.clear();
                self.wide.extend(text.iter().map(|byte| u16::from(*byte)));
                rt.atoms.key_units(&self.wide)
            }
            tag::INT | tag::UINT | tag::DOUBLE | tag::UTF16 | tag::UTF8 => {
                let tag = self.byte()?;
                let value = self.plain(rt, tag)?.ok_or(Damaged)?;
                match value {
                    Value::String(text) => rt.key_js(text),
                    Value::Number(number) => rt.key(&crate::number::number_to_string(number)),
                    _ => return Err(Damaged),
                }
            }
            _ => return Err(Damaged),
        };
        let next = match (fits, key) {
            (Some(shape), PropertyKey::Atom(name)) => {
                rt.shapes.transition(shape, name, WEC).or_else(|| {
                    (shape == ROOT || rt.shapes.lookup(shape, name).is_none())
                        .then(|| rt.shapes.add(shape, name, WEC))
                })
            }
            _ => None,
        };
        if fits == Some(ROOT)
            && let (PropertyKey::Atom(name), Some(next)) = (key, next)
        {
            self.first = Some((name, next));
        }
        Ok(Key { key, next })
    }

    /// The value of a tag, if that is no object.
    fn plain(&mut self, rt: &mut Runtime, tag: u8) -> Part<Option<Value>> {
        Ok(Some(match tag {
            tag::UNDEFINED => Value::Undefined,
            tag::NULL => Value::Null,
            tag::TRUE => Value::Bool(true),
            tag::FALSE => Value::Bool(false),
            tag::INT => {
                let bits = self.number()?;
                Value::from((bits >> 1).cast_signed() ^ -(bits & 1).cast_signed())
            }
            tag::UINT => Value::from(self.number()?),
            tag::DOUBLE => Value::Number(self.double().ok_or(Damaged)?),
            tag::BIGINT => Value::BigInt(self.digits(rt)?),
            tag::LATIN1 => {
                let length = self.length()?;
                rt.string_from_latin1(self.part(length)?)
            }
            tag::UTF8 => {
                let length = self.length()?;
                rt.string_value(&String::from_utf8_lossy(self.part(length)?))
            }
            tag::UTF16 => {
                let length = self.length()?;
                let (units, odd) = self.part(length)?.as_chunks::<2>();
                if !odd.is_empty() {
                    return Err(Damaged);
                }
                let units: Vec<u16> = units.iter().map(|unit| u16::from_le_bytes(*unit)).collect();
                rt.string_from_units(&units)
            }
            _ => return Ok(None),
        }))
    }

    fn digits(&mut self, rt: &mut Runtime) -> Part<JsBigInt> {
        let bits = self.number()?;
        if bits == 1 {
            return Err(Damaged);
        }
        let bytes = self.part((bits >> 1) as usize)?;
        let big = BigInt::from_bytes(bits & 1 == 1, bytes);
        Ok(JsBigInt::new(big, &mut rt.heap))
    }

    fn string(&mut self, rt: &mut Runtime) -> Part<Value> {
        self.peek();
        let tag = self.byte()?;
        let value = self.plain(rt, tag)?;
        value
            .filter(|value| matches!(value, Value::String(_)))
            .ok_or(Damaged)
    }

    fn know(&mut self, object: Gc) -> Value {
        self.objects.push(Some(Value::Object(object)));
        Value::Object(object)
    }

    /// Reads a value, or the start of one that has others in it, which is the last of `stack` then.
    fn start(
        &mut self,
        rt: &mut Runtime,
        host: &mut dyn Receiver,
        stack: &mut Stack,
    ) -> JsResult<Option<Value>> {
        self.peek();
        let begun = self.byte().and_then(|tag| match tag {
            // These ask the host, or fail in other ways.
            tag::HOST
            | tag::REGEXP
            | tag::BUFFER
            | tag::RESIZABLE
            | tag::GIVEN_BUFFER
            | tag::SHARED_BUFFER => Ok((tag, None)),
            _ => self
                .begin(rt, tag, &mut stack.open)
                .map(|value| (tag, value)),
        });
        let value = match begun {
            Err(Damaged) => return Err(damaged(rt)),
            Ok((tag::HOST, _)) => {
                self.hold(rt, stack);
                let id = self.objects.len();
                self.objects.push(None);
                let object = host.read(rt, self)?;
                self.first = None;
                rt.scratch.push(object.clone());
                self.objects[id] = Some(object.clone());
                object
            }
            Ok((tag::REGEXP, _)) => self.regexp(rt)?,
            Ok((
                tag @ (tag::BUFFER | tag::RESIZABLE | tag::GIVEN_BUFFER | tag::SHARED_BUFFER),
                _,
            )) => {
                // Room for its bytes may have to be made.
                self.hold(rt, stack);
                let buffer = self.buffer(rt, host, tag)?;
                self.first = None;
                buffer
            }
            Ok((_, None)) => return Ok(None),
            Ok((_, Some(value))) => value,
        };
        // What a view shows comes before it.
        if let Value::Object(object) = &value
            && matches!(rt.heap.obj(*object).kind, ObjectKind::ArrayBuffer(_))
            && self.peek() == Some(tag::VIEW)
        {
            self.at += 1;
            let view = self.view(rt, &value);
            return view.map(Some).map_err(|Damaged| damaged(rt));
        }
        Ok(Some(value))
    }

    fn begin(&mut self, rt: &mut Runtime, tag: u8, open: &mut Vec<Open>) -> Part<Option<Value>> {
        if let Some(value) = self.plain(rt, tag)? {
            return Ok(Some(value));
        }
        let boxed = match tag {
            tag::KNOWN => {
                let id = self.length()?;
                return self
                    .objects
                    .get(id)
                    .cloned()
                    .flatten()
                    .ok_or(Damaged)
                    .map(Some);
            }
            tag::OBJECT => {
                let object = rt.new_object();
                self.know(object);
                open.push(Open::Properties {
                    object,
                    shape: Some(ROOT),
                    slots: self.slots.len(),
                    key: NO_KEY,
                    count: 0,
                    end: tag::OBJECT_END,
                    length: None,
                });
                return Ok(None);
            }
            tag::DENSE => {
                let length = self.number()?;
                // Each element has a byte at least.
                if length as usize > self.there().len().saturating_sub(self.at) {
                    return Err(Damaged);
                }
                let object = rt.new_array(Vec::new());
                self.know(object);
                open.push(Open::Elements {
                    object,
                    items: self.items.len(),
                    left: length,
                    length,
                });
                return Ok(None);
            }
            tag::SPARSE => {
                let length = self.number()?;
                let object = rt.new_array(Vec::new());
                if let ObjectKind::Array { length: own, .. } = &mut rt.heap.obj_mut(object).kind {
                    *own = length;
                }
                self.know(object);
                open.push(Open::Properties {
                    object,
                    shape: Some(ROOT),
                    slots: self.slots.len(),
                    key: NO_KEY,
                    count: 0,
                    end: tag::SPARSE_END,
                    length: Some(length),
                });
                return Ok(None);
            }
            tag::MAP => {
                let proto = rt.intrinsics.map_prototype;
                let object = rt.new_object_with(Some(proto), ObjectKind::Map(Box::default()));
                self.know(object);
                open.push(Open::Map {
                    object,
                    key: None,
                    count: 0,
                });
                return Ok(None);
            }
            tag::SET => {
                let proto = rt.intrinsics.set_prototype;
                let object = rt.new_object_with(Some(proto), ObjectKind::Set(Box::default()));
                self.know(object);
                open.push(Open::Set { object, count: 0 });
                return Ok(None);
            }
            tag::ERROR => {
                open.push(self.error(rt)?);
                return Ok(None);
            }
            tag::DATE => {
                let time = crate::builtins::date::time_clip(self.double().ok_or(Damaged)?);
                let proto = rt.intrinsics.date_prototype;
                let date = rt.new_object_with(Some(proto), ObjectKind::Date(time));
                return Ok(Some(self.know(date)));
            }
            tag::BOXED_TRUE => Value::Bool(true),
            tag::BOXED_FALSE => Value::Bool(false),
            tag::BOXED_NUMBER => Value::Number(self.double().ok_or(Damaged)?),
            tag::BOXED_BIGINT => Value::BigInt(self.digits(rt)?),
            tag::BOXED_STRING => self.string(rt)?,
            _ => return Err(Damaged),
        };
        let object = rt.to_object(&boxed).map_err(|_| Damaged)?;
        Ok(Some(self.know(object)))
    }

    /// Reads an error up to its cause. Each part is there or not, but in this order.
    fn error(&mut self, rt: &mut Runtime) -> Part<Open> {
        let id = self.objects.len();
        self.objects.push(None);
        let own = &rt.intrinsics;
        let class = match self.there().get(self.at) {
            Some(b'E') => Some(own.eval_error_prototype),
            Some(b'R') => Some(own.range_error_prototype),
            Some(b'F') => Some(own.reference_error_prototype),
            Some(b'S') => Some(own.syntax_error_prototype),
            Some(b'T') => Some(own.type_error_prototype),
            Some(b'U') => Some(own.uri_error_prototype),
            _ => None,
        };
        let proto = class.unwrap_or(own.error_prototype);
        self.at += usize::from(class.is_some());
        let mut part = |tag| {
            if self.there().get(self.at) != Some(&tag) {
                return Ok(None);
            }
            self.at += 1;
            self.string(rt).map(Some)
        };
        Ok(Open::Error {
            id,
            proto,
            message: part(tag::ERROR_MESSAGE)?,
            stack: part(tag::ERROR_STACK)?,
            cause: None,
        })
    }

    fn regexp(&mut self, rt: &mut Runtime) -> JsResult<Value> {
        let id = self.objects.len();
        self.objects.push(None);
        let parts = self
            .string(rt)
            .and_then(|source| self.number().map(|bits| (source, bits)));
        // Scripts cannot set "l".
        let is_known = |bits: u32| {
            bits >> FLAGS.len() == 0
                && !(0..)
                    .zip(FLAGS)
                    .any(|(i, f)| *f == b'l' && bits >> i & 1 == 1)
        };
        let Some((source, bits)) = parts.ok().filter(|(_, bits)| is_known(*bits)) else {
            return Err(damaged(rt));
        };
        let flags: String = (0..)
            .zip(FLAGS)
            .filter(|(i, _)| bits >> i & 1 == 1)
            .map(|(_, flag)| char::from(*flag))
            .collect();
        let flags = rt.string_value(&flags);
        let regexp = rt.regexp_create(&source, &flags)?;
        self.objects[id] = Some(regexp.clone());
        Ok(regexp)
    }

    fn buffer(&mut self, rt: &mut Runtime, host: &mut dyn Receiver, tag: u8) -> JsResult<Value> {
        let sizes = self.length().and_then(|length| match tag {
            tag::RESIZABLE => {
                let most = self.length()?;
                if length > most {
                    return Err(Damaged);
                }
                Ok((length, Some(most)))
            }
            _ => Ok((length, None)),
        });
        let Ok((length, most)) = sizes else {
            return Err(damaged(rt));
        };
        let id = u32::try_from(length).unwrap_or(u32::MAX);
        let buffer = match tag {
            tag::GIVEN_BUFFER => host.given(rt, id)?,
            tag::SHARED_BUFFER => host.shared(rt, self, id)?,
            _ => match self.skip(length) {
                Some(at) => {
                    rt.reserve_heap(length)?;
                    let bytes = self.bytes[at..at + length].to_vec();
                    Some(rt.new_array_buffer_of(bytes, most)?)
                }
                None => None,
            },
        };
        let Some(buffer) = buffer else {
            return Err(damaged(rt));
        };
        self.objects.push(Some(buffer.clone()));
        Ok(buffer)
    }

    fn view(&mut self, rt: &mut Runtime, buffer: &Value) -> Part<Value> {
        let kind = self.byte()?;
        let view = if kind == DATA_VIEW {
            View::Data
        } else {
            let at = VIEWS.iter().position(|one| *one == kind).ok_or(Damaged)?;
            View::Array(TaKind::ALL[at])
        };
        let (offset, length) = (self.length()?, self.length()?);
        let flags = if self.version >= 14 {
            self.number()?
        } else {
            0
        };
        let has_length = flags & TRACKS_LENGTH == 0;
        let can_resize = rt.most_of_buffer(buffer).is_some();
        let is_marked = flags & IS_RESIZABLE != 0;
        let is_shared = rt.shared_bytes_of(buffer).is_some();
        let fits = is_marked == can_resize || is_shared || self.version < 14;
        let may_track = flags & TRACKS_LENGTH == 0 || can_resize;
        if !fits || !may_track || length % view.size() != 0 {
            return Err(Damaged);
        }
        let there = rt.count_bytes_of(buffer).checked_sub(offset);
        if there.is_none_or(|there| there < length) {
            return Err(Damaged);
        }
        let elements = has_length.then_some(length / view.size());
        let view = rt.new_view(view, buffer, (offset, elements), None);
        let view = view.ok_or(Damaged)?;
        self.objects.push(Some(view.clone()));
        Ok(view)
    }
}

/// Before the first name.
const NO_KEY: Key = Key {
    key: PropertyKey::Index(0),
    next: None,
};

#[allow(clippy::cast_possible_truncation)] // As V8 does it.
const fn low(number: u32) -> u8 {
    number as u8
}

/// Adds to a `Map` or a `Set`.
fn insert(rt: &mut Runtime, object: Gc, key: Value, value: Value) {
    let known = MapKey::from_value(&key, &rt.heap);
    if let ObjectKind::Map(data) | ObjectKind::Set(data) = &mut rt.heap.obj_mut(object).kind {
        data.set(known, key, value);
    }
}
