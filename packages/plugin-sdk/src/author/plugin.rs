//! The single author trait, its declaration builder and the host bridge.
//!
//! A plugin implements [`Plugin`]: `declare` lists what it provides,
//! requires, handles and contributes (all type-checked against the
//! BPDL-generated bindings), and `activate`/`deactivate` own its runtime
//! work. [`crate::plugin!`] turns the type into a `plugin_definition()` whose
//! instances are [`DeclaredInstance`]s: a generic implementation of today's
//! `PluginInstance`, so the host is unchanged.

use std::collections::BTreeSet;
use std::future::Future;
use switchy_thread::sync::{Arc, Mutex};

use super::{
    BoxFuture, Call, CommandArgs, CommandDecl, ContractEvent, Error, EventClient, EventDelivery,
    EventEmitter, Extends, ExtensionPoint, HandlesCommands, Provides, ProvidesScoped,
    RequiredInterface, Result,
};
use crate::definition::{
    CommandOutcome, LoadedInstanceId, PluginCallContext, PluginCreateContext, PluginFuture,
    PluginHostServices, PluginInstance, PluginLifecycleContext, PluginResult,
};
use crate::{
    ContributionRegistrar, InterfaceId, NativeCommandContext, NativeLifecycleContext,
    NativeServiceContext, NativeStreamingServiceContext, PluginCallbackContext, PluginEvent,
    PluginEventKind, PortableServiceProvider, ServiceInterfaceDescriptor, ServiceResponse,
    TypedServiceRegistrationContext, TypedServiceRegistry,
};

/// The one author trait.
///
/// Construction uses `Default` or a `create` function named in
/// [`crate::plugin!`]; every host scope gets a fresh instance.
pub trait Plugin: Send + Sync + 'static {
    /// What this plugin provides, requires, handles and contributes. Pure:
    /// no side effects and no host access.
    fn declare(d: &mut Declarations<Self>)
    where
        Self: Sized;

    /// Start: subscribe, spawn scoped tasks, read settings. Everything
    /// acquired here is owned by the activation.
    fn activate(&self, cx: &mut Activation) -> impl Future<Output = Result<()>> + Send {
        let _ = cx;
        async { Ok(()) }
    }

    /// Optional final flush; scoped tasks are already being drained.
    fn deactivate(&self, cx: &mut Deactivation) -> impl Future<Output = Result<()>> + Send {
        let _ = cx;
        async { Ok(()) }
    }
}

/// A typed client a plugin can obtain from its activation.
pub trait ServiceClient: RequiredInterface + Sized {
    /// Connect through the activation's host services.
    fn connect(host: PluginHostServices) -> Self;

    /// Call a bundled provider registered in a typed service handle
    /// directly, with no serialization (the bundled fast path).
    ///
    /// # Errors
    /// The handle holds a different provider type, or the client has no
    /// direct path.
    fn direct(handle: &crate::TypedServiceHandle) -> crate::Result<Self> {
        let _ = handle;
        Err(crate::PluginError::UnsupportedHostOperation {
            operation: "direct typed client",
        })
    }
}

/// A command handler: `async fn(&Call, Args) -> Result<()>`.
pub trait CommandHandler<'a, A>: Send + Sync {
    type Future: Future<Output = Result<()>> + Send + 'a;
    fn call(&self, cx: &'a Call, args: A) -> Self::Future;
}

