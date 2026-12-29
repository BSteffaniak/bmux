#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
#![allow(clippy::result_large_err)]

//! Host-side plugin infrastructure for bmux.
//!
//! This crate provides the registry, loader, discovery, and validation
//! machinery that the bmux runtime uses to manage plugins.
//!
//! **Plugin authors** should depend on [`bmux_plugin_sdk`] instead — it
//! provides the [`Plugin`](bmux_plugin_sdk::author::Plugin) trait, context
//! types, macros, and everything needed to write a plugin without pulling
//! in the host-side dependencies.

/// Neutral host-authenticated stream origin returned by the bound host API.
pub type StreamOrigin = bmux_ipc::StreamProvenance;

pub mod action_dispatch;
pub mod activation_ports;
mod activation_registrations;
mod attach_alerts;
#[cfg(feature = "tui")]
mod attach_presentation;
mod attach_presentation_input;
#[cfg(feature = "tui")]
pub mod attach_presentation_port;
pub mod coalesced_report;
#[cfg(feature = "tui")]
#[cfg(feature = "tui")]
pub mod component_render;
#[cfg(feature = "tui")]
pub mod component_viewport;
pub mod connection_capabilities;
pub mod connection_principals;
mod declaration;
pub mod dependency_version;
mod discovery;
mod event_bus;
mod extension_points;
mod files;
pub mod filesystem;
mod host_builtins;
pub mod host_connections;
pub mod host_lifecycle;
pub mod host_ports;
pub mod host_remote_access;
mod host_runtime;
pub mod host_storage;
mod installed;
pub mod layout;
mod loader;
mod manifest;
pub mod owned_extensions;
#[cfg(feature = "tui")]
pub mod picture_draw;
pub mod prompt;
mod registry;
pub mod render;
#[cfg(feature = "tui")]
pub mod render_paint;
mod service_location;
pub mod shutdown_progress_port;
mod startup_gate;
mod static_definition_registry;
pub mod stream_admission;
#[cfg(feature = "tui")]
pub mod surface;
pub mod test_support;
mod text_transform;
mod typed_dispatch_bridge;
mod typed_service_caller;
pub mod wire_events;

