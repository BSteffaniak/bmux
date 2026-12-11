//! The watcher's log records reach the host's logger in both packaging modes.
//!
//! The test process is the host: it installs one subscriber (wanting the
//! watcher crate's and its traced library's records up to `info`) and the
//! `log` and `tracing` bridges, then loads the watcher bundled and as a
//! dynamic library. Both times its `switchy_log` `info` record, and the
//! traced library's `log` and `tracing` `info` records inside its `tracing`
//! span, arrive with the same level, target, fields and span (with the field
//! recorded on the span later), and the `trace` records are filtered out
//! (inside the library, as the host's maximum level is `info`); the
//! library's records and spans also name the plugin they came from.

use std::sync::{Arc, Mutex};

use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};
use switchy_log::field::{Field, Visit};
use switchy_log::{Event, Interest, Level, LevelFilter, Metadata, SpanData, Subscriber};

const WATCHER_TARGET: &str = "bmux_example_watcher_plugin";
const TRACED_TARGET: &str = bmux_example_traced_library::TARGET;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Captured {
    level: Level,
    target: String,
    fields: Vec<(String, String)>,
    /// The span the record happened in, innermost first: name and fields
    /// as recorded so far.
    spans: Vec<(String, Vec<(String, String)>)>,
}

/// A field recorded on a span after it was opened: span name, field, value.
type Recorded = (String, String, String);

#[derive(Clone, Default)]
struct Capture {
    events: Arc<Mutex<Vec<Captured>>>,
    recorded: Arc<Mutex<Vec<Recorded>>>,
}

/// A span's fields, as the capture keeps them.
struct SpanFields(Vec<(String, String)>);

impl Capture {
    fn wanted(metadata: &Metadata<'_>) -> bool {
        (metadata.target().starts_with(WATCHER_TARGET)
            || metadata.target().starts_with(TRACED_TARGET))
            && metadata.level() <= Level::INFO
    }

    fn take(&self) -> (Vec<Captured>, Vec<Recorded>) {
        (
            std::mem::take(&mut *self.events.lock().unwrap()),
            std::mem::take(&mut *self.recorded.lock().unwrap()),
        )
    }
}

struct Fields(Vec<(String, String)>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.push((field.name().to_owned(), format!("{value:?}")));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.push((field.name().to_owned(), value.to_owned()));
    }
}

impl Subscriber for Capture {
    fn interest(&self, metadata: &Metadata<'_>) -> Interest {
        if Self::wanted(metadata) {
            Interest::Always
        } else {
            Interest::Never
        }
    }
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        Self::wanted(metadata)
    }
    fn max_level(&self) -> LevelFilter {
        LevelFilter::INFO
    }
    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields(Vec::new());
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
        self.events.lock().unwrap().push(Captured {
            level: event.metadata().level(),
            target: event.metadata().target().to_owned(),
            fields: fields.0,
            spans,
        });
    }
    fn new_span(&self, span: &SpanData, fields: &dyn switchy_log::field::Fields) {
        let mut collected = Fields(Vec::new());
        fields.record(&mut collected);
        span.extensions().insert(SpanFields(collected.0));
    }
    fn record(&self, span: &SpanData, fields: &dyn switchy_log::field::Fields) {
        let mut collected = Fields(Vec::new());
        fields.record(&mut collected);
        let name = span.metadata().name().to_owned();
        self.recorded.lock().unwrap().extend(
            collected
                .0
                .iter()
                .map(|(field, value)| (name.clone(), field.clone(), value.clone())),
        );
        if let Some(existing) = span.extensions().get_mut::<SpanFields>() {
            existing.0.extend(collected.0);
        }
    }
}

