//! A dynamic library's log records and spans, written by the host's logger.
//!
//! `switchy_log`, `log` and `tracing` each keep one subscriber (or logger)
//! per image, and a dynamic library has its own copy of each crate, so
//! nothing the host installed reaches records made inside the library. When
//! the host installs its plug-rt table, the library's `switchy_log` gets a
//! [`HostLog`] subscriber, and (in dynamic builds) the library's `log` and
//! `tracing` crates get `switchy_log`'s bridges, so records of all three reach
//! [`HostLog`] as they reach the host's subscriber in a bundled build.
//!
//! [`HostLog`] asks the host's subscriber whether each record is wanted
//! (`log_enabled`, with the record's own level, target and module path, so
//! the host's filter decides exactly as it would for a bundled plugin's
//! record) and hands it over encoded (`log_event`). The host writes it with
//! the same metadata and fields through its own subscriber, adding
//! `plugin_id`: the plugin of the library whose table carried it, never a
//! name the library supplies.
//!
//! Spans opened inside a library become host spans (`log_span_new`), with the
//! same name, target, level, location and fields (plus `plugin_id`), the
//! library span they were opened in as their parent (the host's current span
//! when there is none), and fields recorded later (`log_span_record`).
//! Entering and exiting one enters and exits the host span on the same
//! thread (`log_span_enter`, `log_span_exit`), so the host's span stack holds
//! host and library spans in the order they were entered, as it does for a
//! bundled plugin; dropping the library's last handle closes it
//! (`log_span_close`). An event names the library span it happened in (the
//! host's current span when there is none).
//!
//! The library keeps the host's maximum level (`log_watch`: the host tells it
//! at installation and whenever the maximum changes, see [`refresh`]): a
//! record above it is refused inside the library without crossing the
//! boundary, through the `log` crate's maximum level and `tracing`'s call-site
//! interest (both rebuilt when the maximum changes), and in `switchy_log`'s
//! subscriber. Records within it ask the host each time, so a filter the host
//! changes at run time applies to libraries at once.
//!
//! Field names and span call sites must be `'static` on the host; they are
//! interned (see [`MAX_INTERNED_FIELD_NAMES`] and
//! [`MAX_INTERNED_SPAN_CALLSITES`]).
use super::abi::{RtLevelWatcher, RtStr};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// How many distinct field names the host interns from all libraries in a
/// process, each at most [`MAX_FIELD_NAME_BYTES`] long. A field whose name
/// does not fit (a library naming fields dynamically) is written as
/// `name=value` text under the [`OVERFLOW_FIELD`] field instead, so the
/// memory interning takes is bounded.
pub const MAX_INTERNED_FIELD_NAMES: usize = 4096;
/// The longest field name the host interns.
pub const MAX_FIELD_NAME_BYTES: usize = 128;
/// How many distinct span call sites (name, target, level, location and
/// declared fields) the host interns from all libraries in a process. A span
/// of a call site beyond it is not opened on the host; its events are written
/// in its nearest forwarded ancestor (or the host's current span).
pub const MAX_INTERNED_SPAN_CALLSITES: usize = 4096;
/// The field a name the interner refused is written under.
pub const OVERFLOW_FIELD: &str = "dylib.field";
/// The field naming the plugin whose library made the record.
pub const PLUGIN_ID_FIELD: &str = "plugin_id";
/// A maximum level code: nothing is wanted.
pub const LEVEL_OFF: u32 = 0;
/// A maximum level code: everything is wanted (the most verbose level).
pub const LEVEL_TRACE: u32 = 5;

/// One field value, by the kind `switchy_log` reported it as.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum LogValue {
    Debug(String),
    Str(String),
    I64(i64),
    U64(u64),
    I128(i128),
    U128(u128),
    Bool(bool),
    F64(f64),
}

/// The span a library's event or span belongs to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LogParent {
    /// The calling thread's current span on the host (whose stack holds the
    /// library's entered spans too).
    #[default]
    Current,
    /// No span.
    Root,
    /// A span the library opened: `log_span_new`'s id.
    Span(u64),
}

/// One record made inside a library.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LogRecord {
    pub level: u32,
    pub target: String,
    pub module_path: Option<String>,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub fields: Vec<(String, LogValue)>,
    /// Absent from records of libraries older than span forwarding.
    #[serde(default)]
    pub parent: LogParent,
}

