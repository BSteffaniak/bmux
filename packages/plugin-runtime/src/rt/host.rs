//! Host implementation of [`PlugRtV1`]: one table per loaded library, served
//! by the host's single Tokio runtime.
//!
//! Plugin tasks become ordinary host tasks that poll the plugin future through
//! its `poll` function with the host task's real waker; nothing sleeps or
//! repolls. Work is registered with the activation scope the plugin instance
//! was bound to ([`PlugRtHost::bind_scope`]), so host teardown cancels, drains,
//! aborts and reports it like bundled work.
use super::abi::{
    BUILD_FINGERPRINT, PLUG_RT_ABI_VERSION, PlugRtGuestV1, PlugRtInstallV1, PlugRtV1, RT_CLOSED,
    RT_DELIVERY_MISMATCH, RT_INVALID, RT_NOT_FOUND, RT_PANICKED, RT_PENDING, RT_READY,
    RT_SCHEMA_MISMATCH, RT_TOO_SMALL, RT_UNSUPPORTED, RtCx, RtJob, RtStatus, RtStr, RtTask,
    size_u32,
};
use super::clock::{self, VirtualClock, VirtualSleep};
use super::events::{EventPortError, EventStream, ScopeEvents, SubscribeMode};
use super::services::{PortServices, ScopeServices, StreamEvents, StreamSlot};
use super::waker;
use crate::background::{BackgroundTasks, Ticket};
use std::{
    collections::HashMap,
    ffi::c_void,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    sync::OnceLock,
    task::{Context, Poll},
    time::Duration,
};
use switchy_thread::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

/// Polls slower than this are reported: they stall a shared runtime worker.
const SLOW_POLL: Duration = Duration::from_millis(50);

/// One host timer: on the runtime's clock, or on the virtual clock of the
/// scope that created it (`rt::clock`).
enum HostTimer {
    Real(Pin<Box<switchy_async::time::Sleep>>),
    Virtual(VirtualSleep),
}

