//! Copies of values: for `structuredClone`, for messages to other threads, and for the classes of
//! Node's `v8` that write values down.
//!
//! The engine writes and reads them ([`bmux_js::wire`]). What it asks for objects of ours is
//! known to functions of the scripts.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use bmux_js::host::Rooted;
use bmux_js::object::TaKind;
use bmux_js::shared::SharedBytes;
use bmux_js::wire::{Asks, Reader, Receiver, Refused, Sender, View, Writer};
use bmux_js::{JsResult, Runtime, Throw, Value};

use crate::builtins::files::{Define, flag, given, number_of};
use crate::host::State;
use crate::machine::threads::{Buffer, Parcel};

/// From so many bytes on, a buffer goes beside what is written, and is copied only once.
const APART: usize = 256;

/// What is written of a port instead of a value: that it is one, and which.
const PORT: u32 = 0;

fn error_of(result: JsResult<Value>) -> Throw {
    result.map_or_else(|throw| throw, Throw::Value)
}

fn refused(rt: &mut Runtime, refuse: &Value, this: &Value, why: Refused) -> Throw {
    let args = match why {
        Refused::Value(value) => [value, Value::Bool(false)],
        Refused::Text(text) => [rt.string_value(text), Value::Bool(true)],
    };
    error_of(rt.call(refuse, this, &args))
}

fn damaged(rt: &mut Runtime) -> Throw {
    Throw::Value(rt.new_error("Error", "Unable to deserialize cloned data."))
}

/// Buffers and shared memory that go beside what is written.
#[derive(Default)]
struct Beside {
    /// How many buffers move, whose numbers come first.
    moved: usize,
    /// None goes beside: each who hears gets the same bytes.
    is_for_many: bool,
    buffers: Vec<Buffer>,
    shared: Vec<Arc<SharedBytes>>,
    /// Whose memory `shared` is.
    known: Vec<Value>,
}

impl Beside {
    fn give(&mut self, rt: &mut Runtime, value: &Value) -> JsResult<Option<u32>> {
        let length = rt.count_bytes_of(value);
        if self.is_for_many || length < APART {
            return Ok(None);
        }
        rt.want_room(length)?;
        let (Some(bytes), max) = (rt.view_bytes(value), rt.most_of_buffer(value)) else {
            return Ok(None);
        };
        self.buffers.push(Buffer { bytes, max });
        let id = self.moved + self.buffers.len() - 1;
        Ok(u32::try_from(id).ok())
    }

    fn share(&mut self, rt: &Runtime, value: &Value) -> Option<u32> {
        let at = self.known.iter().position(|one| rt.same_value(one, value));
        let at = if let Some(at) = at {
            at
        } else {
            self.shared.push(rt.shared_bytes_of(value)?);
            self.known.push(value.clone());
            self.known.len() - 1
        };
        u32::try_from(at).ok()
    }
}

/// Buffers and memory that arrive, which become objects when a value has them.
struct Arriving {
    buffers: Vec<Option<Buffer>>,
    made: Vec<Option<Value>>,
    shared: Vec<Arc<SharedBytes>>,
}

impl Arriving {
    fn new(buffers: Vec<Buffer>, shared: Vec<Arc<SharedBytes>>) -> Self {
        Self {
            made: vec![None; buffers.len()],
            buffers: buffers.into_iter().map(Some).collect(),
            shared,
        }
    }

    fn buffer(&mut self, rt: &mut Runtime, id: u32) -> JsResult<Option<Value>> {
        let id = id as usize;
        if let Some(Buffer { bytes, max }) = self.buffers.get_mut(id).and_then(Option::take) {
            self.made[id] = Some(rt.new_array_buffer_of(bytes, max)?);
        }
        Ok(self.made.get(id).cloned().flatten())
    }

    fn shared(&self, rt: &mut Runtime, id: u32) -> JsResult<Option<Value>> {
        let shared = self.shared.get(id as usize).cloned();
        shared
            .map(|shared| rt.new_shared_array_buffer(shared))
            .transpose()
    }
}

