//! Author-facing contract surface consumed by BPDL-generated bindings.
//!
//! `schema!` generates, for every provided service interface, a module
//! `<interface>::v<N>` holding:
//!
//! - an async provider trait (`counter::v1::Counter`) whose methods take a
//!   [`Call`] and return [`Result`];
//! - a typed [`Client`](self) over any transport (`counter::v1::Client`);
//! - a dispatch adapter that serves a provider through today's
//!   `PluginInstance::invoke` path, a portable adapter for checked frames, and
//!   a typed-registry registration for the bundled direct-call fast path;
//! - marker impls of [`ProvidedInterface`], [`Provides`] and
//!   [`RequiredInterface`] that a declaration builder uses to type-check
//!   `provide::<dyn counter::v1::Counter>()` and
//!   `require::<counter::v1::Client>()`.
//!
//! Package-level commands and extension points generate [`CommandDecl`]
//! constants with typed [`CommandArgs`], and [`ExtensionPoint`] types with a
//! behavior trait and a wire [`Extends`] adapter.
//!
//! Everything here is host-agnostic: no product types, no globals, and no
//! runtime. See `docs/plugin-author-api.md` for how the `Plugin` trait,
//! `Declarations` and `plugin!` consume these items.

use std::marker::PhantomData;
use switchy_thread::sync::Arc;

#[cfg(test)]
mod commands_tests;
#[cfg(test)]
mod contributions_tests;
mod plugin;
pub use plugin::{
    Activation, CommandHandler, Deactivation, Declarations, DeclaredInstance, EventHandler,
    MissedEventsHandler, NativeCommandHandler, Plugin, PluginCrate, RegistrationsFn, ServiceClient,
    TypedServicesFn, definition, manifest_contribution, packaged,
};

use crate::definition::{PluginCallContext, PluginHostServices};
use crate::{
    CapabilityId, InterfaceId, NativeServiceContext, NativeStreamingServiceContext,
    PluginCommandError, PluginEventKind, PortableServiceProvider, ServiceCancellation,
    ServiceInterfaceDescriptor, TypedServiceRegistry,
};

/// Result of an author handler.
pub type Result<T> = std::result::Result<T, Error>;

/// Author handler failure: an exit code and a message carried to the caller.
pub type Error = PluginCommandError;

/// Boxed `Send` future used where generated bindings need type erasure.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Per-call context handed to every generated provider method.
///
/// It identifies the invocation and caller when the call arrived through the
/// host, and carries the provider's event emitter. A direct in-process call
/// with no host invocation uses [`Call::detached`].
#[derive(Clone, Default)]
pub struct Call {
    invocation: Option<PluginCallContext>,
    caller_plugin_id: Option<String>,
    caller_client_id: Option<switchy_uuid::Uuid>,
    events: Option<Arc<dyn EventEmitter>>,
    /// Host services a provider-bound base call carries for calls that
    /// arrive without an invocation (the bundled direct fast path).
    bound_host: Option<PluginHostServices>,
    /// Command-outcome metadata recorded by a command handler.
    outcome: Option<Arc<switchy_thread::sync::Mutex<CommandMetadata>>>,
    /// The callback entry the body of this call holds, while it holds it, so
    /// synchronous work can run inside it ([`Call::blocking_entered`]).
    entry: Option<switchy_thread::sync::Weak<HeldEntry>>,
    /// The host's own context of a service invocation, for providers that
    /// declared they check it ([`Call::service_context`]).
    service: Option<Arc<NativeServiceContext>>,
}

/// Command-outcome metadata: generic, host-interpreted keys.
pub type CommandMetadata = std::collections::BTreeMap<String, serde_json::Value>;

impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call")
            .field(
                "invocation",
                &self.invocation.as_ref().map(|c| &c.invocation_id),
            )
            .field("caller_plugin_id", &self.caller_plugin_id)
            .field("caller_client_id", &self.caller_client_id)
            .field("events", &self.events.is_some())
            .field("bound_host", &self.bound_host.is_some())
            .field("outcome", &self.outcome.is_some())
            .field("entry", &self.entry.is_some())
            .field("service", &self.service.is_some())
            .finish()
    }
}

/// The callback entry an author body holds for its whole run, as
/// [`Call::blocking_entered`] reaches it.
pub(crate) struct HeldEntry {
    thread_context: Option<crate::PluginEntryThreadContext>,
}

impl HeldEntry {
    pub(crate) fn new(guard: &crate::PluginCallbackEntryGuard) -> Self {
        Self {
            thread_context: guard.thread_context().cloned(),
        }
    }
}

impl Call {
    /// A call with no host invocation (direct typed call or test).
    #[must_use]
    pub fn detached() -> Self {
        Self::default()
    }