impl HostTimer {
    fn reset(&mut self, deadline: switchy_async::time::Instant) {
        match self {
            Self::Real(sleep) => sleep.as_mut().reset(deadline),
            Self::Virtual(sleep) => sleep.reset(deadline),
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        match self {
            Self::Real(sleep) => sleep.as_mut().poll(cx),
            Self::Virtual(sleep) => sleep.poll(cx),
        }
    }
}

type Timer = Arc<Mutex<HostTimer>>;

/// One asynchronous service call: its outcome once ready, or the waker of
/// the plugin waiting for it.
struct CallSlot {
    scope: u64,
    outcome: Option<Vec<u8>>,
    waiter: Option<std::task::Waker>,
    abort: Option<switchy_async::task::AbortHandle>,
}

/// One plugin subscription: the host stream plus an item the plugin's
/// buffer could not hold yet.
struct Subscription {
    scope: u64,
    stream: Box<dyn EventStream>,
    pending: Option<Vec<u8>>,
}

/// The activation services bound to one scope, each under its binder's key.
type ScopeServiceSet = Vec<(&'static str, Arc<dyn ScopeServices>)>;

/// Host state behind one library's table. Leaked on purpose: the library
/// holding pointers to it is never unloaded.
pub struct PlugRtHost {
    table: PlugRtV1,
    label: String,
    pub(crate) runtime: switchy_async::runtime::Handle,
    matched: AtomicBool,
    pub(crate) scopes: Mutex<HashMap<u64, BackgroundTasks>>,
    tasks: Mutex<HashMap<u64, switchy_async::task::AbortHandle>>,
    timers: Mutex<HashMap<u64, Timer>>,
    events: Mutex<HashMap<u64, Arc<dyn ScopeEvents>>>,
    scope_services: Mutex<HashMap<u64, ScopeServiceSet>>,
    subscriptions: Mutex<HashMap<u64, Arc<Mutex<Subscription>>>>,
    port_services: OnceLock<Arc<dyn PortServices>>,
    calls: Mutex<HashMap<u64, Arc<Mutex<CallSlot>>>>,
    pub(crate) io: Mutex<HashMap<u64, Arc<super::host_io::IoEntry>>>,
    streams: Mutex<HashMap<u64, Arc<Mutex<StreamSlot>>>>,
    pub(crate) log_spans: super::log::HostSpans,
    next: AtomicU64,
}
impl std::fmt::Debug for PlugRtHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PlugRtHost")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> switchy_thread::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
}

impl PlugRtHost {
    /// Create the table for one library, served by `runtime`.
    #[must_use]
    pub fn new(runtime: switchy_async::runtime::Handle, label: impl Into<String>) -> &'static Self {
        let _ = clock::epoch();
        let host: &'static mut Self = Box::leak(Box::new(Self {
            table: PlugRtV1 {
                size: size_u32::<PlugRtV1>(),
                abi_version: PLUG_RT_ABI_VERSION,
                build_fingerprint: BUILD_FINGERPRINT,
                host: std::ptr::null(),
                spawn: host_spawn,
                task_abort: host_task_abort,
                spawn_blocking: host_spawn_blocking,
                now_ns: host_now_ns,
                timer_new: host_timer_new,
                timer_reset: host_timer_reset,
                timer_poll: host_timer_poll,
                timer_drop: host_timer_drop,
                event_register: host_event_register,
                event_publish: host_event_publish,
                event_subscribe: host_event_subscribe,
                event_poll: host_event_poll,
                event_unsubscribe: host_event_unsubscribe,
                service_call: host_service_call,
                service_poll: host_service_poll,
                service_cancel: host_service_cancel,
                io_open: super::host_io::host_io_open,
                io_open_poll: super::host_io::host_io_open_poll,
                io_info: super::host_io::host_io_info,
                io_accept: super::host_io::host_io_accept,
                io_read: super::host_io::host_io_read,
                io_write: super::host_io::host_io_write,
                io_flush: super::host_io::host_io_flush,
                io_shutdown: super::host_io::host_io_shutdown,
                io_wait: super::host_io::host_io_wait,
                io_kill: super::host_io::host_io_kill,
                io_close: super::host_io::host_io_close,
                service_stream: host_service_stream,
                service_stream_poll: host_service_stream_poll,
                service_stream_cancel: host_service_stream_cancel,
                scope_service_open: host_scope_service_open,
                scope_service_provided: host_scope_service_provided,
                scope_events_bound: host_scope_events_bound,
                log_enabled: host_log_enabled,
                log_event: host_log_event,
                log_watch: host_log_watch,
                log_span_new: host_log_span_new,
                log_span_record: host_log_span_record,
                log_span_enter: host_log_span_enter,
                log_span_exit: host_log_span_exit,
                log_span_close: host_log_span_close,
                clock_now_ns: host_clock_now_ns,
                clock_timer_new: host_clock_timer_new,
            },
            label: label.into(),
            runtime,
            matched: AtomicBool::new(false),
            scopes: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()),
            timers: Mutex::new(HashMap::new()),
            events: Mutex::new(HashMap::new()),
            scope_services: Mutex::new(HashMap::new()),
            subscriptions: Mutex::new(HashMap::new()),
            port_services: OnceLock::new(),
            calls: Mutex::new(HashMap::new()),
            io: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
            log_spans: super::log::HostSpans::default(),
            next: AtomicU64::new(1),
        }));
        host.table.host = std::ptr::from_ref::<Self>(host).cast();
        host
    }

    /// The table handed to the plugin; valid for the life of the process.
    #[must_use]
    pub const fn table(&'static self) -> *const PlugRtV1 {
        &raw const self.table
    }

    /// Whether the installed plugin shares this host's build fingerprint.
    #[must_use]
    pub fn fingerprint_matches(&self) -> bool {
        self.matched.load(Ordering::Acquire)
    }

    /// Install this table through the library's exported install function.
    ///
    /// # Safety
    /// `install` must be the library's `bmux_plug_rt_install_v1` export and the
    /// library must never be unloaded afterwards.
    ///
    /// # Errors
    /// The library was not built in dynamic mode, uses another plug-rt ABI, or
    /// was built with `panic = "abort"`.
    pub unsafe fn install(&'static self, install: PlugRtInstallV1) -> Result<(), String> {
        let mut guest = PlugRtGuestV1 {
            size: 0,
            abi_version: 0,
            build_fingerprint: [0; 32],
            panic_unwind: 0,
        };
        let status = unsafe { install(self.table(), &raw mut guest) };
        if guest.size < size_u32::<PlugRtGuestV1>() || guest.abi_version != PLUG_RT_ABI_VERSION {
            return Err(format!(
                "plugin '{}' speaks plug-rt ABI {} (host {PLUG_RT_ABI_VERSION})",
                self.label, guest.abi_version
            ));
        }
        if guest.panic_unwind != 1 {
            return Err(format!(
                "plugin '{}' was built with panic=abort; plug-rt requires panic=unwind",
                self.label
            ));
        }
        match status {
            RT_READY => {}
            super::abi::RT_UNSUPPORTED => {
                return Err(format!(
                    "plugin '{}' was not built in dynamic mode (--cfg bmux_plugin_dylib); rebuild it with the plugin packager",
                    self.label
                ));
            }
            super::abi::RT_RUNTIME_MISMATCH => {
                return Err(format!(
                    "plugin '{}' was built with switchy_async's `tokio` or `simulator` feature enabled, so its tasks cannot run on the host's runtime (a dynamic plugin must select switchy_async's injected backend); find what enables it with `cargo tree -e features -i switchy_async` under `--cfg bmux_plugin_dylib`, and rebuild it without (or enable bmux_plugin_sdk's `dylib-tokio` feature for an image that runs on Tokio by design)",
                    self.label
                ));
            }
            other => {
                return Err(format!(
                    "plugin '{}' refused the plug-rt host table (status {other})",
                    self.label
                ));
            }
        }
        self.matched.store(
            guest.build_fingerprint == BUILD_FINGERPRINT,
            Ordering::Release,
        );
        // The new library heard the host's maximum level when it registered;
        // bring the others up to date with it too.
        super::log::refresh();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn assume_fingerprint_match(&self, matched: bool) {
        self.matched.store(matched, Ordering::Release);
    }

    /// Own work spawned by plugin instance `handle` with `tasks`.
    pub fn bind_scope(&self, handle: u64, tasks: BackgroundTasks) {
        lock(&self.scopes).insert(handle, tasks);
    }

    /// Resolve this library's invocation ports for asynchronous host service
    /// calls. Set once, when the library is loaded.
    pub fn set_port_services(&self, services: Arc<dyn PortServices>) {
        let _ = self.port_services.set(services);
    }

    /// Asynchronous host service calls still owned by plugin scopes.
    #[must_use]
    pub fn service_call_count(&self) -> usize {
        lock(&self.calls).len()
    }

    /// Serve the serialized event port of plugin instance `handle`.
    pub fn bind_scope_events(&self, handle: u64, events: Arc<dyn ScopeEvents>) {
        lock(&self.events).insert(handle, events);
    }

    /// Serve the activation services of plugin instance `handle` (see
    /// [`ScopeServices`]) under `key`.
    ///
    /// Replaces what was bound under the same key; services bound under
    /// other keys keep serving. Released with the scope.
    pub fn bind_scope_services(
        &self,
        handle: u64,
        key: &'static str,
        services: Arc<dyn ScopeServices>,
    ) {
        let replaced = {
            let mut bound = lock(&self.scope_services);
            let set = bound.entry(handle).or_default();
            match set.iter_mut().find(|(bound_key, _)| *bound_key == key) {
                Some((_, slot)) => Some(std::mem::replace(slot, services)),
                None => {
                    set.push((key, services));
                    None
                }
            }
        };
        // Host services drop outside the registry lock.
        drop(replaced);
    }

    /// The service of scope `scope` that serves `name`, if any.
    fn scope_service(&self, scope: u64, name: &str) -> Option<Arc<dyn ScopeServices>> {
        lock(&self.scope_services).get(&scope).and_then(|set| {
            set.iter()
                .find(|(_, services)| services.provides(name))
                .map(|(_, services)| Arc::clone(services))
        })
    }

    /// Stop resolving `handle`; later spawns from it are refused as closed,
    /// and its event port, activation services, every subscription it holds
    /// and every host IO object it opened are released.
    pub fn unbind_scope(&self, handle: u64) {
        lock(&self.scopes).remove(&handle);
        lock(&self.events).remove(&handle);
        let services = lock(&self.scope_services).remove(&handle);
        // Host services drop outside the registry lock.
        drop(services);
        let released: Vec<_> = {
            let mut subscriptions = lock(&self.subscriptions);
            let ids: Vec<u64> = subscriptions
                .iter()
                .filter(|(_, subscription)| lock(subscription).scope == handle)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| subscriptions.remove(&id))
                .collect()
        };
        // Host streams drop outside the registry lock.
        drop(released);
        let calls: Vec<_> = {
            let mut calls = lock(&self.calls);
            let ids: Vec<u64> = calls
                .iter()
                .filter(|(_, slot)| lock(slot).scope == handle)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter().filter_map(|id| calls.remove(&id)).collect()
        };
        for call in calls {
            if let Some(abort) = lock(&call).abort.take() {
                abort.abort();
            }
        }
        let streams: Vec<_> = {
            let mut streams = lock(&self.streams);
            let ids: Vec<u64> = streams
                .iter()
                .filter(|(_, slot)| lock(slot).scope == handle)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| streams.remove(&id))
                .collect()
        };
        for stream in streams {
            close_stream(&stream);
        }
        self.close_scope_io(handle);
    }

    /// Streaming host service calls still owned by plugin scopes.
    #[must_use]
    pub fn service_stream_count(&self) -> usize {
        lock(&self.streams).len()
    }

    /// Live plugin event subscriptions (diagnostics and teardown checks).
    #[must_use]
    pub fn event_subscription_count(&self) -> usize {
        lock(&self.subscriptions).len()
    }

    fn scope_events(&self, scope: u64) -> Result<Arc<dyn ScopeEvents>, RtStatus> {
        lock(&self.events)
            .get(&scope)
            .cloned()
            .ok_or(RT_UNSUPPORTED)
    }

    pub(crate) fn id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    fn admit(
        &self,
        scope: u64,
        name: &str,
        blocking: bool,
    ) -> Result<Option<(BackgroundTasks, Ticket)>, RtStatus> {
        if scope == 0 {
            // Spawned outside any instance poll: owned by the runtime alone.
            return Ok(None);
        }
        let tasks = lock(&self.scopes).get(&scope).cloned().ok_or(RT_CLOSED)?;
        let ticket = if blocking {
            tasks.admit_blocking(name)
        } else {
            tasks.admit_task(name)
        }
        .map_err(|_| RT_CLOSED)?;
        Ok(Some((tasks, ticket)))
    }

    fn spawn(&'static self, scope: u64, task: TaskOwner, name: &str, out: *mut u64) -> RtStatus {
        let admitted = match self.admit(scope, name, false) {
            Ok(admitted) => admitted,
            Err(status) => return status, // `task` drops through the plugin.
        };
        let id = self.id();
        let (tasks, ticket) =
            admitted.map_or((None, None), |(tasks, ticket)| (Some(tasks), Some(ticket)));
        let ticket_id = ticket.as_ref().map(Ticket::id);
        let handle = self.runtime.spawn(HostTask {
            task,
            host: self,
            id,
            name: name.to_string(),
            _ticket: ticket,
        });
        let abort = handle.abort_handle();
        lock(&self.tasks).insert(id, abort.clone());
        if handle.is_finished() {
            lock(&self.tasks).remove(&id);
        }
        if let (Some(tasks), Some(ticket_id)) = (tasks, ticket_id) {
            tasks.bind_abort(ticket_id, Box::new(move || abort.abort()));
        }
        if !out.is_null() {
            unsafe { out.write(id) };
        }
        RT_READY
    }

    fn spawn_blocking(
        &'static self,
        scope: u64,
        job: JobOwner,
        name: &str,
        out: *mut u64,
    ) -> RtStatus {
        let ticket = match self.admit(scope, name, true) {
            Ok(admitted) => admitted.map(|(_, ticket)| ticket),
            Err(status) => return status,
        };
        let label = self.label.clone();
        let name = name.to_string();
        drop(self.runtime.spawn_blocking(move || {
            let _ticket = ticket;
            if job.run() == RT_PANICKED {
                switchy_log::warn!(plugin = %label, job = %name, "plugin blocking job panicked");
            }
        }));
        if !out.is_null() {
            // Blocking jobs have no abort id.
            unsafe { out.write(0) };
        }
        RT_READY
    }
}

