use super::*;
use switchy_log::field::{Field, Visit};
use switchy_log::{Event, Interest, Level, LevelFilter, Metadata, SpanData, Subscriber};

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
        assert_eq!(
            filter_code(LevelFilter::from_level(level)),
            level_code(level)
        );
    }
    assert_eq!(level_of(0), None);
    assert_eq!(filter_code(LevelFilter::OFF), LEVEL_OFF);
}

/// Wants records up to `max`, and keeps what it saw.
#[derive(Clone)]
struct Capture {
    max: LevelFilter,
    seen: Arc<Mutex<Vec<Seen>>>,
}

#[derive(Debug, Clone, PartialEq)]
struct Seen {
    level: Level,
    target: String,
    fields: Vec<(String, String)>,
    /// The span the event happened in and its ancestors, innermost first:
    /// name and fields.
    spans: Vec<(String, Vec<(String, String)>)>,
}

impl Capture {
    fn new(max: LevelFilter) -> Self {
        Self {
            max,
            seen: Arc::default(),
        }
    }

    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

#[derive(Default)]
struct Text(Vec<(String, String)>);

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.push((field.name().to_owned(), format!("{value:?}")));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.push((field.name().to_owned(), value.to_owned()));
    }
}

/// A span's fields, as a capture keeps them.
struct SpanFields(Vec<(String, String)>);

impl Subscriber for Capture {
    fn interest(&self, _metadata: &Metadata<'_>) -> Interest {
        Interest::Sometimes
    }
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.max.admits(metadata.level())
    }
    fn max_level(&self) -> LevelFilter {
        self.max
    }
    fn event(&self, event: &Event<'_>) {
        let mut fields = Text::default();
        event.fields().record(&mut fields);
        let mut spans = Vec::new();
        let mut span = event.span();
        while let Some(data) = span {
            let fields = data
                .extensions()
                .get::<SpanFields>()
                .map(|fields| fields.0.clone())
                .unwrap_or_default();
            spans.push((data.metadata().name().to_owned(), fields));
            span = data.parent().cloned();
        }
        self.seen.lock().unwrap().push(Seen {
            level: event.metadata().level(),
            target: event.metadata().target().to_owned(),
            fields: fields.0,
            spans,
        });
    }
    fn new_span(&self, span: &SpanData, fields: &dyn switchy_log::field::Fields) {
        let mut text = Text::default();
        fields.record(&mut text);
        span.extensions().insert(SpanFields(text.0));
    }
    fn record(&self, span: &SpanData, fields: &dyn switchy_log::field::Fields) {
        let mut text = Text::default();
        fields.record(&mut text);
        let mut extensions = span.extensions();
        if let Some(existing) = extensions.get_mut::<SpanFields>() {
            existing.0.extend(text.0);
        }
    }
}

fn span(name: &str, level: Level, parent: LogParent) -> Vec<u8> {
    serde_json::to_vec(&LogSpan {
        name: name.to_owned(),
        level: level_code(level),
        target: "library".to_owned(),
        module_path: Some("library::work".to_owned()),
        file: Some("work.rs".to_owned()),
        line: Some(7),
        declared: vec!["job".to_owned(), "status".to_owned()],
        fields: vec![("job".to_owned(), LogValue::U64(4))],
        parent,
    })
    .unwrap()
}

fn record(message: &str, parent: LogParent) -> Vec<u8> {
    serde_json::to_vec(&LogRecord {
        level: level_code(Level::INFO),
        target: "library".to_owned(),
        module_path: Some("library::work".to_owned()),
        file: Some("work.rs".to_owned()),
        line: Some(9),
        fields: vec![("message".to_owned(), LogValue::Str(message.to_owned()))],
        parent,
    })
    .unwrap()
}

/// Held by each test that changes the subscriber: while one is scoped to a thread, the maximum
/// level of the whole process is `TRACE`.
fn subscriber_changes() -> std::sync::MutexGuard<'static, ()> {
    static CHANGES: Mutex<()> = Mutex::new(());
    lock(&CHANGES)
}

fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn library_spans_become_host_spans_with_their_fields_and_parents() {
    let _changes = subscriber_changes();
    let capture = Capture::new(LevelFilter::INFO);
    let spans = HostSpans::default();
    switchy_log::with_default(capture.clone(), || {
        let outer = spans.open("plugin.a", &span("outer", Level::INFO, LogParent::Current));
        assert_ne!(outer, 0);
        // Above the host's level: never opened, so nothing to release.
        assert_eq!(
            spans.open(
                "plugin.a",
                &span("verbose", Level::DEBUG, LogParent::Current)
            ),
            0
        );
        let inner = spans.open(
            "plugin.a",
            &span("inner", Level::INFO, LogParent::Span(outer)),
        );
        assert_ne!(inner, 0);
        spans.record(
            inner,
            &serde_json::to_vec(&vec![("status".to_owned(), LogValue::Str("ok".to_owned()))])
                .unwrap(),
        );

        // Entered: the host's current span.
        spans.enter(outer);
        spans.event("plugin.a", &record("in outer", LogParent::Current));
        spans.exit(outer);
        // Named explicitly: that span, entered or not.
        spans.event("plugin.a", &record("in inner", LogParent::Span(inner)));
        spans.event("plugin.a", &record("nowhere", LogParent::Current));
        spans.event("plugin.a", &record("root", LogParent::Root));

        spans.close(inner);
        spans.close(outer);
        assert_eq!(spans.len(), 0);
    });
    let seen = capture.take();
    let outer_fields = pairs(&[("job", "4"), ("plugin_id", "plugin.a")]);
    let inner_fields = pairs(&[("job", "4"), ("plugin_id", "plugin.a"), ("status", "ok")]);
    let message = |text: &str| pairs(&[("message", text), ("plugin_id", "plugin.a")]);
    assert_eq!(
        seen,
        [
            Seen {
                level: Level::INFO,
                target: "library".to_owned(),
                fields: message("in outer"),
                spans: vec![("outer".to_owned(), outer_fields.clone())],
            },
            Seen {
                level: Level::INFO,
                target: "library".to_owned(),
                fields: message("in inner"),
                spans: vec![
                    ("inner".to_owned(), inner_fields),
                    ("outer".to_owned(), outer_fields),
                ],
            },
            Seen {
                level: Level::INFO,
                target: "library".to_owned(),
                fields: message("nowhere"),
                spans: vec![],
            },
            Seen {
                level: Level::INFO,
                target: "library".to_owned(),
                fields: message("root"),
                spans: vec![],
            },
        ]
    );
}