impl<'a, A, F, Fut> CommandHandler<'a, A> for F
where
    F: Fn(&'a Call, A) -> Fut + Send + Sync,
    Fut: Future<Output = Result<()>> + Send + 'a,
{
    type Future = Fut;
    fn call(&self, cx: &'a Call, args: A) -> Fut {
        self(cx, args)
    }
}

/// A command handler over the raw host command context, for commands a
/// plugin's BPDL declares as a `cli-command` (raw argv, no typed arguments).
pub trait NativeCommandHandler<'a, P: 'a>: Send + Sync {
    type Future: Future<Output = Result<i32>> + Send + 'a;
    fn call(&self, plugin: &'a P, cx: &'a Call, context: NativeCommandContext) -> Self::Future;
}

impl<'a, P: 'a, F, Fut> NativeCommandHandler<'a, P> for F
where
    F: Fn(&'a P, &'a Call, NativeCommandContext) -> Fut + Send + Sync,
    Fut: Future<Output = Result<i32>> + Send + 'a,
{
    type Future = Fut;
    fn call(&self, plugin: &'a P, cx: &'a Call, context: NativeCommandContext) -> Fut {
        self(plugin, cx, context)
    }
}

/// An event handler: `async fn(&self, PluginEvent) -> Result<()>`.
pub trait EventHandler<'a, P: 'a>: Send + Sync {
    type Future: Future<Output = Result<()>> + Send + 'a;
    fn call(&self, plugin: &'a P, event: PluginEvent) -> Self::Future;
}

impl<'a, P: 'a, F, Fut> EventHandler<'a, P> for F
where
    F: Fn(&'a P, PluginEvent) -> Fut + Send + Sync,
    Fut: Future<Output = Result<()>> + Send + 'a,
{
    type Future = Fut;
    fn call(&self, plugin: &'a P, event: PluginEvent) -> Fut {
        self(plugin, event)
    }
}

/// A handler of changed settings: `async fn(&self, Option<Value>) -> Result<()>`.
pub trait SettingsHandler<'a, P: 'a>: Send + Sync {
    type Future: Future<Output = Result<()>> + Send + 'a;
    fn call(&self, plugin: &'a P, settings: Option<bmux_toml::Value>) -> Self::Future;
}

impl<'a, P: 'a, F, Fut> SettingsHandler<'a, P> for F
where
    F: Fn(&'a P, Option<bmux_toml::Value>) -> Fut + Send + Sync,
    Fut: Future<Output = Result<()>> + Send + 'a,
{
    type Future = Fut;
    fn call(&self, plugin: &'a P, settings: Option<bmux_toml::Value>) -> Fut {
        self(plugin, settings)
    }
}

/// A handler of missed host events: `async fn(&self, u64) -> Result<()>`.
pub trait MissedEventsHandler<'a, P: 'a>: Send + Sync {
    type Future: Future<Output = Result<()>> + Send + 'a;
    fn call(&self, plugin: &'a P, count: u64) -> Self::Future;
}

impl<'a, P: 'a, F, Fut> MissedEventsHandler<'a, P> for F
where
    F: Fn(&'a P, u64) -> Fut + Send + Sync,
    Fut: Future<Output = Result<()>> + Send + 'a,
{
    type Future = Fut;
    fn call(&self, plugin: &'a P, count: u64) -> Fut {
        self(plugin, count)
    }
}

type Dispatch<P> =
    for<'a> fn(&'a P, Call, NativeServiceContext) -> BoxFuture<'a, Result<ServiceResponse>>;
type DispatchStreaming<P> = for<'a> fn(
    &'a P,
    Call,
    NativeStreamingServiceContext,
) -> BoxFuture<'a, Result<ServiceResponse>>;
type Register<P> =
    fn(Arc<P>, Call, ServiceInterfaceDescriptor, &mut TypedServiceRegistry) -> crate::Result<()>;
type Portable<P> = fn(Arc<P>, Call, ServiceInterfaceDescriptor) -> Arc<dyn PortableServiceProvider>;
type ExtensionDispatch<P> = for<'a> fn(&'a P, &'a Call, &'a [u8]) -> BoxFuture<'a, Result<Vec<u8>>>;
type CommandFn<P> = Box<
    dyn for<'a> Fn(&'a P, Call, NativeCommandContext) -> BoxFuture<'a, Result<i32>> + Send + Sync,
>;
type TypedCommandFn<P> =
    for<'a> fn(&'a P, &'a Call, &str, NativeCommandContext) -> Option<BoxFuture<'a, Result<i32>>>;
type SettingsFn<P> =
    Box<dyn for<'a> Fn(&'a P, Option<bmux_toml::Value>) -> BoxFuture<'a, Result<()>> + Send + Sync>;
type EventFn<P> =
    Box<dyn for<'a> Fn(&'a P, PluginEvent) -> BoxFuture<'a, Result<()>> + Send + Sync>;
type MissedEventsFn<P> = Box<dyn for<'a> Fn(&'a P, u64) -> BoxFuture<'a, Result<()>> + Send + Sync>;
/// Registers typed handles for interfaces whose providers are not generated
/// author bindings, with the host's registration context.
pub type TypedServicesFn<P> =
    fn(&P, TypedServiceRegistrationContext<'_>, &mut TypedServiceRegistry) -> Result<()>;
/// Registers activation-time contributions.
pub type RegistrationsFn<P> = fn(&P, &mut ContributionRegistrar) -> crate::Result<()>;

/// The descriptor a provided interface is served under.
enum ProvidedDescriptor {
    /// The interface's own (`@capability`).
    Bound(ServiceInterfaceDescriptor),
    /// A `@provider-scoped` interface: the descriptor the plugin's world
    /// generated with the capability it names, found among its services.
    Scoped(InterfaceId),
}

impl<P> Provided<P> {
    fn interface_id(&self) -> &str {
        match &self.descriptor {
            ProvidedDescriptor::Bound(descriptor) => descriptor.interface_id.as_str(),
            ProvidedDescriptor::Scoped(interface) => interface.as_str(),
        }
    }

    /// The descriptor this entry is served under, given the world's services.
    fn resolve(
        &self,
        services: &[ServiceInterfaceDescriptor],
    ) -> Option<ServiceInterfaceDescriptor> {
        match &self.descriptor {
            ProvidedDescriptor::Bound(descriptor) => Some(descriptor.clone()),
            ProvidedDescriptor::Scoped(interface) => services
                .iter()
                .find(|service| service.interface_id == *interface)
                .cloned(),
        }
    }
}

struct Provided<P> {
    descriptor: ProvidedDescriptor,
    /// Each call carries the host's service context ([`Call::service_context`]).
    with_context: bool,
    dispatch: Dispatch<P>,
    dispatch_streaming: DispatchStreaming<P>,
    register: Register<P>,
    portable: Portable<P>,
}

type CliCommand =
    Box<dyn Fn(Call, NativeCommandContext) -> BoxFuture<'static, Result<i32>> + Send + Sync>;

enum CommandRun<P> {
    Cli(CliCommand),
    Async(CommandFn<P>),
    /// One command of a generated handler set (`commands::<dyn C>()`).
    Typed(TypedCommandFn<P>),
}

struct Command<P> {
    name: &'static str,
    run: CommandRun<P>,
}

struct Contribution<P> {
    id: &'static str,
    /// Whether a payload decodes as the point's `Data`.
    decodes: fn(&[u8]) -> std::result::Result<(), String>,
    /// The manifest's encoded data (BPDL `contribute`), bound by
    /// [`Declarations::validate`].
    data: Vec<u8>,
    dispatch: ExtensionDispatch<P>,
}

/// One `[[extensions]]` entry of a generated manifest (BPDL `contribute`).
#[derive(serde::Deserialize)]
struct ManifestExtension {
    extension_point: String,
    payload: Vec<u8>,
}

#[derive(serde::Deserialize)]
struct ManifestExtensions {
    #[serde(default)]
    extensions: Vec<ManifestExtension>,
}

/// The data `manifest` (a generated plugin manifest) contributes to
/// extension point `E`: its BPDL `contribute` statement, decoded.
///
/// # Errors
/// Fails when the manifest does not parse, does not contribute to `E`, or
/// its data does not decode as `E::Data`.
pub fn manifest_contribution<E: ExtensionPoint>(manifest: &str) -> Result<E::Data> {
    let manifest: ManifestExtensions =
        bmux_toml::from_str(manifest).map_err(|error| Error::failed(error.to_string()))?;
    let entry = manifest
        .extensions
        .into_iter()
        .find(|entry| entry.extension_point == E::ID)
        .ok_or_else(|| {
            Error::failed(format!(
                "extension point '{}' is not contributed to by the manifest",
                E::ID
            ))
        })?;
    crate::decode_service_message(&entry.payload).map_err(|error| {
        Error::failed(format!(
            "contribution data for '{}' does not decode: {error}",
            E::ID
        ))
    })
}

/// What a plugin declares in [`Plugin::declare`].
pub struct Declarations<P> {
    provided: Vec<Provided<P>>,
    required: Vec<ServiceInterfaceDescriptor>,
    commands: Vec<Command<P>>,
    contributions: Vec<Contribution<P>>,
    events: Option<EventFn<P>>,
    events_missed: Option<MissedEventsFn<P>>,
    settings: Option<SettingsFn<P>>,
    emitted: Vec<(PluginEventKind, EventDelivery)>,
    subscribed: Vec<PluginEventKind>,
    typed_services: Option<TypedServicesFn<P>>,
    registrations: Option<RegistrationsFn<P>>,
    host_io: Vec<crate::rt::io::HostIo>,
}

impl<P> Default for Declarations<P> {
    fn default() -> Self {
        Self {
            provided: Vec::new(),
            required: Vec::new(),
            commands: Vec::new(),
            contributions: Vec::new(),
            events: None,
            events_missed: None,
            settings: None,
            emitted: Vec::new(),
            subscribed: Vec::new(),
            typed_services: None,
            registrations: None,
            host_io: Vec::new(),
        }
    }
}

impl<P: Send + Sync + 'static> Declarations<P> {
    /// Provide a generated service interface: `provide::<dyn counter_commands::v1::CounterCommands>()`.
    /// Does not compile unless `P` implements it.
    pub fn provide<I: ?Sized + Provides<P>>(&mut self) -> &mut Self {
        self.provide_interface::<I>(false)
    }

    /// Like [`provide`](Self::provide), and each call carries the host's
    /// context of the invocation ([`Call::service_context`]): for a provider
    /// that checks its caller's authority with it, beyond answering.
    pub fn provide_with_service_context<I: ?Sized + Provides<P>>(&mut self) -> &mut Self {
        self.provide_interface::<I>(true)
    }

    fn provide_interface<I: ?Sized + Provides<P>>(&mut self, with_context: bool) -> &mut Self {
        fn register<I: ?Sized + Provides<P>, P>(
            provider: Arc<P>,
            base: Call,
            _descriptor: ServiceInterfaceDescriptor,
            registry: &mut TypedServiceRegistry,
        ) -> crate::Result<()> {
            I::register(provider, base, registry)
        }
        fn portable<I: ?Sized + Provides<P>, P>(
            provider: Arc<P>,
            base: Call,
            _descriptor: ServiceInterfaceDescriptor,
        ) -> Arc<dyn PortableServiceProvider> {
            I::portable(provider, base)
        }
        self.provided.push(Provided {
            descriptor: ProvidedDescriptor::Bound(I::DESCRIPTOR),
            with_context,
            dispatch: <I as Provides<P>>::dispatch,
            dispatch_streaming: <I as Provides<P>>::dispatch_streaming,
            register: register::<I, P>,
            portable: portable::<I, P>,
        });
        self
    }

    /// Provide a generated `@provider-scoped` service interface:
    /// `provide_scoped::<dyn attach_input::v1::AttachInput>()`. The plugin's
    /// BPDL world names the capability its provider is served under
    /// (`provide alias.iface capability <id>;`). Does not compile unless `P`
    /// implements it.
    pub fn provide_scoped<I: ?Sized + ProvidesScoped<P>>(&mut self) -> &mut Self {
        self.provide_scoped_interface::<I>(false)
    }

    /// Like [`provide_scoped`](Self::provide_scoped), and each call carries
    /// the host's context of the invocation ([`Call::service_context`]).
    pub fn provide_scoped_with_service_context<I: ?Sized + ProvidesScoped<P>>(
        &mut self,
    ) -> &mut Self {
        self.provide_scoped_interface::<I>(true)
    }

    fn provide_scoped_interface<I: ?Sized + ProvidesScoped<P>>(
        &mut self,
        with_context: bool,
    ) -> &mut Self {
        self.provided.push(Provided {
            descriptor: ProvidedDescriptor::Scoped(I::INTERFACE_ID),
            with_context,
            dispatch: <I as ProvidesScoped<P>>::dispatch,
            dispatch_streaming: <I as ProvidesScoped<P>>::dispatch_streaming,
            register: <I as ProvidesScoped<P>>::register,
            portable: <I as ProvidesScoped<P>>::portable,
        });
        self
    }

    /// Require a generated service interface: `require::<counter_state::v1::Client>()`.
    pub fn require<C: RequiredInterface>(&mut self) -> &mut Self {
        self.required.push(C::DESCRIPTOR);
        self
    }

    /// Handle a BPDL command with typed arguments, without a service instance.
    /// Instance methods cannot be CLI handlers, even on a plugin that provides services.
    ///
    /// ```compile_fail
    /// use bmux_plugin_sdk::author::{Call, CommandArgs, CommandDecl, Declarations, Result};
    /// struct Provider;
    /// struct Args;
    /// impl CommandArgs for Args {
    ///     fn parse(_: &[String]) -> Result<Self> { Ok(Args) }
    /// }
    /// impl Provider {
    ///     async fn run(&self, _: &Call, _: Args) -> Result<()> { Ok(()) }
    /// }
    /// Declarations::<Provider>::default().command(CommandDecl::<Args>::new("run"), Provider::run);
    /// ```
    pub fn command<A, F>(&mut self, decl: CommandDecl<A>, handler: F) -> &mut Self
    where
        A: CommandArgs + Send + 'static,
        F: for<'a> CommandHandler<'a, A> + Copy + 'static,
    {
        self.commands.push(Command {
            name: decl.name(),
            run: CommandRun::Cli(Box::new(move |call, context| {
                let args = A::parse(&context.arguments);
                Box::pin(async move {
                    handler.call(&call, args?).await?;
                    Ok(crate::EXIT_OK)
                })
            })),
        });
        self
    }

    /// Handle every command the manifest declares through the generated
    /// handler trait: `commands::<dyn declaration::Commands>()`.
    ///
    /// The trait has one `async fn` per manifest command: typed BPDL
    /// commands take their generated `*Args`, BPDL `cli-command`s take
    /// the raw [`NativeCommandContext`]. It does not compile unless `P`
    /// implements every handler. Handlers run on this instance (not a fresh
    /// CLI instance) holding the command's callback entry for their whole
    /// run, and record outcome metadata with [`Call::record_outcome`].
    pub fn commands<C: ?Sized + HandlesCommands<P>>(&mut self) -> &mut Self {
        for name in C::NAMES {
            self.commands.push(Command {
                name,
                run: CommandRun::Typed(<C as HandlesCommands<P>>::dispatch),
            });
        }
        self
    }

    /// Handle a BPDL `cli-command` (raw argv), with the raw host
    /// context. Prefer the generated handler trait ([`Self::commands`]).
    pub fn native_command<F>(&mut self, name: &'static str, handler: F) -> &mut Self
    where
        F: for<'a> NativeCommandHandler<'a, P> + Copy + 'static,
    {
        self.commands.push(Command {
            name,
            run: CommandRun::Async(Box::new(move |plugin, call, context| {
                Box::pin(async move { handler.call(plugin, &call, context).await })
            })),
        });
        self
    }

    /// Contribute to an extension point, with `P` implementing the point's
    /// `Behavior`. The contribution's data is the package's BPDL
    /// `contribute` statement for `E` (the manifest's `[[extensions]]`
    /// entry), bound by [`Declarations::validate`].
    pub fn extend<E: Extends<P>>(&mut self) -> &mut Self {
        self.contributions.push(Contribution {
            id: E::ID,
            decodes: |payload| {
                crate::decode_service_message::<E::Data>(payload)
                    .map(drop)
                    .map_err(|error| error.to_string())
            },
            data: Vec::new(),
            dispatch: <E as Extends<P>>::dispatch,
        });
        self
    }

    /// Publish a BPDL contract event: `emits::<counter_events::v1::Changed>()`.
    /// The host registers its channel for the activation before `activate`
    /// runs, so consumers can subscribe before the first `Call::emit`.
    pub fn emits<E: ContractEvent>(&mut self) -> &mut Self {
        if !self.emitted.iter().any(|(kind, _)| *kind == E::KIND) {
            self.emitted.push((E::KIND, E::DELIVERY));
        }
        self
    }

    /// Subscribe to a BPDL events interface:
    /// `subscribe::<counter_events::v1::Client>()`. `Activation::events`
    /// refuses undeclared subscriptions.
    pub fn subscribe<C: EventClient>(&mut self) -> &mut Self {
        if !self.subscribed.contains(&C::KIND) {
            self.subscribed.push(C::KIND);
        }
        self
    }

    /// Receive host events delivered to this plugin. A plugin that does not
    /// call this gets none.
    pub fn on_event<F>(&mut self, handler: F) -> &mut Self
    where
        F: for<'a> EventHandler<'a, P> + Copy + 'static,
    {
        self.events = Some(Box::new(move |plugin, event| {
            Box::pin(async move { handler.call(plugin, event).await })
        }));
        self
    }

    /// Hear that host events were lost, with how many at most. The host drops
    /// the oldest events of a plugin that is far behind. This is called where
    /// they are missing and means: read again whatever you keep. Events that
    /// happened since may repeat what was read. A count of 0 says that nothing
    /// was lost, but what plugins may keep was replaced as a whole. When the
    /// server starts, `bmux.core/server_started` asks for the same: what was
    /// restored is there, and no event tells of it. Without this handler
    /// [`Declarations::on_event`]'s gets the event
    /// ([`PluginEvent::missed_events`]).
    ///
    /// ```
    /// use bmux_plugin_sdk::PluginEvent;
    /// use bmux_plugin_sdk::author::{Declarations, Plugin, Result};
    /// use std::collections::BTreeSet;
    /// use std::sync::Mutex;
    ///
    /// /// Keeps the names of what is open.
    /// #[derive(Default)]
    /// struct Open(Mutex<BTreeSet<String>>);
    ///
    /// impl Open {
    ///     /// Ask whoever owns the list for all of it.
    ///     async fn read(&self) -> Result<BTreeSet<String>> {
    ///         Ok(BTreeSet::new())
    ///     }
    ///
    ///     async fn changed(&self, event: PluginEvent) -> Result<()> {
    ///         if let Some(name) = event.payload["opened"].as_str() {
    ///             self.0.lock().unwrap().insert(name.to_owned());
    ///         }
    ///         Ok(())
    ///     }
    ///
    ///     async fn missed(&self, _count: u64) -> Result<()> {
    ///         let open = self.read().await?;
    ///         *self.0.lock().unwrap() = open;
    ///         Ok(())
    ///     }
    /// }
    ///
    /// impl Plugin for Open {
    ///     fn declare(d: &mut Declarations<Self>) {
    ///         d.on_event(Self::changed).on_events_missed(Self::missed);
    ///     }
    /// }
    /// ```
    pub fn on_events_missed<F>(&mut self, handler: F) -> &mut Self
    where
        F: for<'a> MissedEventsHandler<'a, P> + Copy + 'static,
    {
        self.events_missed = Some(Box::new(move |plugin, count| {
            Box::pin(async move { handler.call(plugin, count).await })
        }));
        self
    }

    /// Take changed settings while the plugin runs. A plugin that declares
    /// `live-settings` in its BPDL component is called with what
    /// [`Activation::settings`] would give now. When it refuses them with an
    /// error, it goes on with the ones it has. Answer within a few seconds:
    /// the host gives up on a plugin that does not, and runs it no more. A
    /// plugin whose settings only its frontend uses checks them here.
    pub fn on_settings<F>(&mut self, handler: F) -> &mut Self
    where
        F: for<'a> SettingsHandler<'a, P> + Copy + 'static,
    {
        self.settings = Some(Box::new(move |plugin, settings| {
            Box::pin(async move { handler.call(plugin, settings).await })
        }));
        self
    }

    /// Register typed handles for services that are not generated providers,
    /// with the host's registration context.
    pub fn typed_services(&mut self, register: TypedServicesFn<P>) -> &mut Self {
        self.typed_services = Some(register);
        self
    }

    /// Register activation-time contributions (state, readiness, frontend).
    pub fn registrations(&mut self, register: RegistrationsFn<P>) -> &mut Self {
        self.registrations = Some(register);
        self
    }

    /// Use one kind of host IO through plug-rt (`rt::net` sockets,
    /// `rt::process` children). The declaration is embedded in the plugin's
    /// metadata; the host grants exactly the declared kinds to the plugin's
    /// scopes, in both packaging modes, and refuses every other use with
    /// `PermissionDenied`.
    pub fn host_io(&mut self, io: crate::rt::io::HostIo) -> &mut Self {
        if !self.host_io.contains(&io) {
            self.host_io.push(io);
        }
        self
    }

    /// The host IO this plugin declared.
    #[must_use]
    pub fn declared_host_io(&self) -> &[crate::rt::io::HostIo] {
        &self.host_io
    }

    /// Check the declarations against the generated manifest: every provided
    /// interface with generated bindings is served exactly once, required
    /// interfaces are required by the world, commands are the manifest's,
    /// and contributions are the manifest's `[[extensions]]` (BPDL
    /// `contribute`), whose data each contribution takes.
    ///
    /// # Errors
    /// Names the first mismatch.
    pub fn validate(
        &mut self,
        manifest: &str,
        services: &[ServiceInterfaceDescriptor],
    ) -> Result<()> {
        #[derive(serde::Deserialize)]
        struct Commands {
            name: String,
        }
        #[derive(serde::Deserialize)]
        struct Manifest {
            #[serde(default)]
            required_capabilities: Vec<String>,
            #[serde(default)]
            optional_capabilities: Vec<String>,
            #[serde(default)]
            commands: Vec<Commands>,
            #[serde(default)]
            extensions: Vec<ManifestExtension>,
            #[serde(default)]
            live_settings: bool,
        }
        let manifest: Manifest =
            bmux_toml::from_str(manifest).map_err(|error| Error::failed(error.to_string()))?;
        if manifest.live_settings && self.settings.is_none() {
            return Err(Error::failed(
                "the manifest declares `live-settings` but declare() has no `on_settings`",
            ));
        }
        if self.events_missed.is_some() && self.events.is_none() {
            return Err(Error::failed(
                "declare() has `on_events_missed` but no `on_event`, so there is nothing to miss",
            ));
        }
        let mut provided = BTreeSet::new();
        for entry in &self.provided {
            let id = entry.interface_id();
            if !provided.insert(id) {
                return Err(Error::failed(format!("interface '{id}' is provided twice")));
            }
            if !services
                .iter()
                .any(|service| service.interface_id.as_str() == id)
            {
                return Err(Error::failed(format!(
                    "declared interface '{id}' is not provided by the BPDL world"
                )));
            }
        }
        if let Some(missing) = services
            .iter()
            .find(|service| !provided.contains(service.interface_id.as_str()))
        {
            return Err(Error::failed(format!(
                "the BPDL world provides '{}' but declare() does not",
                missing.interface_id.as_str()
            )));
        }
        for required in &self.required {
            let capability = required.capability.as_str();
            if !manifest
                .required_capabilities
                .iter()
                .chain(&manifest.optional_capabilities)
                .any(|declared| declared == capability)
            {
                return Err(Error::failed(format!(
                    "required interface '{}' needs capability '{capability}', which the BPDL world does not require",
                    required.interface_id.as_str()
                )));
            }
        }
        let mut commands = BTreeSet::new();
        for command in &self.commands {
            if !commands.insert(command.name) {
                return Err(Error::failed(format!(
                    "command '{}' is handled twice",
                    command.name
                )));
            }
            if !manifest
                .commands
                .iter()
                .any(|declared| declared.name == command.name)
            {
                return Err(Error::failed(format!(
                    "command '{}' is not declared by the manifest",
                    command.name
                )));
            }
        }
        if let Some(missing) = manifest
            .commands
            .iter()
            .find(|declared| !commands.contains(declared.name.as_str()))
        {
            return Err(Error::failed(format!(
                "the manifest declares command '{}' but declare() does not handle it",
                missing.name
            )));
        }
        self.bind_contributions(&manifest.extensions)
    }

    /// Contributions are exactly the manifest's `extensions`; each takes its
    /// entry's data, which must decode as the point's `Data`.
    fn bind_contributions(&mut self, extensions: &[ManifestExtension]) -> Result<()> {
        let mut points = BTreeSet::new();
        for contribution in &mut self.contributions {
            if !points.insert(contribution.id) {
                return Err(Error::failed(format!(
                    "extension point '{}' is extended twice",
                    contribution.id
                )));
            }
            let declared = extensions
                .iter()
                .find(|declared| declared.extension_point == contribution.id)
                .ok_or_else(|| {
                    Error::failed(format!(
                        "extension point '{}' is not contributed to by the manifest",
                        contribution.id
                    ))
                })?;
            (contribution.decodes)(&declared.payload).map_err(|error| {
                Error::failed(format!(
                    "contribution data for '{}' does not decode: {error}",
                    contribution.id
                ))
            })?;
            contribution.data.clone_from(&declared.payload);
        }
        if let Some(missing) = extensions
            .iter()
            .find(|declared| !points.contains(declared.extension_point.as_str()))
        {
            return Err(Error::failed(format!(
                "the manifest contributes to '{}' but declare() does not extend it",
                missing.extension_point
            )));
        }
        Ok(())
    }

    /// Extension points this plugin contributes to, with the encoded data
    /// [`Declarations::validate`] bound from the manifest.
    pub fn contributions(&self) -> impl Iterator<Item = (&'static str, &[u8])> {
        self.contributions
            .iter()
            .map(|contribution| (contribution.id, contribution.data.as_slice()))
    }

    /// Descriptors of the declared required interfaces.
    #[must_use]
    pub fn required(&self) -> &[ServiceInterfaceDescriptor] {
        &self.required
    }

    /// Event channels this plugin publishes, with their delivery.
    #[must_use]
    pub fn emitted(&self) -> &[(PluginEventKind, EventDelivery)] {
        &self.emitted
    }

    /// Event channels this plugin subscribes to.
    #[must_use]
    pub fn subscribed(&self) -> &[PluginEventKind] {
        &self.subscribed
    }
}

/// The activation context handed to [`Plugin::activate`].
pub struct Activation {
    context: PluginLifecycleContext,
    tasks: Option<crate::HostAsyncHandle>,
    required: Vec<ServiceInterfaceDescriptor>,
    subscribed: Vec<PluginEventKind>,
    emitter: Arc<Mutex<Arc<dyn EventEmitter>>>,
}

impl Activation {
    /// The plugin's id.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.context.native.plugin_id
    }

    /// This plugin's settings, if configured.
    #[must_use]
    pub const fn settings(&self) -> Option<&bmux_toml::Value> {
        self.context.native.settings.as_ref()
    }

    /// The host lifecycle context (connection paths, registered services…).
    #[must_use]
    pub const fn native(&self) -> &NativeLifecycleContext {
        &self.context.native
    }

    /// Host-supplied in-process values for this activation (bundled only).
    #[must_use]
    pub const fn capabilities(&self) -> &crate::definition::ActivationCapabilities {
        &self.context.capabilities
    }

    /// The host lifecycle context with this activation's host-supplied
    /// capabilities attached, for host helpers that read activation capabilities from a
    /// [`NativeLifecycleContext`].
    #[must_use]
    pub fn native_with_capabilities(&self) -> NativeLifecycleContext {
        let mut native = self.context.native.clone();
        native.capabilities = self.context.capabilities.clone();
        native
    }

    /// The activation's host services.
    ///
    /// # Errors
    /// Fails when the host bound none.
    pub fn host(&self) -> Result<PluginHostServices> {
        self.context
            .native
            .host_service_port
            .clone()
            .ok_or_else(|| Error::unavailable("activation has no host services"))
    }

    /// A typed client for a declared requirement: a lease through the host,
    /// never a reference to the provider.
    ///
    /// # Errors
    /// Fails for an interface `declare()` did not require, or without host services.
    pub fn service<C: ServiceClient>(&self) -> Result<C> {
        let descriptor = C::DESCRIPTOR;
        let wanted = descriptor.interface_id.as_str();
        if !self
            .required
            .iter()
            .any(|required| required.interface_id.as_str() == wanted)
        {
            return Err(Error::failed(format!(
                "'{wanted}' is not required in declare()"
            )));
        }
        Ok(C::connect(self.host()?))
    }

    /// A typed client for a declared event subscription; its
    /// `subscribe_<event>()` streams are owned by this activation.
    ///
    /// # Errors
    /// Fails for an events interface `declare()` did not subscribe to, or
    /// without host services.
    pub fn events<C: EventClient>(&self) -> Result<C> {
        if !self.subscribed.contains(&C::KIND) {
            return Err(Error::failed(format!(
                "'{}' is not subscribed in declare()",
                C::KIND.as_str()
            )));
        }
        Ok(C::connect(self.host()?))
    }

    /// Spawn work owned by this activation on the host runtime; the host
    /// cancels and drains it with the activation.
    ///
    /// # Errors
    /// Fails when the host provided no task scope for this activation.
    pub fn spawn(
        &self,
        name: &str,
        future: impl Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        let tasks = self
            .tasks
            .as_ref()
            .ok_or_else(|| Error::unavailable("activation has no host task scope"))?;
        drop(tasks.spawn_with_name(name, future));
        Ok(())
    }

    /// The whole host lifecycle context (scope, activation id, callback
    /// execution), for plugins that bind host ports to this activation.
    #[must_use]
    pub const fn lifecycle(&self) -> &PluginLifecycleContext {
        &self.context
    }

    /// The activation's task scope, when the host provides one.
    #[must_use]
    pub const fn tasks(&self) -> Option<&crate::HostAsyncHandle> {
        self.tasks.as_ref()
    }

    /// Bind the host event bus this plugin's `Call::emit` publishes through.
    pub fn bind_events(&self, events: Arc<dyn EventEmitter>) {
        if let Ok(mut slot) = self.emitter.lock() {
            *slot = events;
        }
    }
}

