use std::collections::BTreeMap;
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::UNIX_EPOCH;

use bmux_config::{DiagnosticTraceLevel, DiagnosticsConfig};
use bmux_diagnostic_log::{BackgroundGuard, BackgroundWriter, QueueLimit, SegmentLimit, SharedLog};
use serde::Serialize;
use switchy_log::field::{Field, Fields, Visit};
use switchy_log::registry::{Layer, Scope};
use switchy_log::{Event, Level, SpanData};

/// Appends events to `diagnostics/events.jsonl` and the segments that follow
/// it, which the server and its clients share. Whoever logs only queues the
/// line: a slow disk holds up the writer's thread, never a pane or a client.
#[derive(Debug)]
pub(super) struct OperationalDiagnosticsLayer {
    config: DiagnosticsConfig,
    writer: BackgroundWriter,
}

/// What the events of all processes take on disk at most: 32 MiB. `bmux
/// diagnostics watch` opens no segment beyond 16 MiB.
const EVENTS_LIMIT: SegmentLimit = SegmentLimit {
    bytes: 16 * 1024 * 1024,
    segments: 2,
};

#[derive(Debug, Clone, Default)]
struct DiagnosticFields {
    values: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
struct PersistedDiagnosticEvent {
    timestamp_ms: u128,
    level: String,
    target: String,
    component: String,
    message: Option<String>,
    fields: BTreeMap<String, String>,
}

impl OperationalDiagnosticsLayer {
    /// The layer, and the guard that writes out its last events when dropped.
    pub(super) fn new(
        config: DiagnosticsConfig,
        state_dir: &std::path::Path,
    ) -> Option<(Self, BackgroundGuard)> {
        if !config.enabled || !config.persist {
            return None;
        }
        let events = SharedLog::new(
            state_dir.join("diagnostics").join("events.jsonl"),
            EVENTS_LIMIT,
        );
        let (writer, guard) =
            BackgroundWriter::start("bmux-diagnostics", QueueLimit::default(), events, |count| {
                dropped_event(count).line()
            })
            .ok()?;
        Some((Self { config, writer }, guard))
    }

    pub(super) const fn writer(&self) -> &BackgroundWriter {
        &self.writer
    }

    fn component_for(&self, target: &str, fields: &DiagnosticFields) -> String {
        if let Some(component) = fields.values.get("bmux.component") {
            return component.clone();
        }
        self.config
            .targets
            .iter()
            .filter(|(prefix, rule)| {
                !rule.component.is_empty() && target.starts_with(prefix.as_str())
            })
            .max_by_key(|(prefix, _)| prefix.len())
            .map_or_else(|| target.to_string(), |(_, rule)| rule.component.clone())
    }