// ----- structuredClone -----

/// Copies a value in the same thread. Of an object of ours, `own` gives a copy.
struct Copying<'a> {
    own: &'a Value,
    refuse: &'a Value,
    beside: Beside,
    copies: Vec<Value>,
}

impl Sender for Copying<'_> {
    fn asks(&self) -> Asks {
        Asks::Named
    }

    fn is_own(&mut self, rt: &mut Runtime, _: &mut Writer, value: &Value) -> JsResult<bool> {
        let copy = rt.call(self.own, &Value::Undefined, std::slice::from_ref(value))?;
        let is_own = !matches!(copy, Value::Undefined);
        if is_own {
            self.copies.push(copy);
        }
        Ok(is_own)
    }

    fn write(&mut self, _: &mut Runtime, writer: &mut Writer, _: &Value) -> JsResult<()> {
        writer.varint(u32::try_from(self.copies.len() - 1).unwrap_or(u32::MAX));
        Ok(())
    }

    fn give(&mut self, rt: &mut Runtime, _: &Writer, value: &Value) -> JsResult<Option<u32>> {
        self.beside.give(rt, value)
    }

    fn share(&mut self, rt: &mut Runtime, _: &mut Writer, value: &Value) -> JsResult<u32> {
        let id = self.beside.share(rt, value);
        id.ok_or_else(|| self.refuse(rt, Refused::Value(value.clone())))
    }

    fn refuse(&mut self, rt: &mut Runtime, why: Refused) -> Throw {
        refused(rt, self.refuse, &Value::Undefined, why)
    }
}

struct Copied {
    copies: Vec<Value>,
    arriving: Arriving,
}

impl Receiver for Copied {
    fn read(&mut self, rt: &mut Runtime, reader: &mut Reader) -> JsResult<Value> {
        let id = reader.varint().unwrap_or(u32::MAX);
        let copy = self.copies.get(id as usize).cloned();
        copy.ok_or_else(|| damaged(rt))
    }

    fn given(&mut self, rt: &mut Runtime, id: u32) -> JsResult<Option<Value>> {
        self.arriving.buffer(rt, id)
    }

    fn shared(&mut self, rt: &mut Runtime, _: &mut Reader, id: u32) -> JsResult<Option<Value>> {
        self.arriving.shared(rt, id)
    }
}

/// `(value, own, refuse, ...buffers)`: a copy of `value`; of an object of ours `own(object)` gives
/// one. `refuse(what, isText)` makes the error for what cannot be copied. With `buffers`, which
/// move if nothing failed, a list of the copy and of what became of them.
pub fn copy(rt: &mut Runtime, args: &[Value]) -> JsResult<Value> {
    let (value, own, refuse) = (given(args, 0), given(args, 1), given(args, 2));
    let moved = args.get(3..).unwrap_or_default();
    match &value {
        // These are their own copies.
        Value::Object(_) | Value::Symbol(_) => {}
        _ if moved.is_empty() => return Ok(value),
        _ => {}
    }
    let mut writer = Writer::new();
    for (id, buffer) in (0..).zip(moved) {
        writer.give(buffer, id);
    }
    let mut copying = Copying {
        own: &own,
        refuse: &refuse,
        beside: Beside {
            moved: moved.len(),
            ..Beside::default()
        },
        copies: Vec::new(),
    };
    writer.value(rt, &mut copying, &value)?;
    let Copying { beside, copies, .. } = copying;
    let mut buffers = take_buffers(rt, moved);
    buffers.extend(beside.buffers);
    let mut copied = Copied {
        copies,
        arriving: Arriving::new(buffers, beside.shared),
    };
    let mut reader = Reader::of(writer.take());
    let copy = reader.value(rt, &mut copied)?;
    if moved.is_empty() {
        return Ok(copy);
    }
    let mut all = vec![copy];
    for id in (0..).take(moved.len()) {
        all.push(copied.arriving.buffer(rt, id)?.unwrap_or_default());
    }
    Ok(Value::Object(rt.new_array(all)))
}

