//! `#[repr(C)]` host function table for dynamic (cdylib) plugins: `PlugRtV1`.
//!
//! The host installs one table per loaded library through the exported
//! [`INSTALL_SYMBOL`] before any instance is created, and every plug-rt spawn,
//! blocking job and timer goes through it onto the host's single runtime. (An
//! image that runs `switchy_async` on its own Tokio backend, `dylib-tokio` or
//! any Windows image, also has its own Tokio runtime for that work: see
//! `scope::own_tokio`.)
//!
//! Ownership rules:
//! - Plugin futures cross as [`RtTask`] `{data, poll, drop}` and blocking work
//!   as [`RtJob`] `{data, run, drop}`. Ownership always transfers to the host,
//!   even when `spawn` refuses: the host then calls `drop` before returning.
//!   The host calls `drop` exactly once, always through the plugin's function,
//!   so memory is freed by the side that allocated it.
//! - [`RtWaker`] values are borrowed for one call unless cloned through their
//!   own vtable; each side frees only the boxes it allocated.
//! - Every plugin-side entry point catches panics and reports
//!   [`RT_PANICKED`]; nothing unwinds across the boundary.
//! - Libraries that ever received a table are never unloaded.
use std::{ffi::c_void, task::Waker};

/// Exported by every dynamic-mode plugin wrapper (`export_plugin_entrypoint!`).
pub const INSTALL_SYMBOL: &str = "bmux_plug_rt_install_v1";
pub const PLUG_RT_ABI_VERSION: u32 = 2;

pub type RtStatus = i32;
/// Completed (`poll`) or accepted (calls that admit work).
pub const RT_READY: RtStatus = 0;
pub const RT_PENDING: RtStatus = 1;
/// A plugin poll, drop, or blocking job panicked; the panic was contained.
pub const RT_PANICKED: RtStatus = 2;
/// The owning scope stopped admitting work.
pub const RT_CLOSED: RtStatus = 3;
pub const RT_INVALID: RtStatus = 4;
/// The library was not built in dynamic mode (`--cfg bmux_plugin_dylib`).
pub const RT_UNSUPPORTED: RtStatus = 5;
/// Size, version, or panic-strategy mismatch.
pub const RT_INCOMPATIBLE: RtStatus = 6;
/// The output buffer is too small; the required length was written and the
/// item is retained for the next call.
pub const RT_TOO_SMALL: RtStatus = 7;
/// The calling scope did not declare the host IO capability the operation
/// needs (`Declarations::host_io`), or no plugin scope is entered.
pub const RT_DENIED: RtStatus = 8;
/// A host IO operation failed; the call's [`RtIoError`] describes it.
pub const RT_IO_ERROR: RtStatus = 9;
/// An event channel the operation names is not registered.
pub const RT_NOT_FOUND: RtStatus = 10;
/// An event channel carries a different payload schema than the caller's.
pub const RT_SCHEMA_MISMATCH: RtStatus = 11;
/// An event channel uses the other delivery mode (broadcast or state).
pub const RT_DELIVERY_MISMATCH: RtStatus = 12;
/// The library's `switchy_async` does not run on the executor plug-rt
/// installs (its `injected` backend): something in its build enables
/// `switchy_async`'s `tokio` or `simulator` feature, which takes precedence.
pub const RT_RUNTIME_MISMATCH: RtStatus = 13;

/// Borrowed UTF-8 bytes, valid for one call.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RtStr {
    pub ptr: *const u8,
    pub len: usize,
}
impl RtStr {
    #[must_use]
    pub const fn new(value: &str) -> Self {
        Self {
            ptr: value.as_ptr(),
            len: value.len(),
        }
    }
    /// # Safety
    /// `ptr` must be readable for `len` bytes for the returned borrow.
    #[must_use]
    pub unsafe fn as_str<'a>(self) -> &'a str {
        if self.ptr.is_null() || self.len == 0 {
            return "";
        }
        let bytes = unsafe { std::slice::from_raw_parts(self.ptr, self.len) };
        std::str::from_utf8(bytes).unwrap_or("<invalid task name>")
    }
}