    fn min_level_for(&self, target: &str, component: &str) -> DiagnosticTraceLevel {
        if let Some(level) = self
            .config
            .targets
            .iter()
            .filter(|(prefix, _)| target.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .and_then(|(_, rule)| rule.min_level)
        {
            return level;
        }
        self.config
            .components
            .get(component)
            .and_then(|policy| policy.min_level)
            .unwrap_or(self.config.min_level)
    }

    const fn should_capture(level: Level, min_level: DiagnosticTraceLevel) -> bool {
        level.verbosity() <= config_level_rank(min_level)
    }
}

impl PersistedDiagnosticEvent {
    /// The event as a line of the file; empty if it does not encode.
    fn line(&self) -> Vec<u8> {
        serde_json::to_vec(self).map_or_else(
            |_| Vec::new(),
            |mut line| {
                line.push(b'\n');
                line
            },
        )
    }
}

/// Stands in the file for `count` events that did not fit the queue.
fn dropped_event(count: u64) -> PersistedDiagnosticEvent {
    let message = "diagnostic events were dropped: the disk was too slow".to_string();
    PersistedDiagnosticEvent {
        timestamp_ms: now_ms(),
        level: Level::WARN.to_string(),
        target: module_path!().to_string(),
        component: module_path!().to_string(),
        message: Some(message.clone()),
        fields: BTreeMap::from([
            ("dropped".to_string(), count.to_string()),
            ("message".to_string(), message),
        ]),
    }
}

fn now_ms() -> u128 {
    switchy_time::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

impl Layer for OperationalDiagnosticsLayer {
    fn on_new_span(&self, span: &SpanData, fields: &dyn Fields) {
        let mut collected = DiagnosticFields::default();
        fields.record(&mut FieldVisitor::new(&mut collected.values));
        span.extensions().insert(collected);
    }

    fn on_event(&self, event: &Event<'_>, scope: Scope<'_>) {
        let metadata = event.metadata();
        let mut fields = DiagnosticFields::default();
        let _ = scope.from_root(|span| {
            if let Some(span_fields) = span.extensions().get::<DiagnosticFields>() {
                fields.values.extend(span_fields.values.clone());
            }
            Ok::<(), ()>(())
        });
        event
            .fields()
            .record(&mut FieldVisitor::new(&mut fields.values));
        let component = self.component_for(metadata.target(), &fields);
        let min_level = self.min_level_for(metadata.target(), &component);
        if !Self::should_capture(metadata.level(), min_level) {
            return;
        }
        let persisted = PersistedDiagnosticEvent {
            timestamp_ms: now_ms(),
            level: metadata.level().to_string(),
            target: metadata.target().to_string(),
            component,
            message: fields.values.get("message").cloned(),
            fields: fields.values,
        };
        self.writer.write_line(persisted.line());
    }
}

struct FieldVisitor<'a> {
    fields: &'a mut BTreeMap<String, String>,
}

impl<'a> FieldVisitor<'a> {
    const fn new(fields: &'a mut BTreeMap<String, String>) -> Self {
        Self { fields }
    }
}

impl Visit for FieldVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.fields
            .insert(field.name().to_string(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .insert(field.name().to_string(), value.to_string());
    }
}

const fn config_level_rank(level: DiagnosticTraceLevel) -> u8 {
    match level {
        DiagnosticTraceLevel::Error => 1,
        DiagnosticTraceLevel::Warn => 2,
        DiagnosticTraceLevel::Info => 3,
        DiagnosticTraceLevel::Debug => 4,
        DiagnosticTraceLevel::Trace => 5,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Seek, SeekFrom, Write};
    use std::time::Duration;
    use switchy_log::filter::Filter;
    use switchy_log::registry::Registry;

    /// A FIFO nobody reads stands in for a disk that does not answer: opening
    /// it to write blocks until the test reads it.
    #[test]
    fn logging_returns_at_once_while_the_events_file_blocks() {
        let state = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let directory = state.path().join("diagnostics");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("events.jsonl");
        let made = switchy_process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());

        let (layer, guard) =
            OperationalDiagnosticsLayer::new(DiagnosticsConfig::default(), state.path()).unwrap();
        let writer = layer.writer().clone();
        let registry = Registry::new(Filter::try_new("trace").unwrap(), vec![Box::new(layer)]);
        let (finished, logged) = switchy_thread::sync::mpsc::channel();
        switchy_thread::thread::spawn(move || {
            switchy_log::with_default(registry, || {
                for number in 0..10 {
                    switchy_log::warn!(number, "the disk is slow");
                }
            });
            finished.send(()).unwrap();
        });
        logged
            .recv_timeout(Duration::from_secs(30))
            .expect("logging waited for the file");
        assert!(!writer.flush(Duration::from_millis(10)));

        // The events were kept, and reach the file once it answers.
        let reader = switchy_thread::thread::spawn(move || fs::read_to_string(path).unwrap());
        assert!(writer.flush(Duration::from_secs(30)));
        drop(guard);
        let events = reader.join().unwrap();
        assert_eq!(events.lines().count(), 10, "{events}");
        for (number, line) in events.lines().enumerate() {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(event["message"], "the disk is slow");
            assert_eq!(event["fields"]["number"], number.to_string());
        }
    }

    #[test]
    fn the_newest_events_of_a_file_from_before_the_limit_are_kept() {
        let state = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let directory = state.path().join("diagnostics");
        fs::create_dir_all(&directory).unwrap();
        let old = directory.join("events.jsonl");
        // Sparse: it takes no space.
        let mut file = fs::File::create(&old).unwrap();
        file.seek(SeekFrom::Start(700 * 1024 * 1024)).unwrap();
        file.write_all(b"\nnewest\n").unwrap();
        drop(file);

        let (layer, guard) =
            OperationalDiagnosticsLayer::new(DiagnosticsConfig::default(), state.path()).unwrap();
        let writer = layer.writer().clone();
        let registry = Registry::new(Filter::try_new("trace").unwrap(), vec![Box::new(layer)]);
        switchy_log::with_default(registry, || switchy_log::warn!("new"));
        assert!(writer.flush(Duration::from_secs(30)));
        drop(guard);
        assert!(!old.exists());
        let events = fs::read_to_string(directory.join("events.1.jsonl")).unwrap();
        assert!(events.starts_with("newest\n{"), "{events}");
        assert_eq!(events.lines().count(), 2, "{events}");
    }

    #[test]
    fn dropped_events_leave_a_line_in_the_files_format() {
        let line = dropped_event(3).line();
        assert_eq!(line.last(), Some(&b'\n'));
        let event: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(event["level"], "WARN");
        assert_eq!(event["fields"]["dropped"], "3");
    }
}
