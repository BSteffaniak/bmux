//! Explicit recording activation composition; recording behavior stays plugin-owned.
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_plugin_sdk::PluginCommandError;
use bmux_recording_bridge::{SinkCell, SinkSlot};
use bmux_recording_plugin_api::{
    RecordingPluginConfig, recording_events, recording_failure_events_v1,
};
use std::sync::Arc;

/// The recording host a bundled recording definition binds: it installs its
/// sink into the host's producer sink and publishes on the host's bus.
struct RecordingPorts {
    events: Arc<bmux_plugin::EventBus>,
    sink: Arc<SinkCell>,
}
impl bmux_recording_plugin::RecordingHost for RecordingPorts {
    fn install_sink(
        &self,
        sink: bmux_recording_runtime::RecordingSinkHandle,
    ) -> Result<(), String> {
        self.events
            .register_channel::<recording_events::RecordingEvent>(recording_events::EVENT_KIND);
        self.events
            .register_channel::<recording_failure_events_v1::FailureEvent>(
                recording_failure_events_v1::EVENT_KIND,
            );
        self.sink.install(sink)
    }
    fn remove_sink(&self) -> Result<(), String> {
        self.sink.remove()
    }
    fn publish(&self, event: recording_events::RecordingEvent) -> Result<(), String> {
        self.events
            .emit(&recording_events::EVENT_KIND, event)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
    fn publish_failure(
        &self,
        event: recording_failure_events_v1::FailureEvent,
    ) -> Result<(), String> {
        self.events
            .emit(&recording_failure_events_v1::EVENT_KIND, event)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

pub(super) fn configuration(config: &BmuxConfig, paths: &ConfigPaths) -> RecordingPluginConfig {
    bmux_recording_bootstrap::recording_plugin_config(
        config,
        paths,
        false,
        &bmux_server::rolling_recording_settings_from_config(config),
        None,
    )
}

/// Discovery publishes the same author implementation without inventing runtime
/// configuration. Production command/server composition replaces this binding
/// with `definition` using the selected snapshot before loading an instance.
pub(super) fn unbound_definition() -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_recording_plugin::plugin_definition_with_activation_configuration(|_, _| {
        Err(PluginCommandError::unavailable(
            "recording activation requires an explicitly selected host configuration",
        ))
    })
}

/// A bundled recording definition whose activations install their sink into
/// `sink`, the host's producer sink, and publish on `events`.
pub(in crate::runtime) fn definition(
    config: RecordingPluginConfig,
    sink: Arc<SinkCell>,
    events: Arc<bmux_plugin::EventBus>,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_recording_plugin::plugin_definition_with_activation_configuration(move |_, _| {
        Ok(bind_configuration(
            config.clone(),
            Arc::clone(&sink),
            events.clone(),
        ))
    })
}
fn bind_configuration(
    config: RecordingPluginConfig,
    sink: Arc<SinkCell>,
    events: Arc<bmux_plugin::EventBus>,
) -> bmux_recording_plugin::RecordingActivationConfiguration {
    // Process orchestration dispatches through each call's own host
    // services; activation binds only configuration and the host ports.
    bmux_recording_plugin::RecordingActivationConfiguration {
        config,
        host: Arc::new(RecordingPorts { events, sink }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_recording_plugin::RecordingHost;
    use bmux_recording_protocol::{RecordingEventKind, RecordingPayload};
    use bmux_recording_runtime::{RecordMeta, RecordingSink, RecordingSinkHandle};
    use switchy_thread::sync::atomic::{AtomicUsize, Ordering};

    struct CountingSink(Arc<AtomicUsize>);

    impl RecordingSink for CountingSink {
        fn record(
            &self,
            _kind: RecordingEventKind,
            _payload: RecordingPayload<bmux_ipc::Event, bmux_ipc::ErrorCode>,
            _meta: RecordMeta,
        ) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn record_checked(
            &self,
            kind: RecordingEventKind,
            payload: RecordingPayload<bmux_ipc::Event, bmux_ipc::ErrorCode>,
            meta: RecordMeta,
        ) -> Result<(), String> {
            self.record(kind, payload, meta);
            Ok(())
        }
    }

    #[test]
    fn standalone_configuration_preserves_capture_defaults_without_server_startup_intent() {
        let mut config = BmuxConfig::default();
        config.recording.enabled = true;
        config.recording.rolling_window_secs = 120;
        let paths = ConfigPaths::new(
            "/selected/config".into(),
            "/selected/runtime".into(),
            "/selected/data".into(),
            "/selected/state".into(),
        );
        let selected = configuration(&config, &paths);
        let expected = bmux_server::rolling_recording_settings_from_config(&config);
        assert_eq!(selected.rolling_defaults.window_secs, expected.window_secs);
        assert_eq!(selected.rolling_defaults.event_kinds, expected.event_kinds);
        assert_eq!(selected.recordings_dir, config.recordings_dir(&paths));
        assert!(!selected.rolling_auto_start);
        assert!(selected.startup_recording.is_none());
    }

    #[test]
    fn sink_is_installed_only_into_its_host_and_withdraws_retained_handles() {
        let producers = Arc::new(SinkCell::default());
        let other = SinkCell::default();
        let host = RecordingPorts {
            events: Arc::new(bmux_plugin::EventBus::new()),
            sink: producers.clone(),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        host.install_sink(RecordingSinkHandle::new(CountingSink(calls.clone())))
            .unwrap();
        assert!(other.current().is_none());
        let sink = RecordingSinkHandle::from_arc(producers);
        let enqueue = || {
            sink.0.record_checked(
                RecordingEventKind::PaneOutputRaw,
                RecordingPayload::Bytes { data: vec![1] },
                RecordMeta::default(),
            )
        };
        enqueue().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(host.install_sink(RecordingSinkHandle::noop()).is_err());
        host.remove_sink().unwrap();
        assert!(enqueue().unwrap_err().contains("withdrawn"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