/// `extern "C"` waker shim. Functions belong to the side that created `data`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RtWaker {
    pub data: *const c_void,
    pub vtable: *const RtWakerVTable,
}
#[repr(C)]
pub struct RtWakerVTable {
    /// Returns an owned waker the receiver must eventually `wake` or `drop`.
    pub clone: unsafe extern "C" fn(*const c_void) -> RtWaker,
    /// Consumes an owned waker.
    pub wake: unsafe extern "C" fn(*const c_void),
    pub wake_by_ref: unsafe extern "C" fn(*const c_void),
    /// Releases an owned waker.
    pub drop: unsafe extern "C" fn(*const c_void),
}

/// Poll context passed into every cross-boundary poll.
///
/// `rust_waker` is non-null only when both images share a build fingerprint;
/// the receiver may then use the sender's `Waker` directly (zero allocation).
/// Otherwise the receiver must use the `waker` shim.
#[repr(C)]
pub struct RtCx {
    pub waker: RtWaker,
    pub rust_waker: *const Waker,
}

/// A plugin future. `poll` returns `RT_READY`, `RT_PENDING` or `RT_PANICKED`.
#[repr(C)]
pub struct RtTask {
    pub data: *mut c_void,
    pub poll: unsafe extern "C" fn(*mut c_void, *const RtCx) -> RtStatus,
    pub drop: unsafe extern "C" fn(*mut c_void),
}
// SAFETY: the plugin side only builds tasks from `Send` futures.
unsafe impl Send for RtTask {}

/// Plugin blocking work. `run` is called at most once, then `drop` exactly once.
#[repr(C)]
pub struct RtJob {
    pub data: *mut c_void,
    pub run: unsafe extern "C" fn(*mut c_void) -> RtStatus,
    pub drop: unsafe extern "C" fn(*mut c_void),
}
// SAFETY: the plugin side only builds jobs from `Send` closures.
unsafe impl Send for RtJob {}

/// An IO failure crossing the boundary: a stable error-kind code, the raw OS
/// error when there is one, and a bounded UTF-8 message.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RtIoError {
    pub kind: u32,
    /// 1 when `os_code` holds a raw OS error.
    pub has_os_code: u32,
    pub os_code: i32,
    pub message_len: u32,
    pub message: [u8; RT_IO_ERROR_MESSAGE],
}
/// Bytes of an [`RtIoError`] message; longer messages are truncated.
pub const RT_IO_ERROR_MESSAGE: usize = 240;
impl RtIoError {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            kind: 0,
            has_os_code: 0,
            os_code: 0,
            message_len: 0,
            message: [0; RT_IO_ERROR_MESSAGE],
        }
    }
}

