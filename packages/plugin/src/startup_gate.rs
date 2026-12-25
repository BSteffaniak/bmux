//! Plugin-registered attach startup ready gates.
//!
//! A startup ready gate is a plugin-declared `(plugin_id, signal)`
//! pair plus a per-gate timeout. The attach runtime polls every
//! registered gate before kicking off its first render pass, so any
//! plugin that needs its initial async work (e.g. publishing a scene,
//! priming a cache) to complete before user-visible behavior starts
//! can self-register a gate instead of core attaching runtime
//! hardcoding plugin-specific waits.
//!
//! # Lifecycle
//!
//! 1. The attach runtime offers each frontend activation its registry as a
//!    [`StartupGatePort`] ([`offer`]); the plugin's activation code
//!    registers a gate with its own plugin id, a signal name already
//!    declared in the plugin manifest, and a timeout, in either packaging
//!    mode.
//! 2. Attach runtime iterates its registry's
//!    [`StartupReadyGateRegistry::snapshot`] on startup; for each gate, it
//!    calls the shared `ReadyTracker` to await the signal, honoring the
//!    per-gate timeout.
//! 3. When every gate has fired (or timed out), the first render
//!    pass begins.
//!
//! Gates are additive: plugin authors can register multiple gates
//! across multiple signals, and several plugins can gate against
//! different signals concurrently.

use std::time::Duration;
use switchy_thread::sync::{Arc, RwLock};

/// A single registered startup gate. Plugins construct one per signal
/// they want core attach startup to wait on.
#[derive(Debug, Clone)]
pub struct StartupReadyGate {
    /// Plugin id that owns the signal. Matches `PluginId::as_str()`.
    pub plugin_id: String,
    /// Signal name declared in the plugin manifest.
    pub signal: String,
    /// Maximum time the attach runtime should wait for this signal
    /// before giving up and continuing (logging a warning). Callers
    /// should pick a value generous enough to cover slow cold starts
    /// but short enough that a missing plugin doesn't hang startup.
    pub timeout: Duration,
}

/// Thread-safe registry of startup ready gates.
#[derive(Default)]
pub struct StartupReadyGateRegistry {
    entries: RwLock<Vec<StartupReadyGate>>,
}

impl std::fmt::Debug for StartupReadyGateRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.entries.read().map_or(0, |g| g.len());
        f.debug_struct("StartupReadyGateRegistry")
            .field("entries", &count)
            .finish()
    }
}

impl StartupReadyGateRegistry {
    /// Construct an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a gate. Re-registering the same `(plugin_id, signal)`
    /// replaces the timeout instead of accumulating duplicate waits.
    pub fn register(&self, gate: StartupReadyGate) {
        if let Ok(mut guard) = self.entries.write() {
            if let Some(existing) = guard.iter_mut().find(|existing| {
                existing.plugin_id == gate.plugin_id && existing.signal == gate.signal
            }) {
                *existing = gate;
                return;
            }
            guard.push(gate);
        }
    }

    /// Snapshot of currently-registered gates.
    #[must_use]
    pub fn snapshot(&self) -> Vec<StartupReadyGate> {
        self.entries.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Number of registered gates.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.read().map_or(0, |g| g.len())
    }