    /// A call admitted by the host for one service invocation.
    #[must_use]
    pub fn from_service(call: PluginCallContext, context: &NativeServiceContext) -> Self {
        Self {
            invocation: Some(call),
            caller_plugin_id: Some(context.request.caller_plugin_id.clone())
                .filter(|id| !id.is_empty()),
            caller_client_id: context.caller_client_id,
            ..Self::default()
        }
    }

    /// A call admitted by the host with no service request (commands).
    #[must_use]
    pub fn from_invocation(call: PluginCallContext) -> Self {
        Self {
            invocation: Some(call),
            ..Self::default()
        }
    }

    /// Bind host services for calls that arrive without an invocation: a
    /// provider-bound base call made from the activation's services, so the
    /// bundled direct fast path can make onward calls the way a host-routed
    /// call does. An invocation's own services always take precedence.
    #[must_use]
    pub fn with_bound_host(mut self, host: Option<PluginHostServices>) -> Self {
        self.bound_host = host;
        self
    }

    /// Collect command-outcome metadata recorded through
    /// [`Call::record_outcome`]. Command dispatch attaches a fresh sink per
    /// command; other calls record nothing.
    #[must_use]
    pub fn with_outcome(mut self) -> Self {
        self.outcome = Some(Arc::default());
        self
    }

    /// Carry the host's context of this service invocation
    /// ([`Self::service_context`]).
    #[must_use]
    pub fn with_service_context(mut self, context: Arc<NativeServiceContext>) -> Self {
        self.service = Some(context);
        self
    }

    /// The host's own context of this service invocation (its request,
    /// deadline, enabled plugins and authority bridge), when the provider
    /// was declared with
    /// [`provide_with_service_context`](Declarations::provide_with_service_context)
    /// and the call came through the host. A provider that keeps checking
    /// its caller's authority after it answers (queued input, say) holds it.
    #[must_use]
    pub const fn service_context(&self) -> Option<&Arc<NativeServiceContext>> {
        self.service.as_ref()
    }

    /// Bind the callback entry the body of this call holds, for
    /// [`Self::blocking_entered`]. Only a weak view: a clone of this call
    /// that outlives the body never extends the entry.
    #[must_use]
    pub(crate) fn with_entry(mut self, entry: Option<&Arc<HeldEntry>>) -> Self {
        self.entry = entry.map(Arc::downgrade);
        self
    }

    /// Record command-outcome metadata (for example
    /// [`crate::COMMAND_OUTCOME_STATUS_MESSAGE_KEY`]) returned with this
    /// command's outcome. Async-safe replacement for
    /// [`crate::record_command_outcome_metadata`], whose thread-local capture
    /// does not survive an `.await`. Outside a command it records nothing.
    pub fn record_outcome(&self, key: impl Into<String>, value: serde_json::Value) {
        if let Some(outcome) = &self.outcome
            && let Ok(mut metadata) = outcome.lock()
        {
            metadata.insert(key.into(), value);
        }
    }

    /// Record the command's status message
    /// ([`crate::COMMAND_OUTCOME_STATUS_MESSAGE_KEY`]).
    pub fn set_status_message(&self, message: impl Into<String>) {
        self.record_outcome(
            crate::COMMAND_OUTCOME_STATUS_MESSAGE_KEY,
            serde_json::Value::String(message.into()),
        );
    }

    /// Run a synchronous section that records metadata through
    /// [`crate::record_command_outcome_metadata`], and keep what it recorded
    /// as this command's outcome metadata. `body` must not suspend.
    pub fn capture_outcome<T>(&self, body: impl FnOnce() -> T) -> T {
        let (value, metadata) = crate::host_services::capture_command_outcome_metadata(body);
        for (key, value) in metadata {
            self.record_outcome(key, value);
        }
        value
    }