pub use activation_registrations::{
    ActivationRegistrationPort, ActivationRegistrationRegistry, AdmittedRegistration,
    RegistrationError, RegistrationSnapshot, RegistrationSubscription, RegistrationUpdate,
    RegistrationUpdateBatch,
};
pub use attach_alerts::{AttachAlert, AttachAlerts, AttachBellPolicy, AttachNotification};
#[cfg(feature = "tui")]
pub use attach_presentation::{
    AttachPresentationResources, PresentationOutput, PresentationScope, RegistryOutput,
};
pub use attach_presentation_input::{
    AttachPresentationCommandHandler, AttachPresentationCommittedHandler,
    AttachPresentationFocusChangedHandler, AttachPresentationFocusLostHandler,
    AttachPresentationInputDispatch, AttachPresentationInputHandler,
    AttachPresentationInputObserver, AttachPresentationInputRegistry,
    AttachPresentationPasteHandler, PresentationEndpointRoutes, PresentationFuture,
    PresentationInputForwarder, PresentationRoutes,
};
pub use bmux_plugin_runtime::{
    ConcurrencyGate, EffectiveConcurrencyPolicy, PluginConcurrencyConfig,
};
pub use bmux_plugin_sdk::PluginEventKind;
/// Event bus payload types (see [`EventBus`]).
pub use bmux_plugin_sdk::{EventBytes, EventPayload};
pub use bmux_presentation_scene::{RenderLink, RenderLinkKey, RenderLinks};
pub use declaration::{
    NativePlugin, PluginDeclaration, PluginDependency, PluginEntrypoint, PluginExecutionClass,
    PluginId, PluginLifecycle, PluginOwnedPath,
};
pub use discovery::{
    DEFAULT_PLUGIN_MANIFEST_FILE, PluginDiscoveryReport, discover_plugin_candidates_in_roots,
    discover_plugin_manifests, discover_plugin_manifests_in_roots, discover_registered_plugins,
    discover_registered_plugins_in_roots,
};
pub use event_bus::{
    ActivationEventBus, DEFAULT_EVENT_BUS_CAPACITY, DeliveryMode, EventBus, EventBusBytesError,
    EventBusError, EventBusResult, JsonPluginEvent, Observers,
    activation_binder as event_bus_activation_binder, activation_event_bus,
    remote::subscribe_payloads as subscribe_event_payloads, take_activation_event_bus,
};
pub use extension_points::{
    Extension, ExtensionInvoker, ExtensionPoints, ExtensionSet, OwnedContribution,
};
pub use host_builtins::{AdvertisedServices, InvocationHostBuiltins, is_host_builtin};
pub use host_runtime::{
    HostRuntimeApi, InvocationKernelDispatch, InvocationKernelPort, ServiceCaller,
};
pub use installed::{
    ARTIFACT_RECEIPT_FILE, ARTIFACT_RECEIPT_SCHEMA_VERSION, HOST_BUILD, HOST_TARGET,
    InstalledArtifact, InstalledArtifactError, InstalledDescriptor, InstalledPlugin,
    InstalledResources, PLUGIN_RESOURCES_DECLARATION, PLUGIN_RESOURCES_DIRECTORY,
    PLUGIN_SELECTION_FILE, PLUGIN_SELECTION_FORMAT, PluginSelection, SelectedComponents,
    SelectedVersion, SelectionOrigin, discover_installed_artifacts, discover_installed_components,
    discover_installed_plugins, host_compatibility, installed_resources, interface_compatibility,
    is_interface_compatibility, read_plugin_selection, selected_version_artifacts,
    selected_version_resources, share_installed_plugins,
};
pub use loader::scoped::{
    ActivationBinder, CallbackBinding, CallbackEntryLease, CallbackReentry, DefinitionArtifact,
    LifecycleCallbackDispatch, LifecycleCallbackFactory, LoadedExecution, LoadedLibraries,
    LoaderCallbackHost, OperationSignal, VerifiedArtifact, WeakCallbackEntryLease,
    remove_private_plugin_images,
};
pub use loader::{
    EXECUTABLE_DIGEST_CACHE_ENV, LoadedPlugin, NativePluginLoader, ProcessHost, ProcessInvocation,
    executable_sha256, load_process_plugin, opened_executable_sha256, retain_executable,
    retain_executable_snapshot,
};
pub use manifest::{
    PluginManifest, PluginManifestCompatibility, PluginManifestExtension,
    PluginManifestKeybindings, PluginRuntime,
};
pub use registry::{
    CapabilityProvider, PluginCandidate, PluginCandidateInventory, PluginCandidatePreference,
    PluginCandidateSource, PluginCompatibilityReport, PluginRegistry, PluginSelectionRequest,
    RegisteredPlugin, SelectedPluginCandidate, ServiceProvider,
};
pub use render::{
    AttachInput, AttachInputCodec, AttachInputEndpoint, AttachInputEvent, AttachInputHook,
    AttachInputHookFilter, AttachInputKeyModes, AttachInputModifiers, AttachInputMouseModes,
    AttachInputMouseTracking, AttachInputPaneContext, AttachInputPaneModes, AttachInputResult,
    AttachInputServiceInvocation, AttachInputTarget, AttachKeyPhase, AttachPointerButton,
    AttachPointerInput, AttachPointerPhase, AttachRenderExtension, AttachVisualAdapter,
    AttachVisualAdapterOutput, AttachVisualAdapterRequest, AttachVisualCellRef,
    AttachVisualFrameView, AttachVisualProjectionResult, AttachVisualProjectionUpdate,
    AttachVisualSurfaceView, BorderGlyphs, ContentEmbed, EmbedSource, ExtensionRect, RenderCell,
    RenderColor, RenderDamage, RenderExtensionContext, RenderExtensionLayer,
    RenderExtensionRegistry, RenderLayerItem, RenderLayerScene, RenderLayerSceneBuilder,
    RenderNamedColor, RenderOp, RenderSceneItem, RenderSceneItemKey, RenderStyle,
    RenderSurfaceChrome, RenderSurfaceRole, RenderTextSpan, RenderUnderCell, RenderUnderline,
    TerminalGraphicFill, TerminalGraphicOverlay, TerminalRenderCapabilities, TerminalRgba,
    VisualAdapterRegistry, clip_render_text_run_to_rect, render_char_display_width_u16,
    render_single_display_cell_char, render_text_width_u16,
};
pub use service_location::{
    ServiceEndpoint, ServiceEndpointError, ServiceLocation, ServiceLocationMap,
    global_service_locations,
};
pub use startup_gate::{
    STARTUP_GATES_SERVICE, StartupGatePort, StartupReadyGate, StartupReadyGateRegistry,
    offer as offer_startup_gates,
};
pub use text_transform::{
    PaneTextAction, PaneTextMatch, PaneTextPattern, PaneTextRule, PaneTextRules,
};
pub use typed_dispatch_bridge::{
    ASYNC_SERVICE_ROUTE_V1, AsyncCommandRouteGuard, AsyncServiceClient, AsyncServiceRequest,
    ServiceCallerDispatchClient, block_on_typed_dispatch, capture_async_command_route,
    enter_async_command_route,
};
pub use typed_service_caller::TypedServiceCaller;
