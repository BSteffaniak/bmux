//! The principals a host bound to its connected clients, as an activation
//! port in both packaging modes.
//!
//! A server binds each client connection to a principal at its handshake. It
//! offers activations a read-only lookup ([`offer`]); a plugin takes it with
//! [`PrincipalPort::for_activation`]. In process the port calls the host's
//! lookup; inside a dynamic library it asks the same lookup through the
//! plug-rt activation service [`PRINCIPALS_SERVICE`], answered while the call
//! opens, so lookups stay synchronous.
use switchy_thread::sync::Arc;

use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};
use bmux_plugin_sdk::definition::ActivationCapabilities;
use switchy_uuid::Uuid;

use crate::host_ports::{self, Route};

/// The activation service a dynamic plugin's [`PrincipalPort`] reaches.
pub const PRINCIPALS_SERVICE: &str = "bmux.connection-principals";

/// The principal bound to a connected client id, if any.
pub type PrincipalLookup = Arc<dyn Fn(Uuid) -> Option<Uuid> + Send + Sync>;

struct OfferedLookup(PrincipalLookup);

/// Offer `lookup` to the activation of `capabilities`.
///
/// # Errors
/// It was already offered.
pub fn offer(
    capabilities: &ActivationCapabilities,
    lookup: PrincipalLookup,
) -> Result<(), bmux_plugin_sdk::PluginCommandError> {
    host_ports::offer(
        capabilities,
        PRINCIPALS_SERVICE,
        OfferedLookup(Arc::clone(&lookup)),
        Arc::new(HostPrincipals(lookup)),
    )
}

/// A plugin's read-only route to the principals its host bound to clients.
#[derive(Clone)]
pub struct PrincipalPort(Route<PrincipalLookup>);

impl std::fmt::Debug for PrincipalPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrincipalPort(..)")
    }
}

impl PrincipalPort {
    /// The port the host offered this activation, if any.
    #[must_use]
    pub fn for_activation(capabilities: &ActivationCapabilities) -> Option<Self> {
        Some(Self(
            match host_ports::take::<OfferedLookup>(capabilities, PRINCIPALS_SERVICE)? {
                Route::Local(OfferedLookup(lookup)) => Route::Local(lookup),
                Route::Remote { scope } => Route::Remote { scope },
            },
        ))
    }

    /// A port answering from `lookup` directly (hosts and tests).
    #[must_use]
    pub fn local(lookup: PrincipalLookup) -> Self {
        Self(Route::Local(lookup))
    }

    /// The principal bound to `client`, if it is connected and bound.
    #[must_use]
    pub fn principal(&self, client: Uuid) -> Option<Uuid> {
        match &self.0 {
            Route::Local(lookup) => lookup(client),
            Route::Remote { scope } => {
                let answer = host_ports::query(*scope, PRINCIPALS_SERVICE, client.as_bytes())?;
                bmux_plugin_sdk::decode_service_message::<Option<Uuid>>(&answer).ok()?
            }
        }
    }
}

struct HostPrincipals(PrincipalLookup);

impl ScopeServices for HostPrincipals {
    fn provides(&self, name: &str) -> bool {
        name == PRINCIPALS_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != PRINCIPALS_SERVICE {
            return None;
        }
        let principal = Uuid::from_slice(&request)
            .ok()
            .and_then(|client| (self.0)(client));
        Some(host_ports::answer(
            &events,
            bmux_plugin_sdk::encode_service_message(&principal).unwrap_or_default(),
        ))
    }
}