    /// Run legacy synchronous work (blocking host calls through a raw
    /// context) on the host's blocking pool, keeping the metadata it records
    /// through [`crate::record_command_outcome_metadata`] as this command's
    /// outcome metadata. Prefer async generated clients.
    ///
    /// # Errors
    /// The blocking pool could not run `work`.
    pub async fn blocking_captured<T: Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        let (value, metadata) = blocking(name, move || {
            crate::host_services::capture_command_outcome_metadata(work)
        })
        .await?;
        for (key, value) in metadata {
            self.record_outcome(key, value);
        }
        Ok(value)
    }

    /// Run synchronous work on the host's blocking pool inside the callback
    /// entry this call's body holds, keeping the outcome metadata it records.
    /// Use it for synchronous work that needs the entry's thread context,
    /// such as capturing the issuing command's async route; host calls made
    /// from any thread while the body holds its entry (plain
    /// [`blocking`] work included) carry the entry already. Without a host
    /// execution authority (tests, detached calls) it runs like
    /// [`Self::blocking_captured`].
    ///
    /// # Errors
    /// The body no longer holds its entry, or the host could not run `work`.
    pub async fn blocking_entered<T: Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        let Some(entry) = &self.entry else {
            return self.blocking_captured(name, work).await;
        };
        let context = entry
            .upgrade()
            .ok_or_else(|| Error::unavailable(format!("{name}: the callback entry has ended")))?
            .thread_context
            .clone();
        self.blocking_captured(name, move || {
            let _thread = context.as_ref().map(|enter| enter());
            work()
        })
        .await
    }

    /// The metadata recorded so far.
    #[must_use]
    pub fn outcome_metadata(&self) -> CommandMetadata {
        self.outcome
            .as_ref()
            .and_then(|outcome| outcome.lock().ok().map(|metadata| metadata.clone()))
            .unwrap_or_default()
    }

    /// Attach the emitter that [`Call::emit`] publishes through.
    #[must_use]
    pub fn with_events(mut self, events: Arc<dyn EventEmitter>) -> Self {
        self.events = Some(events);
        self
    }

    /// Host invocation authority, when the call came through the host.
    #[must_use]
    pub const fn invocation(&self) -> Option<&PluginCallContext> {
        self.invocation.as_ref()
    }

    /// Plugin that issued the call, when known.
    #[must_use]
    pub fn caller_plugin_id(&self) -> Option<&str> {
        self.caller_plugin_id.as_deref()
    }

    /// Client on whose behalf the call runs, when known.
    #[must_use]
    pub const fn caller_client_id(&self) -> Option<switchy_uuid::Uuid> {
        self.caller_client_id
    }

    /// Cancellation of the host invocation, when the call came through the host.
    #[must_use]
    pub fn cancellation(&self) -> Option<&ServiceCancellation> {
        self.invocation.as_ref().map(|call| &call.cancellation)
    }

    /// Host services for onward calls under this invocation's authority.
    #[must_use]
    pub fn host(&self) -> Option<&PluginHostServices> {
        self.invocation
            .as_ref()
            .and_then(|call| call.host_services.as_ref())
            .or(self.bound_host.as_ref())
    }

    /// Host services for onward calls, or an `unavailable` error naming
    /// `operation` when the call carries none.
    ///
    /// # Errors
    /// The call arrived without host services.
    pub fn require_host(&self, operation: &str) -> Result<&PluginHostServices> {
        self.host()
            .ok_or_else(|| Error::unavailable(format!("{operation} needs host services")))
    }

    /// Publish a contract event on its generated channel.
    ///
    /// The payload crosses as JSON, the host event bus's serialized form,
    /// so subscribers in either packaging mode decode it with the
    /// generated `subscribe_<event>()`.
    ///
    /// # Errors
    /// Fails when no emitter is attached, the payload cannot be encoded, or
    /// the emitter rejects it.
    // Taking the event by value mirrors publishing it: the caller hands it off.
    #[allow(clippy::needless_pass_by_value)]
    pub fn emit<E: ContractEvent>(&self, event: E) -> Result<()> {
        let events = self.events.as_ref().ok_or_else(|| {
            Error::unavailable(format!(
                "no event emitter is attached for '{}'",
                E::KIND.as_str()
            ))
        })?;
        let payload =
            serde_json::to_vec(&event).map_err(|error| Error::failed(error.to_string()))?;
        events.emit(&E::KIND, E::DELIVERY, payload)
    }
}

/// How a contract event channel delivers values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventDelivery {
    /// Every subscriber receives every value.
    Broadcast,
    /// Retained state: new subscribers receive the latest value first.
    State,
}

/// Publishes encoded contract events. The host or a test supplies it.
pub trait EventEmitter: Send + Sync {
    /// # Errors
    /// Returns an error when the event cannot be delivered.
    fn emit(&self, kind: &PluginEventKind, delivery: EventDelivery, payload: Vec<u8>)
    -> Result<()>;
}

/// An event payload bound to its BPDL interface's channel.
pub trait ContractEvent: serde::Serialize + Send + 'static {
    /// Namespaced event channel (`<plugin.id>/<interface>`).
    const KIND: PluginEventKind;
    /// Broadcast or retained state.
    const DELIVERY: EventDelivery;
}

/// Where typed subscriptions come from: the host's subscription route.
///
/// [`PluginHostServices`] implements it in both packaging modes (the
/// subscription is owned by the activation those services belong to);
/// tests can supply their own.
pub trait EventSource {
    /// Subscribe to one serialized event channel (`state` for retained state).
    ///
    /// # Errors
    /// The host bound no route, the activation is closed, or the channel
    /// cannot be observed.
    fn subscribe_event(
        &self,
        kind: &str,
        state: bool,
    ) -> crate::Result<crate::HostEventSubscription>;
}

impl EventSource for PluginHostServices {
    fn subscribe_event(
        &self,
        kind: &str,
        state: bool,
    ) -> crate::Result<crate::HostEventSubscription> {
        Self::subscribe_event(self, kind, state)
    }
}