/// Host function table. Fields past `size` must not be read.
#[repr(C)]
pub struct PlugRtV1 {
    pub size: u32,
    pub abi_version: u32,
    pub build_fingerprint: [u8; 32],
    /// Opaque host state passed back to every function.
    pub host: *const c_void,
    /// `scope` is the plugin instance handle that owns the task (0 = none).
    pub spawn: unsafe extern "C" fn(*const c_void, u64, RtTask, RtStr, *mut u64) -> RtStatus,
    pub task_abort: unsafe extern "C" fn(*const c_void, u64),
    pub spawn_blocking:
        unsafe extern "C" fn(*const c_void, u64, RtJob, RtStr, *mut u64) -> RtStatus,
    /// Nanoseconds on the host's monotonic runtime clock.
    pub now_ns: unsafe extern "C" fn(*const c_void) -> u64,
    pub timer_new: unsafe extern "C" fn(*const c_void, u64, *mut u64) -> RtStatus,
    pub timer_reset: unsafe extern "C" fn(*const c_void, u64, u64) -> RtStatus,
    pub timer_poll: unsafe extern "C" fn(*const c_void, u64, *const RtCx) -> RtStatus,
    pub timer_drop: unsafe extern "C" fn(*const c_void, u64),
    /// Serialized activation events (see `rt::events`). `scope` is the
    /// instance handle; `RT_UNSUPPORTED` means the host bound no events.
    /// Register a channel owned by the scope's activation: `kind`, its
    /// payload `schema`, `state` = 1 for a retained state channel seeded with
    /// the serialized `initial` value (ignored for broadcast).
    pub event_register:
        unsafe extern "C" fn(*const c_void, u64, RtStr, RtStr, u32, *const u8, usize) -> RtStatus,
    /// Publish one serialized payload. A non-empty `schema` must equal the
    /// channel's; an empty one publishes untyped (the channel decodes it).
    pub event_publish:
        unsafe extern "C" fn(*const c_void, u64, RtStr, RtStr, *const u8, usize) -> RtStatus,
    /// Subscribe to `kind` (`mode`: 0 broadcast, 1 state, 2 registration
    /// changes of the scope's bus, `kind` ignored). A non-empty `schema` must
    /// equal the channel's. The subscription belongs to the scope and is
    /// released with it.
    pub event_subscribe:
        unsafe extern "C" fn(*const c_void, u64, RtStr, RtStr, u32, *mut u64) -> RtStatus,
    /// Copy the next item into `buf`: `RT_READY` (length written),
    /// `RT_PENDING` (the waker in `cx` is woken on the next item),
    /// `RT_TOO_SMALL` (length written, item retained) or `RT_CLOSED`.
    pub event_poll: unsafe extern "C" fn(
        *const c_void,
        u64,
        *const RtCx,
        *mut u8,
        usize,
        *mut usize,
    ) -> RtStatus,
    pub event_unsubscribe: unsafe extern "C" fn(*const c_void, u64),
    /// Asynchronous host service calls (see `rt::services`). `scope` is the
    /// instance handle that owns the call, `port` the invocation port the
    /// call is made through (its authority), and the request is the SDK's
    /// encoded host request. The call runs as a host task owned by the
    /// scope.
    pub service_call:
        unsafe extern "C" fn(*const c_void, u64, u64, *const u8, usize, *mut u64) -> RtStatus,
    /// Copy the encoded outcome into `buf`: `RT_READY` (length written; the
    /// call is finished and released), `RT_PENDING` (the waker in `cx` is
    /// woken on completion), `RT_TOO_SMALL` (length written, outcome
    /// retained) or `RT_CLOSED` (unknown or aborted call).
    pub service_poll: unsafe extern "C" fn(
        *const c_void,
        u64,
        *const RtCx,
        *mut u8,
        usize,
        *mut usize,
    ) -> RtStatus,
    /// Cancel and release a call; its host future is dropped.
    pub service_cancel: unsafe extern "C" fn(*const c_void, u64),
    /// Host IO (see `rt::io`): sockets and child processes the host owns and
    /// drives on its runtime, refused with [`RT_DENIED`] unless the calling
    /// scope declared the capability. Objects belong to the scope and are
    /// closed with it; ids are never reused.
    ///
    /// Open one object from a serialized request: `RT_READY` (opened; the id
    /// is usable), `RT_PENDING` (opening; drive it with `io_open_poll`),
    /// `RT_DENIED`, `RT_CLOSED` (scope closed) or `RT_IO_ERROR`.
    pub io_open: unsafe extern "C" fn(
        *const c_void,
        u64,
        *const u8,
        usize,
        *mut u64,
        *mut RtIoError,
    ) -> RtStatus,
    /// Drive an opening object: `RT_READY`, `RT_PENDING` (woken when it
    /// settles) or `RT_IO_ERROR` (the object is released).
    pub io_open_poll:
        unsafe extern "C" fn(*const c_void, u64, *const RtCx, *mut RtIoError) -> RtStatus,
    /// Serialized description of an opened object (addresses, pid, pipes).
    pub io_info: unsafe extern "C" fn(*const c_void, u64, *mut u8, usize, *mut usize) -> RtStatus,
    /// Accept one connection on a listener; the new stream's id is written.
    pub io_accept:
        unsafe extern "C" fn(*const c_void, u64, *const RtCx, *mut u64, *mut RtIoError) -> RtStatus,
    /// Read into `buf`; `RT_READY` with 0 bytes is end of stream.
    pub io_read: unsafe extern "C" fn(
        *const c_void,
        u64,
        *const RtCx,
        *mut u8,
        usize,
        *mut usize,
        *mut RtIoError,
    ) -> RtStatus,
    pub io_write: unsafe extern "C" fn(
        *const c_void,
        u64,
        *const RtCx,
        *const u8,
        usize,
        *mut usize,
        *mut RtIoError,
    ) -> RtStatus,
    pub io_flush: unsafe extern "C" fn(*const c_void, u64, *const RtCx, *mut RtIoError) -> RtStatus,
    /// Shut down the write half of a stream (closes a child's stdin).
    pub io_shutdown:
        unsafe extern "C" fn(*const c_void, u64, *const RtCx, *mut RtIoError) -> RtStatus,
    /// Wait for a child process. A null `cx` only checks (`RT_PENDING` when
    /// still running, nothing registered). `RT_READY` writes the platform's
    /// raw exit status.
    pub io_wait:
        unsafe extern "C" fn(*const c_void, u64, *const RtCx, *mut i64, *mut RtIoError) -> RtStatus,
    /// Start killing a child process.
    pub io_kill: unsafe extern "C" fn(*const c_void, u64, *mut RtIoError) -> RtStatus,
    /// Release an object (a pending open is abandoned).
    pub io_close: unsafe extern "C" fn(*const c_void, u64),
    /// Streaming host service calls (see `rt::services`): like
    /// `service_call`, plus a credit window. The host queues at most
    /// `window` undelivered event frames; a provider event beyond it is
    /// refused (the provider's emit fails), never dropped or buffered
    /// without bound. `RT_UNSUPPORTED` when the host has no streaming route.
    pub service_stream:
        unsafe extern "C" fn(*const c_void, u64, u64, *const u8, usize, u32, *mut u64) -> RtStatus,
    /// Copy the next item into `buf`: event frames in order, then the
    /// terminal outcome (`*terminal` = 1; the stream is then released).
    /// `RT_READY` (length written), `RT_PENDING` (woken on the next item),
    /// `RT_TOO_SMALL` (length written, item retained) or `RT_CLOSED`.
    /// Taking a frame returns its credit.
    pub service_stream_poll: unsafe extern "C" fn(
        *const c_void,
        u64,
        *const RtCx,
        *mut u8,
        usize,
        *mut usize,
        *mut u32,
    ) -> RtStatus,
    /// Cancel and release a stream; its host future is dropped.
    pub service_stream_cancel: unsafe extern "C" fn(*const c_void, u64),
    /// Activation services (see `rt::services::ScopeServices`): named
    /// services the host bound to the calling scope's activation, such as
    /// the frontend prompt and action ports. Opens one call to service
    /// `name` with a credit window, polled and cancelled like a stream
    /// (`service_stream_poll`, `service_stream_cancel`). `RT_UNSUPPORTED`
    /// when the scope's activation was bound no such service, `RT_CLOSED`
    /// once the scope stopped admitting work.
    pub scope_service_open: unsafe extern "C" fn(
        *const c_void,
        u64,
        RtStr,
        *const u8,
        usize,
        u32,
        *mut u64,
    ) -> RtStatus,
    /// `RT_READY` when the scope's activation serves `name`,
    /// `RT_UNSUPPORTED` otherwise.
    pub scope_service_provided: unsafe extern "C" fn(*const c_void, u64, RtStr) -> RtStatus,
    /// `RT_READY` when the host serves an event port for the scope (bound
    /// an event bus to its activation), `RT_UNSUPPORTED` otherwise. A host
    /// without a bus answers the same way a bundled plugin sees no bus.
    pub scope_events_bound: unsafe extern "C" fn(*const c_void, u64) -> RtStatus,
    /// Whether the host's logger wants a record of this level (see
    /// `rt::log`), target and module path (empty: none). Answers `RT_READY`
    /// when it does, `RT_CLOSED` when it does not.
    pub log_enabled: unsafe extern "C" fn(*const c_void, u32, RtStr, RtStr) -> RtStatus,
    /// Write one encoded `rt::log::LogRecord` through the host's logger,
    /// attributed to this table's plugin.
    pub log_event: unsafe extern "C" fn(*const c_void, *const u8, usize),
    /// Register the library's level watcher (see `rt::log`). The host calls
    /// it once with its logger's current maximum level code (0 nothing,
    /// 1 error .. 5 trace) before returning, then, from any thread, with
    /// each new maximum. Answers `RT_READY`.
    pub log_watch: unsafe extern "C" fn(*const c_void, RtLevelWatcher) -> RtStatus,
    /// Open a host span from one encoded `rt::log::LogSpan`, attributed to
    /// this table's plugin. Answers its id, or 0 when the host's logger does
    /// not want it.
    pub log_span_new: unsafe extern "C" fn(*const c_void, *const u8, usize) -> u64,
    /// Record encoded `rt::log` fields on span `id`.
    pub log_span_record: unsafe extern "C" fn(*const c_void, u64, *const u8, usize),
    /// Span `id` became the calling thread's current span.
    pub log_span_enter: unsafe extern "C" fn(*const c_void, u64),
    /// Span `id` stopped being the calling thread's current span.
    pub log_span_exit: unsafe extern "C" fn(*const c_void, u64),
    /// The library dropped its last handle to span `id`.
    pub log_span_close: unsafe extern "C" fn(*const c_void, u64),
    /// Nanoseconds on the clock of instance scope `scope` (`rt::time`; see
    /// `rt::clock`), on `now_ns`'s origin: the virtual clock the host bound
    /// to the scope's activation, else (and for scope 0) the host's
    /// monotonic runtime clock, as `now_ns`.
    pub clock_now_ns: unsafe extern "C" fn(*const c_void, u64) -> u64,
    /// A timer firing at `nanos` on the clock of instance scope `scope` (as
    /// `clock_now_ns` picks it); otherwise as `timer_new`. The timer keeps
    /// that clock: `timer_reset`, `timer_poll` and `timer_drop` serve it.
    pub clock_timer_new: unsafe extern "C" fn(*const c_void, u64, u64, *mut u64) -> RtStatus,
}
// SAFETY: the table is immutable after installation and its functions are
// thread-safe; `host` is only interpreted by the host.
unsafe impl Send for PlugRtV1 {}
unsafe impl Sync for PlugRtV1 {}