fn take_buffers(rt: &mut Runtime, moved: &[Value]) -> Vec<Buffer> {
    let take = |buffer| {
        let (bytes, max) = rt.take_array_buffer(buffer).unwrap_or_default();
        Buffer { bytes, max }
    };
    moved.iter().map(take).collect()
}

// ----- Messages to other threads -----

/// The functions of `internal/crossing` for what the engine does not know.
#[derive(Clone)]
pub struct Crossing {
    /// `(object, ports)`: nothing if it is none of ours, the number of a port in `ports`, or what
    /// `make` makes another of.
    own: Rooted,
    /// `(what, isText)`: the error for what cannot cross.
    refuse: Rooted,
    /// `(parts)`: the object of ours.
    make: Rooted,
}

struct Leaving<'a> {
    crossing: &'a Crossing,
    ports: &'a Value,
    asks: Asks,
    beside: Beside,
    /// What there is to write of the object that was asked for last.
    parts: Value,
}

impl Sender for Leaving<'_> {
    fn asks(&self) -> Asks {
        self.asks
    }

    fn is_own(&mut self, rt: &mut Runtime, _: &mut Writer, value: &Value) -> JsResult<bool> {
        let args = [value.clone(), self.ports.clone()];
        self.parts = rt.call(&self.crossing.own.value(), &Value::Undefined, &args)?;
        Ok(!matches!(self.parts, Value::Undefined))
    }

    fn write(&mut self, rt: &mut Runtime, writer: &mut Writer, _: &Value) -> JsResult<()> {
        let parts = std::mem::take(&mut self.parts);
        if matches!(parts, Value::Number(_)) {
            writer.varint(PORT);
            writer.varint(rt.to_int32(&parts)?.cast_unsigned());
            return Ok(());
        }
        writer.varint(PORT + 1);
        writer.value(rt, self, &parts)
    }

    fn give(&mut self, rt: &mut Runtime, _: &Writer, value: &Value) -> JsResult<Option<u32>> {
        self.beside.give(rt, value)
    }

    fn share(&mut self, rt: &mut Runtime, _: &mut Writer, value: &Value) -> JsResult<u32> {
        let id = self.beside.share(rt, value);
        id.ok_or_else(|| self.refuse(rt, Refused::Value(value.clone())))
    }

    fn refuse(&mut self, rt: &mut Runtime, why: Refused) -> Throw {
        refused(rt, &self.crossing.refuse.value(), &Value::Undefined, why)
    }
}

struct Entering<'a> {
    crossing: &'a Crossing,
    ports: &'a [Value],
    arriving: Arriving,
}

impl Receiver for Entering<'_> {
    fn read(&mut self, rt: &mut Runtime, reader: &mut Reader) -> JsResult<Value> {
        if reader.varint() == Some(PORT) {
            let port = reader.varint().and_then(|id| self.ports.get(id as usize));
            return port.cloned().ok_or_else(|| damaged(rt));
        }
        let parts = reader.value(rt, self)?;
        rt.call(&self.crossing.make.value(), &Value::Undefined, &[parts])
    }

    fn given(&mut self, rt: &mut Runtime, id: u32) -> JsResult<Option<Value>> {
        self.arriving.buffer(rt, id)
    }

    fn shared(&mut self, rt: &mut Runtime, _: &mut Reader, id: u32) -> JsResult<Option<Value>> {
        self.arriving.shared(rt, id)
    }
}

impl Crossing {
    /// `(own, refuse, make)`
    pub fn new(rt: &Runtime, args: &[Value]) -> Self {
        let roots = rt.root_table();
        let [own, refuse, make] = [0, 1, 2].map(|at| roots.root(given(args, at)));
        Self { own, refuse, make }
    }