/// One span opened inside a library.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LogSpan {
    pub name: String,
    pub level: u32,
    pub target: String,
    pub module_path: Option<String>,
    pub file: Option<String>,
    pub line: Option<u32>,
    /// Every field the call site declares, recorded now or later.
    pub declared: Vec<String>,
    /// The fields recorded when it was opened.
    pub fields: Vec<(String, LogValue)>,
    pub parent: LogParent,
}

pub(crate) const fn level_code(level: switchy_log::Level) -> u32 {
    match level {
        switchy_log::Level::ERROR => 1,
        switchy_log::Level::WARN => 2,
        switchy_log::Level::INFO => 3,
        switchy_log::Level::DEBUG => 4,
        _ => LEVEL_TRACE,
    }
}

pub(crate) const fn level_of(code: u32) -> Option<switchy_log::Level> {
    match code {
        1 => Some(switchy_log::Level::ERROR),
        2 => Some(switchy_log::Level::WARN),
        3 => Some(switchy_log::Level::INFO),
        4 => Some(switchy_log::Level::DEBUG),
        LEVEL_TRACE => Some(switchy_log::Level::TRACE),
        _ => None,
    }
}

/// The code of a maximum level: [`LEVEL_OFF`], or its most verbose level's.
pub(crate) const fn filter_code(filter: switchy_log::LevelFilter) -> u32 {
    match filter.into_level() {
        Some(level) => level_code(level),
        None => LEVEL_OFF,
    }
}