/// The deactivation context handed to [`Plugin::deactivate`].
pub struct Deactivation {
    context: PluginLifecycleContext,
}

impl Deactivation {
    /// The plugin's id.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.context.native.plugin_id
    }

    /// The host lifecycle context.
    #[must_use]
    pub const fn native(&self) -> &NativeLifecycleContext {
        &self.context.native
    }

    /// The whole host lifecycle context of this deactivation.
    #[must_use]
    pub const fn lifecycle(&self) -> &PluginLifecycleContext {
        &self.context
    }

    /// The host lifecycle context with the host-supplied capabilities
    /// attached.
    #[must_use]
    pub fn native_with_capabilities(&self) -> NativeLifecycleContext {
        let mut native = self.context.native.clone();
        native.capabilities = self.context.capabilities.clone();
        native
    }
}

/// Drops events until a host event bus is bound (dylib event transport is
/// still being built); `Call::emit` then succeeds without subscribers.
struct Unbound;

impl EventEmitter for Unbound {
    fn emit(&self, kind: &PluginEventKind, _: EventDelivery, _: Vec<u8>) -> Result<()> {
        switchy_log::debug!(
            kind = kind.as_str(),
            "event dropped: no host event bus is bound"
        );
        Ok(())
    }
}

/// Publishes through the activation's host services: the host event bus in
/// both packaging modes. Declared channels are registered at activation; a
/// channel first emitted without a declaration is registered on first use.
struct HostEvents {
    host: PluginHostServices,
    registered: Mutex<BTreeSet<String>>,
}

