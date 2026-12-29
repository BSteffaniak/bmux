//! The format in which V8 writes values down, for hosts that copy values (`structuredClone`),
//! send them to other threads (`postMessage`) or let scripts write them (`v8.serialize` of
//! Node).
//!
//! It is written after what Node reads and writes: a tag of one byte for each value, numbers of
//! seven bits a byte, everything else little-endian. [`Writer`] and [`Reader`] go through values
//! of any depth without recursion. What the engine knows nothing of (objects of the host, what
//! moves instead of being copied, errors) they ask a [`Sender`] or a [`Receiver`] for.

mod copy;
mod read;
mod write;

pub use copy::{Arriving, Beside, Buffer, copy, refused, take_buffers};
pub use read::{Reader, Receiver, View};
pub use write::{Asks, Refused, Sender, Writer};

/// The version of the format.
pub const VERSION: u32 = 15;

/// The error for bytes that are no value.
pub fn damaged(rt: &mut crate::runtime::Runtime) -> crate::value::Throw {
    crate::value::Throw::Value(rt.new_error("Error", "Unable to deserialize cloned data."))
}

/// The tags of values, and of parts of them.
mod tag {
    pub const VERSION: u8 = 0xFF;
    pub const PADDING: u8 = 0;
    pub const CHECKED_COUNT: u8 = b'?';
    pub const HOLE: u8 = b'-';
    pub const UNDEFINED: u8 = b'_';
    pub const NULL: u8 = b'0';
    pub const TRUE: u8 = b'T';
    pub const FALSE: u8 = b'F';
    pub const INT: u8 = b'I';
    pub const UINT: u8 = b'U';
    pub const DOUBLE: u8 = b'N';
    pub const BIGINT: u8 = b'Z';
    pub const LATIN1: u8 = b'"';
    pub const UTF8: u8 = b'S';
    pub const UTF16: u8 = b'c';
    pub const KNOWN: u8 = b'^';
    pub const OBJECT: u8 = b'o';
    pub const OBJECT_END: u8 = b'{';
    pub const DENSE: u8 = b'A';
    pub const DENSE_END: u8 = b'$';
    pub const SPARSE: u8 = b'a';
    pub const SPARSE_END: u8 = b'@';
    pub const DATE: u8 = b'D';
    pub const BOXED_TRUE: u8 = b'y';
    pub const BOXED_FALSE: u8 = b'x';
    pub const BOXED_NUMBER: u8 = b'n';
    pub const BOXED_BIGINT: u8 = b'z';
    pub const BOXED_STRING: u8 = b's';
    pub const REGEXP: u8 = b'R';
    pub const MAP: u8 = b';';
    pub const MAP_END: u8 = b':';
    pub const SET: u8 = b'\'';
    pub const SET_END: u8 = b',';
    pub const BUFFER: u8 = b'B';
    pub const RESIZABLE: u8 = b'~';
    pub const GIVEN_BUFFER: u8 = b't';
    pub const SHARED_BUFFER: u8 = b'u';
    pub const VIEW: u8 = b'V';
    pub const ERROR: u8 = b'r';
    pub const ERROR_MESSAGE: u8 = b'm';
    pub const ERROR_STACK: u8 = b's';
    pub const ERROR_CAUSE: u8 = b'c';
    pub const ERROR_END: u8 = b'.';
    pub const HOST: u8 = b'\\';
}

/// The bits of the flags of a regular expression, from the lowest on. Scripts cannot set `l`.
const FLAGS: &[u8] = b"gimyusldv";

/// How a view is told to follow the length of its buffer.
const TRACKS_LENGTH: u32 = 1;
/// How a view is told to be of a buffer that can be resized.
const IS_RESIZABLE: u32 = 2;

/// The tags of the kinds of views, in the order of [`crate::object::TaKind::ALL`].
const VIEWS: &[u8; 12] = b"bBCwWdDqQhfF";
/// The tag of a `DataView`.
const DATA_VIEW: u8 = b'?';