#[test]
fn malformed_and_unknown_spans_are_ignored() {
    let _changes = subscriber_changes();
    let capture = Capture::new(LevelFilter::TRACE);
    let spans = HostSpans::default();
    switchy_log::with_default(capture.clone(), || {
        assert_eq!(spans.open("plugin.a", b"not json"), 0);
        spans.enter(41);
        spans.exit(41);
        spans.record(41, b"[]");
        spans.close(41);
        // An unknown parent: the host's current span.
        spans.event("plugin.a", &record("orphan", LogParent::Span(41)));
    });
    let seen = capture.take();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].spans.is_empty());
}

/// What the test watcher was told, in order.
static TOLD_LEVELS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

unsafe extern "C" fn test_watcher(level: u32) {
    TOLD_LEVELS.lock().unwrap().push(level);
}

fn told() -> Vec<u32> {
    TOLD_LEVELS.lock().unwrap().clone()
}

#[test]
fn the_host_tells_libraries_its_maximum_level_when_it_changes() {
    let _changes = subscriber_changes();
    // The host's own subscriber wants up to `info`.
    let _ = switchy_log::set_global_default(Capture::new(LevelFilter::INFO));
    let quiet = host_level();
    assert_ne!(quiet, LEVEL_TRACE);

    // Registering tells the current maximum at once.
    host_watch(test_watcher);
    assert_eq!(told(), [quiet]);
    // Unchanged: not told again.
    refresh();
    assert_eq!(told(), [quiet]);

    // A scoped subscriber may want anything: the next record a library
    // offers brings it up to date, as an explicit refresh would.
    switchy_log::with_default(Capture::new(LevelFilter::TRACE), || {
        assert_eq!(host_level(), LEVEL_TRACE);
        let _ = host_enabled(level_code(Level::TRACE), "library", None);
        assert_eq!(told(), [quiet, LEVEL_TRACE]);
        refresh();
        assert_eq!(told(), [quiet, LEVEL_TRACE]);
    });
    refresh();
    assert_eq!(told(), [quiet, LEVEL_TRACE, quiet]);
}

#[test]
fn a_library_refuses_records_above_the_level_it_heard() {
    heard(2);
    assert_eq!(host_level_heard(), 2);
    assert!(host_admits(1));
    assert!(host_admits(2));
    assert!(!host_admits(3));
    heard(LEVEL_OFF);
    assert!(!host_admits(1));
    // An unknown code is the most verbose.
    heard(99);
    assert_eq!(host_level_heard(), LEVEL_TRACE);
    assert!(host_admits(LEVEL_TRACE));
}

#[test]
fn records_of_libraries_older_than_span_forwarding_still_decode() {
    let old = br#"{"level":3,"target":"t","module_path":null,"file":null,"line":null,"fields":[]}"#;
    let record: LogRecord = serde_json::from_slice(old).unwrap();
    assert_eq!(record.parent, LogParent::Current);
}

#[test]
fn log_table_entries_extend_the_frozen_prefix() {
    use super::super::abi::PlugRtV1;
    use std::mem::{offset_of, size_of};
    let word = size_of::<usize>();
    let after_log_event = offset_of!(PlugRtV1, log_event) + word;
    assert_eq!(offset_of!(PlugRtV1, log_watch), after_log_event);
    assert_eq!(offset_of!(PlugRtV1, log_span_new), after_log_event + word);
    assert_eq!(
        offset_of!(PlugRtV1, log_span_record),
        after_log_event + 2 * word
    );
    assert_eq!(
        offset_of!(PlugRtV1, log_span_enter),
        after_log_event + 3 * word
    );
    assert_eq!(
        offset_of!(PlugRtV1, log_span_exit),
        after_log_event + 4 * word
    );
    assert_eq!(
        offset_of!(PlugRtV1, log_span_close),
        after_log_event + 5 * word
    );
    assert_eq!(
        offset_of!(PlugRtV1, clock_now_ns),
        after_log_event + 6 * word
    );
    if usize::BITS == 64 {
        assert_eq!(offset_of!(PlugRtV1, log_enabled), 312);
        assert_eq!(offset_of!(PlugRtV1, log_event), 320);
    }
}