impl HostEvents {
    /// Register every declared channel for the activation.
    ///
    /// Returns `None` when the host offers no publication route (events stay
    /// unbound, as before).
    fn bind(
        host: PluginHostServices,
        declared: &[(PluginEventKind, EventDelivery)],
    ) -> Result<Option<Self>> {
        if !host.publishes_events() {
            return Ok(None);
        }
        let mut registered = BTreeSet::new();
        for (kind, delivery) in declared {
            match host.register_event_channel(kind.as_str(), *delivery == EventDelivery::State) {
                Ok(()) => {
                    registered.insert(kind.as_str().to_owned());
                }
                Err(crate::PluginError::UnsupportedHostOperation { .. }) => return Ok(None),
                Err(error) => {
                    return Err(Error::failed(format!(
                        "registering event channel '{}': {error}",
                        kind.as_str()
                    )));
                }
            }
        }
        Ok(Some(Self {
            host,
            registered: Mutex::new(registered),
        }))
    }
}

impl EventEmitter for HostEvents {
    fn emit(
        &self,
        kind: &PluginEventKind,
        delivery: EventDelivery,
        payload: Vec<u8>,
    ) -> Result<()> {
        let failed = |error: crate::PluginError| {
            Error::failed(format!("publishing '{}': {error}", kind.as_str()))
        };
        {
            let mut registered = self
                .registered
                .lock()
                .map_err(|_| Error::failed("event registration lock poisoned"))?;
            if !registered.contains(kind.as_str()) {
                match self
                    .host
                    .register_event_channel(kind.as_str(), delivery == EventDelivery::State)
                {
                    Ok(()) => {}
                    Err(crate::PluginError::UnsupportedHostOperation { .. }) => {
                        return Unbound.emit(kind, delivery, payload);
                    }
                    Err(error) => return Err(failed(error)),
                }
                registered.insert(kind.as_str().to_owned());
            }
        }
        self.host
            .publish_event(kind.as_str(), &payload)
            .map_err(failed)
    }
}