    /// `true` when no gate is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The activation service a dynamic plugin's [`StartupGatePort`] reaches.
pub const STARTUP_GATES_SERVICE: &str = "bmux.startup-gates";

#[derive(serde::Serialize, serde::Deserialize)]
struct GateRequest {
    plugin_id: String,
    signal: String,
    timeout_ms: u64,
}

struct OfferedGates(Arc<StartupReadyGateRegistry>);

/// Offer `registry` to the activation of `capabilities`.
///
/// # Errors
/// It was already offered.
pub fn offer(
    capabilities: &bmux_plugin_sdk::definition::ActivationCapabilities,
    registry: Arc<StartupReadyGateRegistry>,
) -> Result<(), bmux_plugin_sdk::PluginCommandError> {
    crate::host_ports::offer(
        capabilities,
        STARTUP_GATES_SERVICE,
        OfferedGates(Arc::clone(&registry)),
        Arc::new(HostGates(registry)),
    )
}

/// A plugin's route to its host's startup ready gates.
pub struct StartupGatePort(crate::host_ports::Route<Arc<StartupReadyGateRegistry>>);

impl StartupGatePort {
    /// The port the host offered this activation, if any (only hosts that
    /// wait on gates offer one).
    #[must_use]
    pub fn for_activation(
        capabilities: &bmux_plugin_sdk::definition::ActivationCapabilities,
    ) -> Option<Self> {
        use crate::host_ports::Route;
        Some(Self(
            match crate::host_ports::take::<OfferedGates>(capabilities, STARTUP_GATES_SERVICE)? {
                Route::Local(OfferedGates(registry)) => Route::Local(registry),
                Route::Remote { scope } => Route::Remote { scope },
            },
        ))
    }

    /// Register `gate` (see [`StartupReadyGateRegistry::register`]).
    ///
    /// # Errors
    /// The host is unavailable.
    pub fn register(&self, gate: StartupReadyGate) -> Result<(), String> {
        match &self.0 {
            crate::host_ports::Route::Local(registry) => {
                registry.register(gate);
                Ok(())
            }
            crate::host_ports::Route::Remote { scope } => {
                let request = GateRequest {
                    plugin_id: gate.plugin_id,
                    signal: gate.signal,
                    timeout_ms: u64::try_from(gate.timeout.as_millis()).unwrap_or(u64::MAX),
                };
                let bytes = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
                crate::host_ports::query(*scope, STARTUP_GATES_SERVICE, &bytes)
                    .map(|_| ())
                    .ok_or_else(|| "startup gate host unavailable".to_owned())
            }
        }
    }
}

struct HostGates(Arc<StartupReadyGateRegistry>);

impl bmux_plugin_runtime::rt::services::ScopeServices for HostGates {
    fn provides(&self, name: &str) -> bool {
        name == STARTUP_GATES_SERVICE
    }

    fn open(
        &self,
        name: &str,
        request: Vec<u8>,
        events: bmux_plugin_runtime::rt::services::StreamEvents,
    ) -> Option<bmux_plugin_runtime::rt::services::ServiceOutcome> {
        if name != STARTUP_GATES_SERVICE {
            return None;
        }
        let request = serde_json::from_slice::<GateRequest>(&request).ok()?;
        self.0.register(StartupReadyGate {
            plugin_id: request.plugin_id,
            signal: request.signal,
            timeout: Duration::from_millis(request.timeout_ms),
        });
        Some(crate::host_ports::answer(&events, vec![1]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_tracks_entries() {
        let registry = StartupReadyGateRegistry::new();
        assert!(registry.is_empty());
        registry.register(StartupReadyGate {
            plugin_id: "plug.a".to_string(),
            signal: "ready".to_string(),
            timeout: Duration::from_millis(500),
        });
        registry.register(StartupReadyGate {
            plugin_id: "plug.b".to_string(),
            signal: "warm".to_string(),
            timeout: Duration::from_millis(100),
        });
        assert_eq!(registry.len(), 2);
        let snap = registry.snapshot();
        assert_eq!(snap[0].plugin_id, "plug.a");
        assert_eq!(snap[1].signal, "warm");
    }

    #[test]
    fn registry_replaces_duplicate_gate() {
        let registry = StartupReadyGateRegistry::new();
        registry.register(StartupReadyGate {
            plugin_id: "plug.a".to_string(),
            signal: "ready".to_string(),
            timeout: Duration::from_millis(500),
        });
        registry.register(StartupReadyGate {
            plugin_id: "plug.a".to_string(),
            signal: "ready".to_string(),
            timeout: Duration::from_millis(25),
        });

        let snap = registry.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].timeout, Duration::from_millis(25));
    }
}
