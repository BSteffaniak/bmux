//! The recording host ports this host offers its plugins.
//!
//! Composition only: the neutral bridge crate carries the host's recording
//! configuration and the producers' sink to plugins in either packaging mode.
//! The recording plugin alone is offered the bridge (its sink receives pane
//! input); the pane runtime alone, the producers' sink it records into.
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_recording_bridge::{RECORDING_PLUGIN_ID, RecordingBridge, SinkCell};
use bmux_recording_plugin_api::RecordingPluginConfig;
use std::sync::Arc;

/// The plugins that record into the host's producer sink.
const RECORDING_PRODUCERS: &[&str] = &["bmux.pane_runtime"];

/// The configuration a command host (no server startup intent) selects.
pub(super) fn command_configuration(
    config: &BmuxConfig,
    paths: &ConfigPaths,
) -> RecordingPluginConfig {
    bmux_recording_bootstrap::recording_plugin_config(
        config,
        paths,
        false,
        &bmux_server::rolling_recording_settings_from_config(config),
        None,
    )
}

/// One host's recording ports: the producers' sink, and the bridge that
/// installs the recording plugin's sink into it.
#[derive(Clone)]
pub(in crate::runtime) struct RecordingHostPorts {
    sink: Arc<SinkCell>,
    bridge: RecordingBridge,
}

impl RecordingHostPorts {
    /// Ports serving the recording plugin `config`.
    ///
    /// # Errors
    /// The configuration does not encode.
    pub(in crate::runtime) fn new(config: &RecordingPluginConfig) -> bmux_error::Result<Self> {
        let sink = Arc::new(SinkCell::default());
        let bridge = RecordingBridge::new(serde_json::to_vec(config)?, sink.clone());
        Ok(Self { sink, bridge })
    }

    /// The producers' sink, which a bundled recording definition installs
    /// its sink into directly.
    pub(in crate::runtime) fn sink(&self) -> Arc<SinkCell> {
        Arc::clone(&self.sink)
    }

    /// The ports offered to the activations of plugin `plugin_id`, if any.
    pub(in crate::runtime) fn binder_for(
        &self,
        plugin_id: &str,
    ) -> Option<Arc<bmux_plugin::ActivationBinder>> {
        if plugin_id == RECORDING_PLUGIN_ID {
            Some(bmux_recording_bridge::bridge_binder(self.bridge.clone()))
        } else if RECORDING_PRODUCERS.contains(&plugin_id) {
            Some(bmux_recording_bridge::producer_binder(self.sink()))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_sdk::definition::ActivationCapabilities;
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
    }

    fn ports() -> RecordingHostPorts {
        let paths = ConfigPaths::new(
            "/selected/config".into(),
            "/selected/runtime".into(),
            "/selected/data".into(),
            "/selected/state".into(),
        );
        RecordingHostPorts::new(&command_configuration(&BmuxConfig::default(), &paths)).unwrap()
    }

    fn bind(ports: &RecordingHostPorts, plugin_id: &str) -> Option<ActivationCapabilities> {
        let binder = ports.binder_for(plugin_id)?;
        let capabilities = ActivationCapabilities::default();
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::new(),
        );
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        binder(&activation, &capabilities).unwrap();
        Some(capabilities)
    }

    #[test]
    fn only_the_recording_plugin_is_offered_the_bridge_and_only_producers_the_sink() {
        let ports = ports();
        assert!(ports.binder_for("example.other").is_none());
        let recording = bind(&ports, RECORDING_PLUGIN_ID).unwrap();
        assert!(bmux_recording_bridge::take_producer(&recording).is_none());
        let Some(bmux_recording_bridge::BridgeRoute::Local(bridge)) =
            bmux_recording_bridge::take_bridge(&recording)
        else {
            panic!("the recording plugin takes the bridge in process");
        };
        let producer = bind(&ports, "bmux.pane_runtime").unwrap();
        assert!(bmux_recording_bridge::take_bridge(&producer).is_none());
        let sink = bmux_recording_bridge::take_producer(&producer).unwrap();

        // What the recording plugin installs through the bridge is what the
        // producers record into, and withdrawing it stops a retained handle.
        let calls = Arc::new(AtomicUsize::new(0));
        bridge
            .install_local(RecordingSinkHandle::new(CountingSink(calls.clone())))
            .unwrap();
        let record = || {
            sink.0.record(
                RecordingEventKind::PaneOutputRaw,
                RecordingPayload::Bytes { data: vec![1] },
                RecordMeta::default(),
            );
        };
        record();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        bridge.remove_local().unwrap();
        record();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