    /// Writes a value down for another thread, or for many. `moved` are the buffers that
    /// [`take_moved`] takes then, and `ports` a list of the ports that move. With `asks_all`, each
    /// object is asked for.
    pub fn pack(
        &self,
        rt: &mut Runtime,
        value: &Value,
        moved: &[Value],
        ports: &Value,
        (asks_all, is_for_many): (bool, bool),
    ) -> JsResult<Parcel> {
        let mut writer = Writer::new();
        for (id, buffer) in (0..).zip(moved) {
            writer.give(buffer, id);
        }
        let mut leaving = Leaving {
            crossing: self,
            ports,
            asks: if asks_all { Asks::All } else { Asks::Named },
            beside: Beside {
                moved: moved.len(),
                is_for_many,
                ..Beside::default()
            },
            parts: Value::Undefined,
        };
        writer.value(rt, &mut leaving, value)?;
        Ok(Parcel {
            bytes: writer.take(),
            buffers: leaving.beside.buffers,
            shared: leaving.beside.shared,
            ports: Vec::new(),
        })
    }

    /// The value of a parcel, whose ports are `ports`.
    pub fn open(&self, rt: &mut Runtime, parcel: Parcel, ports: &[Value]) -> JsResult<Value> {
        let mut entering = Entering {
            crossing: self,
            ports,
            arriving: Arriving::new(parcel.buffers, parcel.shared),
        };
        Reader::of(parcel.bytes).value(rt, &mut entering)
    }
}

/// Takes the memory of the buffers that move with a parcel.
pub fn take_moved(rt: &mut Runtime, parcel: &mut Parcel, moved: &[Value]) {
    let copied = std::mem::replace(&mut parcel.buffers, take_buffers(rt, moved));
    parcel.buffers.extend(copied);
}

// ----- The classes of `v8` -----

/// The numbers of the kinds of views, as Node counts them.
const KINDS: [View; 14] = [
    View::Array(TaKind::Int8),
    View::Array(TaKind::Uint8),
    View::Array(TaKind::Uint8Clamped),
    View::Array(TaKind::Int16),
    View::Array(TaKind::Uint16),
    View::Array(TaKind::Int32),
    View::Array(TaKind::Uint32),
    View::Array(TaKind::Float32),
    View::Array(TaKind::Float64),
    View::Data,
    // That of a `Buffer`.
    View::Array(TaKind::Uint8),
    View::Array(TaKind::BigInt64),
    View::Array(TaKind::BigUint64),
    View::Array(TaKind::Float16),
];
const BUFFER: usize = 10;

/// What a method is asked for, by its number.
#[derive(Clone, Copy)]
enum Ask {
    Write = 0,
    Share = 1,
    Refuse = 2,
    RefuseText = 3,
    Read = 4,
    Shared = 5,
}

/// A writer or a reader of a script, and what keeps the objects that it knows.
#[derive(Default)]
struct Shared<T> {
    own: RefCell<T>,
    kept: RefCell<Vec<Rooted>>,
}

impl<T> Shared<T> {
    fn keep(&self, rt: &mut Runtime, objects: Vec<Value>) {
        if !objects.is_empty() {
            let list = Value::Object(rt.new_array(objects));
            self.kept.borrow_mut().push(rt.root_table().root(list));
        }
    }
}

/// Asks the methods of the script's object `me`, which may write or read meanwhile.
struct Asking<'a, T> {
    ask: &'a Value,
    me: &'a Value,
    shared: &'a Shared<T>,
}

impl<T: Default> Asking<'_, T> {
    fn ask(&self, rt: &mut Runtime, own: &mut T, what: Ask, value: Value) -> JsResult<Value> {
        self.shared.own.replace(std::mem::take(own));
        let result = self.just_ask(rt, what, value);
        *own = self.shared.own.take();
        result
    }

    fn just_ask(&self, rt: &mut Runtime, what: Ask, value: Value) -> JsResult<Value> {
        let args = [self.me.clone(), Value::from(what as u32), value];
        rt.call(self.ask, &Value::Undefined, &args)
    }
}

