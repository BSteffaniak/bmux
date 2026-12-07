//! The server's performance capture settings, offered to plugin activations.
//!
//! The server's event-push rate limiter reads the settings; the plugin that
//! changes them at run time reaches the same store through this port, in
//! process as a [`PerformanceSettingsHandle`] and from a dynamic library
//! through [`PERFORMANCE_SETTINGS_SERVICE`].
use std::sync::Arc;

use bmux_performance_state::{
    PERFORMANCE_SETTINGS_SERVICE, PerformanceCaptureSettings, PerformanceSettingsHandle,
    PerformanceSettingsReader as _, PerformanceSettingsRequest, PerformanceSettingsStore,
    PerformanceSettingsWriter as _,
};
use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};

/// Offer `store` to the activation of `capabilities`.
pub fn offer(
    capabilities: &bmux_plugin_sdk::definition::ActivationCapabilities,
    store: &PerformanceSettingsStore,
) -> Result<(), bmux_plugin_sdk::PluginCommandError> {
    bmux_plugin::host_ports::offer(
        capabilities,
        PERFORMANCE_SETTINGS_SERVICE,
        PerformanceSettingsHandle::from_arc(Arc::new(store.clone())),
        Arc::new(Served(store.clone())),
    )
}

struct Served(PerformanceSettingsStore);

impl ScopeServices for Served {
    fn provides(&self, name: &str) -> bool {
        name == PERFORMANCE_SETTINGS_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != PERFORMANCE_SETTINGS_SERVICE {
            return None;
        }
        match bmux_plugin_sdk::decode_service_message::<PerformanceSettingsRequest>(&request)
            .ok()?
        {
            PerformanceSettingsRequest::Get => {}
            PerformanceSettingsRequest::Set(settings) => self
                .0
                .set(PerformanceCaptureSettings::from_runtime_settings(&settings)),
        }
        let current = self.0.current().to_runtime_settings();
        Some(bmux_plugin::host_ports::answer(
            &events,
            bmux_plugin_sdk::encode_service_message(&current).unwrap_or_default(),
        ))
    }
}