/// A typed stream of one BPDL event channel, returned by a generated
/// client's `subscribe_<event>()`.
///
/// Items arrive in order; a state channel yields its current value first
/// (an unset state channel yields nothing until its first publication). The
/// stream ends (`None`) when the owning activation is released or the
/// channel goes away; dropping it releases the subscription. Waits are
/// woken by the host in both packaging modes.
pub struct Subscription<E> {
    inner: crate::HostEventSubscription,
    state: bool,
    event: PhantomData<fn() -> E>,
}

impl<E> std::fmt::Debug for Subscription<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl<E: serde::de::DeserializeOwned> Subscription<E> {
    /// The next event, `Some(Err(..))` for a payload that does not decode as
    /// `E` (the stream continues), or `None` once the stream ended.
    pub async fn next(&mut self) -> Option<Result<E>> {
        loop {
            let payload = self.inner.next().await?;
            if self.state && payload.as_slice() == b"null" {
                // A registered state channel with no publication yet.
                continue;
            }
            return Some(serde_json::from_slice(&payload).map_err(|error| {
                Error::failed(format!(
                    "event payload does not match its contract: {error}"
                ))
            }));
        }
    }
}

/// Subscribe to `kind` through `source`, decoding payloads as `E`. Generated
/// `subscribe_<event>()` methods call this with their channel's constants.
///
/// # Errors
/// As [`EventSource::subscribe_event`].
pub fn subscribe<E: serde::de::DeserializeOwned>(
    source: &impl EventSource,
    kind: &PluginEventKind,
    delivery: EventDelivery,
) -> Result<Subscription<E>> {
    let state = delivery == EventDelivery::State;
    let inner = source
        .subscribe_event(kind.as_str(), state)
        .map_err(|error| Error::unavailable(error.to_string()))?;
    Ok(Subscription {
        inner,
        state,
        event: PhantomData,
    })
}

/// A generated client for a BPDL events interface.
///
/// Declared with `Declarations::subscribe::<C>()` and obtained from
/// `Activation::events::<C>()`.
pub trait EventClient: Sized {
    /// The interface's channel.
    const KIND: PluginEventKind;
    /// Broadcast or retained state.
    const DELIVERY: EventDelivery;
    /// Connect through the activation's host services.
    fn connect(host: PluginHostServices) -> Self;
}

/// A BPDL service interface a plugin can provide. Implemented by the
/// generated `dyn <Interface>` marker type.
pub trait ProvidedInterface {
    /// Generated service descriptor (capability, kind, interface id, contract).
    const DESCRIPTOR: ServiceInterfaceDescriptor;
}

/// `P` implements the provided interface `Self` (`dyn counter::v1::Counter`).
/// A declaration of `provide::<dyn I>()` for a plugin that does not implement
/// `I` fails to compile.
///
/// Calls that arrive without host invocation context (direct bundled calls
/// and portable frames) run with `base`: the provider-bound [`Call`] that
/// carries its event emitter.
pub trait Provides<P>: ProvidedInterface {
    /// Byte-level checked adapter for dylib and cross-process callers.
    fn portable(provider: Arc<P>, base: Call) -> Arc<dyn PortableServiceProvider>;

    /// Register `provider` for the bundled direct typed-call fast path,
    /// together with its portable adapter.
    ///
    /// # Errors
    /// Returns an error when the registry rejects the descriptor.
    fn register(
        provider: Arc<P>,
        base: Call,
        registry: &mut TypedServiceRegistry,
    ) -> crate::Result<()>;

    /// Serve one host invocation of this interface through `provider`.
    fn dispatch(
        provider: &P,
        call: Call,
        context: NativeServiceContext,
    ) -> BoxFuture<'_, Result<crate::ServiceResponse>>;

    /// Serve one streaming host invocation (`PluginInstance::invoke_streaming`).
    fn dispatch_streaming(
        provider: &P,
        call: Call,
        context: NativeStreamingServiceContext,
    ) -> BoxFuture<'_, Result<crate::ServiceResponse>>;
}

/// A `@provider-scoped` BPDL service interface a plugin can provide.
///
/// One contract many plugins serve, each under the capability its world
/// names (`provide alias.iface capability <id>;`). Implemented by the
/// generated `dyn <Interface>` marker type.
pub trait ProvidedScopedInterface {
    /// The interface's id; the plugin's world supplies its descriptor.
    const INTERFACE_ID: InterfaceId;

    /// The interface's descriptor for the provider guarded by `capability`.
    fn descriptor(capability: CapabilityId) -> ServiceInterfaceDescriptor;
}

/// `P` implements the `@provider-scoped` interface `Self`. Declared with
/// `Declarations::provide_scoped::<dyn I>()`; the capability comes from the
/// plugin's BPDL world.
pub trait ProvidesScoped<P>: ProvidedScopedInterface {
    /// Byte-level checked adapter serving `descriptor`.
    fn portable(
        provider: Arc<P>,
        base: Call,
        descriptor: ServiceInterfaceDescriptor,
    ) -> Arc<dyn PortableServiceProvider>;