const fn opt(value: Option<&str>) -> RtStr {
    match value {
        Some(value) => RtStr::new(value),
        None => RtStr {
            ptr: std::ptr::null(),
            len: 0,
        },
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Library side.
// ---------------------------------------------------------------------------

/// The host logger's maximum level as this image last heard it. The most
/// verbose until the host answers, so nothing is lost before it does.
static HOST_LEVEL: AtomicU32 = AtomicU32::new(LEVEL_TRACE);

/// Whether the host's maximum level admits records of level code `level`:
/// the library's first check, made without crossing the boundary.
#[must_use]
pub fn host_admits(level: u32) -> bool {
    level <= HOST_LEVEL.load(Ordering::Relaxed)
}

/// The host logger's maximum level code as this image last heard it.
#[must_use]
pub fn host_level_heard() -> u32 {
    HOST_LEVEL.load(Ordering::Relaxed)
}

/// The library's level watcher (`log_watch`): the host calls it with its
/// new maximum level code.
unsafe extern "C" fn level_changed(level: u32) {
    let _ = std::panic::catch_unwind(|| heard(level));
}

fn heard(level: u32) {
    HOST_LEVEL.store(level.min(LEVEL_TRACE), Ordering::Relaxed);
    #[cfg(bmux_plugin_dylib)]
    bridges::level_changed();
}

/// Collects fields by kind.
#[derive(Default)]
struct Collect(Vec<(String, LogValue)>);

impl switchy_log::field::Visit for Collect {
    fn record_debug(&mut self, field: &switchy_log::field::Field, value: &dyn fmt::Debug) {
        self.0.push((
            field.name().to_owned(),
            LogValue::Debug(format!("{value:?}")),
        ));
    }
    fn record_str(&mut self, field: &switchy_log::field::Field, value: &str) {
        self.0
            .push((field.name().to_owned(), LogValue::Str(value.to_owned())));
    }
    fn record_i64(&mut self, field: &switchy_log::field::Field, value: i64) {
        self.0.push((field.name().to_owned(), LogValue::I64(value)));
    }
    fn record_u64(&mut self, field: &switchy_log::field::Field, value: u64) {
        self.0.push((field.name().to_owned(), LogValue::U64(value)));
    }
    fn record_i128(&mut self, field: &switchy_log::field::Field, value: i128) {
        self.0
            .push((field.name().to_owned(), LogValue::I128(value)));
    }
    fn record_u128(&mut self, field: &switchy_log::field::Field, value: u128) {
        self.0
            .push((field.name().to_owned(), LogValue::U128(value)));
    }
    fn record_bool(&mut self, field: &switchy_log::field::Field, value: bool) {
        self.0
            .push((field.name().to_owned(), LogValue::Bool(value)));
    }
    fn record_f64(&mut self, field: &switchy_log::field::Field, value: f64) {
        self.0.push((field.name().to_owned(), LogValue::F64(value)));
    }
}

fn collect(fields: &dyn switchy_log::field::Fields) -> Vec<(String, LogValue)> {
    let mut collected = Collect::default();
    fields.record(&mut collected);
    collected.0
}

/// The host span a library span was opened as.
struct HostSpan {
    id: u64,
    client: &'static super::guest::Client,
}

impl Drop for HostSpan {
    fn drop(&mut self) {
        self.client.log_span_close(self.id);
    }
}

fn host_span_id(span: &switchy_log::SpanData) -> Option<u64> {
    span.extensions().get::<HostSpan>().map(|span| span.id)
}

/// The nearest of `span` and its ancestors the host opened, or the host's
/// current span.
fn forwarded_parent(mut span: Option<&Arc<switchy_log::SpanData>>) -> LogParent {
    while let Some(data) = span {
        if let Some(id) = host_span_id(data) {
            return LogParent::Span(id);
        }
        span = data.parent();
    }
    LogParent::Current
}

/// Encode one event as the host's `log_event` takes it.
#[must_use]
pub fn encode(event: &switchy_log::Event<'_>) -> Vec<u8> {
    let metadata = event.metadata();
    let record = LogRecord {
        level: level_code(metadata.level()),
        target: metadata.target().to_owned(),
        module_path: metadata.module_path().map(str::to_owned),
        file: metadata.file().map(str::to_owned),
        line: metadata.line(),
        fields: collect(event.fields()),
        parent: forwarded_parent(event.span().as_ref()),
    };
    serde_json::to_vec(&record).unwrap_or_default()
}

/// Encode one new span as the host's `log_span_new` takes it.
#[must_use]
pub fn encode_span(
    span: &switchy_log::SpanData,
    fields: &dyn switchy_log::field::Fields,
) -> Vec<u8> {
    let metadata = span.metadata();
    let record = LogSpan {
        name: metadata.name().to_owned(),
        level: level_code(metadata.level()),
        target: metadata.target().to_owned(),
        module_path: metadata.module_path().map(str::to_owned),
        file: metadata.file().map(str::to_owned),
        line: metadata.line(),
        declared: metadata
            .fields()
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        fields: collect(fields),
        parent: forwarded_parent(span.parent()),
    };
    serde_json::to_vec(&record).unwrap_or_default()
}

/// The subscriber of a library's `switchy_log`: every record and span goes to
/// the host's logger through `client`'s table.
pub struct HostLog {
    pub(crate) client: &'static super::guest::Client,
}

impl switchy_log::Subscriber for HostLog {
    fn interest(&self, _metadata: &switchy_log::Metadata<'_>) -> switchy_log::Interest {
        // `switchy_log` would keep any other answer while the library runs,
        // and the host's filter may change meanwhile: `enabled` decides.
        switchy_log::Interest::Sometimes
    }

    fn enabled(&self, metadata: &switchy_log::Metadata<'_>) -> bool {
        let level = level_code(metadata.level());
        host_admits(level)
            && self.client.log_enabled(
                level,
                RtStr::new(metadata.target()),
                opt(metadata.module_path()),
            )
    }

    fn max_level(&self) -> switchy_log::LevelFilter {
        // `switchy_log` reads this once, at installation; `enabled` checks
        // the host's current maximum first instead.
        switchy_log::LevelFilter::TRACE
    }

    fn event(&self, event: &switchy_log::Event<'_>) {
        self.client.log_event(&encode(event));
    }

    fn new_span(&self, span: &switchy_log::SpanData, fields: &dyn switchy_log::field::Fields) {
        let id = self.client.log_span_new(&encode_span(span, fields));
        if id != 0 {
            span.extensions().insert(HostSpan {
                id,
                client: self.client,
            });
        }
    }

    fn record(&self, span: &switchy_log::SpanData, fields: &dyn switchy_log::field::Fields) {
        if let Some(id) = host_span_id(span) {
            let fields = serde_json::to_vec(&collect(fields)).unwrap_or_default();
            self.client.log_span_record(id, &fields);
        }
    }

    fn enter(&self, span: &switchy_log::SpanData) {
        if let Some(id) = host_span_id(span) {
            self.client.log_span_enter(id);
        }
    }

    fn exit(&self, span: &switchy_log::SpanData) {
        if let Some(id) = host_span_id(span) {
            self.client.log_span_exit(id);
        }
    }
}

/// Library side, at table installation: send this image's records to the
/// host's logger. A subscriber the library installed first keeps its
/// records (and the host's level is then not applied to them).
pub(crate) fn install(client: &'static super::guest::Client) {
    let forwarded = switchy_log::set_global_default(HostLog { client }).is_ok();
    #[cfg(bmux_plugin_dylib)]
    bridges::install(forwarded);
    if forwarded {
        client.log_watch(level_changed);
    }
}

/// The `log` and `tracing` crates of a dynamic library, sent to its
/// `switchy_log` (and so to the host) through `switchy_log`'s bridges.
#[cfg(bmux_plugin_dylib)]
mod bridges {
    use super::{HOST_LEVEL, LEVEL_OFF, host_admits};
    use std::sync::atomic::{AtomicBool, Ordering};
    use switchy_log::tracing_bridge::TracingBridge;
    use tracing_core::span::{Attributes, Current, Id, Record};
    use tracing_core::subscriber::Interest;
    use tracing_core::{Event, LevelFilter, Metadata};

    /// Whether this image's `log` logger is the bridge (not one the library
    /// installed first), so the host's maximum applies to it.
    static LOG_BRIDGED: AtomicBool = AtomicBool::new(false);

    pub(super) fn install(forwarded: bool) {
        let logged = switchy_log::log_bridge::LogBridge::init().is_ok();
        LOG_BRIDGED.store(logged && forwarded, Ordering::Relaxed);
        let dispatch = if forwarded {
            tracing_core::Dispatch::new(Gated(TracingBridge::default()))
        } else {
            tracing_core::Dispatch::new(TracingBridge::default())
        };
        let _ = tracing_core::dispatcher::set_global_default(dispatch);
    }

    /// The host's maximum changed: rebuild what caches it.
    pub(super) fn level_changed() {
        if LOG_BRIDGED.load(Ordering::Relaxed) {
            log::set_max_level(log_filter(HOST_LEVEL.load(Ordering::Relaxed)));
        }
        tracing_core::callsite::rebuild_interest_cache();
    }

    const fn log_filter(level: u32) -> log::LevelFilter {
        match level {
            LEVEL_OFF => log::LevelFilter::Off,
            1 => log::LevelFilter::Error,
            2 => log::LevelFilter::Warn,
            3 => log::LevelFilter::Info,
            4 => log::LevelFilter::Debug,
            _ => log::LevelFilter::Trace,
        }
    }

    const fn tracing_filter(level: u32) -> LevelFilter {
        match level {
            LEVEL_OFF => LevelFilter::OFF,
            1 => LevelFilter::ERROR,
            2 => LevelFilter::WARN,
            3 => LevelFilter::INFO,
            4 => LevelFilter::DEBUG,
            _ => LevelFilter::TRACE,
        }
    }

    fn code(level: tracing_core::Level) -> u32 {
        match level {
            tracing_core::Level::ERROR => 1,
            tracing_core::Level::WARN => 2,
            tracing_core::Level::INFO => 3,
            tracing_core::Level::DEBUG => 4,
            _ => super::LEVEL_TRACE,
        }
    }

    /// `switchy_log`'s `tracing` bridge, behind the host's maximum level:
    /// call sites above it are never wanted (until the maximum changes and
    /// `tracing` asks again).
    struct Gated(TracingBridge);

    impl tracing_core::Subscriber for Gated {
        fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
            if host_admits(code(*metadata.level())) {
                self.0.register_callsite(metadata)
            } else {
                Interest::never()
            }
        }

        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            host_admits(code(*metadata.level())) && self.0.enabled(metadata)
        }

        fn max_level_hint(&self) -> Option<LevelFilter> {
            Some(tracing_filter(HOST_LEVEL.load(Ordering::Relaxed)))
        }

        fn new_span(&self, attributes: &Attributes<'_>) -> Id {
            self.0.new_span(attributes)
        }

        fn record(&self, span: &Id, values: &Record<'_>) {
            self.0.record(span, values);
        }

        fn record_follows_from(&self, span: &Id, follows: &Id) {
            self.0.record_follows_from(span, follows);
        }

        fn event(&self, event: &Event<'_>) {
            self.0.event(event);
        }

        fn enter(&self, span: &Id) {
            self.0.enter(span);
        }

        fn exit(&self, span: &Id) {
            self.0.exit(span);
        }

        fn clone_span(&self, id: &Id) -> Id {
            self.0.clone_span(id)
        }

        fn try_close(&self, id: Id) -> bool {
            self.0.try_close(id)
        }

        fn current_span(&self) -> Current {
            self.0.current_span()
        }
    }
}

