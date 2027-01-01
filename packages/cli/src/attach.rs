use bmux_client::BmuxClient;
use bmux_error::Result;

pub use crate::runtime::attach::frontend_bindings::{
    EmbedderFrontend, FrontendBindingRegistrar, FrontendBindings,
};
pub use bmux_plugin::action_dispatch::ActionDispatchPort;
pub use bmux_plugin::prompt::PromptPort;
pub use bmux_plugin::{AsyncServiceClient, EventBus};

/// The largest screen an attachment presents.
pub use bmux_terminal_grid::{MAX_SCREEN_CELLS, MAX_SCREEN_SIDE};

pub use crate::runtime::attach::runtime::{
    NativeAlertHandler, NativeAttachEvent, NativeAttachHandle, NativeAttachHost,
    NativeClipboardRequest, NativeOfferError, NativePanePointer, NativePaneZoomRefresh,
    NativePaneZoomRequestReceipt, NativePaneZoomRequestStatus, NativePaneZoomTarget,
    PresentationEventsTap, QueueLatencySnapshot, QueueMetricsSnapshot, run_native_with_client,
};

/// Install the same configured client plugin adapters as the standalone CLI,
/// for attachments run on `runtime`'s reactor on this thread.
///
/// Uses explicit paths; does not parse CLI arguments or select another
/// runtime.
///
/// The embedding host hands over the owner of the runtime it runs
/// attachments on (`crate::runtime_owner::RuntimeDriver`): the plugin
/// instances an attachment keeps (its presentations, the frontends its
/// commands keep) run on that reactor, which outlives them.
///
/// # Errors
/// Returns plugin discovery or configuration admission failures.
pub fn initialize_native_runtime_state(
    config: &bmux_config::BmuxConfig,
    paths: &bmux_config::ConfigPaths,
    runtime: &crate::runtime_owner::RuntimeOwner,
) -> Result<()> {
    crate::runtime::initialize_native_plugins(config, paths, runtime)
}

/// Install native worker plugin configuration using explicit paths, for
/// attachments run on `runtime`'s reactor on this thread.
///
/// # Errors
/// Returns plugin discovery or configuration admission failures.
pub fn initialize_native_plugins(
    config: &bmux_config::BmuxConfig,
    paths: &bmux_config::ConfigPaths,
    runtime: &crate::runtime_owner::RuntimeOwner,
) -> Result<()> {
    crate::runtime::initialize_native_plugins(config, paths, runtime)
}

pub use crate::runtime::attach::adapters::{
    AttachAdapterFuture, AttachClock, AttachEventBus, AttachEventEnvelope, AttachRenderSink,
    AttachScheduledWake, AttachScheduler, AttachServiceCall, AttachServiceHost, AttachStorage,
    AttachStorageKey, AttachTerminalInputSource, FixedAttachClock, SystemAttachClock,
};
pub use crate::runtime::attach::input::{
    TerminalGeometry, TerminalInputEvent, TerminalKeyCode, TerminalKeyEvent, TerminalKeyPhase,
    TerminalModifiers, TerminalMouseButton, TerminalMouseEvent, TerminalMousePhase,
};
pub use crate::runtime::{
    ActionDispatchError, ActionDispatchRequest, AttachExitReason, AttachRunOutcome, PromptEvent,
    PromptField, PromptFormField, PromptFormLayout, PromptFormSection, PromptFormValue,
    PromptOption, PromptPolicy, PromptRequest, PromptResponse, PromptSubmitError, PromptValidation,
    PromptValue, PromptWidth,
};

/// Run the attach TUI using an already-connected client.
///
/// # Errors
/// Returns an error when attach setup or runtime processing fails.
pub async fn run_with_client(
    client: BmuxClient,
    target: Option<&str>,
    follow: Option<&str>,
    global: bool,
) -> Result<AttachRunOutcome> {
    crate::runtime::run_attach_with_client(client, target, follow, global).await
}

/// Run the attach TUI on an already-connected client, serving `frontend`.
///
/// The embedding program's prompt and action ports (from
/// [`EmbedderFrontend::new`]) reach this attachment exactly as a plugin
/// frontend's do, and fail once it ends.
///
/// # Errors
/// Returns an error when attach setup or runtime processing fails.
pub async fn run_with_client_and_frontend(
    client: BmuxClient,
    target: Option<&str>,
    follow: Option<&str>,
    global: bool,
    frontend: EmbedderFrontend,
) -> Result<AttachRunOutcome> {
    crate::runtime::run_attach_with_client_and_frontend(client, target, follow, global, frontend)
        .await
}