    /// Register `provider` under `descriptor` for the bundled direct
    /// typed-call fast path, together with its portable adapter.
    ///
    /// # Errors
    /// Returns an error when the registry rejects the descriptor.
    fn register(
        provider: Arc<P>,
        base: Call,
        descriptor: ServiceInterfaceDescriptor,
        registry: &mut TypedServiceRegistry,
    ) -> crate::Result<()>;

    /// Serve one host invocation of this interface through `provider`.
    fn dispatch(
        provider: &P,
        call: Call,
        context: NativeServiceContext,
    ) -> BoxFuture<'_, Result<crate::ServiceResponse>>;

    /// Serve one streaming host invocation (`PluginInstance::invoke_streaming`).
    fn dispatch_streaming(
        provider: &P,
        call: Call,
        context: NativeStreamingServiceContext,
    ) -> BoxFuture<'_, Result<crate::ServiceResponse>>;
}

/// A typed client for a BPDL service interface a plugin consumes.
pub trait RequiredInterface {
    /// Generated service descriptor of the consumed interface.
    const DESCRIPTOR: ServiceInterfaceDescriptor;
}

/// Typed arguments of a BPDL plugin command, parsed from its CLI arguments.
pub trait CommandArgs: Sized {
    /// Parse `--name value` style arguments as declared in the manifest.
    ///
    /// # Errors
    /// Returns an invalid-arguments error naming the offending argument.
    fn parse(arguments: &[String]) -> Result<Self>;
}

/// The command handler set generated for a plugin's manifest
/// (`declaration::Commands`): every command the manifest declares, by name.
/// Implemented by the generated `dyn Commands` marker type.
pub trait CommandSet {
    /// Names of the handled commands, in manifest order.
    const NAMES: &'static [&'static str];
}

/// `P` implements the generated command handler trait `Self`
/// (`dyn declaration::Commands`). Declaring `commands::<dyn Commands>()` for a
/// plugin that does not implement it fails to compile.
pub trait HandlesCommands<P>: CommandSet {
    /// Run command `name` through `plugin`: typed BPDL commands parse their
    /// arguments first; BPDL `cli-command`s receive the raw context.
    /// `None` when `name` is not one of [`CommandSet::NAMES`].
    fn dispatch<'a>(
        plugin: &'a P,
        call: &'a Call,
        name: &str,
        context: crate::NativeCommandContext,
    ) -> Option<BoxFuture<'a, Result<i32>>>;
}

/// A BPDL plugin command with typed arguments.
pub struct CommandDecl<A> {
    name: &'static str,
    args: PhantomData<fn() -> A>,
}

impl<A> CommandDecl<A> {
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            args: PhantomData,
        }
    }

    /// Command name as declared in BPDL and the manifest.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }
}

impl<A: CommandArgs> CommandDecl<A> {
    /// Parse this command's arguments.
    ///
    /// # Errors
    /// Returns an invalid-arguments error.
    pub fn parse(&self, arguments: &[String]) -> Result<A> {
        A::parse(arguments)
    }
}

impl<A> Clone for CommandDecl<A> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<A> Copy for CommandDecl<A> {}

impl<A> std::fmt::Debug for CommandDecl<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CommandDecl").field(&self.name).finish()
    }
}

/// A typed extension point declared in BPDL (`extension-point p version N`).
pub trait ExtensionPoint {
    /// Stable id, `<package>.<name>/v<version>`.
    const ID: &'static str;
    /// Extension point version.
    const VERSION: u32;
    /// Declarative data every contribution supplies, readable before activation.
    type Data: serde::Serialize + serde::de::DeserializeOwned + Send + 'static;

    /// Where a contribution sorts (ascending); hosts break ties on plugin
    /// id. Generated from a data field named `order`.
    fn order(data: &Self::Data) -> i64 {
        let _ = data;
        0
    }

    /// A contribution's identity within the point; hosts reject a second
    /// contribution with the same key. Generated from a string data field
    /// named `id`.
    fn key(data: &Self::Data) -> Option<&str> {
        let _ = data;
        None
    }
}

/// `B` implements the behavior of extension point `Self`.
pub trait Extends<B>: ExtensionPoint {
    /// Decode one wire request, run the behavior and encode its response.
    fn dispatch<'a>(
        behavior: &'a B,
        call: &'a Call,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>>>;
}

/// Plugin metadata derived from a generated manifest.
///
/// Id, version, component roles, required capabilities and contracts all
/// come from the manifest, so a definition can never disagree with its
/// declaration.
///
/// `services` are the generated descriptors of the provided interfaces
/// (`declaration::SERVICE_CONTRACTS`). Their contract identities are embedded
/// as `modeled_service_contracts`, the evidence a host needs to route checked
/// frames to a dylib. Descriptors without evidence (unresolved imported wire
/// types) keep routing but are never advertised.
///
/// # Errors
/// Rejects a manifest that is not valid TOML or lacks id, version or roles.
pub fn metadata(
    manifest: &str,
    services: &[ServiceInterfaceDescriptor],
) -> Result<crate::definition::PluginMetadata> {
    metadata_with_declared(manifest, services, &[], false)
}