// ---------------------------------------------------------------------------
// Host side.
// ---------------------------------------------------------------------------

/// The libraries' level watchers, each with the maximum it was last told.
// simulation-safe: host-only logging bookkeeping, never reached by a simulated run
static WATCHERS: Mutex<Vec<(RtLevelWatcher, u32)>> = Mutex::new(Vec::new());

/// The maximum the watchers were last brought up to date with.
static TOLD: AtomicU32 = AtomicU32::new(u32::MAX);

/// The host logger's maximum level code now.
fn host_level() -> u32 {
    filter_code(switchy_log::max_level())
}

/// Host side: register a library's level watcher, telling it the current
/// maximum before returning.
pub(crate) fn host_watch(watcher: RtLevelWatcher) {
    let mut watchers = lock(&WATCHERS);
    let level = host_level();
    // Told under the lock, so a concurrent `refresh` cannot be overtaken.
    unsafe { watcher(level) };
    watchers.push((watcher, level));
}

/// Tell every installed library the host logger's current maximum level, so
/// records above it are refused inside the library and records within it
/// are offered again.
///
/// Installing a table does this, and so does every record a library hands
/// over; a host that changes its logger (installs a subscriber, or enters a
/// scoped one with `switchy_log::with_default`) after libraries were loaded,
/// and before they hand over anything, calls it.
pub fn refresh() {
    let mut watchers = lock(&WATCHERS);
    let level = host_level();
    TOLD.store(level, Ordering::Relaxed);
    for (watcher, told) in watchers.iter_mut() {
        if *told != level {
            *told = level;
            // Under the lock, so libraries hear changes in order. A watcher
            // only rebuilds the library's own caches: it never calls back.
            unsafe { watcher(level) };
        }
    }
}

