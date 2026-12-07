//! A dynamic library's log records, written by the host's logger.
//!
//! `switchy_log` keeps one subscriber per image, and a dynamic library has
//! its own copy of the crate, so nothing the host installed reaches records
//! made inside the library. When the host installs its plug-rt table, the
//! library's `switchy_log` gets a [`HostLog`] subscriber instead, which asks
//! the host's subscriber whether each record is wanted (`log_enabled`, with
//! the record's own level, target and module path, so the host's filter
//! decides exactly as it would for a bundled plugin's record) and hands it
//! over encoded (`log_event`). The host writes it with the same metadata and
//! fields through its own subscriber, adding `plugin_id`: the plugin of the
//! library whose table carried it, never a name the library supplies.
//!
//! Every enabled-check of a library's record asks the host (its interest is
//! never cached in the library), so a filter the host changes at run time
//! applies to libraries at once. Spans opened inside a library are not
//! forwarded: its events reach the host in the host's current span.
//!
//! Field names must be `'static` on the host; they are interned (see
//! [`MAX_INTERNED_FIELD_NAMES`]).
use super::abi::RtStr;
use std::fmt;

/// How many distinct field names the host interns from all libraries in a
/// process, each at most [`MAX_FIELD_NAME_BYTES`] long. A field whose name
/// does not fit (a library naming fields dynamically) is written as
/// `name=value` text under the [`OVERFLOW_FIELD`] field instead, so the
/// memory interning takes is bounded.
pub const MAX_INTERNED_FIELD_NAMES: usize = 4096;
/// The longest field name the host interns.
pub const MAX_FIELD_NAME_BYTES: usize = 128;
/// The field a name the interner refused is written under.
pub const OVERFLOW_FIELD: &str = "dylib.field";
/// The field naming the plugin whose library made the record.
pub const PLUGIN_ID_FIELD: &str = "plugin_id";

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

/// One record made inside a library.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LogRecord {
    pub level: u32,
    pub target: String,
    pub module_path: Option<String>,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub fields: Vec<(String, LogValue)>,
}

pub(crate) const fn level_code(level: switchy_log::Level) -> u32 {
    match level {
        switchy_log::Level::ERROR => 1,
        switchy_log::Level::WARN => 2,
        switchy_log::Level::INFO => 3,
        switchy_log::Level::DEBUG => 4,
        _ => 5,
    }
}

pub(crate) const fn level_of(code: u32) -> Option<switchy_log::Level> {
    match code {
        1 => Some(switchy_log::Level::ERROR),
        2 => Some(switchy_log::Level::WARN),
        3 => Some(switchy_log::Level::INFO),
        4 => Some(switchy_log::Level::DEBUG),
        5 => Some(switchy_log::Level::TRACE),
        _ => None,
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

/// Collects an event's fields by kind.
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

/// Encode one event as the host's `log_event` takes it.
#[must_use]
pub fn encode(event: &switchy_log::Event<'_>) -> Vec<u8> {
    let metadata = event.metadata();
    let mut fields = Collect::default();
    event.fields().record(&mut fields);
    let record = LogRecord {
        level: level_code(metadata.level()),
        target: metadata.target().to_owned(),
        module_path: metadata.module_path().map(str::to_owned),
        file: metadata.file().map(str::to_owned),
        line: metadata.line(),
        fields: fields.0,
    };
    serde_json::to_vec(&record).unwrap_or_default()
}

/// The subscriber of a library's `switchy_log`: every record goes to the
/// host's logger through `client`'s table.
pub struct HostLog {
    pub(crate) client: &'static super::guest::Client,
}

impl switchy_log::Subscriber for HostLog {
    fn interest(&self, _metadata: &switchy_log::Metadata<'_>) -> switchy_log::Interest {
        // Asked each time: the host's filter may change while the library runs.
        switchy_log::Interest::Sometimes
    }

    fn enabled(&self, metadata: &switchy_log::Metadata<'_>) -> bool {
        self.client.log_enabled(
            level_code(metadata.level()),
            RtStr::new(metadata.target()),
            opt(metadata.module_path()),
        )
    }

    fn max_level(&self) -> switchy_log::LevelFilter {
        switchy_log::LevelFilter::TRACE
    }

    fn event(&self, event: &switchy_log::Event<'_>) {
        self.client.log_event(&encode(event));
    }

    fn new_span(&self, _span: &switchy_log::SpanData, _fields: &dyn switchy_log::field::Fields) {}

    fn record(&self, _span: &switchy_log::SpanData, _fields: &dyn switchy_log::field::Fields) {}
}

/// Host side: whether the host's subscriber wants a library's record.
pub(crate) fn host_enabled(level: u32, target: &str, module_path: Option<&str>) -> bool {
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
static FIELD_NAMES: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The interned `'static` copy of `name`, or `None` when the interner is
/// full or the name too long.
pub(crate) fn intern(name: &str) -> Option<&'static str> {
    if name.len() > MAX_FIELD_NAME_BYTES {
        return None;
    }
    let mut names = FIELD_NAMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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

/// Host side: write a library's record through the host's subscriber,
/// attributed to `plugin_id`. Malformed records are dropped.
pub(crate) fn host_event(plugin_id: &str, bytes: &[u8]) {
    let Ok(record) = serde_json::from_slice::<LogRecord>(bytes) else {
        return;
    };
    let Some(level) = level_of(record.level) else {
        return;
    };
    let mut names: Vec<&'static str> = Vec::with_capacity(record.fields.len() + 2);
    let mut values: Vec<Box<dyn switchy_log::field::Value>> =
        Vec::with_capacity(record.fields.len() + 2);
    let mut overflow = Vec::new();
    for (name, value) in record.fields {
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
    names.push(PLUGIN_ID_FIELD);
    values.push(Box::new(plugin_id.to_owned()));
    let metadata = switchy_log::Metadata::new(
        "dylib event",
        &record.target,
        level,
        record.module_path.as_deref(),
        record.file.as_deref(),
        record.line,
        &names,
        switchy_log::Kind::Event,
    );
    if !(switchy_log::level_enabled(level) && switchy_log::dispatch::enabled(&metadata)) {
        return;
    }
    let values: Vec<&dyn switchy_log::field::Value> = values.iter().map(AsRef::as_ref).collect();
    switchy_log::dispatch::event(
        &metadata,
        &switchy_log::field::ValueSet::new(&names, &values),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interning_is_bounded_and_deduplicated() {
        let first = intern("interning.test.name").unwrap();
        let second = intern("interning.test.name").unwrap();
        assert!(std::ptr::eq(first, second));
        assert!(intern(&"x".repeat(MAX_FIELD_NAME_BYTES + 1)).is_none());
    }

    #[test]
    fn levels_round_trip() {
        for level in [
            switchy_log::Level::ERROR,
            switchy_log::Level::WARN,
            switchy_log::Level::INFO,
            switchy_log::Level::DEBUG,
            switchy_log::Level::TRACE,
        ] {
            assert_eq!(level_of(level_code(level)), Some(level));
        }
        assert_eq!(level_of(0), None);
    }
}