/// [`metadata`] plus what the plugin's code declared.
///
/// Embedded in the manifest, it reaches the host the same way in both packaging
/// modes: the host IO the plugin uses (`Declarations::host_io`) and whether it
/// has no handler for host events (`Declarations::on_event`).
///
/// # Errors
/// As [`metadata`].
pub fn metadata_with_declared(
    manifest: &str,
    services: &[ServiceInterfaceDescriptor],
    host_io: &[crate::rt::io::HostIo],
    ignores_events: bool,
) -> Result<crate::definition::PluginMetadata> {
    let mut value: bmux_toml::Table =
        bmux_toml::from_str(manifest).map_err(|error| Error::failed(error.to_string()))?;
    if !host_io.is_empty() {
        let mut declared = host_io.to_vec();
        declared.sort_unstable();
        declared.dedup();
        value.insert(
            "host_io".into(),
            bmux_toml::to_value(&declared).map_err(|error| Error::failed(error.to_string()))?,
        );
    }
    if ignores_events {
        value.insert("ignores_events".into(), true.into());
    }
    let modeled = services
        .iter()
        .filter(|descriptor| !descriptor.contract.is_empty())
        .map(|descriptor| crate::definition::DeclaredServiceContract {
            capability: descriptor.capability.as_str().to_owned(),
            kind: descriptor.kind,
            interface_id: descriptor.interface_id.as_str().to_owned(),
            contract: descriptor.contract.to_vec(),
        })
        .collect::<Vec<_>>();
    for contract in &modeled {
        contract.validate()?;
    }
    if !modeled.is_empty() {
        value.insert(
            "modeled_service_contracts".into(),
            bmux_toml::to_value(&modeled).map_err(|error| Error::failed(error.to_string()))?,
        );
    }
    let contracts = negotiation_contracts(&value, &modeled)?;
    if !contracts.is_empty() {
        value.insert(
            "contracts".into(),
            bmux_toml::to_value(&contracts).map_err(|error| Error::failed(error.to_string()))?,
        );
    }
    let manifest =
        bmux_toml::to_string(&value).map_err(|error| Error::failed(error.to_string()))?;
    // The identity comes from the table just serialized; reparsing the text
    // would read the same values back.
    identity_metadata(bmux_toml::Value::Table(value), manifest)
}

/// Version-negotiation contracts: the manifest's explicit ones plus one per
/// modeled `<name>/v<N>` interface (major `N`). An explicit entry for the same
/// interface must agree.
fn negotiation_contracts(
    manifest: &bmux_toml::Table,
    modeled: &[crate::definition::DeclaredServiceContract],
) -> Result<Vec<crate::definition::ContractDescriptor>> {
    let mut contracts = manifest
        .get("contracts")
        .cloned()
        .map(bmux_toml::from_value::<Vec<crate::definition::ContractDescriptor>>)
        .transpose()
        .map_err(|error| Error::failed(error.to_string()))?
        .unwrap_or_default();
    for service in modeled {
        let Some((_, version)) = service.interface_id.rsplit_once("/v") else {
            continue;
        };
        let major = version
            .parse::<u16>()
            .ok()
            .filter(|major| *major > 0 && major.to_string() == version)
            .ok_or_else(|| Error::failed("invalid generated interface version"))?;
        let descriptor = crate::definition::ContractDescriptor {
            interface_id: service.interface_id.clone(),
            major,
            minor: 0,
        };
        match contracts
            .iter()
            .find(|entry| entry.interface_id == descriptor.interface_id)
        {
            Some(explicit) if explicit != &descriptor => {
                return Err(Error::failed(
                    "explicit contract conflicts with generated version evidence",
                ));
            }
            Some(_) => {}
            None => contracts.push(descriptor),
        }
    }
    Ok(contracts)
}

fn identity_metadata(
    manifest_value: bmux_toml::Value,
    manifest: String,
) -> Result<crate::definition::PluginMetadata> {
    #[derive(serde::Deserialize)]
    struct Identity {
        id: String,
        version: String,
        #[serde(default)]
        component_roles: Vec<crate::definition::ComponentRole>,
        #[serde(default)]
        required_capabilities: Vec<String>,
        #[serde(default)]
        contracts: Vec<crate::definition::ContractDescriptor>,
    }
    let mut identity: Identity =
        bmux_toml::from_value(manifest_value).map_err(|error| Error::failed(error.to_string()))?;
    // Capabilities are a set; hosts read them in canonical (sorted) order.
    identity.required_capabilities.sort();
    identity.required_capabilities.dedup();
    if identity.component_roles.is_empty() {
        return Err(Error::failed(
            "manifest must declare component_roles explicitly",
        ));
    }
    Ok(crate::definition::PluginMetadata {
        plugin_id: identity.id,
        version: identity.version,
        roles: identity.component_roles,
        required_capabilities: identity.required_capabilities,
        contracts: identity.contracts,
        manifest_toml: Some(manifest),
    })
}