/// [`refresh`], when the host's maximum changed since the last one.
fn refresh_if_changed() {
    if TOLD.load(Ordering::Relaxed) != host_level() {
        refresh();
    }
}

/// Host side: whether the host's subscriber wants a library's record.
pub(crate) fn host_enabled(level: u32, target: &str, module_path: Option<&str>) -> bool {
    refresh_if_changed();
    let Some(level) = level_of(level) else {
        return false;
    };
    switchy_log::level_enabled(level)
        && switchy_log::dispatch::enabled(&switchy_log::Metadata::new(
            "dylib event",
            target,
            level,
            module_path,
            None,
            None,
            &[],
            switchy_log::Kind::Event,
        ))
}

/// Interned field names, bounded (see [`MAX_INTERNED_FIELD_NAMES`]).
// simulation-safe: host-only logging bookkeeping, never reached by a simulated run
static FIELD_NAMES: Mutex<std::collections::BTreeSet<&'static str>> =
    Mutex::new(std::collections::BTreeSet::new());

/// The interned `'static` copy of `name`, or `None` when the interner is
/// full or the name too long.
pub(crate) fn intern(name: &str) -> Option<&'static str> {
    if name.len() > MAX_FIELD_NAME_BYTES {
        return None;
    }
    let mut names = lock(&FIELD_NAMES);
    if let Some(existing) = names.get(name) {
        return Some(existing);
    }
    if names.len() >= MAX_INTERNED_FIELD_NAMES {
        return None;
    }
    let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
    names.insert(leaked);
    Some(leaked)
}

/// A span call site, as interned.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct SpanKey {
    name: String,
    target: String,
    level: u32,
    module_path: Option<String>,
    file: Option<String>,
    line: Option<u32>,
    declared: Vec<String>,
}

/// Interned span call sites, bounded (see [`MAX_INTERNED_SPAN_CALLSITES`]).
// simulation-safe: host-only logging bookkeeping, never reached by a simulated run
static SPAN_CALLSITES: Mutex<BTreeMap<SpanKey, &'static switchy_log::Metadata<'static>>> =
    Mutex::new(BTreeMap::new());

fn leak(text: &str) -> &'static str {
    Box::leak(text.to_owned().into_boxed_str())
}