async fn contract(mode: Mode, capture: Capture) -> author::Result<()> {
    capture.take();
    let host = TestHost::new(mode)
        .load(bmux_example_counter_plugin::plugin_crate())
        .await?
        .load(bmux_example_watcher_plugin::plugin_crate())
        .await?;
    host.shutdown().await?;
    let (records, recorded) = capture.take();
    let field = |record: &Captured, name: &str| {
        record
            .fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.clone())
    };
    let expected_plugin_id = match mode {
        Mode::Bundled => None,
        Mode::Dylib => Some("example.watcher".to_owned()),
    };
    let bumped: Vec<_> = records
        .iter()
        .filter(|record| field(record, "message").as_deref() == Some("watcher.activation.bumped"))
        .collect();
    assert_eq!(bumped.len(), 2, "{mode:?}: {records:#?}");
    for (record, (value, by)) in bumped.iter().zip([("2", "2"), ("5", "3")]) {
        assert_eq!(record.level, Level::INFO);
        assert!(record.target.starts_with(WATCHER_TARGET), "{record:?}");
        assert_eq!(field(record, "bumped").as_deref(), Some(value));
        assert_eq!(field(record, "by").as_deref(), Some(by));
        let plugin_id = field(record, "plugin_id");
        match mode {
            Mode::Bundled => assert_eq!(plugin_id, None),
            Mode::Dylib => assert_eq!(plugin_id.as_deref(), Some("example.watcher")),
        }
    }
    assert!(
        records
            .iter()
            .all(|record| field(record, "message").as_deref() != Some("watcher.activation.traced")),
        "{mode:?}: the host's filter drops trace records: {records:#?}"
    );

    // The traced library's `tracing` and `log` records, each inside its
    // `tracing` span, once per bump.
    for (message, kind) in [("traced.tracing", "tracing"), ("traced.log job=", "log")] {
        let library: Vec<_> = records
            .iter()
            .filter(|record| {
                field(record, "message")
                    .is_some_and(|text| text.starts_with(message) && !text.contains("verbose"))
            })
            .collect();
        assert_eq!(library.len(), 2, "{mode:?} {kind}: {records:#?}");
        for (record, job) in library.iter().zip(["2", "5"]) {
            assert_eq!(record.level, Level::INFO, "{mode:?} {kind}: {record:?}");
            assert_eq!(record.target, TRACED_TARGET, "{mode:?} {kind}: {record:?}");
            assert_eq!(field(record, "plugin_id"), expected_plugin_id, "{record:?}");
            match kind {
                "tracing" => assert_eq!(field(record, "stage").as_deref(), Some("inside")),
                _ => {
                    assert_eq!(
                        field(record, "message"),
                        Some(format!("traced.log job={job}"))
                    );
                    assert_eq!(field(record, "log.target").as_deref(), Some(TRACED_TARGET));
                    assert_eq!(
                        field(record, "log.module_path").as_deref(),
                        Some(TRACED_TARGET)
                    );
                }
            }
            let (span, span_fields) = record
                .spans
                .first()
                .unwrap_or_else(|| panic!("{mode:?} {kind}: no span: {record:?}"));
            assert_eq!(span, "traced.work", "{mode:?} {kind}: {record:?}");
            let span_field = |name: &str| {
                span_fields
                    .iter()
                    .find(|(field, _)| field == name)
                    .map(|(_, value)| value.clone())
            };
            assert_eq!(span_field("job").as_deref(), Some(job), "{record:?}");
            assert_eq!(span_field("plugin_id"), expected_plugin_id, "{record:?}");
            // Recorded only after these records.
            assert_eq!(span_field("status"), None, "{record:?}");
        }
    }
    assert!(
        records.iter().all(|record| {
            field(record, "message").is_none_or(|text| !text.contains("verbose"))
        }),
        "{mode:?}: the host's filter drops the library's trace records: {records:#?}"
    );
    let done: Vec<_> = recorded
        .iter()
        .filter(|(span, field, _)| span == "traced.work" && field == "status")
        .collect();
    assert_eq!(done.len(), 2, "{mode:?}: {recorded:#?}");
    assert!(
        done.iter().all(|(_, _, value)| value == "done"),
        "{recorded:#?}"
    );
    Ok(())
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_logs_reach_the_host_logger_in_both_modes() {
    let capture = Capture::default();
    switchy_log::set_global_default(capture.clone()).expect("the test's only subscriber");
    // As the BMUX host does, so bundled code's `log` and `tracing` records
    // reach the subscriber; a dynamic library bridges its own.
    switchy_log::log_bridge::LogBridge::init().expect("the test's only logger");
    switchy_log::tracing_bridge::TracingBridge::init().expect("the test's only tracing subscriber");
    both_modes(move |mode| contract(mode, capture.clone()))
        .await
        .unwrap();
}