/// Run a synchronous body (for example legacy blocking host calls) on the
/// host's blocking pool, owned by the current operation, and await it.
///
/// # Errors
/// Fails when the host cannot run the work or it panicked.
pub async fn blocking<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    crate::rt::spawn_blocking_for_operation(name, work)
        .await
        .map_err(|error| Error::failed(format!("{name}: {error}")))
}

/// Map a transport failure from a generated client call to an author error.
#[must_use]
pub fn client_error(error: crate::TypedServiceClientError) -> Error {
    match error {
        crate::TypedServiceClientError::Dispatch(crate::TypedDispatchClientError::Server {
            details,
            ..
        }) => Error::failed(details),
        other => Error::failed(other.to_string()),
    }
}

/// Map an author error to the service response the host returns to callers:
/// a passed deadline is a timeout; otherwise the error's service code
/// ([`Error::service`]), or the generic `provider_failed`.
#[must_use]
pub fn error_response(error: &Error) -> crate::ServiceResponse {
    if error.code == crate::EXIT_TEMPFAIL {
        return crate::ServiceResponse::deadline_exceeded(error.message.clone());
    }
    crate::ServiceResponse::error(
        error.service_code().unwrap_or("provider_failed"),
        error.message.clone(),
    )
}

/// Parser for generated command arguments (`--name value`, `--name=value`,
/// bare `--flag` for booleans, repeated names for lists).
#[derive(Debug)]
pub struct CommandArgParser<'a> {
    values: Vec<(&'a str, Option<&'a str>)>,
}

impl<'a> CommandArgParser<'a> {
    /// Split `arguments` into named values.
    ///
    /// # Errors
    /// Rejects positional arguments and empty names.
    pub fn new(arguments: &'a [String], booleans: &[&str]) -> Result<Self> {
        let mut values = Vec::new();
        let mut iter = arguments.iter().map(String::as_str);
        while let Some(token) = iter.next() {
            let Some(name) = token.strip_prefix("--").filter(|name| !name.is_empty()) else {
                return Err(Error::invalid_arguments(format!(
                    "unexpected argument '{token}'; arguments are named (--name value)"
                )));
            };
            if let Some((name, value)) = name.split_once('=') {
                values.push((name, Some(value)));
            } else if booleans.contains(&name) {
                values.push((name, None));
            } else {
                let value = iter.next().ok_or_else(|| {
                    Error::invalid_arguments(format!("argument '--{name}' requires a value"))
                })?;
                values.push((name, Some(value)));
            }
        }
        Ok(Self { values })
    }

    /// Reject names the command does not declare.
    ///
    /// # Errors
    /// Names the first unknown argument.
    pub fn deny_unknown(&self, known: &[&str]) -> Result<()> {
        self.values
            .iter()
            .find(|(name, _)| !known.contains(name))
            .map_or(Ok(()), |(name, _)| {
                Err(Error::invalid_arguments(format!(
                    "unknown argument '--{name}'"
                )))
            })
    }

    /// The last value of an optional argument.
    ///
    /// # Errors
    /// Fails when the value cannot be parsed.
    pub fn optional<T: std::str::FromStr>(&self, name: &str) -> Result<Option<T>> {
        self.values
            .iter()
            .rev()
            .find(|(candidate, _)| *candidate == name)
            .map(|(_, value)| parse_value(name, value.unwrap_or("true")))
            .transpose()
    }

    /// A required argument.
    ///
    /// # Errors
    /// Fails when it is missing or cannot be parsed.
    pub fn required<T: std::str::FromStr>(&self, name: &str) -> Result<T> {
        self.optional(name)?.ok_or_else(|| {
            Error::invalid_arguments(format!("missing required argument '--{name}'"))
        })
    }

    /// Every value of a repeated argument.
    ///
    /// # Errors
    /// Fails when a value cannot be parsed.
    pub fn many<T: std::str::FromStr>(&self, name: &str) -> Result<Vec<T>> {
        self.values
            .iter()
            .filter(|(candidate, _)| *candidate == name)
            .map(|(_, value)| parse_value(name, value.unwrap_or("true")))
            .collect()
    }

    /// Whether a boolean flag is set.
    ///
    /// # Errors
    /// Fails when an explicit value is not a boolean.
    pub fn flag(&self, name: &str) -> Result<bool> {
        Ok(self.optional::<bool>(name)?.unwrap_or(false))
    }
}

