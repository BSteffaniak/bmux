//! The recording sink bridge this host offers the recording plugin.
//!
//! Composition only: the bridge (a neutral crate) carries the host's
//! recording configuration and the producers' sink slot to the recording
//! plugin in either packaging mode. A dynamic recording plugin reaches it as
//! the plug-rt activation service offered to its id alone; nothing else can
//! open it, because the sink receives pane input.
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_recording_bridge::{
    RECORDING_PLUGIN_ID, RecordingBridge, SINK_SERVICE, SinkCell, SinkSlot,
};
use bmux_recording_plugin_api::RecordingPluginConfig;
use bmux_recording_runtime::RecordingSinkHandle;
use std::sync::{Arc, RwLock};

/// The producers' sink in a host state registry: they find it as the
/// registry's `RecordingSinkHandle`, which forwards to what is installed and
/// withdraws with it, so a handle a producer retained stops recording too.
struct RegistrySlot {
    state: Arc<bmux_plugin::PluginStateRegistry>,
    cell: Arc<SinkCell>,
}

impl SinkSlot for RegistrySlot {
    fn install(&self, sink: RecordingSinkHandle) -> Result<(), String> {
        self.cell.install(sink)?;
        self.state
            .register(&Arc::new(RwLock::new(RecordingSinkHandle::from_arc(
                self.cell.clone(),
            ))));
        Ok(())
    }

    fn remove(&self) -> Result<(), String> {
        self.cell.remove()
    }
}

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

/// Offer the recording plugin `config` and the producers' sink in `state`,
/// once per registry: a bundled activation finds the bridge in its host
/// state, a dynamic one opens it as [`SINK_SERVICE`].
///
/// # Errors
/// The configuration does not encode, or the offer is refused.
pub(super) fn offer(
    state: &Arc<bmux_plugin::PluginStateRegistry>,
    config: &RecordingPluginConfig,
) -> bmux_error::Result<()> {
    if state.get::<RecordingBridge>().is_some() {
        return Ok(());
    }
    let bridge = RecordingBridge::new(
        serde_json::to_vec(config)?,
        Arc::new(RegistrySlot {
            state: Arc::clone(state),
            cell: Arc::new(SinkCell::default()),
        }),
    );
    bmux_plugin::activation_offers::ActivationServiceOffers::offer_in(
        state,
        RECORDING_PLUGIN_ID,
        SINK_SERVICE,
        bridge.services(),
    )?;
    state.register(&Arc::new(RwLock::new(bridge)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_recording_protocol::{RecordingEventKind, RecordingPayload};
    use bmux_recording_runtime::{RecordMeta, RecordingSink};
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    #[test]
    fn the_bridge_installs_into_the_registry_and_withdraws_retained_handles() {
        let state = Arc::new(bmux_plugin::PluginStateRegistry::new());
        let paths = ConfigPaths::new(
            "/selected/config".into(),
            "/selected/runtime".into(),
            "/selected/data".into(),
            "/selected/state".into(),
        );
        let config = command_configuration(&BmuxConfig::default(), &paths);
        offer(&state, &config).unwrap();
        // Offered once per registry.
        offer(&state, &config).unwrap();
        let bridge = state
            .get::<RecordingBridge>()
            .unwrap()
            .read()
            .unwrap()
            .clone();
        let served: RecordingPluginConfig = serde_json::from_slice(bridge.config()).unwrap();
        assert_eq!(served.recordings_dir, config.recordings_dir);
        assert!(state.get::<RecordingSinkHandle>().is_none());

        let calls = Arc::new(AtomicUsize::new(0));
        bridge
            .install_local(RecordingSinkHandle::new(CountingSink(calls.clone())))
            .unwrap();
        let retained = state
            .get::<RecordingSinkHandle>()
            .unwrap()
            .read()
            .unwrap()
            .clone();
        let record = || {
            retained.0.record(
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