/// What the plugin reports back from installation.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PlugRtGuestV1 {
    pub size: u32,
    pub abi_version: u32,
    pub build_fingerprint: [u8; 32],
    /// 1 when the library was built with `panic = "unwind"`.
    pub panic_unwind: u32,
}

/// A library's level watcher (`PlugRtV1::log_watch`): told the host
/// logger's maximum level code.
pub type RtLevelWatcher = unsafe extern "C" fn(u32);

pub type PlugRtInstallV1 = unsafe extern "C" fn(*const PlugRtV1, *mut PlugRtGuestV1) -> RtStatus;

pub(crate) const fn size_u32<T>() -> u32 {
    let size = std::mem::size_of::<T>();
    assert!(size <= u32::MAX as usize);
    let bytes = size.to_le_bytes();
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

const fn fnv(seed: u64, bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ seed;
    let mut index = 0;
    while index < bytes.len() {
        hash ^= bytes[index] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        index += 1;
    }
    hash
}

/// Fingerprint of everything a direct `Waker` hand-off depends on: compiler
/// release and commit, target, panic strategy and this ABI version.
pub const BUILD_FINGERPRINT: [u8; 32] = {
    let compiler = env!("BMUX_PLUG_RT_COMPILER").as_bytes();
    let panic: u64 = if cfg!(panic = "unwind") { 1 } else { 2 };
    let version = PLUG_RT_ABI_VERSION as u64;
    let mut out = [0_u8; 32];
    let mut lane = 0;
    while lane < 4 {
        let hash = fnv((lane as u64) << 56 | panic << 8 | version, compiler).to_le_bytes();
        let mut byte = 0;
        while byte < 8 {
            out[lane * 8 + byte] = hash[byte];
            byte += 1;
        }
        lane += 1;
    }
    out
};
