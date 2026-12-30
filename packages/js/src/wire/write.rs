//! Writing values down.

use std::ops::Range;

use super::{DATA_VIEW, FLAGS, IS_RESIZABLE, TRACKS_LENGTH, VERSION, VIEWS, tag};
use crate::atoms::{names, symbols};
use crate::bigint::BigInt;
use crate::heap::StrUnits;
use crate::object::{ObjectKind, Slot};
use crate::runtime::Runtime;
use crate::shape::{ENUMERABLE, ROOT, ShapeId, WEC};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, PropertyKey, Throw, Value};

/// How much is written between two looks at the bound of the memory.
const STEP: usize = 32 << 10;

/// What cannot be written down.
#[derive(Debug, Clone)]
pub enum Refused {
    /// A value of a kind that has no form.
    Value(Value),
    /// Something else, as V8 says it.
    Text(&'static str),
}

/// Which objects a [`Sender`] wants to be asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asks {
    /// None: it has no objects of its own.
    Nothing,
    /// Those of the host, and those with a class that names itself (`Symbol.toStringTag`), and is
    /// none of the engine's.
    Named,
    /// All.
    All,
}

/// What a [`Writer`] asks its host.
pub trait Sender {
    /// Which objects [`Self::is_own`] is asked for.
    fn asks(&self) -> Asks {
        Asks::Nothing
    }

    /// Whether `value` is an object of the host, which [`Self::write`] writes.
    ///
    /// # Errors
    ///
    /// * It must not be written.
    fn is_own(&mut self, _: &mut Runtime, _: &mut Writer, _: &Value) -> JsResult<bool> {
        Ok(false)
    }

    /// Writes an object of the host, or a view if the writer leaves those to it.
    ///
    /// # Errors
    ///
    /// * It cannot be written.
    fn write(&mut self, rt: &mut Runtime, writer: &mut Writer, value: &Value) -> JsResult<()>;

    /// The number of an `ArrayBuffer` whose bytes go another way.
    ///
    /// # Errors
    ///
    /// * There is no room for them.
    fn give(&mut self, _: &mut Runtime, _: &Writer, _: &Value) -> JsResult<Option<u32>> {
        Ok(None)
    }

    /// The number of a `SharedArrayBuffer`.
    ///
    /// # Errors
    ///
    /// * It must not be written.
    fn share(&mut self, rt: &mut Runtime, _: &mut Writer, value: &Value) -> JsResult<u32> {
        Err(self.refuse(rt, Refused::Value(value.clone())))
    }

    /// The error for what cannot be written.
    fn refuse(&mut self, rt: &mut Runtime, why: Refused) -> Throw;
}

/// The numbers of the objects that were written, in their order.
#[derive(Default)]
struct Known {
    objects: Vec<Gc>,
    /// Where each is in `objects`, plus one, from the place its handle gives on; a power of two
    /// of places. Empty while there are only a few objects.
    places: Vec<u32>,
}

impl Known {
    /// So many are found by looking at each.
    const FEW: usize = 8;

    const fn first_place(&self, g: Gc) -> usize {
        (g.index().wrapping_mul(0x9E37_79B1) >> 7) as usize & (self.places.len() - 1)
    }

    fn find(&self, g: Gc) -> Option<u32> {
        if self.places.is_empty() {
            let at = self.objects.iter().position(|one| *one == g)?;
            return u32::try_from(at).ok();
        }
        let mut place = self.first_place(g);
        while let Some(at) = self.places[place].checked_sub(1) {
            if self.objects[at as usize] == g {
                return Some(at);
            }
            place = (place + 1) & (self.places.len() - 1);
        }
        None
    }

    fn add(&mut self, g: Gc) {
        self.objects.push(g);
        if self.objects.len() <= Self::FEW {
            return;
        }
        if self.objects.len() * 2 > self.places.len() {
            self.places = vec![0; (self.objects.len() * 4).next_power_of_two()];
            for at in 0..self.objects.len() {
                self.place(at);
            }
        } else {
            self.place(self.objects.len() - 1);
        }
    }

    fn place(&mut self, at: usize) {
        let mut place = self.first_place(self.objects[at]);
        while self.places[place] != 0 {
            place = (place + 1) & (self.places.len() - 1);
        }
        self.places[place] = u32::try_from(at + 1).unwrap_or(u32::MAX);
    }