/// Owns one plugin future; dropping it frees the future through the plugin.
struct TaskOwner(RtTask);
impl Drop for TaskOwner {
    fn drop(&mut self) {
        unsafe { (self.0.drop)(self.0.data) };
    }
}

/// Owns one plugin blocking job; dropping it frees the job through the plugin.
struct JobOwner(RtJob);
impl JobOwner {
    fn run(&self) -> RtStatus {
        unsafe { (self.0.run)(self.0.data) }
    }
}
impl Drop for JobOwner {
    fn drop(&mut self) {
        unsafe { (self.0.drop)(self.0.data) };
    }
}

struct HostTask {
    // Field order is drop order: the plugin future is freed first, then the
    // scope registration settles.
    task: TaskOwner,
    host: &'static PlugRtHost,
    id: u64,
    name: String,
    _ticket: Option<Ticket>,
}
impl Future for HostTask {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let started = std::time::Instant::now();
        let matched = this.host.fingerprint_matches();
        let task = &this.task.0;
        let status = waker::with_cx(cx.waker(), matched, |rtcx| unsafe {
            (task.poll)(task.data, rtcx)
        });
        let elapsed = started.elapsed();
        if elapsed >= SLOW_POLL {
            switchy_log::warn!(
                plugin = %this.host.label,
                task = %this.name,
                micros = elapsed.as_micros(),
                "slow plugin task poll"
            );
        }
        match status {
            RT_PENDING => Poll::Pending,
            RT_READY => Poll::Ready(()),
            RT_PANICKED => {
                switchy_log::warn!(plugin = %this.host.label, task = %this.name, "plugin task panicked");
                Poll::Ready(())
            }
            other => {
                switchy_log::warn!(plugin = %this.host.label, task = %this.name, status = other, "invalid plugin task poll status");
                Poll::Ready(())
            }
        }
    }
}
impl Drop for HostTask {
    fn drop(&mut self) {
        lock(&self.host.tasks).remove(&self.id);
    }
}