/// Forwards to whatever emitter is currently bound.
struct Bound(Arc<Mutex<Arc<dyn EventEmitter>>>);

impl EventEmitter for Bound {
    fn emit(
        &self,
        kind: &PluginEventKind,
        delivery: EventDelivery,
        payload: Vec<u8>,
    ) -> Result<()> {
        let current = self
            .0
            .lock()
            .map_err(|_| Error::failed("event emitter lock poisoned"))?
            .clone();
        current.emit(kind, delivery, payload)
    }
}

/// The host-facing instance [`crate::plugin!`] creates for a [`Plugin`].
pub struct DeclaredInstance<P> {
    plugin: Arc<P>,
    declarations: Arc<Declarations<P>>,
    events: Arc<Mutex<Arc<dyn EventEmitter>>>,
    services: &'static [ServiceInterfaceDescriptor],
    instance: Option<LoadedInstanceId>,
}

impl<P: Plugin> DeclaredInstance<P> {
    /// Wrap a fresh plugin value.
    ///
    /// # Errors
    /// Returns the first mismatch between `declare()` and the manifest.
    pub fn new(
        plugin: P,
        manifest: &str,
        services: &'static [ServiceInterfaceDescriptor],
    ) -> Result<Self> {
        let mut declarations = Declarations::default();
        P::declare(&mut declarations);
        declarations.validate(manifest, services)?;
        Ok(Self {
            plugin: Arc::new(plugin),
            declarations: Arc::new(declarations),
            events: Arc::new(Mutex::new(Arc::new(Unbound))),
            services,
            instance: None,
        })
    }

    /// Bind the host-issued instance this value serves. Synchronous bodies
    /// enter their callbacks on it; without it they are refused.
    #[must_use]
    pub const fn for_instance(mut self, instance: LoadedInstanceId) -> Self {
        self.instance = Some(instance);
        self
    }

    /// The plugin value (tests and in-process hosts).
    #[must_use]
    pub const fn plugin(&self) -> &Arc<P> {
        &self.plugin
    }

    /// The validated declarations.
    #[must_use]
    pub fn declarations(&self) -> &Declarations<P> {
        &self.declarations
    }

    fn emitter(&self) -> Arc<dyn EventEmitter> {
        Arc::new(Bound(self.events.clone()))
    }

    /// The base call for invocations that carry no host context.
    fn base_call(&self, host: Option<PluginHostServices>) -> Call {
        Call::detached()
            .with_events(self.emitter())
            .with_bound_host(host)
    }

    fn provided(&self, interface: &str) -> Option<&Provided<P>> {
        self.declarations
            .provided
            .iter()
            .find(|entry| entry.interface_id() == interface)
    }