    const fn held(&self) -> usize {
        self.objects.capacity() * size_of::<Gc>() + self.places.capacity() * size_of::<u32>()
    }
}

/// How the properties of an object end.
#[derive(Clone, Copy)]
enum Ending {
    Object,
    Dense(u32),
    Sparse(u32),
}

/// What is being written.
enum Open {
    /// Properties: the names left are those of `Runtime::held_names` in `names`, which has those
    /// of the object from `held` on.
    Properties {
        object: Gc,
        shape: Option<ShapeId>,
        held: usize,
        names: Range<usize>,
        count: u32,
        ending: Ending,
    },
    /// The elements of an array without holes.
    Elements { object: Gc, at: u32, length: u32 },
    /// Values of `Runtime::scratch`, of which there were `count`.
    List {
        values: Range<usize>,
        count: usize,
        end: u8,
    },
    /// An error, of which only the cause and the end are missing.
    Error { cause: Option<Value> },
}

/// What an object is written as.
enum Form {
    Plain,
    /// Of a class of the host.
    Host,
    Array(u32),
    Error,
    Date(f64),
    Boxed(Value),
    RegExp(JsStr, JsStr),
    Map,
    Set,
    Buffer,
    View,
    None,
}

/// Writes values down. The objects in them have the same numbers for all that one writes.
#[derive(Default)]
pub struct Writer {
    bytes: Vec<u8>,
    known: Known,
    /// Views are left to the [`Sender`], without the buffers they show.
    pub leaves_views: bool,
    /// The buffers that move, and their numbers.
    given: Vec<(Gc, u32)>,
    /// How many bytes are held for what is being written.
    open: usize,
    /// How many bytes were held when the bound of the memory was looked at.
    checked: usize,
    /// The last prototype that was looked at for its name, and whether it has one.
    named: Option<(Gc, u32, bool)>,
}

impl Writer {
    /// One that wrote nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes what was written.
    pub fn take(&mut self) -> Vec<u8> {
        self.checked = 0;
        std::mem::take(&mut self.bytes)
    }

