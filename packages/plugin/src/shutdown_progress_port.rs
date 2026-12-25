//! The host's shutdown progress as an activation port, in both packaging
//! modes.
//!
//! A host that publishes its shutdown progress offers each activation the
//! counter ([`offer`]). A plugin whose cleanup completes steps the host
//! reports takes it with [`ShutdownProgressPort::for_activation`] and
//! advances it: in process the port is the host's counter; inside a dynamic
//! library each step reaches the same counter through the plug-rt activation
//! service [`SHUTDOWN_PROGRESS_SERVICE`], answered while the call opens.
//! Without a host port, a step is not observed by anyone.
use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};
use bmux_plugin_runtime::shutdown_progress::ShutdownProgress;
use bmux_plugin_sdk::definition::ActivationCapabilities;

use crate::host_ports::{self, Route};

/// The activation service a dynamic plugin's [`ShutdownProgressPort`]
/// reaches.
pub const SHUTDOWN_PROGRESS_SERVICE: &str = "bmux.shutdown-progress";

/// The host's counter, offered as an activation capability.
struct OfferedProgress(ShutdownProgress);

/// Offer `progress` to the activation of `capabilities`.
///
/// # Errors
/// It was already offered.
pub fn offer(
    capabilities: &ActivationCapabilities,
    progress: ShutdownProgress,
) -> Result<(), bmux_plugin_sdk::PluginCommandError> {
    host_ports::offer(
        capabilities,
        SHUTDOWN_PROGRESS_SERVICE,
        OfferedProgress(progress.clone()),
        switchy_thread::sync::Arc::new(HostProgress(progress)),
    )
}

/// A plugin's route to its host's shutdown progress.
#[derive(Clone)]
pub struct ShutdownProgressPort(Option<Route<ShutdownProgress>>);

impl std::fmt::Debug for ShutdownProgressPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShutdownProgressPort")
            .field("offered", &self.0.is_some())
            .finish()
    }
}

impl Default for ShutdownProgressPort {
    /// A port no host offered: steps are observed by nobody.
    fn default() -> Self {
        Self(None)
    }
}

impl ShutdownProgressPort {
    /// The port the host offered this activation; unobserved when it
    /// offered none.
    #[must_use]
    pub fn for_activation(capabilities: &ActivationCapabilities) -> Self {
        Self(
            host_ports::take::<OfferedProgress>(capabilities, SHUTDOWN_PROGRESS_SERVICE).map(
                |route| match route {
                    Route::Local(OfferedProgress(progress)) => Route::Local(progress),
                    Route::Remote { scope } => Route::Remote { scope },
                },
            ),
        )
    }

    /// The host's own counter (in process).
    #[must_use]
    pub const fn local(progress: ShutdownProgress) -> Self {
        Self(Some(Route::Local(progress)))
    }

    /// Report that `step` completed (see [`ShutdownProgress::advance`]).
    ///
    /// # Errors
    /// The host could not publish the step, or did not answer.
    pub fn advance(&self, step: &str) -> Result<(), String> {
        match &self.0 {
            None => Ok(()),
            Some(Route::Local(progress)) => progress.advance(step),
            Some(Route::Remote { scope }) => {
                let answer = host_ports::query(*scope, SHUTDOWN_PROGRESS_SERVICE, step.as_bytes())
                    .ok_or_else(|| "shutdown progress host unavailable".to_owned())?;
                bmux_plugin_sdk::decode_service_message::<Result<(), String>>(&answer)
                    .map_err(|error| error.to_string())?
            }
        }
    }
}

/// The host side of [`SHUTDOWN_PROGRESS_SERVICE`].
struct HostProgress(ShutdownProgress);

impl ScopeServices for HostProgress {
    fn provides(&self, name: &str) -> bool {
        name == SHUTDOWN_PROGRESS_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != SHUTDOWN_PROGRESS_SERVICE {
            return None;
        }
        let step = String::from_utf8(request).ok()?;
        let answer = bmux_plugin_sdk::encode_service_message(&self.0.advance(&step)).ok()?;
        Some(host_ports::answer(&events, answer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unoffered_port_accepts_steps_nobody_observes() {
        let capabilities = ActivationCapabilities::default();
        let port = ShutdownProgressPort::for_activation(&capabilities);
        assert!(port.advance("step").is_ok());
    }

    #[test]
    fn an_offered_port_advances_the_host_counter_in_process() {
        let capabilities = ActivationCapabilities::default();
        let progress = ShutdownProgress::default();
        offer(&capabilities, progress).unwrap();
        let port = ShutdownProgressPort::for_activation(&capabilities);
        assert!(matches!(port.0, Some(Route::Local(_))));
        // Inactive progress accepts steps without publishing.
        assert!(port.advance("step").is_ok());
    }
}