impl Sender for Asking<'_, Writer> {
    fn write(&mut self, rt: &mut Runtime, writer: &mut Writer, value: &Value) -> JsResult<()> {
        self.ask(rt, writer, Ask::Write, value.clone()).map(drop)
    }

    fn share(&mut self, rt: &mut Runtime, writer: &mut Writer, value: &Value) -> JsResult<u32> {
        let id = self.ask(rt, writer, Ask::Share, value.clone())?;
        Ok(rt.to_int32(&id)?.cast_unsigned())
    }

    fn refuse(&mut self, rt: &mut Runtime, why: Refused) -> Throw {
        error_of(match why {
            Refused::Value(value) => self.just_ask(rt, Ask::Refuse, value),
            Refused::Text(text) => {
                let text = rt.string_value(text);
                self.just_ask(rt, Ask::RefuseText, text)
            }
        })
    }
}

/// The bytes that a reader reads: those of a buffer, which has none while it reads.
struct Reading<'a> {
    asking: Asking<'a, Reader>,
    /// What the script gave of buffers, by number.
    given: &'a [(u32, Rooted)],
    source: &'a Value,
}

/// Gives a reader the bytes of `source` while it does something.
fn lending<T>(
    rt: &mut Runtime,
    reader: &mut Reader,
    source: &Value,
    act: impl FnOnce(&mut Runtime, &mut Reader) -> T,
) -> T {
    reader.lend(rt.lend_bytes(source).unwrap_or_default());
    let result = act(rt, reader);
    rt.return_bytes(source, reader.give_back());
    result
}

/// The other way: the source has its bytes meanwhile.
fn returning<T>(
    rt: &mut Runtime,
    reader: &mut Reader,
    source: &Value,
    act: impl FnOnce(&mut Runtime, &mut Reader) -> T,
) -> T {
    rt.return_bytes(source, reader.give_back());
    let result = act(rt, reader);
    reader.lend(rt.lend_bytes(source).unwrap_or_default());
    result
}

impl Receiver for Reading<'_> {
    fn read(&mut self, rt: &mut Runtime, reader: &mut Reader) -> JsResult<Value> {
        returning(rt, reader, self.source, |rt, reader| {
            self.asking.ask(rt, reader, Ask::Read, Value::Undefined)
        })
    }

    fn given(&mut self, _: &mut Runtime, id: u32) -> JsResult<Option<Value>> {
        let given = self.given.iter().rfind(|(one, _)| *one == id);
        Ok(given.map(|(_, buffer)| buffer.value()))
    }

    fn shared(
        &mut self,
        rt: &mut Runtime,
        reader: &mut Reader,
        id: u32,
    ) -> JsResult<Option<Value>> {
        let shared = returning(rt, reader, self.source, |rt, reader| {
            self.asking.ask(rt, reader, Ask::Shared, Value::from(id))
        })?;
        Ok(Some(shared).filter(|shared| matches!(shared, Value::Object(_))))
    }
}

/// Writes views as Node's `DefaultSerializer`: their kind, length and bytes.
struct Plain<'a> {
    asking: Asking<'a, Writer>,
    buffer: &'a Value,
}

impl Sender for Plain<'_> {
    fn write(&mut self, rt: &mut Runtime, writer: &mut Writer, value: &Value) -> JsResult<()> {
        if rt.was_moved(value) {
            const WHY: [&str; 2] = [
                "Cannot perform Construct on a detached ArrayBuffer",
                "Cannot perform get DataView.prototype.byteLength on a detached ArrayBuffer",
            ];
            let is_data = rt.view_kind(value) == Some(View::Data);
            let why = WHY[usize::from(is_data)];
            return Err(Throw::Value(rt.new_error("TypeError", why)));
        }
        let kind = if rt.inherits_from(value, self.buffer) {
            BUFFER
        } else {
            let kind = rt.view_kind(value);
            let at = KINDS.iter().position(|one| Some(*one) == kind);
            at.unwrap_or(BUFFER)
        };
        writer.varint(u32::try_from(kind).unwrap_or(0));
        writer.varint(u32::try_from(rt.count_bytes_of(value)).unwrap_or(u32::MAX));
        writer.bytes_of(rt, value)
    }

    fn refuse(&mut self, rt: &mut Runtime, why: Refused) -> Throw {
        self.asking.refuse(rt, why)
    }
}