    fn activation(
        &self,
        context: PluginLifecycleContext,
        tasks: Option<crate::HostAsyncHandle>,
    ) -> Result<Activation> {
        // Before the plugin's own activation runs: its declared channels
        // exist, and every `Call::emit` reaches the host event bus.
        if let Some(host) = context.native.host_service_port.clone()
            && let Some(events) = HostEvents::bind(host, &self.declarations.emitted)?
            && let Ok(mut slot) = self.events.lock()
        {
            *slot = Arc::new(events);
        }
        Ok(Activation {
            context,
            tasks,
            required: self.declarations.required.clone(),
            subscribed: self.declarations.subscribed.clone(),
            emitter: self.events.clone(),
        })
    }

    async fn run_activation(&self, mut cx: Activation) -> PluginResult<()> {
        let result = self.plugin.activate(&mut cx).await;
        if result.is_err() {
            self.unbind_events();
        }
        result
    }

    fn unbind_events(&self) {
        if let Ok(mut slot) = self.events.lock() {
            *slot = Arc::new(Unbound);
        }
    }

    async fn activate_declared(
        &self,
        context: PluginLifecycleContext,
        tasks: Option<crate::HostAsyncHandle>,
    ) -> PluginResult<()> {
        self.run_activation(self.activation(context, tasks)?).await
    }

    fn register_provided(
        &self,
        registry: &mut TypedServiceRegistry,
        host: Option<&PluginHostServices>,
    ) -> PluginResult<()> {
        for entry in &self.declarations.provided {
            (entry.register)(
                self.plugin.clone(),
                self.base_call(host.cloned()),
                self.descriptor(entry)?,
                registry,
            )
            .map_err(|error| Error::failed(error.to_string()))?;
        }
        Ok(())
    }

    /// The descriptor `entry` is served under: a `@provider-scoped`
    /// interface's comes from the world (`services`), with the capability it
    /// names.
    fn descriptor(&self, entry: &Provided<P>) -> Result<ServiceInterfaceDescriptor> {
        entry.resolve(self.services).ok_or_else(|| {
            Error::failed(format!(
                "the BPDL world does not provide '{}'",
                entry.interface_id()
            ))
        })
    }

    /// Run one instance-bound async command with an outcome sink and return
    /// its outcome with the recorded metadata. The body holds the command's
    /// callback entry throughout, as provider bodies do.
    async fn run_command<'a>(
        &'a self,
        call: PluginCallContext,
        run: impl FnOnce(&'a P, Call) -> BoxFuture<'a, Result<i32>>,
    ) -> CommandOutcome {
        let execution = call.callback_execution.clone();
        let cx = Call::from_invocation(call)
            .with_events(self.emitter())
            .with_outcome();
        let result = within_entry(execution.as_ref(), self.instance, cx.clone(), |cx| {
            run(&self.plugin, cx)
        })
        .await;
        let mut outcome = CommandOutcome::from(result);
        outcome.metadata = cx.outcome_metadata();
        outcome
    }
}

/// Run an async author body while holding this invocation's callback entry,
/// as synchronous bodies do: onward host calls (services, kernel requests,
/// nested plugin commands) carry the entry as their call-chain parent, so
/// same-instance re-entry is detected exactly as for a blocking body
/// (`@reentrant` queries admitted, other recursion refused). Without a host
/// execution authority or a bound instance (tests, detached calls) the body
/// runs as is. The body's `Call` reaches the held entry
/// ([`Call::blocking_entered`]) only while it is held.
async fn within_entry<T, F: Future<Output = Result<T>>>(
    execution: Option<&PluginCallbackContext>,
    instance: Option<LoadedInstanceId>,
    cx: Call,
    body: impl FnOnce(Call) -> F,
) -> Result<T> {
    let entry = match (execution, instance) {
        (Some(execution), Some(instance)) => Some(execution.enter_adapter_entry(instance)?),
        _ => None,
    };
    let held = entry
        .as_ref()
        .map(|guard| Arc::new(super::HeldEntry::new(guard)));
    let result = body(cx.with_entry(held.as_ref())).await;
    drop(held);
    drop(entry);
    result
}

/// Run a CLI-scoped BPDL command and return its outcome with the metadata
/// it recorded through [`Call::record_outcome`]. The body holds the
/// command's callback entry on `instance` throughout.
async fn run_cli(
    run: &CliCommand,
    instance: Option<LoadedInstanceId>,
    call: PluginCallContext,
    context: NativeCommandContext,
) -> CommandOutcome {
    let execution = call.callback_execution.clone();
    let cx = Call::from_invocation(call).with_outcome();
    let result = within_entry(execution.as_ref(), instance, cx.clone(), |cx| {
        run(cx, context)
    })
    .await;
    let mut outcome = CommandOutcome::from(result);
    outcome.metadata = cx.outcome_metadata();
    outcome
}

fn unsupported_interface(interface: &str) -> ServiceResponse {
    ServiceResponse::error(
        "unsupported_service_interface",
        format!("interface '{interface}' is not provided"),
    )
}

impl<P: Plugin> PluginInstance for DeclaredInstance<P> {
    fn activate(&self, context: PluginLifecycleContext) -> PluginFuture<'_, PluginResult<()>> {
        Box::pin(self.activate_declared(context, None))
    }

    fn activate_with_async(
        &self,
        context: PluginLifecycleContext,
        runtime: crate::HostAsyncHandle,
    ) -> PluginFuture<'_, PluginResult<()>> {
        Box::pin(self.activate_declared(context, Some(runtime)))
    }

    fn deactivate(&self, context: PluginLifecycleContext) -> PluginFuture<'_, PluginResult<()>> {
        Box::pin(async move {
            let mut cx = Deactivation { context };
            let result = self.plugin.deactivate(&mut cx).await;
            // The activation's channels go with it.
            self.unbind_events();
            result
        })
    }

    fn command(
        &self,
        call: PluginCallContext,
        context: NativeCommandContext,
    ) -> PluginFuture<'_, CommandOutcome> {
        Box::pin(async move {
            let Some(command) = self
                .declarations
                .commands
                .iter()
                .find(|command| command.name == context.command)
            else {
                return Err(crate::PluginCommandError::unknown_command(&context.command)).into();
            };
            match &command.run {
                CommandRun::Cli(run) => run_cli(run, self.instance, call, context).await,
                CommandRun::Async(run) => {
                    self.run_command(call, |plugin, cx| run(plugin, cx, context))
                        .await
                }
                CommandRun::Typed(dispatch) => {
                    let dispatch = *dispatch;
                    let name = context.command.clone();
                    self.run_command(call, move |plugin, cx| {
                        Box::pin(async move {
                            match dispatch(plugin, &cx, &name, context) {
                                Some(run) => run.await,
                                None => Err(Error::unknown_command(&name)),
                            }
                        })
                    })
                    .await
                }
            }
        })
    }

    fn invoke(
        &self,
        call: PluginCallContext,
        context: NativeServiceContext,
    ) -> PluginFuture<'_, PluginResult<ServiceResponse>> {
        Box::pin(async move {
            let interface = context.request.service.interface_id.clone();
            let execution = call.callback_execution.clone();
            if let Some(entry) = self.provided(&interface) {
                let mut cx = Call::from_service(call, &context).with_events(self.emitter());
                if entry.with_context {
                    cx = cx.with_service_context(Arc::new(context.clone()));
                }
                return within_entry(execution.as_ref(), self.instance, cx, |cx| {
                    (entry.dispatch)(&self.plugin, cx, context)
                })
                .await;
            }
            Ok(unsupported_interface(&interface))
        })
    }

    fn invoke_streaming(
        &self,
        call: PluginCallContext,
        context: NativeStreamingServiceContext,
    ) -> PluginFuture<'_, PluginResult<ServiceResponse>> {
        Box::pin(async move {
            let interface = context.service.request.service.interface_id.clone();
            let execution = call.callback_execution.clone();
            if let Some(entry) = self.provided(&interface) {
                let mut cx = Call::from_service(call, &context.service).with_events(self.emitter());
                if entry.with_context {
                    cx = cx.with_service_context(Arc::new(context.service.clone()));
                }
                return within_entry(execution.as_ref(), self.instance, cx, |cx| {
                    (entry.dispatch_streaming)(&self.plugin, cx, context)
                })
                .await;
            }
            Ok(unsupported_interface(&interface))
        })
    }

    fn event(&self, event: PluginEvent) -> PluginFuture<'_, PluginResult<()>> {
        Box::pin(async move {
            if let Some(settings) = event.new_settings() {
                // The host sends this only to a plugin that declares it.
                return match &self.declarations.settings {
                    Some(handler) => handler(&self.plugin, settings?).await,
                    None => Err(Error::unavailable(
                        "this plugin takes no settings while it runs",
                    )),
                };
            }
            if let Some(count) = event.missed_events()
                && let Some(handler) = &self.declarations.events_missed
            {
                return handler(&self.plugin, count).await;
            }
            match &self.declarations.events {
                Some(handler) => handler(&self.plugin, event).await,
                None => Ok(()),
            }
        })
    }

    fn extension(
        &self,
        call: PluginCallContext,
        contract: String,
        payload: Vec<u8>,
    ) -> PluginFuture<'_, PluginResult<Vec<u8>>> {
        Box::pin(async move {
            let contribution = self
                .declarations
                .contributions
                .iter()
                .find(|contribution| contribution.id == contract)
                .ok_or_else(|| Error::unavailable(format!("no contribution to '{contract}'")))?;
            let cx = Call::from_invocation(call).with_events(self.emitter());
            (contribution.dispatch)(&self.plugin, &cx, &payload).await
        })
    }

    /// Each `extend::<E>()` as an extension contribution: the host reads
    /// the encoded data and routes behavior calls back through `extension`.
    fn register_contributions(
        &self,
        registrar: &mut crate::ContributionRegistrar,
    ) -> PluginResult<()> {
        for (extension_point, data) in self.declarations.contributions() {
            registrar
                .register(crate::PluginContribution::Extension {
                    id: format!("extension:{extension_point}"),
                    extension_point: extension_point.to_owned(),
                    payload: data.to_vec(),
                })
                .map_err(Error::failed)?;
        }
        self.declarations.registrations.map_or(Ok(()), |register| {
            register(&self.plugin, registrar).map_err(|error| Error::failed(error.to_string()))
        })
    }

    fn portable_services(&self) -> PluginResult<Vec<Arc<dyn PortableServiceProvider>>> {
        self.declarations
            .provided
            .iter()
            .map(|entry| {
                Ok((entry.portable)(
                    self.plugin.clone(),
                    self.base_call(None),
                    self.descriptor(entry)?,
                ))
            })
            .collect()
    }

    fn service_contract_for(&self, interface: &str) -> Option<&'static [u8]> {
        self.provided(interface)
            .and_then(|entry| entry.resolve(self.services))
            .map(|descriptor| descriptor.contract)
    }

    fn register_typed_services_with_context(
        &self,
        context: TypedServiceRegistrationContext<'_>,
        registry: &mut TypedServiceRegistry,
    ) -> PluginResult<()> {
        // Direct bundled calls run with the activation's host services, so a
        // provider can make onward calls on the fast path too.
        self.register_provided(registry, context.host_service_port)?;
        self.declarations
            .typed_services
            .map_or(Ok(()), |register| register(&self.plugin, context, registry))
    }

    fn register_typed_services(&self, registry: &mut TypedServiceRegistry) -> PluginResult<()> {
        self.register_provided(registry, None)
    }
}

