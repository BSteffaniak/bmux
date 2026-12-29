//! Copies of values, as `structuredClone` makes them, and what goes beside the bytes of such a
//! copy.

use std::sync::Arc;

use super::{Asks, Reader, Receiver, Refused, Sender, Writer, damaged};
use crate::runtime::Runtime;
use crate::shared::SharedBytes;
use crate::value::{JsResult, Throw, Value};

/// From so many bytes on, a buffer goes beside what is written, and is copied only once.
const APART: usize = 256;

/// The memory of an `ArrayBuffer`, and up to where it can be resized if it can.
pub struct Buffer {
    /// Its bytes.
    pub bytes: Vec<u8>,
    /// How many there can be at most.
    pub max: Option<usize>,
}

/// The error that a function of a script makes for what cannot be written: `refuse(what,
/// isText)`.
pub fn refused(rt: &mut Runtime, refuse: &Value, why: Refused) -> Throw {
    let args = match why {
        Refused::Value(value) => [value, Value::Bool(false)],
        Refused::Text(text) => [rt.string_value(text), Value::Bool(true)],
    };
    let made = rt.call(refuse, &Value::Undefined, &args);
    made.map_or_else(|throw| throw, Throw::Value)
}

/// Buffers and shared memory that go beside what is written.
#[derive(Default)]
pub struct Beside {
    /// How many buffers move, whose numbers come first.
    moved: usize,
    /// None goes beside: each who hears gets the same bytes.
    is_for_many: bool,
    pub buffers: Vec<Buffer>,
    /// The memory that both have.
    pub shared: Vec<Arc<SharedBytes>>,
    /// Whose memory `shared` is.
    known: Vec<Value>,
}

impl Beside {
    /// What goes beside a value from which so many buffers move. If it `is_for_many`, all is
    /// written, so that each gets it.
    #[must_use]
    pub fn new(moved: usize, is_for_many: bool) -> Self {
        Self {
            moved,
            is_for_many,
            ..Self::default()
        }
    }

    /// The number of a copy of the bytes of a buffer; none for few, which are written.
    ///
    /// # Errors
    ///
    /// * There is no room for it.
    pub fn give(&mut self, rt: &mut Runtime, value: &Value) -> JsResult<Option<u32>> {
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

    /// The number of a `SharedArrayBuffer`.
    pub fn share(&mut self, rt: &Runtime, value: &Value) -> Option<u32> {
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
pub struct Arriving {
    buffers: Vec<Option<Buffer>>,
    made: Vec<Option<Value>>,
    shared: Vec<Arc<SharedBytes>>,
}

impl Arriving {
    /// Those of a [`Beside`], behind those that moved.
    #[must_use]
    pub fn new(buffers: Vec<Buffer>, shared: Vec<Arc<SharedBytes>>) -> Self {
        Self {
            made: vec![None; buffers.len()],
            buffers: buffers.into_iter().map(Some).collect(),
            shared,
        }
    }

    /// The `ArrayBuffer` with this number.
    ///
    /// # Errors
    ///
    /// * There is no room for it.
    pub fn buffer(&mut self, rt: &mut Runtime, id: u32) -> JsResult<Option<Value>> {
        let id = id as usize;
        if let Some(Buffer { bytes, max }) = self.buffers.get_mut(id).and_then(Option::take) {
            self.made[id] = Some(rt.new_array_buffer_of(bytes, max)?);
        }
        Ok(self.made.get(id).cloned().flatten())
    }

    /// The `SharedArrayBuffer` with this number.
    ///
    /// # Errors
    ///
    /// * There is no room for it.
    pub fn shared(&self, rt: &mut Runtime, id: u32) -> JsResult<Option<Value>> {
        let shared = self.shared.get(id as usize).cloned();
        shared
            .map(|shared| rt.new_shared_array_buffer(shared))
            .transpose()
    }
}

/// Copies a value in the same thread. Of an object of the host, `own` gives a copy.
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
        refused(rt, self.refuse, why)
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

fn arg(args: &[Value], at: usize) -> Value {
    args.get(at).cloned().unwrap_or_default()
}

/// A copy of the first of `(value, own, refuse, ...buffers)`.
///
/// Of an object of the host `own(object)` gives one. `refuse(what, isText)` makes the error for
/// what cannot be copied. With `buffers`, which move if nothing failed, it is a list of the copy
/// and of what became of them.
///
/// # Errors
///
/// * Something in the value cannot be copied, a getter throws, or there is no room for it.
pub fn copy(rt: &mut Runtime, args: &[Value]) -> JsResult<Value> {
    let (value, own, refuse) = (arg(args, 0), arg(args, 1), arg(args, 2));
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
        beside: Beside::new(moved.len(), false),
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

/// Takes the memory of buffers, which are detached then.
pub fn take_buffers(rt: &mut Runtime, moved: &[Value]) -> Vec<Buffer> {
    let take = |buffer| {
        let (bytes, max) = rt.take_array_buffer(buffer).unwrap_or_default();
        Buffer { bytes, max }
    };
    moved.iter().map(take).collect()
}