    /// The objects that were written, but for the first `from`. They have to stay alive as long
    /// as the writer is used, and [`Self::value`] roots them only for the native function that
    /// calls it.
    pub fn objects(&self, from: usize) -> impl Iterator<Item = Value> + '_ {
        self.known
            .objects
            .iter()
            .skip(from)
            .map(|g| Value::Object(*g))
    }

    /// How many objects were written.
    #[must_use]
    pub const fn count(&self) -> usize {
        self.known.objects.len()
    }

    /// From now on, `buffer` is written as number `id`.
    pub fn give(&mut self, buffer: &Value, id: u32) {
        if let Value::Object(g) = buffer {
            self.given.push((*g, id));
        }
    }

    /// Writes the start of the format.
    pub fn header(&mut self) {
        self.bytes.push(tag::VERSION);
        self.varint(VERSION);
    }

    /// Writes a number of seven bits a byte.
    pub fn varint(&mut self, number: u32) {
        self.varint64(u64::from(number));
    }

    /// The same for a longer one.
    pub fn varint64(&mut self, mut number: u64) {
        while number >= 128 {
            self.bytes.push(low(number) | 128);
            number >>= 7;
        }
        self.bytes.push(low(number));
    }

    /// Writes a number of eight bytes.
    pub fn double(&mut self, number: f64) {
        let number = if number.is_nan() { f64::NAN } else { number };
        self.bytes.extend_from_slice(&number.to_le_bytes());
    }

    /// Writes bytes as they are.
    ///
    /// # Errors
    ///
    /// * There is no room for them.
    pub fn raw(&mut self, rt: &mut Runtime, bytes: &[u8]) -> JsResult<()> {
        self.want(rt, bytes.len())?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    /// Writes the bytes that a view shows, or a buffer has.
    ///
    /// # Errors
    ///
    /// * There is no room for them.
    pub fn bytes_of(&mut self, rt: &mut Runtime, value: &Value) -> JsResult<()> {
        self.want(rt, rt.count_bytes_of(value))?;
        if let Some(bytes) = rt.bytes_of(value) {
            self.bytes.extend_from_slice(&bytes);
        }
        Ok(())
    }

    /// Makes room for `more` bytes. This may collect what has no root.
    fn want(&mut self, rt: &mut Runtime, more: usize) -> JsResult<()> {
        let length = self.bytes.len() + more;
        let grows = if length > self.bytes.capacity() {
            length
        } else {
            0
        };
        let held = self.bytes.capacity() + self.known.held() + self.open + grows;
        if held >= self.checked + STEP {
            rt.reserve_heap(held)?;
            self.checked = held;
        }
        // What is long is rarely followed by as much again.
        if more >= STEP && more > self.bytes.len() {
            self.bytes.reserve_exact(more + 64);
        }
        Ok(())
    }

    fn units(&mut self, units: StrUnits<'_>) {
        match units {
            StrUnits::Latin1(bytes) => {
                self.bytes.push(tag::LATIN1);
                self.count_of(bytes.len());
                self.bytes.extend_from_slice(bytes);
            }
            StrUnits::Utf16(units) => self.wide(units),
        }
    }

    fn wide(&mut self, units: &[u16]) {
        if units.iter().fold(0, |all, unit| all | unit) < 0x100 {
            self.bytes.push(tag::LATIN1);
            self.count_of(units.len());
            self.bytes
                .extend(units.iter().map(|unit| unit.to_le_bytes()[0]));
            return;
        }
        let length = units.len() * 2;
        // The text starts at an even place.
        let digits = (length.ilog2() / 7 + 1) as usize;
        if (self.bytes.len() + 1 + digits) % 2 == 1 {
            self.bytes.push(tag::PADDING);
        }
        self.bytes.push(tag::UTF16);
        self.count_of(length);
        self.bytes
            .extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
    }

    fn count_of(&mut self, count: usize) {
        self.varint(u32::try_from(count).unwrap_or(u32::MAX));
    }

    fn string(&mut self, rt: &mut Runtime, text: JsStr) -> JsResult<()> {
        self.want(rt, 2 * text.len(&rt.heap))?;
        self.units(rt.heap.str_units(text));
        Ok(())
    }

    fn number(&mut self, number: f64) {
        #[allow(clippy::cast_possible_truncation)] // Compared.
        let int = number as i32;
        if f64::from(int).to_bits() == number.to_bits() {
            self.bytes.push(tag::INT);
            self.varint(((int << 1) ^ (int >> 31)).cast_unsigned());
        } else {
            self.bytes.push(tag::DOUBLE);
            self.double(number);
        }
    }

    fn digits(&mut self, big: &BigInt) {
        let limbs = big.magnitude();
        // Words of eight bytes.
        let length = limbs.len().div_ceil(2) * 8;
        self.count_of(length * 2 + usize::from(big.is_negative()));
        let end = self.bytes.len() + length;
        self.bytes
            .extend(limbs.iter().flat_map(|limb| limb.to_le_bytes()));
        self.bytes.resize(end, 0);
    }

    fn key(&mut self, rt: &Runtime, key: PropertyKey) {
        match key {
            PropertyKey::Index(index) => self.number(f64::from(index)),
            PropertyKey::Atom(name) => {
                if let Some(units) = rt.atoms.units(name) {
                    self.wide(units);
                }
            }
        }
    }

    /// Writes a value, with all that is in it. A native function has to call this, and what the
    /// [`Sender`] calls may write to the same writer.
    ///
    /// # Errors
    ///
    /// * A getter throws, something in it cannot be written, or there is no room for it.
    pub fn value(
        &mut self,
        rt: &mut Runtime,
        host: &mut dyn Sender,
        value: &Value,
    ) -> JsResult<()> {
        let held = rt.held_names.len();
        let written = self.all(rt, host, value.clone());
        rt.held_names.truncate(held);
        written
    }

    fn all(&mut self, rt: &mut Runtime, host: &mut dyn Sender, value: Value) -> JsResult<()> {
        // Most messages are only one value.
        let mut open = Vec::new();
        self.any(rt, host, value, &mut open)?;
        while !open.is_empty() {
            self.open = open.capacity() * size_of::<Open>();
            rt.native_tick()?;
            self.want(rt, 0)?;
            let Some(top) = open.last_mut() else { break };
            let next = self.next(rt, top)?;
            if let Some(value) = next {
                self.any(rt, host, value, &mut open)?;
            } else if let Some(Open::Properties { held, .. }) = open.pop() {
                rt.held_names.truncate(held);
            }
        }
        Ok(())
    }

    /// The next value of what is being written, after what goes before it; `None` after its
    /// end.
    fn next(&mut self, rt: &mut Runtime, open: &mut Open) -> JsResult<Option<Value>> {
        match open {
            Open::Properties {
                object,
                shape,
                names,
                count,
                ending,
                ..
            } => {
                for at in names.by_ref() {
                    let (key, slot) = rt.held_names[at];
                    let known = shape.is_some() && rt.heap.obj(*object).shape() == *shape;
                    let slot = known.then_some(slot);
                    if let Some(value) = property(rt, *object, key, slot)? {
                        self.key(rt, key);
                        *count += 1;
                        return Ok(Some(value));
                    }
                }
                let (end, length) = match ending {
                    Ending::Object => (tag::OBJECT_END, None),
                    Ending::Dense(length) => (tag::DENSE_END, Some(*length)),
                    Ending::Sparse(length) => (tag::SPARSE_END, Some(*length)),
                };
                self.bytes.push(end);
                self.varint(*count);
                if let Some(length) = length {
                    self.varint(length);
                }
                Ok(None)
            }
            Open::Elements { object, at, length } => {
                while *at < *length {
                    let index = *at;
                    *at += 1;
                    let key = PropertyKey::Index(index);
                    if let Some(value) = property(rt, *object, key, None)? {
                        return Ok(Some(value));
                    }
                    // One that was read before removed it.
                    self.bytes.push(tag::HOLE);
                }
                // Its elements may have added some.
                let names = hold_names(rt, *object, true)?;
                *open = Open::Properties {
                    object: *object,
                    shape: rt.heap.obj(*object).shape(),
                    held: names.start,
                    names,
                    count: 0,
                    ending: Ending::Dense(*length),
                };
                self.next(rt, open)
            }
            Open::List { values, count, end } => {
                if let Some(at) = values.next() {
                    return Ok(Some(rt.scratch[at].clone()));
                }
                self.bytes.push(*end);
                self.count_of(*count);
                Ok(None)
            }
            Open::Error { cause } => {
                if let Some(cause) = cause.take() {
                    self.bytes.push(tag::ERROR_CAUSE);
                    return Ok(Some(cause));
                }
                self.bytes.push(tag::ERROR_END);
                Ok(None)
            }
        }
    }

    fn any(
        &mut self,
        rt: &mut Runtime,
        host: &mut dyn Sender,
        value: Value,
        open: &mut Vec<Open>,
    ) -> JsResult<()> {
        match &value {
            Value::Undefined | Value::Empty => self.bytes.push(tag::UNDEFINED),
            Value::Null => self.bytes.push(tag::NULL),
            Value::Bool(true) => self.bytes.push(tag::TRUE),
            Value::Bool(false) => self.bytes.push(tag::FALSE),
            Value::Number(number) => self.number(*number),
            Value::String(text) => self.string(rt, *text)?,
            Value::BigInt(big) => {
                self.bytes.push(tag::BIGINT);
                self.digits(big.get(&rt.heap));
            }
            Value::Symbol(_) => return Err(host.refuse(rt, Refused::Value(value))),
            Value::Object(object) => self.object(rt, host, *object, open)?,
        }
        Ok(())
    }

    fn object(
        &mut self,
        rt: &mut Runtime,
        host: &mut dyn Sender,
        object: Gc,
        open: &mut Vec<Open>,
    ) -> JsResult<()> {
        if let Some(known) = self.known.find(object) {
            self.bytes.push(tag::KNOWN);
            self.varint(known);
            return Ok(());
        }
        let value = Value::Object(object);
        let form = form_of(rt, object);
        if matches!(form, Form::View)
            && !self.leaves_views
            && let Some(buffer) = buffer_of(rt, object)
        {
            // What it shows comes before it.
            self.object(rt, host, buffer, open)?;
        }
        // Reading a property of something else may be the end of this.
        rt.scratch.push(value.clone());
        self.known.add(object);
        if matches!(form, Form::View) {
            if self.leaves_views {
                self.bytes.push(tag::HOST);
                return host.write(rt, self, &value);
            }
            self.view(rt, object);
            return Ok(());
        }
        let is_asked = match host.asks() {
            Asks::Nothing => false,
            Asks::Named => {
                matches!(form, Form::Host)
                    || matches!(form, Form::Plain | Form::Error) && self.has_name(rt, object)
            }
            Asks::All => true,
        };
        if is_asked && host.is_own(rt, self, &value)? {
            self.bytes.push(tag::HOST);
            return host.write(rt, self, &value);
        }
        match form {
            Form::Plain | Form::Host => {
                self.bytes.push(tag::OBJECT);
                let names = hold_names(rt, object, false)?;
                open.push(Open::Properties {
                    object,
                    shape: rt.heap.obj(object).shape(),
                    held: names.start,
                    names,
                    count: 0,
                    ending: Ending::Object,
                });
            }
            Form::Array(length) => {
                let is_dense = has_each(rt, object, length);
                self.bytes
                    .push(if is_dense { tag::DENSE } else { tag::SPARSE });
                self.varint(length);
                open.push(if is_dense {
                    Open::Elements {
                        object,
                        at: 0,
                        length,
                    }
                } else {
                    let names = hold_names(rt, object, false)?;
                    Open::Properties {
                        object,
                        shape: rt.heap.obj(object).shape(),
                        held: names.start,
                        names,
                        count: 0,
                        ending: Ending::Sparse(length),
                    }
                });
            }
            Form::Error => self.error(rt, object, open)?,
            Form::Date(time) => {
                self.bytes.push(tag::DATE);
                self.double(time);
            }
            Form::Boxed(value) => self.boxed(rt, &value)?,
            Form::RegExp(source, flags) => self.regexp(rt, source, flags)?,
            Form::Map | Form::Set => {
                let is_map = matches!(form, Form::Map);
                let (start, end) = if is_map {
                    (tag::MAP, tag::MAP_END)
                } else {
                    (tag::SET, tag::SET_END)
                };
                self.bytes.push(start);
                let values = hold_entries(rt, object, is_map)?;
                open.push(Open::List {
                    count: values.len(),
                    values,
                    end,
                });
            }
            Form::Buffer => self.buffer(rt, host, object)?,
            Form::None | Form::View => return Err(host.refuse(rt, Refused::Value(value))),
        }
        Ok(())
    }

    /// Whether a class of `object` has a name of its own to show, but for those of the engine.
    fn has_name(&mut self, rt: &Runtime, object: Gc) -> bool {
        let Some(first) = rt.heap.obj(object).proto else {
            return false;
        };
        let epoch = rt.shapes.epoch();
        if let Some((known, then, has_name)) = self.named
            && known == first
            && then == epoch
        {
            return has_name;
        }
        let mut at = Some(first);
        let mut has_name = false;
        while let Some(holder) = at {
            if holder == rt.intrinsics.object_prototype || holder == rt.intrinsics.error_prototype {
                break;
            }
            let holder = rt.heap.obj(holder);
            if holder
                .get_named(&rt.shapes, symbols::TO_STRING_TAG)
                .is_some()
            {
                has_name = true;
                break;
            }
            at = holder.proto;
        }
        self.named = Some((first, epoch, has_name));
        has_name
    }

    fn regexp(&mut self, rt: &mut Runtime, source: JsStr, flags: JsStr) -> JsResult<()> {
        self.bytes.push(tag::REGEXP);
        let source = crate::builtins::regexp::escape_source(source, &mut rt.heap);
        self.string(rt, source)?;
        let bits = flags.units(&rt.heap).iter().filter_map(|flag| {
            let at = FLAGS.iter().position(|one| u16::from(*one) == *flag)?;
            Some(1 << at)
        });
        let bits = bits.fold(0, |all, bit: u32| all | bit);
        self.varint(bits);
        Ok(())
    }

    fn boxed(&mut self, rt: &mut Runtime, value: &Value) -> JsResult<()> {
        match value {
            Value::Bool(true) => self.bytes.push(tag::BOXED_TRUE),
            Value::Bool(false) => self.bytes.push(tag::BOXED_FALSE),
            Value::Number(number) => {
                self.bytes.push(tag::BOXED_NUMBER);
                self.double(*number);
            }
            Value::BigInt(big) => {
                self.bytes.push(tag::BOXED_BIGINT);
                self.digits(big.get(&rt.heap));
            }
            Value::String(text) => {
                self.bytes.push(tag::BOXED_STRING);
                self.string(rt, *text)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn buffer(&mut self, rt: &mut Runtime, host: &mut dyn Sender, object: Gc) -> JsResult<()> {
        let value = Value::Object(object);
        if let Some((_, id)) = self.given.iter().find(|(one, _)| *one == object) {
            self.bytes.push(tag::GIVEN_BUFFER);
            self.varint(*id);
            return Ok(());
        }
        let Some(data) = rt.buffer(object) else {
            return Ok(());
        };
        if data.shared.is_some() {
            let id = host.share(rt, self, &value)?;
            self.bytes.push(tag::SHARED_BUFFER);
            self.varint(id);
            return Ok(());
        }
        if data.detached {
            const WHY: &str = "An ArrayBuffer is detached and could not be cloned.";
            return Err(host.refuse(rt, Refused::Text(WHY)));
        }
        let (length, most) = (data.len(), data.max_len);
        if let Some(id) = host.give(rt, self, &value)? {
            self.bytes.push(tag::GIVEN_BUFFER);
            self.varint(id);
            return Ok(());
        }
        self.bytes.push(if most.is_some() {
            tag::RESIZABLE
        } else {
            tag::BUFFER
        });
        self.count_of(length);
        if let Some(most) = most {
            self.count_of(most);
        }
        self.bytes_of(rt, &value)
    }

    fn view(&mut self, rt: &Runtime, object: Gc) {
        let (kind, buffer, offset, tracks) = match &rt.heap.obj(object).kind {
            ObjectKind::TypedArray(view) => (
                VIEWS[view.kind.index()],
                view.buffer,
                view.offset,
                view.length.is_none(),
            ),
            ObjectKind::DataView(view) => {
                (DATA_VIEW, view.buffer, view.offset, view.length.is_none())
            }
            _ => return,
        };
        let is_resizable = rt.buffer(buffer).is_some_and(|b| b.max_len.is_some());
        self.bytes.push(tag::VIEW);
        self.bytes.push(kind);
        self.count_of(offset);
        let mut flags = 0;
        if tracks {
            flags |= TRACKS_LENGTH;
            self.varint(0);
        } else {
            self.count_of(rt.count_bytes_of(&Value::Object(object)));
        }
        if is_resizable {
            flags |= IS_RESIZABLE;
        }
        self.varint(flags);
    }

    fn error(&mut self, rt: &mut Runtime, object: Gc, open: &mut Vec<Open>) -> JsResult<()> {
        self.bytes.push(tag::ERROR);
        if let Value::String(name) = rt.get(object, names::NAME.into())? {
            let class = match rt.heap.to_rust_string(name).as_str() {
                "EvalError" => b"E",
                "RangeError" => b"R",
                "ReferenceError" => b"F",
                "SyntaxError" => b"S",
                "TypeError" => b"T",
                "URIError" => b"U",
                _ => &[][..],
            };
            self.bytes.extend_from_slice(class);
        }
        if let Some(message) = own_value(rt, object, names::MESSAGE)? {
            self.bytes.push(tag::ERROR_MESSAGE);
            let message = match &message {
                // As `String` does it.
                Value::Symbol(symbol) => crate::builtins::symbol::descriptive_string(rt, *symbol),
                _ => rt.to_string(&message)?,
            };
            self.string(rt, message)?;
        }
        let stack = rt.key("stack");
        let stack = rt.get(object, stack)?;
        let cause = own_value(rt, object, names::CAUSE)?;
        if let Value::String(stack) = stack {
            self.bytes.push(tag::ERROR_STACK);
            self.string(rt, stack)?;
        }
        rt.scratch.extend(cause.clone());
        open.push(Open::Error { cause });
        Ok(())
    }
}

#[allow(clippy::cast_possible_truncation)] // What is meant.
const fn low(number: u64) -> u8 {
    number as u8
}

fn form_of(rt: &Runtime, object: Gc) -> Form {
    match &rt.heap.obj(object).kind {
        ObjectKind::Ordinary | ObjectKind::Guarded(_) | ObjectKind::Context(_) => Form::Plain,
        ObjectKind::Host { .. } => Form::Host,
        ObjectKind::Array { length, .. } => Form::Array(*length),
        ObjectKind::Error(_) => Form::Error,
        ObjectKind::Date(time) => Form::Date(*time),
        ObjectKind::Boolean(value) => Form::Boxed(Value::Bool(*value)),
        ObjectKind::Number(value) => Form::Boxed(Value::Number(*value)),
        ObjectKind::String(value) => Form::Boxed(Value::String(*value)),
        ObjectKind::BigInt(value) => Form::Boxed(Value::BigInt(*value)),
        ObjectKind::RegExp(regexp) => Form::RegExp(regexp.source, regexp.flags),
        ObjectKind::Map(_) => Form::Map,
        ObjectKind::Set(_) => Form::Set,
        ObjectKind::ArrayBuffer(_) => Form::Buffer,
        ObjectKind::TypedArray(_) | ObjectKind::DataView(_) => Form::View,
        _ => Form::None,
    }
}

fn buffer_of(rt: &Runtime, view: Gc) -> Option<Gc> {
    match &rt.heap.obj(view).kind {
        ObjectKind::TypedArray(view) => Some(view.buffer),
        ObjectKind::DataView(view) => Some(view.buffer),
        _ => None,
    }
}

/// The value of an own property, from its `slot` if the object still has the same shape; `None`
/// if it is there no longer.
fn property(
    rt: &mut Runtime,
    object: Gc,
    key: PropertyKey,
    slot: Option<u32>,
) -> JsResult<Option<Value>> {
    let o = rt.heap.obj(object);
    let data = match key {
        PropertyKey::Index(index)
            if matches!(o.kind, ObjectKind::Array { .. } | ObjectKind::Ordinary) =>
        {
            o.get_element(index).map(|property| property.slot)
        }
        _ => slot.and_then(|slot| o.slot_at(slot)),
    };
    if let Some(Slot::Data(value)) = data {
        return Ok(Some(value.get()));
    }
    if rt.get_own_property(object, key)?.is_none() {
        return Ok(None);
    }
    let value = rt.get(object, key)?;
    // A getter's result has no other root.
    if value.as_cell().is_some() {
        rt.scratch.push(value.clone());
    }
    Ok(Some(value))
}

/// The value of an own property that no getter gives.
fn own_value(rt: &mut Runtime, object: Gc, name: crate::value::Atom) -> JsResult<Option<Value>> {
    let own = rt.get_own_property(object, name.into())?;
    Ok(own.and_then(|own| own.value))
}

/// Puts what a `Map` or a `Set` has at the end of `Runtime::scratch`.
fn hold_entries(rt: &mut Runtime, object: Gc, is_map: bool) -> JsResult<Range<usize>> {
    let start = rt.scratch.len();
    if let ObjectKind::Map(data) | ObjectKind::Set(data) = &rt.heap.obj(object).kind {
        rt.check_heap_room(2 * data.live * size_of::<Value>())?;
        for (key, value) in data.entries.iter().flatten() {
            rt.scratch.push(key.clone());
            if is_map {
                rt.scratch.push(value.clone());
            }
        }
    }
    Ok(start..rt.scratch.len())
}

/// Whether an array of `length` has each of its elements, and all are as those of a literal.
fn has_each(rt: &Runtime, object: Gc, length: u32) -> bool {
    let o = rt.heap.obj(object);
    if !o.extensible() {
        return false;
    }
    if o.dense().is_some_and(crate::heap::DenseVec::is_packed) {
        return o.element_slots() == length as usize;
    }
    (0..length).all(|index| {
        let one = o.get_element(index);
        one.is_some_and(|one| one.attrs == WEC && matches!(one.slot, Slot::Data(_)))
    })
}

/// Puts the names of the properties that `object` shows at the end of `Runtime::held_names`,
/// where they stay interned; perhaps without the indexes.
fn hold_names(rt: &mut Runtime, object: Gc, skips_indexes: bool) -> JsResult<Range<usize>> {
    let start = rt.held_names.len();
    let o = rt.heap.obj(object);
    if let Some(shape) = o.shape()
        && !matches!(o.kind, ObjectKind::Context(_))
        && object != rt.intrinsics.global
    {
        if !skips_indexes && !o.has_no_elements() {
            for index in o.element_keys() {
                let one = o.get_element(index);
                if one.is_some_and(|one| one.attrs & ENUMERABLE != 0) {
                    rt.held_names.push((PropertyKey::Index(index), u32::MAX));
                }
            }
        }
        if shape != ROOT {
            for (slot, (name, attrs)) in (0..).zip(rt.shapes.keys(shape)) {
                if attrs & ENUMERABLE != 0 && !rt.atoms.is_symbol(name) {
                    rt.held_names.push((PropertyKey::Atom(name), slot));
                }
            }
        }
    } else {
        for key in rt.own_property_keys(object)? {
            if skips_indexes && matches!(key, PropertyKey::Index(_)) || rt.key_is_symbol(key) {
                continue;
            }
            let own = rt.get_own_property(object, key)?;
            if own.is_some_and(|own| own.enumerable == Some(true)) {
                rt.held_names.push((key, u32::MAX));
            }
        }
    }
    Ok(start..rt.held_names.len())
}