/// Reads them: as in Node, they show the memory of what is read, if they can.
struct PlainReading<'a> {
    buffer: &'a Value,
    source: &'a Value,
}

impl Receiver for PlainReading<'_> {
    fn read(&mut self, rt: &mut Runtime, reader: &mut Reader) -> JsResult<Value> {
        let failed = |rt: &mut Runtime, what: &str| {
            Throw::Value(rt.new_error("Error", &format!("{what}() failed")))
        };
        let Some((kind, length)) = reader.varint().zip(reader.varint()) else {
            return Err(failed(rt, "ReadUint32"));
        };
        let (kind, length) = (kind as usize, length as usize);
        let Some(at) = reader.skip(length) else {
            return Err(failed(rt, "ReadRawBytes"));
        };
        let Some(view) = KINDS.get(kind).copied() else {
            return Err(damaged(rt));
        };
        let elements = length / view.size();
        let proto = (kind == BUFFER).then_some(self.buffer);
        let made = returning(rt, reader, self.source, |rt, _| {
            if at % view.size() == 0 {
                return Ok(rt.new_view(view, self.source, (at, Some(elements)), proto));
            }
            rt.want_room(length)?;
            let part = at..at + elements * view.size();
            let bytes = rt
                .part_of(self.source, part)
                .unwrap_or_default()
                .into_owned();
            let copy = rt.new_array_buffer_of(bytes, None)?;
            Ok(rt.new_view(view, &copy, (0, Some(elements)), proto))
        })?;
        made.ok_or_else(|| damaged(rt))
    }
}

/// The buffer of a view with the part of it that it shows; a copy if threads share it.
fn source_of(rt: &mut Runtime, view: &Value) -> JsResult<(Value, std::ops::Range<usize>)> {
    let Some((buffer, part)) = rt.buffer_of_view(view) else {
        let empty = rt.new_array_buffer_of(Vec::new(), None)?;
        return Ok((empty, 0..0));
    };
    if rt.shared_bytes_of(&buffer).is_none() {
        return Ok((buffer, part));
    }
    let bytes = rt.view_bytes(view).unwrap_or_default();
    let length = bytes.len();
    Ok((rt.new_array_buffer_of(bytes, None)?, 0..length))
}

type Writing = Shared<Writer>;

/// What a script reads, and with it.
#[derive(Default)]
struct Script {
    reader: Shared<Reader>,
    source: RefCell<Option<Rooted>>,
    /// Where what is read starts in the source.
    start: usize,
    given: RefCell<Vec<(u32, Rooted)>>,
}