/// The host's `'static` description of a library span's call site: its
/// declared fields (those the interner refused under [`OVERFLOW_FIELD`]) and
/// [`PLUGIN_ID_FIELD`]. `None` once [`MAX_INTERNED_SPAN_CALLSITES`] are
/// interned.
fn span_metadata(
    span: &LogSpan,
    level: switchy_log::Level,
) -> Option<&'static switchy_log::Metadata<'static>> {
    let key = SpanKey {
        name: span.name.clone(),
        target: span.target.clone(),
        level: span.level,
        module_path: span.module_path.clone(),
        file: span.file.clone(),
        line: span.line,
        declared: span.declared.clone(),
    };
    let mut callsites = lock(&SPAN_CALLSITES);
    if let Some(metadata) = callsites.get(&key) {
        return Some(metadata);
    }
    if callsites.len() >= MAX_INTERNED_SPAN_CALLSITES {
        return None;
    }
    let mut fields: Vec<&'static str> = Vec::with_capacity(span.declared.len() + 2);
    let mut overflow = false;
    for name in &span.declared {
        match intern(name) {
            Some(name) => fields.push(name),
            None => overflow = true,
        }
    }
    if overflow {
        fields.push(OVERFLOW_FIELD);
    }
    fields.push(PLUGIN_ID_FIELD);
    let metadata: &'static switchy_log::Metadata<'static> =
        Box::leak(Box::new(switchy_log::Metadata::new(
            leak(&span.name),
            leak(&span.target),
            level,
            span.module_path.as_deref().map(leak),
            span.file.as_deref().map(leak),
            span.line,
            Box::leak(fields.into_boxed_slice()),
            switchy_log::Kind::Span,
        )));
    callsites.insert(key, metadata);
    Some(metadata)
}

/// A value recorded through its rendered `Debug` text, written unquoted.
struct Rendered(String);

impl fmt::Debug for Rendered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl switchy_log::field::Value for Rendered {
    fn record(
        &self,
        field: &switchy_log::field::Field,
        visitor: &mut dyn switchy_log::field::Visit,
    ) {
        visitor.record_debug(field, self);
    }
}

impl switchy_log::field::Value for LogValue {
    fn record(
        &self,
        field: &switchy_log::field::Field,
        visitor: &mut dyn switchy_log::field::Visit,
    ) {
        match self {
            Self::Debug(text) => visitor.record_debug(field, &Rendered(text.clone())),
            Self::Str(text) => visitor.record_str(field, text),
            Self::I64(value) => visitor.record_i64(field, *value),
            Self::U64(value) => visitor.record_u64(field, *value),
            Self::I128(value) => visitor.record_i128(field, *value),
            Self::U128(value) => visitor.record_u128(field, *value),
            Self::Bool(value) => visitor.record_bool(field, *value),
            Self::F64(value) => visitor.record_f64(field, *value),
        }
    }
}

fn render(value: &LogValue) -> String {
    match value {
        LogValue::Debug(text) => text.clone(),
        LogValue::Str(text) => format!("{text:?}"),
        LogValue::I64(value) => value.to_string(),
        LogValue::U64(value) => value.to_string(),
        LogValue::I128(value) => value.to_string(),
        LogValue::U128(value) => value.to_string(),
        LogValue::Bool(value) => value.to_string(),
        LogValue::F64(value) => value.to_string(),
    }
}

/// A library's fields as the host writes them: interned names, the rest as
/// text under [`OVERFLOW_FIELD`], then `plugin_id` when given.
struct Values {
    names: Vec<&'static str>,
    values: Vec<Box<dyn switchy_log::field::Value>>,
}

impl Values {
    fn new(fields: Vec<(String, LogValue)>, plugin_id: Option<&str>) -> Self {
        let mut names: Vec<&'static str> = Vec::with_capacity(fields.len() + 2);
        let mut values: Vec<Box<dyn switchy_log::field::Value>> =
            Vec::with_capacity(fields.len() + 2);
        let mut overflow = Vec::new();
        for (name, value) in fields {
            match intern(&name) {
                Some(name) => {
                    names.push(name);
                    values.push(Box::new(value));
                }
                None => overflow.push(format!("{name}={}", render(&value))),
            }
        }
        if !overflow.is_empty() {
            names.push(OVERFLOW_FIELD);
            values.push(Box::new(Rendered(overflow.join(" "))));
        }
        if let Some(plugin_id) = plugin_id {
            names.push(PLUGIN_ID_FIELD);
            values.push(Box::new(plugin_id.to_owned()));
        }
        Self { names, values }
    }