/// A plugin crate as test harnesses load it, emitted by [`crate::plugin!`]
/// as `plugin_crate()`: the bundled definition and the crate manifest the
/// packager builds as a dynamic library (`dynamic-backend`).
#[derive(Debug, Clone, Copy)]
pub struct PluginCrate {
    definition: fn() -> crate::definition::PluginDefinition,
    manifest: &'static str,
}

impl PluginCrate {
    #[must_use]
    pub const fn new(
        definition: fn() -> crate::definition::PluginDefinition,
        manifest: &'static str,
    ) -> Self {
        Self {
            definition,
            manifest,
        }
    }

    /// The bundled definition.
    #[must_use]
    pub fn definition(&self) -> crate::definition::PluginDefinition {
        (self.definition)()
    }

    /// The crate's `Cargo.toml`.
    #[must_use]
    pub const fn manifest(&self) -> &'static str {
        self.manifest
    }
}

/// A scoped CLI invocation carries host authority but owns no provider state.
struct CliInstance {
    name: &'static str,
    run: CliCommand,
    instance: LoadedInstanceId,
}

impl PluginInstance for CliInstance {
    fn command(
        &self,
        call: PluginCallContext,
        context: NativeCommandContext,
    ) -> PluginFuture<'_, CommandOutcome> {
        Box::pin(async move {
            if context.command != self.name {
                return Err(Error::unknown_command(&context.command)).into();
            }
            run_cli(&self.run, Some(self.instance), call, context).await
        })
    }
}

/// Build the definition [`crate::plugin!`] emits.
///
/// # Errors
/// Fails when the manifest lacks identity/roles.
pub fn definition<P: Plugin>(
    manifest: &'static str,
    services: &'static [ServiceInterfaceDescriptor],
    create: impl Fn(&PluginCreateContext) -> Result<P> + Send + Sync + 'static,
) -> Result<crate::definition::PluginDefinition> {
    let metadata = {
        let mut declarations = Declarations::<P>::default();
        P::declare(&mut declarations);
        super::metadata_with_declared(
            manifest,
            services,
            &declarations.host_io,
            declarations.events.is_none(),
        )?
    };
    let definition =
        crate::definition::PluginDefinition::new(metadata, move |scope: PluginCreateContext| {
            if let Some(name) = &scope.cli_command {
                let mut declarations = Declarations::default();
                P::declare(&mut declarations);
                declarations.validate(manifest, services)?;
                let entry = declarations
                    .commands
                    .into_iter()
                    .find(|entry| entry.name == name)
                    .ok_or_else(|| Error::unknown_command(name))?;
                if let CommandRun::Cli(run) = entry.run {
                    return Ok(Arc::new(CliInstance {
                        name: entry.name,
                        run,
                        instance: scope.instance,
                    }) as Arc<dyn PluginInstance>);
                }
                // Legacy instance-bound commands retain their existing lifecycle.
            }
            let plugin = create(&scope)?;
            Ok(Arc::new(
                DeclaredInstance::new(plugin, manifest, services)?.for_instance(scope.instance),
            ) as Arc<dyn PluginInstance>)
        });
    definition.validate()?;
    Ok(definition)
}

