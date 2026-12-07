//! The watcher's log records reach the host's logger in both packaging modes.
//!
//! The test process is the host: it installs one subscriber (wanting the
//! watcher crate's records up to `info`), then loads the watcher bundled and
//! as a dynamic library. Both times its `info` record arrives with the same
//! level, target and fields, and its `trace` record is filtered out by the
//! host's subscriber; the library's record also names the plugin it came
//! from.

use std::sync::{Arc, Mutex};

use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};
use switchy_log::field::{Field, Visit};
use switchy_log::{Event, Interest, Level, LevelFilter, Metadata, SpanData, Subscriber};

const WATCHER_TARGET: &str = "bmux_example_watcher_plugin";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Captured {
    level: Level,
    target: String,
    fields: Vec<(String, String)>,
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<Captured>>>);

impl Capture {
    fn wanted(metadata: &Metadata<'_>) -> bool {
        metadata.target().starts_with(WATCHER_TARGET) && metadata.level() <= Level::INFO
    }

    fn take(&self) -> Vec<Captured> {
        std::mem::take(&mut *self.0.lock().unwrap())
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
        LevelFilter::TRACE
    }
    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields(Vec::new());
        event.fields().record(&mut fields);
        self.0.lock().unwrap().push(Captured {
            level: event.metadata().level(),
            target: event.metadata().target().to_owned(),
            fields: fields.0,
        });
    }
    fn new_span(&self, _span: &SpanData, _fields: &dyn switchy_log::field::Fields) {}
    fn record(&self, _span: &SpanData, _fields: &dyn switchy_log::field::Fields) {}
}

async fn contract(mode: Mode, capture: Capture) -> author::Result<()> {
    capture.take();
    let host = TestHost::new(mode)
        .load(bmux_example_counter_plugin::plugin_crate())
        .await?
        .load(bmux_example_watcher_plugin::plugin_crate())
        .await?;
    host.shutdown().await?;
    let records = capture.take();
    let field = |record: &Captured, name: &str| {
        record
            .fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.clone())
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
    Ok(())
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_logs_reach_the_host_logger_in_both_modes() {
    let capture = Capture::default();
    switchy_log::set_global_default(capture.clone()).expect("the test's only subscriber");
    both_modes(move |mode| contract(mode, capture.clone()))
        .await
        .unwrap();
}