fn define_writer(define: &mut Define<'_>, ask: &Rooted) {
    fn writing(rt: &Runtime, state: &State, args: &[Value]) -> Rc<Writing> {
        let kept = state.held.get(rt, args.first());
        kept.unwrap_or_default()
    }
    define.now("writer", |rt, state, _| {
        Ok(state.held.add(rt, Rc::new(Writing::default())))
    });
    // `(writer, me, value)`
    let ask = ask.clone();
    define.now("writeValue", move |rt, state, args| {
        let shared = writing(rt, state, args);
        let mut writer = shared.own.take();
        let known = writer.count();
        let mut asking = Asking {
            ask: &ask.value(),
            me: &given(args, 1),
            shared: &shared,
        };
        let written = writer.value(rt, &mut asking, &given(args, 2));
        // Those of a call within this one are kept twice, which is no harm.
        let objects = writer.objects(known).collect();
        shared.own.replace(writer);
        shared.keep(rt, objects);
        written.map(|()| Value::Bool(true))
    });
    define.now("writeHeader", |rt, state, args| {
        writing(rt, state, args).own.borrow_mut().header();
        Ok(Value::Undefined)
    });
    // `(writer, number)`
    define.now("writeUint32", |rt, state, args| {
        let number = rt.to_int32(&given(args, 1))?.cast_unsigned();
        writing(rt, state, args).own.borrow_mut().varint(number);
        Ok(Value::Undefined)
    });
    // `(writer, high, low)`
    define.now("writeUint64", |rt, state, args| {
        let high = rt.to_int32(&given(args, 1))?.cast_unsigned();
        let low = rt.to_int32(&given(args, 2))?.cast_unsigned();
        let number = u64::from(high) << 32 | u64::from(low);
        writing(rt, state, args).own.borrow_mut().varint64(number);
        Ok(Value::Undefined)
    });
    // `(writer, number)`
    define.now("writeDouble", |rt, state, args| {
        let number = rt.to_number(&given(args, 1))?;
        writing(rt, state, args).own.borrow_mut().double(number);
        Ok(Value::Undefined)
    });
    // `(writer, view)`
    define.now("writeRawBytes", |rt, state, args| {
        let writing = writing(rt, state, args);
        writing.own.borrow_mut().bytes_of(rt, &given(args, 1))?;
        Ok(Value::Undefined)
    });
    // `(writer, number, buffer)`
    define.now("writeAs", |rt, state, args| {
        let number = rt.to_int32(&given(args, 1))?.cast_unsigned();
        let (writing, buffer) = (writing(rt, state, args), given(args, 2));
        writing.own.borrow_mut().give(&buffer, number);
        writing.keep(rt, vec![buffer]);
        Ok(Value::Undefined)
    });
    // `(writer, whether)`
    define.now("leaveViews", |rt, state, args| {
        writing(rt, state, args).own.borrow_mut().leaves_views = flag(args, 1);
        Ok(Value::Undefined)
    });
}

fn define_reader(define: &mut Define<'_>, ask: &Rooted) {
    fn script(rt: &Runtime, state: &State, args: &[Value]) -> Rc<Script> {
        let kept = state.held.get(rt, args.first());
        kept.unwrap_or_default()
    }
    /// Has the reader of the first argument do something with its bytes.
    fn with<T>(
        rt: &mut Runtime,
        state: &State,
        args: &[Value],
        act: impl FnOnce(&mut Reader) -> T,
    ) -> T {
        let script = script(rt, state, args);
        let source = script.source.borrow().as_ref().map(Rooted::value);
        let source = source.unwrap_or_default();
        let mut reader = script.reader.own.borrow_mut();
        lending(rt, &mut reader, &source, |_, reader| act(reader))
    }
    // `(view)`
    define.now("reader", |rt, state, args| {
        let (source, part) = source_of(rt, &given(args, 0))?;
        let script = Script {
            source: RefCell::new(Some(rt.root_table().root(source))),
            start: part.start,
            ..Script::default()
        };
        script.reader.own.replace(Reader::new(part));
        Ok(state.held.add(rt, Rc::new(script)))
    });
    // `(reader, me)`
    let ask = ask.clone();
    define.now("readValue", move |rt, state, args| {
        let script = script(rt, state, args);
        let source = script.source.borrow().as_ref().map(Rooted::value);
        let source = source.unwrap_or_default();
        let mut reader = script.reader.own.take();
        let known = reader.count();
        let given_buffers = script.given.borrow().clone();
        let mut reading = Reading {
            asking: Asking {
                ask: &ask.value(),
                me: &given(args, 1),
                shared: &script.reader,
            },
            given: &given_buffers,
            source: &source,
        };
        let read = lending(rt, &mut reader, &source, |rt, reader| {
            reader.value(rt, &mut reading)
        });
        let objects = reader.objects(known).collect();
        script.reader.own.replace(reader);
        script.reader.keep(rt, objects);
        read
    });
    define.now("readHeader", |rt, state, args| {
        Ok(Value::Bool(with(rt, state, args, Reader::header)))
    });
    define.now("version", |rt, state, args| {
        let version = with(rt, state, args, |reader| reader.version());
        Ok(Value::from(version))
    });
    // The next give nothing if there is not as much.
    define.now("readUint32", |rt, state, args| {
        let number = with(rt, state, args, Reader::varint);
        Ok(number.map_or(Value::Undefined, Value::from))
    });
    // `[high, low]`
    define.now("readUint64", |rt, state, args| {
        let Some(number) = with(rt, state, args, Reader::varint64) else {
            return Ok(Value::Undefined);
        };
        let parts = vec![number_of(number >> 32), number_of(number & 0xffff_ffff)];
        Ok(Value::Object(rt.new_array(parts)))
    });
    define.now("readDouble", |rt, state, args| {
        let number = with(rt, state, args, Reader::double);
        Ok(number.map_or(Value::Undefined, Value::Number))
    });
    // `(reader, length)`: where the bytes are, from the start of what is read.
    define.now("skip", |rt, state, args| {
        let length = match args.get(1) {
            Some(Value::Number(length)) if *length >= 0.0 => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Saturates.
                let length = *length as usize;
                length
            }
            _ => 0,
        };
        let at = with(rt, state, args, |reader| reader.skip(length));
        let start = script(rt, state, args).start;
        Ok(at.map_or(Value::Undefined, |at| number_of((at - start) as u64)))
    });
    // `(reader, number, buffer)`
    define.now("readAs", |rt, state, args| {
        let number = rt.to_int32(&given(args, 1))?.cast_unsigned();
        let buffer = rt.root_table().root(given(args, 2));
        let script = script(rt, state, args);
        script.given.borrow_mut().push((number, buffer));
        Ok(Value::Undefined)
    });
}