fn parse_value<T: std::str::FromStr>(name: &str, value: &str) -> Result<T> {
    value
        .parse()
        .map_err(|_| Error::invalid_arguments(format!("invalid value '{value}' for '--{name}'")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct Changed {
        value: u64,
    }
    impl ContractEvent for Changed {
        const KIND: PluginEventKind = PluginEventKind::from_static("acme.counter/counter");
        const DELIVERY: EventDelivery = EventDelivery::State;
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<(String, EventDelivery, Vec<u8>)>>);
    impl EventEmitter for Recorder {
        fn emit(
            &self,
            kind: &PluginEventKind,
            delivery: EventDelivery,
            payload: Vec<u8>,
        ) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .push((kind.as_str().to_owned(), delivery, payload));
            Ok(())
        }
    }

    #[test]
    fn error_responses_carry_the_authors_service_code() {
        let coded = error_response(&Error::service("broker_cancelled", "cancelled by caller"));
        let error = coded.error.unwrap();
        assert_eq!(error.code, "broker_cancelled");
        assert_eq!(error.message, "cancelled by caller");
        let kept = Error::unavailable("gone").with_service_code("plugin_gone");
        assert_eq!(kept.code, crate::EXIT_UNAVAILABLE);
        assert_eq!(error_response(&kept).error.unwrap().code, "plugin_gone");
        assert_eq!(
            error_response(&Error::failed("plain")).error.unwrap().code,
            "provider_failed"
        );
        // A passed deadline stays a timeout whatever the author named.
        let late = Error::deadline_exceeded("late").with_service_code("ignored");
        assert_eq!(
            error_response(&late).error.unwrap().code,
            crate::ServiceError::DEADLINE_EXCEEDED
        );
    }

    #[test]
    fn emit_encodes_on_the_generated_channel_and_requires_an_emitter() {
        assert!(Call::detached().emit(Changed { value: 1 }).is_err());
        let recorder = Arc::new(Recorder::default());
        let call = Call::detached().with_events(recorder.clone());
        call.emit(Changed { value: 7 }).unwrap();
        let (kind, delivery, payload) = recorder.0.lock().unwrap().remove(0);
        assert_eq!(kind, "acme.counter/counter");
        assert_eq!(delivery, EventDelivery::State);
        let decoded: Changed = serde_json::from_slice(&payload).unwrap();
        assert_eq!(decoded, Changed { value: 7 });
    }

    /// A host subscription over a fixed list of JSON payloads.
    struct Fixed(std::collections::VecDeque<Vec<u8>>);
    impl crate::HostEventStream for Fixed {
        fn poll_next(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Vec<u8>>> {
            std::task::Poll::Ready(self.0.pop_front())
        }
    }

    #[derive(Clone, Default)]
    struct Source(Arc<Mutex<Vec<(String, bool)>>>);
    impl EventSource for Source {
        fn subscribe_event(
            &self,
            kind: &str,
            state: bool,
        ) -> crate::Result<crate::HostEventSubscription> {
            self.0.lock().unwrap().push((kind.to_owned(), state));
            Ok(crate::HostEventSubscription::new(Fixed(
                [b"null".to_vec(), br#"{"value":3}"#.to_vec(), b"{}".to_vec()].into(),
            )))
        }
    }

    #[switchy_async::test]
    async fn subscriptions_decode_typed_events_and_skip_unset_state() {
        let source = Source::default();
        let mut changes =
            subscribe::<Changed>(&source, &Changed::KIND, EventDelivery::State).unwrap();
        assert_eq!(
            source.0.lock().unwrap().as_slice(),
            [("acme.counter/counter".to_owned(), true)]
        );
        assert_eq!(changes.next().await.unwrap().unwrap(), Changed { value: 3 });
        assert!(changes.next().await.unwrap().is_err(), "mismatch surfaces");
        assert!(changes.next().await.is_none());
    }

    #[test]
    fn command_arguments_are_named_typed_and_strict() {
        let args = [
            "--name",
            "ada",
            "--count=3",
            "--loud",
            "--tag",
            "a",
            "--tag",
            "b",
        ]
        .map(String::from);
        let parser = CommandArgParser::new(&args, &["loud"]).unwrap();
        parser
            .deny_unknown(&["name", "count", "loud", "tag"])
            .unwrap();
        assert_eq!(parser.required::<String>("name").unwrap(), "ada");
        assert_eq!(parser.optional::<u32>("count").unwrap(), Some(3));
        assert!(parser.flag("loud").unwrap());
        assert_eq!(parser.many::<String>("tag").unwrap(), ["a", "b"]);
        assert!(parser.deny_unknown(&["name"]).is_err());
        assert!(parser.required::<String>("missing").is_err());
        assert!(CommandArgParser::new(&["positional".to_owned()], &[]).is_err());
        assert!(CommandArgParser::new(&["--name".to_owned()], &[]).is_err());
    }
}
