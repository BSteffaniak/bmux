//! The capabilities a host negotiated with its connected clients, as an
//! activation port in both packaging modes.
//!
//! A server and each client agree on a set of capabilities at the handshake.
//! It offers activations a read-only lookup ([`offer`]); a plugin whose
//! answers depend on what the caller understands takes it with
//! [`CapabilitiesPort::for_activation`]. In process the port calls the host's
//! lookup; inside a dynamic library it asks the same lookup through the
//! plug-rt activation service [`CAPABILITIES_SERVICE`], answered while the call
//! opens, so lookups stay synchronous.
use std::sync::Arc;

use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};
use bmux_plugin_sdk::definition::ActivationCapabilities;
use switchy_uuid::Uuid;

use crate::host_ports::{self, Route};

/// The activation service a dynamic plugin's [`CapabilitiesPort`] reaches.
pub const CAPABILITIES_SERVICE: &str = "bmux.connection-capabilities";

/// The capabilities negotiated with a connected client id, if it is connected.
pub type CapabilitiesLookup = Arc<dyn Fn(Uuid) -> Option<Arc<[String]>> + Send + Sync>;

struct OfferedLookup(CapabilitiesLookup);

/// Offer `lookup` to the activation of `capabilities`.
///
/// # Errors
/// It was already offered.
pub fn offer(
    capabilities: &ActivationCapabilities,
    lookup: CapabilitiesLookup,
) -> Result<(), bmux_plugin_sdk::PluginCommandError> {
    host_ports::offer(
        capabilities,
        CAPABILITIES_SERVICE,
        OfferedLookup(Arc::clone(&lookup)),
        Arc::new(HostCapabilities(lookup)),
    )
}

/// A plugin's read-only route to the capabilities its host negotiated.
#[derive(Clone)]
pub struct CapabilitiesPort(Route<CapabilitiesLookup>);

impl std::fmt::Debug for CapabilitiesPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CapabilitiesPort(..)")
    }
}

impl CapabilitiesPort {
    /// The port the host offered this activation, if any.
    #[must_use]
    pub fn for_activation(capabilities: &ActivationCapabilities) -> Option<Self> {
        Some(Self(
            match host_ports::take::<OfferedLookup>(capabilities, CAPABILITIES_SERVICE)? {
                Route::Local(OfferedLookup(lookup)) => Route::Local(lookup),
                Route::Remote { scope } => Route::Remote { scope },
            },
        ))
    }

    /// A port answering from `lookup` directly (hosts and tests).
    #[must_use]
    pub fn local(lookup: CapabilitiesLookup) -> Self {
        Self(Route::Local(lookup))
    }

    /// The capabilities negotiated with `client`, if it is connected.
    #[must_use]
    pub fn capabilities(&self, client: Uuid) -> Option<Arc<[String]>> {
        match &self.0 {
            Route::Local(lookup) => lookup(client),
            Route::Remote { scope } => {
                let answer = host_ports::query(*scope, CAPABILITIES_SERVICE, client.as_bytes())?;
                bmux_plugin_sdk::decode_service_message::<Option<Vec<String>>>(&answer)
                    .ok()?
                    .map(Arc::from)
            }
        }
    }
}

struct HostCapabilities(CapabilitiesLookup);

impl ScopeServices for HostCapabilities {
    fn provides(&self, name: &str) -> bool {
        name == CAPABILITIES_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != CAPABILITIES_SERVICE {
            return None;
        }
        let negotiated: Option<Vec<String>> = Uuid::from_slice(&request)
            .ok()
            .and_then(|client| (self.0)(client))
            .map(|negotiated| negotiated.to_vec());
        Some(host_ports::answer(
            &events,
            bmux_plugin_sdk::encode_service_message(&negotiated).unwrap_or_default(),
        ))
    }
}