/// `(Buffer.prototype, ask, what fails)`: the functions of `internal/wire`. `ask(me, number,
/// value)` asks a method of `me`, one of [`Ask`].
pub fn functions(rt: &mut Runtime, state: &Rc<State>, args: &[Value]) -> Value {
    let roots = rt.root_table();
    let [buffer, ask, serializer] = [0, 1, 2].map(|at| roots.root(given(args, at)));
    Define::object(rt, state, |define| {
        define_writer(define, &ask);
        define_reader(define, &ask);
        // `(writer)`: takes what was written.
        let proto = buffer.clone();
        define.now("release", move |rt, state, args| {
            let writing = state.held.get::<Writing>(rt, args.first());
            let bytes = writing.map(|writing| writing.own.borrow_mut().take());
            rt.new_uint8_array_of_with(&proto.value(), bytes.unwrap_or_default())
        });
        let proto = buffer.clone();
        define.now("serialize", move |rt, _, args| {
            let mut writer = Writer::new();
            writer.leaves_views = true;
            writer.header();
            let mut plain = Plain {
                asking: Asking {
                    ask: &ask.value(),
                    me: &serializer.value(),
                    shared: &Writing::default(),
                },
                buffer: &proto.value(),
            };
            writer.value(rt, &mut plain, &given(args, 0))?;
            rt.new_uint8_array_of_with(&proto.value(), writer.take())
        });
        // `(view)`; nothing if it starts with no version that is known.
        define.now("deserialize", move |rt, _, args| {
            let (source, part) = source_of(rt, &given(args, 0))?;
            let mut reading = PlainReading {
                buffer: &buffer.value(),
                source: &source,
            };
            let read = lending(rt, &mut Reader::new(part), &source, |rt, reader| {
                if !reader.header() {
                    return Ok(None);
                }
                reader.value(rt, &mut reading).map(Some)
            })?;
            // (A list, since the value may be nothing, too.)
            Ok(read.map_or(Value::Undefined, |value| {
                Value::Object(rt.new_array(vec![value]))
            }))
        });
    })
}