pub(crate) unsafe fn host_ref(host: *const c_void) -> &'static PlugRtHost {
    // SAFETY: `host` is the leaked `PlugRtHost` this table was built from.
    unsafe { &*host.cast::<PlugRtHost>() }
}

unsafe extern "C" fn host_spawn(
    host: *const c_void,
    scope: u64,
    task: RtTask,
    name: RtStr,
    out: *mut u64,
) -> RtStatus {
    let owner = TaskOwner(task);
    catch_unwind(AssertUnwindSafe(move || {
        let host = unsafe { host_ref(host) };
        host.spawn(scope, owner, unsafe { name.as_str() }, out)
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_task_abort(host: *const c_void, id: u64) {
    let _ = catch_unwind(|| {
        let host = unsafe { host_ref(host) };
        let abort = lock(&host.tasks).get(&id).cloned();
        if let Some(abort) = abort {
            abort.abort();
        }
    });
}

unsafe extern "C" fn host_spawn_blocking(
    host: *const c_void,
    scope: u64,
    job: RtJob,
    name: RtStr,
    out: *mut u64,
) -> RtStatus {
    let owner = JobOwner(job);
    catch_unwind(AssertUnwindSafe(move || {
        let host = unsafe { host_ref(host) };
        host.spawn_blocking(scope, owner, unsafe { name.as_str() }, out)
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_now_ns(_: *const c_void) -> u64 {
    clock::nanos_since_epoch(switchy_async::time::Instant::now())
}

impl PlugRtHost {
    /// The virtual clock bound to instance scope `scope`'s activation, if
    /// any (none while no virtual clock exists in the process).
    fn scope_clock(&self, scope: u64) -> Option<VirtualClock> {
        if scope == 0 || !clock::any_live() {
            return None;
        }
        lock(&self.scopes)
            .get(&scope)
            .and_then(|tasks| tasks.clock().cloned())
    }

    fn timer_new(&self, scope: u64, nanos: u64, out: *mut u64) -> RtStatus {
        if out.is_null() {
            return RT_INVALID;
        }
        let deadline = clock::from_epoch(nanos);
        let timer = match self.scope_clock(scope) {
            Some(clock) => HostTimer::Virtual(VirtualSleep::new(&clock, deadline)),
            None => {
                let _runtime = self.runtime.enter();
                HostTimer::Real(Box::pin(switchy_async::time::sleep_until(deadline)))
            }
        };
        let id = self.id();
        lock(&self.timers).insert(id, Arc::new(Mutex::new(timer)));
        unsafe { out.write(id) };
        RT_READY
    }
}

unsafe extern "C" fn host_clock_now_ns(host: *const c_void, scope: u64) -> u64 {
    catch_unwind(|| {
        let host = unsafe { host_ref(host) };
        let now = host
            .scope_clock(scope)
            .map_or_else(switchy_async::time::Instant::now, |clock| clock.now());
        clock::nanos_since_epoch(now)
    })
    .unwrap_or_else(|_| unsafe { host_now_ns(host) })
}

unsafe extern "C" fn host_timer_new(host: *const c_void, nanos: u64, out: *mut u64) -> RtStatus {
    catch_unwind(|| unsafe { host_ref(host) }.timer_new(0, nanos, out)).unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_clock_timer_new(
    host: *const c_void,
    scope: u64,
    nanos: u64,
    out: *mut u64,
) -> RtStatus {
    catch_unwind(|| unsafe { host_ref(host) }.timer_new(scope, nanos, out)).unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_timer_reset(host: *const c_void, id: u64, nanos: u64) -> RtStatus {
    catch_unwind(|| {
        let host = unsafe { host_ref(host) };
        let Some(timer) = lock(&host.timers).get(&id).cloned() else {
            return RT_INVALID;
        };
        lock(&timer).reset(clock::from_epoch(nanos));
        RT_READY
    })
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_timer_poll(host: *const c_void, id: u64, cx: *const RtCx) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if cx.is_null() {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(timer) = lock(&host.timers).get(&id).cloned() else {
            return RT_INVALID;
        };
        let mut timer = lock(&timer);
        let polled =
            unsafe { waker::with_waker(cx, |waker| timer.poll(&mut Context::from_waker(waker))) };
        if polled.is_ready() {
            RT_READY
        } else {
            RT_PENDING
        }
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_timer_drop(host: *const c_void, id: u64) {
    let _ = catch_unwind(|| {
        let host = unsafe { host_ref(host) };
        let timer = lock(&host.timers).remove(&id);
        drop(timer);
    });
}

fn event_status(result: Result<(), EventPortError>) -> RtStatus {
    match result {
        Ok(()) => RT_READY,
        Err(EventPortError::Closed) => RT_CLOSED,
        Err(EventPortError::Unsupported) => RT_UNSUPPORTED,
        Err(EventPortError::NotRegistered) => RT_NOT_FOUND,
        Err(EventPortError::SchemaMismatch) => RT_SCHEMA_MISMATCH,
        Err(EventPortError::DeliveryMismatch) => RT_DELIVERY_MISMATCH,
        Err(EventPortError::Rejected(reason)) => {
            switchy_log::debug!(%reason, "plugin event port operation rejected");
            RT_INVALID
        }
    }
}

/// Borrow `length` bytes at `bytes` for one call; `None` for a null pointer
/// with a non-zero length.
unsafe fn borrowed_bytes<'a>(bytes: *const u8, length: usize) -> Option<&'a [u8]> {
    if length == 0 {
        Some(&[])
    } else if bytes.is_null() {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(bytes, length) })
    }
}

/// An empty schema is untyped serialized access.
fn schema_of(schema: &str) -> Option<&str> {
    (!schema.is_empty()).then_some(schema)
}

unsafe extern "C" fn host_event_register(
    host: *const c_void,
    scope: u64,
    kind: RtStr,
    schema: RtStr,
    state: u32,
    initial: *const u8,
    length: usize,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(initial) = (unsafe { borrowed_bytes(initial, length) }) else {
            return RT_INVALID;
        };
        let host = unsafe { host_ref(host) };
        match host.scope_events(scope) {
            Ok(events) => event_status(events.register(
                unsafe { kind.as_str() },
                unsafe { schema.as_str() },
                state == 1,
                initial,
            )),
            Err(status) => status,
        }
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_event_publish(
    host: *const c_void,
    scope: u64,
    kind: RtStr,
    schema: RtStr,
    payload: *const u8,
    length: usize,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(payload) = (unsafe { borrowed_bytes(payload, length) }) else {
            return RT_INVALID;
        };
        let host = unsafe { host_ref(host) };
        match host.scope_events(scope) {
            Ok(events) => event_status(events.publish(
                unsafe { kind.as_str() },
                schema_of(unsafe { schema.as_str() }),
                payload,
            )),
            Err(status) => status,
        }
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_event_subscribe(
    host: *const c_void,
    scope: u64,
    kind: RtStr,
    schema: RtStr,
    mode: u32,
    out: *mut u64,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(mode) = SubscribeMode::from_code(mode) else {
            return RT_INVALID;
        };
        if out.is_null() {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let events = match host.scope_events(scope) {
            Ok(events) => events,
            Err(status) => return status,
        };
        match events.subscribe(
            unsafe { kind.as_str() },
            schema_of(unsafe { schema.as_str() }),
            mode,
        ) {
            Ok(stream) => {
                let id = host.id();
                lock(&host.subscriptions).insert(
                    id,
                    Arc::new(Mutex::new(Subscription {
                        scope,
                        stream,
                        pending: None,
                    })),
                );
                unsafe { out.write(id) };
                RT_READY
            }
            Err(error) => event_status(Err(error)),
        }
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_event_poll(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    buffer: *mut u8,
    capacity: usize,
    length: *mut usize,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if cx.is_null() || length.is_null() || (capacity > 0 && buffer.is_null()) {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        // A released subscription (plugin drop or scope teardown) has ended.
        let Some(subscription) = lock(&host.subscriptions).get(&id).cloned() else {
            return RT_CLOSED;
        };
        let mut subscription = lock(&subscription);
        let item = match subscription.pending.take() {
            Some(item) => item,
            None => {
                let polled = unsafe {
                    waker::with_waker(cx, |waker| {
                        subscription
                            .stream
                            .poll_next(&mut Context::from_waker(waker))
                    })
                };
                match polled {
                    Poll::Pending => return RT_PENDING,
                    Poll::Ready(None) => return RT_CLOSED,
                    Poll::Ready(Some(item)) => item,
                }
            }
        };
        unsafe { length.write(item.len()) };
        if item.len() > capacity {
            subscription.pending = Some(item);
            return RT_TOO_SMALL;
        }
        if !item.is_empty() {
            unsafe { std::ptr::copy_nonoverlapping(item.as_ptr(), buffer, item.len()) };
        }
        RT_READY
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_event_unsubscribe(host: *const c_void, id: u64) {
    let _ = catch_unwind(|| {
        let host = unsafe { host_ref(host) };
        let released = lock(&host.subscriptions).remove(&id);
        drop(released);
    });
}

unsafe extern "C" fn host_service_call(
    host: *const c_void,
    scope: u64,
    port: u64,
    request: *const u8,
    length: usize,
    out: *mut u64,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if out.is_null() || (request.is_null() && length != 0) {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(services) = host.port_services.get().cloned() else {
            return RT_UNSUPPORTED;
        };
        let request = if length == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(request, length) }.to_vec()
        };
        // The call is work of the plugin scope: refused once it closes, and
        // aborted with the scope's other raw tasks at teardown.
        let (tasks, ticket) = match host.admit(scope, "host-service-call", false) {
            Ok(Some((tasks, ticket))) => (Some(tasks), Some(ticket)),
            Ok(None) => (None, None),
            Err(status) => return status,
        };
        let id = host.id();
        let slot = Arc::new(Mutex::new(CallSlot {
            scope,
            outcome: None,
            waiter: None,
            abort: None,
        }));
        let outcome = services.call(port, request);
        let completed = Arc::clone(&slot);
        let ticket_id = ticket.as_ref().map(Ticket::id);
        let handle = host.runtime.spawn(async move {
            let _ticket = ticket;
            let bytes = outcome.await;
            let waiter = {
                let mut slot = lock(&completed);
                slot.outcome = Some(bytes);
                slot.waiter.take()
            };
            if let Some(waiter) = waiter {
                waiter.wake();
            }
        });
        let abort = handle.abort_handle();
        lock(&slot).abort = Some(abort.clone());
        if let (Some(tasks), Some(ticket_id)) = (tasks, ticket_id) {
            tasks.bind_abort(ticket_id, Box::new(move || abort.abort()));
        }
        lock(&host.calls).insert(id, slot);
        unsafe { out.write(id) };
        RT_READY
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_service_poll(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    buffer: *mut u8,
    capacity: usize,
    length: *mut usize,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if cx.is_null() || length.is_null() || (capacity > 0 && buffer.is_null()) {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(slot) = lock(&host.calls).get(&id).cloned() else {
            return RT_CLOSED;
        };
        let mut guard = lock(&slot);
        let Some(outcome) = guard.outcome.as_ref() else {
            // Registered under the slot lock the completing task takes, so a
            // completion cannot slip between this check and the wait.
            let waiter = unsafe { waker::with_waker(cx, Clone::clone) };
            guard.waiter = Some(waiter);
            return RT_PENDING;
        };
        unsafe { length.write(outcome.len()) };
        if outcome.len() > capacity {
            return RT_TOO_SMALL;
        }
        if !outcome.is_empty() {
            unsafe { std::ptr::copy_nonoverlapping(outcome.as_ptr(), buffer, outcome.len()) };
        }
        drop(guard);
        lock(&host.calls).remove(&id);
        RT_READY
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_service_cancel(host: *const c_void, id: u64) {
    let _ = catch_unwind(|| {
        let host = unsafe { host_ref(host) };
        let released = lock(&host.calls).remove(&id);
        if let Some(slot) = released
            && let Some(abort) = lock(&slot).abort.take()
        {
            abort.abort();
        }
    });
}

/// End a stream: no more frames are admitted, its host future is aborted
/// and a waiting plugin is woken (it then sees the stream closed).
fn close_stream(stream: &Mutex<StreamSlot>) {
    let (abort, waker) = {
        let mut slot = lock(stream);
        (slot.abort.take(), slot.close())
    };
    if let Some(abort) = abort {
        abort.abort();
    }
    if let Some(waker) = waker {
        waker.wake();
    }
}

unsafe extern "C" fn host_service_stream(
    host: *const c_void,
    scope: u64,
    port: u64,
    request: *const u8,
    length: usize,
    window: u32,
    out: *mut u64,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if out.is_null() || (request.is_null() && length != 0) {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(services) = host.port_services.get().cloned() else {
            return RT_UNSUPPORTED;
        };
        let request = unsafe { copy_request(request, length) };
        host.start_stream(scope, window, out, "host-service-stream", |events| {
            services.stream(port, request, events)
        })
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_scope_service_open(
    host: *const c_void,
    scope: u64,
    name: RtStr,
    request: *const u8,
    length: usize,
    window: u32,
    out: *mut u64,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if out.is_null() || (request.is_null() && length != 0) {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let name = unsafe { name.as_str() }.to_string();
        let Some(services) = host.scope_service(scope, &name) else {
            return RT_UNSUPPORTED;
        };
        let request = unsafe { copy_request(request, length) };
        host.start_stream(scope, window, out, "scope-service-call", |events| {
            services.open(&name, request, events)
        })
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_scope_events_bound(host: *const c_void, scope: u64) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let host = unsafe { host_ref(host) };
        if host.scope_events(scope).is_ok() {
            RT_READY
        } else {
            RT_UNSUPPORTED
        }
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_scope_service_provided(
    host: *const c_void,
    scope: u64,
    name: RtStr,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let host = unsafe { host_ref(host) };
        let name = unsafe { name.as_str() };
        if host.scope_service(scope, name).is_some() {
            RT_READY
        } else {
            RT_UNSUPPORTED
        }
    }))
    .unwrap_or(RT_PANICKED)
}

/// Copy a borrowed plugin request.
///
/// # Safety
/// `request` must be readable for `length` bytes (or `length` is 0).
unsafe fn copy_request(request: *const u8, length: usize) -> Vec<u8> {
    if length == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(request, length) }.to_vec()
    }
}

impl PlugRtHost {
    /// Start one stream owned by plugin scope `scope`: refused once the scope
    /// closes, aborted with its other raw tasks at teardown, and polled
    /// through `service_stream_poll`.
    fn start_stream(
        &'static self,
        scope: u64,
        window: u32,
        out: *mut u64,
        name: &str,
        open: impl FnOnce(StreamEvents) -> Option<super::services::ServiceOutcome>,
    ) -> RtStatus {
        let (tasks, ticket) = match self.admit(scope, name, false) {
            Ok(Some((tasks, ticket))) => (Some(tasks), Some(ticket)),
            Ok(None) => (None, None),
            Err(status) => return status,
        };
        let slot = Arc::new(Mutex::new(StreamSlot::new(scope, window)));
        let Some(outcome) = open(StreamEvents(Arc::clone(&slot))) else {
            return RT_UNSUPPORTED;
        };
        let id = self.id();
        let completed = Arc::clone(&slot);
        let ticket_id = ticket.as_ref().map(Ticket::id);
        let handle = self.runtime.spawn(async move {
            let _ticket = ticket;
            let bytes = outcome.await;
            // The terminal outcome follows every frame the provider queued.
            let waiter = lock(&completed).finish(bytes);
            if let Some(waiter) = waiter {
                waiter.wake();
            }
        });
        let abort = handle.abort_handle();
        lock(&slot).abort = Some(abort.clone());
        if let (Some(tasks), Some(ticket_id)) = (tasks, ticket_id) {
            tasks.bind_abort(ticket_id, Box::new(move || abort.abort()));
        }
        lock(&self.streams).insert(id, slot);
        unsafe { out.write(id) };
        RT_READY
    }
}

unsafe extern "C" fn host_service_stream_poll(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    buffer: *mut u8,
    capacity: usize,
    length: *mut usize,
    terminal: *mut u32,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if cx.is_null()
            || length.is_null()
            || terminal.is_null()
            || (capacity > 0 && buffer.is_null())
        {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(stream) = lock(&host.streams).get(&id).cloned() else {
            return RT_CLOSED;
        };
        let mut slot = lock(&stream);
        let Some((bytes, last)) = slot.peek() else {
            if slot.is_closed_without_outcome() {
                drop(slot);
                lock(&host.streams).remove(&id);
                return RT_CLOSED;
            }
            // Registered under the slot lock every push takes, so a frame
            // cannot slip between this check and the wait.
            unsafe { waker::with_waker(cx, |waker| slot.wait(waker)) };
            return RT_PENDING;
        };
        unsafe { length.write(bytes.len()) };
        if bytes.len() > capacity {
            return RT_TOO_SMALL;
        }
        if !bytes.is_empty() {
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len()) };
        }
        slot.taken(last);
        unsafe { terminal.write(u32::from(last)) };
        drop(slot);
        if last {
            lock(&host.streams).remove(&id);
        }
        RT_READY
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_service_stream_cancel(host: *const c_void, id: u64) {
    let _ = catch_unwind(|| {
        let host = unsafe { host_ref(host) };
        let released = lock(&host.streams).remove(&id);
        if let Some(stream) = released {
            close_stream(&stream);
        }
    });
}

unsafe extern "C" fn host_log_enabled(
    _host: *const c_void,
    level: u32,
    target: RtStr,
    module_path: RtStr,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let target = unsafe { target.as_str() };
        let module_path = (!module_path.ptr.is_null()).then(|| unsafe { module_path.as_str() });
        if super::log::host_enabled(level, target, module_path) {
            RT_READY
        } else {
            RT_CLOSED
        }
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_log_event(host: *const c_void, bytes: *const u8, len: usize) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if bytes.is_null() {
            return;
        }
        let host = unsafe { host_ref(host) };
        let bytes = unsafe { std::slice::from_raw_parts(bytes, len) };
        host.log_spans.event(&host.label, bytes);
    }));
}

unsafe extern "C" fn host_log_watch(
    _host: *const c_void,
    watcher: super::abi::RtLevelWatcher,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        super::log::host_watch(watcher);
        RT_READY
    }))
    .unwrap_or(RT_PANICKED)
}

unsafe extern "C" fn host_log_span_new(host: *const c_void, bytes: *const u8, len: usize) -> u64 {
    catch_unwind(AssertUnwindSafe(|| {
        if bytes.is_null() {
            return 0;
        }
        let host = unsafe { host_ref(host) };
        let bytes = unsafe { std::slice::from_raw_parts(bytes, len) };
        host.log_spans.open(&host.label, bytes)
    }))
    .unwrap_or(0)
}

unsafe extern "C" fn host_log_span_record(
    host: *const c_void,
    id: u64,
    bytes: *const u8,
    len: usize,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if bytes.is_null() {
            return;
        }
        let host = unsafe { host_ref(host) };
        let bytes = unsafe { std::slice::from_raw_parts(bytes, len) };
        host.log_spans.record(id, bytes);
    }));
}

unsafe extern "C" fn host_log_span_enter(host: *const c_void, id: u64) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        unsafe { host_ref(host) }.log_spans.enter(id);
    }));
}

unsafe extern "C" fn host_log_span_exit(host: *const c_void, id: u64) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        unsafe { host_ref(host) }.log_spans.exit(id);
    }));
}

unsafe extern "C" fn host_log_span_close(host: *const c_void, id: u64) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        unsafe { host_ref(host) }.log_spans.close(id);
    }));
}