/// Declare a [`Plugin`] type. Emits `plugin_definition()`, and the single
/// dynamic-library entry symbol when built by the packager.
///
/// ```ignore
/// bmux_plugin_sdk::plugin!(Counter);                       // Default construction
/// bmux_plugin_sdk::plugin!(Counter, create = Counter::new); // fn(&PluginCreateContext) -> Result<Counter>
/// ```
///
/// The plugin crate's `declaration` module (generated by `schema!`/
/// `plugin_manifest!`) supplies the manifest and contract descriptors; pass
/// `declaration = path::to::module` when it lives elsewhere.
///
/// The packager builds the crate with `cargo rustc --crate-type cdylib
/// --features dynamic-<role>` and `--cfg bmux_plugin_dylib`; only then does
/// the expansion export the entry symbol, for exactly that role. Plugin
/// crates declare the `dynamic-backend`/`dynamic-frontend` features.
// `crate::declaration` deliberately names the *calling* crate's generated
// module: `plugin!` binds a plugin to its own manifest.
#[allow(clippy::crate_in_macro_def)]
#[macro_export]
macro_rules! plugin {
    ($plugin:ty $(,)?) => {
        $crate::plugin!(
            $plugin,
            create =
                |_| ::core::result::Result::Ok(<$plugin as ::core::default::Default>::default()),
            declaration = crate::declaration
        );
    };
    ($plugin:ty, declaration = $declaration:path $(,)?) => {
        $crate::plugin!(
            $plugin,
            create =
                |_| ::core::result::Result::Ok(<$plugin as ::core::default::Default>::default()),
            declaration = $declaration
        );
    };
    ($plugin:ty, create = $create:expr $(,)?) => {
        $crate::plugin!($plugin, create = $create, declaration = crate::declaration);
    };
    ($plugin:ty, create = $create:expr, declaration = $declaration:path $(,)?) => {
        /// This crate's plugin definition (inert until the host creates an instance).
        ///
        /// # Panics
        /// Panics when the generated manifest lacks identity or roles, which
        /// `schema!`/`plugin_manifest!` never produce.
        #[must_use]
        pub fn plugin_definition() -> $crate::definition::PluginDefinition {
            use $declaration as __declaration;
            $crate::author::definition::<$plugin>(
                __declaration::PLUGIN_MANIFEST,
                __declaration::SERVICE_CONTRACTS,
                $create,
            )
            .expect("generated manifest declares identity and roles")
        }
        /// This crate as a test harness loads it: its definition (bundled)
        /// and the manifest the packager builds as a dynamic library.
        #[must_use]
        pub fn plugin_crate() -> $crate::author::PluginCrate {
            $crate::author::PluginCrate::new(
                plugin_definition,
                ::core::concat!(::core::env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
            )
        }
        $crate::packaged_entry!(plugin_definition);
    };
}

/// Export `definition` as this crate's packaged plugin entry.
///
/// [`plugin!`] calls this for `impl Plugin` crates. Product author layers
/// that build a [`PluginDefinition`](crate::definition::PluginDefinition)
/// themselves call it from their own macro with the path of a
/// `fn() -> PluginDefinition`, and get the same packaged entry:
///
/// ```ignore
/// fn my_definition() -> bmux_plugin_sdk::definition::PluginDefinition { /* ... */ }
/// bmux_plugin_sdk::packaged_entry!(my_definition);
/// ```
///
/// The crate declares the `dynamic-backend`/`dynamic-frontend` role features
/// and is built by the plugin packager, which selects one role and sets
/// `--cfg bmux_plugin_dylib` for the whole build. That cfg is evaluated here,
/// in the SDK, so crates never name it; the role features are evaluated in
/// the calling crate. Every other build (workspace, bundled, tests) exports
/// nothing.
#[cfg(bmux_plugin_dylib)]
#[macro_export]
macro_rules! packaged_entry {
    ($definition:path $(,)?) => {
        #[cfg(all(feature = "dynamic-backend", feature = "dynamic-frontend"))]
        ::core::compile_error!(
            "a dynamic library packages one component: enable either `dynamic-backend` or `dynamic-frontend`"
        );
        #[cfg(all(feature = "dynamic-backend", not(feature = "dynamic-frontend")))]
        $crate::__plugin_dylib_export!($definition, Backend);
        #[cfg(all(feature = "dynamic-frontend", not(feature = "dynamic-backend")))]
        $crate::__plugin_dylib_export!($definition, Frontend);
    };
}

/// Export `definition` as this crate's packaged plugin entry.
///
/// Without `--cfg bmux_plugin_dylib` (every workspace and bundled build)
/// nothing is exported; see the packaged variant for details.
#[cfg(not(bmux_plugin_dylib))]
#[macro_export]
macro_rules! packaged_entry {
    ($definition:path $(,)?) => {};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __plugin_dylib_export {
    ($definition:path, $role:ident) => {
        const _: () = {
            fn __bmux_packaged_definition() -> $crate::definition::PluginDefinition {
                $crate::author::packaged($definition(), $crate::ComponentRole::$role)
            }
            $crate::export_plugin_entrypoint!(__bmux_packaged_definition);
            $crate::__plugin_metadata_record!();
            // The packager's build label, retained in the artifact bytes (the
            // byte hash is the artifact identity; this is only a label).
            #[used]
            static __BMUX_PACKAGING_IDENTITY: &str =
                match ::core::option_env!("BMUX_PLUGIN_ARTIFACT_ID") {
                    ::core::option::Option::Some(label) => label,
                    ::core::option::Option::None => "unlabelled",
                };
        };
    };
}

/// The packaged artifact's metadata record, in its dedicated object-file
/// section (see `bmux_plugin_artifact`).
///
/// The plugin packager evaluates the metadata once per build and passes it to
/// the compiler as the file `BMUX_PLUGIN_METADATA_FILE`, together with
/// `--cfg bmux_plugin_metadata`, so install and discovery read it from the
/// file without loading the library.
#[cfg(bmux_plugin_metadata)]
#[doc(hidden)]
#[macro_export]
macro_rules! __plugin_metadata_record {
    () => {
        $crate::__plugin_metadata_record_emit!(::core::include_bytes!(::core::env!(
            "BMUX_PLUGIN_METADATA_FILE",
            "the plugin packager sets BMUX_PLUGIN_METADATA_FILE with --cfg bmux_plugin_metadata"
        )));
    };
}

/// A library built outside the packager carries a record without metadata.
#[cfg(not(bmux_plugin_metadata))]
#[doc(hidden)]
#[macro_export]
macro_rules! __plugin_metadata_record {
    () => {
        $crate::__plugin_metadata_record_emit!(b"");
    };
}

/// Emit the record section. `bmux_plugin_metadata_record_v1` keeps it
/// referenced, so no linker discards it, and lets a loaded library report the
/// record it carries.
#[doc(hidden)]
#[macro_export]
macro_rules! __plugin_metadata_record_emit {
    ($metadata:expr) => {
        const __BMUX_PLUGIN_METADATA: &[u8] = $metadata;
        #[cfg_attr(target_vendor = "apple", unsafe(link_section = "__DATA,__bmux_plugin"))]
        #[cfg_attr(windows, unsafe(link_section = ".bmuxplg"))]
        #[cfg_attr(
            not(any(target_vendor = "apple", windows)),
            unsafe(link_section = ".bmux_plugin")
        )]
        #[used]
        static __BMUX_PLUGIN_RECORD: [u8; $crate::artifact::record_len(__BMUX_PLUGIN_METADATA)] =
            $crate::artifact::encode_record(
                $crate::abi::ABI_VERSION,
                $crate::abi::DESCRIPTOR_CAPABILITIES,
                __BMUX_PLUGIN_METADATA,
            );
        /// The metadata record this library carries; writes its length.
        ///
        /// # Safety
        /// `length` must be null or writable.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn bmux_plugin_metadata_record_v1(length: *mut usize) -> *const u8 {
            if !length.is_null() {
                unsafe { length.write(__BMUX_PLUGIN_RECORD.len()) };
            }
            // simulation-safe: read by whoever loads the library
            __BMUX_PLUGIN_RECORD.as_ptr()
        }
    };
}

/// Restrict a definition to the component a dynamic library packages.
///
/// The artifact declares that one role everywhere: in its metadata and in its
/// embedded manifest, which the packager publishes verbatim as the artifact's
/// declaration. A manifest that does not declare `role` is left as it is, so
/// validation still refuses it.
#[doc(hidden)]
#[must_use]
pub fn packaged(
    mut definition: crate::definition::PluginDefinition,
    role: crate::ComponentRole,
) -> crate::definition::PluginDefinition {
    definition
        .metadata
        .roles
        .retain(|candidate| *candidate == role);
    if let Some(restricted) = definition
        .metadata
        .manifest_toml
        .as_deref()
        .and_then(|manifest| manifest_declaring_only(manifest, role))
    {
        definition.metadata.manifest_toml = Some(restricted);
    }
    if let Some(manifest) = &mut definition.metadata.manifest_toml {
        // Top-level keys come before the first table.
        manifest.insert_str(
            0,
            &format!("plugin_interface = {}\n", crate::PLUGIN_INTERFACE),
        );
    }
    definition
}

/// `manifest` declaring only `role`, when it declares `role` among others.
fn manifest_declaring_only(manifest: &str, role: crate::ComponentRole) -> Option<String> {
    let mut table: bmux_toml::Table = bmux_toml::from_str(manifest).ok()?;
    let roles: Vec<crate::ComponentRole> =
        bmux_toml::from_value(table.get("component_roles")?.clone()).ok()?;
    if !roles.contains(&role) || roles.iter().all(|candidate| *candidate == role) {
        return None;
    }
    table.insert(
        "component_roles".to_owned(),
        bmux_toml::to_value(&[role]).ok()?,
    );
    bmux_toml::to_string(&table).ok()
}
