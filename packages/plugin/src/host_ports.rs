//! Host objects a host offers one activation, in both packaging modes.
//!
//! A host port is one interface with two routes. A host's activation binder
//! offers the port's in-process object together with the plug-rt activation
//! service that serves the same object to a dynamic library ([`offer`]).
//!
//! - **In process** the plugin takes the object itself from its activation's
//!   capabilities.
//! - **Dynamic** live objects cannot cross the native ABI. The loader binds
//!   the offered service to the instance's scope ([`serve_dynamic`]), and the
//!   plugin's port names that scope ([`Route::Remote`]).
//!
//! Each port type picks its own service name and codec; nothing here knows
//! what a port does. A port answers a synchronous query by pushing its answer
//! as the first event frame while the host opens the call ([`query`]), so
//! synchronous author APIs stay synchronous in a dynamic library.
use switchy_thread::sync::Arc;

use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};
use bmux_plugin_sdk::PluginCommandError;
use bmux_plugin_sdk::definition::ActivationCapabilities;

/// Builds a port's plug-rt service for one dynamic instance scope.
pub type RemoteFactory = Box<
    dyn FnOnce(&'static bmux_plugin_runtime::rt::host::PlugRtHost, u64) -> Arc<dyn ScopeServices>
        + Send,
>;

/// The plug-rt services offered to one activation, served to a dynamic
/// instance by the loader.
#[derive(Default)]
struct Offers(Vec<(&'static str, RemoteFactory)>);

/// Offer port `name` to the activation of `capabilities`: `local` is taken
/// in process, `remote` serves the same object to a dynamic library.
///
/// # Errors
/// The port was already offered, or the capabilities are poisoned.
pub fn offer<T: Send + 'static>(
    capabilities: &ActivationCapabilities,
    name: &'static str,
    local: T,
    remote: Arc<dyn ScopeServices>,
) -> Result<(), PluginCommandError> {
    offer_with(capabilities, name, local, Box::new(move |_, _| remote))
}

/// [`offer`] with a service built for the dynamic instance scope it serves
/// (a port that reaches the scope's own host objects).
///
/// # Errors
/// As [`offer`].
pub fn offer_with<T: Send + 'static>(
    capabilities: &ActivationCapabilities,
    name: &'static str,
    local: T,
    remote: RemoteFactory,
) -> Result<(), PluginCommandError> {
    let mut offers = capabilities.take::<Offers>().unwrap_or_default();
    if offers.0.iter().any(|(offered, _)| *offered == name) {
        return Err(PluginCommandError::failed(format!(
            "host port {name} offered twice"
        )));
    }
    offers.0.push((name, remote));
    capabilities.insert(offers)?;
    capabilities.insert(local)
}

/// Bind every port offered in `capabilities` to dynamic instance scope
/// `handle`, each under its own name. Released with the scope.
pub(crate) fn serve_dynamic(
    plug_rt: &'static bmux_plugin_runtime::rt::host::PlugRtHost,
    handle: u64,
    capabilities: &ActivationCapabilities,
) {
    let Ok(offers) = capabilities.take::<Offers>() else {
        return;
    };
    for (name, build) in offers.0 {
        let services = build(plug_rt, handle);
        plug_rt.bind_scope_services(handle, name, Arc::new(Named { name, services }));
    }
}

/// An offered service, serving only its own name.
struct Named {
    name: &'static str,
    services: Arc<dyn ScopeServices>,
}

impl ScopeServices for Named {
    fn provides(&self, name: &str) -> bool {
        name == self.name
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        (name == self.name)
            .then(|| self.services.open(name, request, events))
            .flatten()
    }
}

/// Where a port reaches its host object.
#[derive(Clone, Debug)]
pub enum Route<T> {
    /// The object itself (in process).
    Local(T),
    /// The service of this instance scope (a dynamic library).
    Remote { scope: u64 },
}

/// The route of port `name` for the activation of `capabilities`.
///
/// In process it is the offered object; inside a dynamic library, the scope
/// service the host bound the instance scope entered on this thread. `None`
/// when the host offered no such port.
#[must_use]
pub fn take<T: Send + 'static>(
    capabilities: &ActivationCapabilities,
    name: &'static str,
) -> Option<Route<T>> {
    if let Ok(local) = capabilities.take::<T>() {
        return Some(Route::Local(local));
    }
    remote(name).map(|scope| Route::Remote { scope })
}

/// The instance scope entered on this thread, when this image is a dynamic
/// library whose host bound that scope service `name`.
#[must_use]
pub fn remote(name: &'static str) -> Option<u64> {
    if !bmux_plugin_runtime::rt::is_dynamic_build() {
        return None;
    }
    let scope = bmux_plugin_runtime::rt::current_instance();
    bmux_plugin_runtime::rt::services::scope_service_provided(scope, name).then_some(scope)
}

/// A synchronous call to service `name` of `scope`: the host answers by
/// pushing one event frame while it opens the call. `None` when the host
/// refused the call or did not answer in the open.
#[must_use]
pub fn query(scope: u64, name: &str, request: &[u8]) -> Option<Vec<u8>> {
    use bmux_plugin_runtime::rt::services::StreamItem;
    let mut call = bmux_plugin_runtime::rt::services::open_scope_service(scope, name, request, 1)?;
    if call.refused().is_some() {
        return None;
    }
    let context = std::task::Context::from_waker(std::task::Waker::noop());
    match call.poll_next(&context) {
        std::task::Poll::Ready(Ok(StreamItem::Event(frame) | StreamItem::Terminal(frame))) => {
            Some(frame)
        }
        _ => None,
    }
}

/// Answer a [`query`]: push `answer` as the call's first frame now, and end
/// the call.
pub fn answer(events: &StreamEvents, answer: Vec<u8>) -> ServiceOutcome {
    let _ = events.push(answer);
    Box::pin(async { Vec::new() })
}