    fn with<R>(&self, f: impl FnOnce(&switchy_log::field::ValueSet<'_>) -> R) -> R {
        let values: Vec<&dyn switchy_log::field::Value> =
            self.values.iter().map(AsRef::as_ref).collect();
        f(&switchy_log::field::ValueSet::new(&self.names, &values))
    }
}

/// The host spans one library opened, by id.
#[derive(Default)]
pub(crate) struct HostSpans {
    spans: Mutex<HashMap<u64, switchy_log::Span>>,
    next: AtomicU64,
}

impl HostSpans {
    fn get(&self, id: u64) -> Option<Arc<switchy_log::SpanData>> {
        lock(&self.spans)
            .get(&id)
            .and_then(|span| span.data().cloned())
    }

    fn insert(&self, span: switchy_log::Span) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        lock(&self.spans).insert(id, span);
        id
    }

    /// Open spans (for tests).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        lock(&self.spans).len()
    }

    /// Host side: open a library's encoded [`LogSpan`] attributed to
    /// `plugin_id`; its id, or 0 when the host's subscriber does not want it
    /// (or it is malformed).
    pub(crate) fn open(&self, plugin_id: &str, bytes: &[u8]) -> u64 {
        refresh_if_changed();
        let Ok(span) = serde_json::from_slice::<LogSpan>(bytes) else {
            return 0;
        };
        let Some(level) = level_of(span.level) else {
            return 0;
        };
        if !switchy_log::level_enabled(level) {
            return 0;
        }
        let Some(metadata) = span_metadata(&span, level) else {
            return 0;
        };
        if !switchy_log::dispatch::enabled(metadata) {
            return 0;
        }
        let parent = match span.parent {
            LogParent::Current => switchy_log::span::current_span(),
            LogParent::Root => None,
            LogParent::Span(id) => self.get(id).or_else(switchy_log::span::current_span),
        };
        let values = Values::new(span.fields, Some(plugin_id));
        let opened = values.with(|fields| switchy_log::Span::new(metadata, fields, parent));
        if opened.is_none() {
            return 0;
        }
        self.insert(opened)
    }

    /// Host side: record encoded fields on span `id`.
    pub(crate) fn record(&self, id: u64, bytes: &[u8]) {
        let Ok(fields) = serde_json::from_slice::<Vec<(String, LogValue)>>(bytes) else {
            return;
        };
        if let Some(span) = self.get(id) {
            Values::new(fields, None).with(|fields| switchy_log::span::record(&span, fields));
        }
    }

    /// Host side: span `id` became the calling thread's current span.
    pub(crate) fn enter(&self, id: u64) {
        if let Some(span) = self.get(id) {
            switchy_log::span::enter(&span);
        }
    }

    /// Host side: span `id` stopped being the calling thread's current span.
    pub(crate) fn exit(&self, id: u64) {
        if let Some(span) = self.get(id) {
            switchy_log::span::exit(&span);
        }
    }

    /// Host side: the library dropped span `id`.
    pub(crate) fn close(&self, id: u64) {
        let closed = lock(&self.spans).remove(&id);
        drop(closed);
    }

    /// Host side: write a library's record through the host's subscriber,
    /// attributed to `plugin_id`. Malformed records are dropped.
    pub(crate) fn event(&self, plugin_id: &str, bytes: &[u8]) {
        refresh_if_changed();
        let Ok(record) = serde_json::from_slice::<LogRecord>(bytes) else {
            return;
        };
        let Some(level) = level_of(record.level) else {
            return;
        };
        let values = Values::new(record.fields, Some(plugin_id));
        let metadata = switchy_log::Metadata::new(
            "dylib event",
            &record.target,
            level,
            record.module_path.as_deref(),
            record.file.as_deref(),
            record.line,
            &values.names,
            switchy_log::Kind::Event,
        );
        if !(switchy_log::level_enabled(level) && switchy_log::dispatch::enabled(&metadata)) {
            return;
        }
        let explicit = match record.parent {
            LogParent::Span(id) => self.get(id),
            LogParent::Current | LogParent::Root => None,
        };
        let parent = match (&explicit, record.parent) {
            (Some(span), _) => switchy_log::Parent::Explicit(span),
            (None, LogParent::Root) => switchy_log::Parent::Root,
            (None, _) => switchy_log::Parent::Current,
        };
        values.with(|fields| switchy_log::dispatch::event_in(&metadata, fields, parent));
    }
}

#[cfg(test)]
#[path = "log_tests.rs"]
mod tests;
