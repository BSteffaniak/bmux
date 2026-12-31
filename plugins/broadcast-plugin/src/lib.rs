//! Optional server-owned live publisher. CLI callers only invoke typed services.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_broadcast_plugin_api::export_schema,
            crate_path: ::bmux_broadcast_plugin_api,
        },
        imports: {
            attach_input: {
                schema: ::bmux_attach_input_protocol::export_schema,
                crate_path: ::bmux_attach_input_protocol,
            },
        },
    }
}

pub mod authorization;

mod committed_output;
pub use committed_output::authorize_committed_output;
mod controller;
mod deploy;
mod diagnostics;
mod indicator;
mod platform;
mod presentation;
mod profiles;
pub use controller::{DeliveryCounters, IndicatorPort};
pub use presentation::BroadcastPresentation;
mod guided;
mod http;
mod identity;
mod inline_ui;
mod relay;
mod services;
mod setup_ui;
mod start_identity;
mod startup_ui;
pub mod terminal;
use bmux_attach_input_protocol::extension_points::presentation_v1;
use bmux_attach_input_protocol::kept::{KeptPresentation, KeptSlot, PresentationContributor};
use bmux_broadcast_plugin_api::broadcast_control_v1 as control;
use bmux_plugin::activation_ports::ActivationPorts;
use bmux_plugin::prompt::PromptPort;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::definition::ComponentRole;
use bmux_plugin_sdk::rt::{self, io::HostIo};
use bmux_plugin_sdk::{HostConnectionInfo, NativeCommandContext, PluginCommandError};
use declaration::provides::{
    broadcast_control_v1, broadcast_diagnostics_v1, broadcast_output_v1, broadcast_presentation_v1,
    broadcast_turnkey_v1,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct Registry {
    controller: Option<Arc<controller::Controller>>,
    enabled: bool,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            controller: None,
            enabled: true,
        }
    }
}
/// A rejected operation, named by its closed reason code.
fn error(code: &'static str) -> author::Error {
    author::Error::failed(code)
}
#[derive(Clone)]
pub struct BroadcastPlugin {
    registry: Arc<Mutex<Registry>>,
    authorization: Arc<authorization::Authorization>,
    indicator: Arc<dyn IndicatorPort>,
    /// The frontend activation's prompt and action ports (an attachment's
    /// kept instance, which runs the guided commands an attachment invokes).
    frontend: Arc<ActivationPorts>,
    /// Whether this is a frontend instance: it binds the ports and owns no
    /// controller, and its attachment's presentation companion, not it,
    /// publishes the indicator.
    is_frontend: Arc<AtomicBool>,
    /// The serving host's directories, bound at activation: proofs, profiles,
    /// start identities and observers live under them.
    connection: Arc<Mutex<Option<HostConnectionInfo>>>,
    /// The indicator mirror of the attachment that keeps this activation.
    presentation: Arc<KeptSlot<BroadcastPresentation>>,
}

impl PresentationContributor for BroadcastPlugin {
    fn kept_presentation(&self) -> Option<Arc<KeptPresentation>> {
        self.presentation.presentation()
    }
}
impl Default for BroadcastPlugin {
    fn default() -> Self {
        // The backend's indicator answers status queries and is forwarded as
        // state; an attachment's presentation mirror publishes the indicator fact where its
        // presentations read it.
        Self::with_indicator(Arc::new(indicator::FactIndicator::default()))
    }
}
impl BroadcastPlugin {
    /// Diagnostics for this exact loaded instance; shared hosts must use this
    /// rather than the legacy process facade.
    pub fn delivery_counters(&self) -> Option<DeliveryCounters> {
        self.registry
            .lock()
            .ok()?
            .controller
            .as_ref()?
            .delivery_counters()
            .ok()
    }

    pub fn with_indicator(indicator: Arc<dyn IndicatorPort>) -> Self {
        Self {
            registry: Arc::new(Mutex::new(Registry::default())),
            authorization: Arc::new(authorization::Authorization::default()),
            indicator,
            frontend: Arc::new(ActivationPorts::default()),
            is_frontend: Arc::new(AtomicBool::new(false)),
            connection: Arc::new(Mutex::new(None)),
            presentation: Arc::default(),
        }
    }
    /// Show the live indicator on the attachment that keeps this activation,
    /// when one does.
    fn keep_presentation(
        &self,
        cx: &Activation,
        kept: Option<Arc<KeptPresentation>>,
    ) -> author::Result<()> {
        let Some(presentation) = kept else {
            return Ok(());
        };
        let mirror = BroadcastPresentation::install(&cx.host()?, presentation.port().clone())
            .map_err(author::Error::failed)?;
        self.presentation.set(presentation, mirror);
        Ok(())
    }
    fn frontend_only(&self) -> bool {
        self.is_frontend.load(Ordering::Acquire)
    }
    fn controller(&self) -> author::Result<Arc<controller::Controller>> {
        let mut registry = self
            .registry
            .lock()
            .map_err(|_| error("controller_unavailable"))?;
        if !registry.enabled {
            return Err(error("controller_stopped"));
        }
        if let Some(controller) = registry.controller.as_ref() {
            return Ok(Arc::clone(controller));
        }
        let next = Arc::new(
            controller::Controller::with_indicator(Arc::clone(&self.indicator)).map_err(error)?,
        );
        registry.controller = Some(Arc::clone(&next));
        Ok(next)
    }
    fn enabled(&self) -> author::Result<()> {
        if self
            .registry
            .lock()
            .map_err(|_| error("controller_unavailable"))?
            .enabled
        {
            Ok(())
        } else {
            Err(error("controller_stopped"))
        }
    }
    /// The serving host's directories, bound at activation.
    fn connection(&self) -> author::Result<HostConnectionInfo> {
        self.connection
            .lock()
            .map_err(|_| error("controller_unavailable"))?
            .clone()
            .ok_or_else(|| error("controller_unavailable"))
    }
    fn authenticated(&self, cx: &Call) -> author::Result<switchy_uuid::Uuid> {
        self.authorization
            .check(
                cx.caller_client_id()
                    .ok_or_else(|| error("authentication_required"))?,
            )
            .map_err(error)
    }
    fn activate_owner(&self) {
        if let Ok(mut registry) = self.registry.lock() {
            registry.enabled = true;
        }
        self.indicator.update("stopped", "offline");
    }
    async fn deactivate_owner(&self) -> author::Result<()> {
        let controller = {
            let mut registry = self
                .registry
                .lock()
                .map_err(|_| author::Error::failed("broadcast shutdown unavailable"))?;
            registry.enabled = false;
            registry.controller.clone()
        };
        // Retain the controller and relay on unacknowledged stop.
        if let Some(controller) = controller {
            controller
                .shutdown_checked()
                .await
                .map_err(author::Error::failed)?;
        }
        self.authorization.revoke().map_err(author::Error::failed)?;
        self.registry
            .lock()
            .map_err(|_| author::Error::failed("broadcast shutdown unavailable"))?
            .controller = None;
        self.indicator.update("stopped", "offline");
        self.indicator.remove();
        self.indicator.publish_state(None);
        Ok(())
    }
}
impl Plugin for BroadcastPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn broadcast_control_v1::v1::BroadcastControlV1>()
            .provide::<dyn broadcast_output_v1::v1::BroadcastOutputV1>()
            .provide::<dyn broadcast_turnkey_v1::v1::BroadcastTurnkeyV1>()
            .provide::<dyn broadcast_presentation_v1::v1::BroadcastPresentationV1>()
            .provide::<dyn broadcast_diagnostics_v1::v1::BroadcastDiagnosticsV1>()
            .commands::<dyn declaration::Commands>()
            // The relay and the doctor connect out; commands reach the local
            // server over its Unix socket (a named pipe on Windows); terminal
            // observers and the deploy installer are child processes, and
            // observers hand their output back through a private Unix socket
            // (a private named pipe on Windows).
            .host_io(HostIo::TcpConnect)
            .host_io(HostIo::UnixConnect)
            .host_io(HostIo::UnixListen)
            .host_io(HostIo::NamedPipeConnect)
            .host_io(HostIo::NamedPipeListen)
            .host_io(HostIo::Process)
            // Each attachment keeps an instance that shows the live
            // indicator.
            .extend::<presentation_v1::Point>();
    }

    /// A frontend instance (an attachment's kept instance) only binds the
    /// attachment's prompt and action ports.
    fn activate(&self, cx: &mut Activation) -> impl Future<Output = author::Result<()>> + Send {
        let kept = KeptPresentation::for_activation(cx.plugin_id(), cx.capabilities());
        let bound = if cx.lifecycle().scope.role == ComponentRole::Frontend || kept.is_some() {
            self.is_frontend.store(true, Ordering::Release);
            self.frontend
                .activate(cx.lifecycle())
                .and_then(|()| self.keep_presentation(cx, kept))
        } else {
            if let Ok(mut connection) = self.connection.lock() {
                *connection = Some(cx.native().connection.clone());
            }
            self.indicator
                .publish_state(bmux_plugin::activation_event_bus(
                    &cx.native_with_capabilities(),
                ));
            self.activate_owner();
            Ok(())
        };
        std::future::ready(bound)
    }

    /// The host aborted this activation's tasks before this hook: the relay
    /// worker and terminal observers are gone, and the relay is told the
    /// publication stopped here.
    async fn deactivate(&self, cx: &mut Deactivation) -> author::Result<()> {
        self.presentation.clear();
        if self.frontend_only() {
            return self
                .frontend
                .close(cx.lifecycle())
                .and_then(|()| self.frontend.drained(cx.lifecycle()));
        }
        self.deactivate_owner().await
    }
}

impl declaration::Commands for BroadcastPlugin {
    async fn broadcast(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run_command(context).await
    }
    async fn broadcast_start(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(context).await
    }
    async fn broadcast_pause(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(context).await
    }
    async fn broadcast_resume(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(context).await
    }
    async fn broadcast_stop(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(context).await
    }
    async fn broadcast_setup(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(context).await
    }
    async fn broadcast_doctor(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(context).await
    }
}

impl BroadcastPlugin {
    async fn run_command(&self, context: NativeCommandContext) -> author::Result<i32> {
        if context.invocation_source
            == bmux_plugin_sdk::NativeCommandInvocationSource::AttachKeybinding
        {
            // An attachment runs these commands on its kept frontend instance
            // (`host-instance`), whose activation holds the attachment's
            // prompt port; the workflow's prompts and its failure notice go
            // through it, and they outlive the command: the workflow is a
            // task of that instance.
            if !rt::runtime_available() {
                return Err(PluginCommandError::failed(
                    "broadcast prompts require the attachment's runtime",
                ));
            }
            let prompts = self.frontend.ports().ok().map(|(prompts, _)| prompts);
            drop(rt::spawn_named("broadcast-guided-workflow", async move {
                if let Err(error) = run_command(context, prompts.as_ref()).await {
                    report_failure(prompts, &error).await;
                }
            }));
            return Ok(bmux_plugin_sdk::EXIT_OK);
        }
        run_command(context, None).await
    }
}
/// Show a failed attachment-invoked workflow through the attachment's prompt
/// port, or log it when the host supplied none.
async fn report_failure(prompts: Option<PromptPort>, error: &PluginCommandError) {
    let text = format!("Broadcast action failed: {error}");
    let Some(prompts) = prompts else {
        switchy_log::warn!(%text, "broadcast failure has no prompt host to report to");
        return;
    };
    let _ = prompts
        .request(bmux_plugin::prompt::PromptRequest::confirm(text).confirm_labels("OK", "Close"))
        .await;
}
fn command_paths(context: &NativeCommandContext) -> bmux_config::ConfigPaths {
    bmux_config::ConfigPaths::new(
        context.connection.config_dir.clone().into(),
        context.connection.runtime_dir.clone().into(),
        context.connection.data_dir.clone().into(),
        context.connection.state_dir.clone().into(),
    )
}
async fn run_command(
    mut context: NativeCommandContext,
    prompts: Option<&PromptPort>,
) -> Result<i32, PluginCommandError> {
    if let Some(action) = context.command.strip_prefix("broadcast-") {
        context.arguments.insert(0, action.to_owned());
    }
    if context.arguments.first().is_some_and(|arg| arg == "deploy") {
        return deploy::run(&context, &context.arguments[1..]).await;
    }
    let guided = guided::Guided::new(&context, prompts);
    if guided::local(&guided).await? {
        return Ok(bmux_plugin_sdk::EXIT_OK);
    }
    let paths = command_paths(&context);
    let mut client = bmux_client::BmuxClient::connect_with_paths_and_timeout(
        &paths,
        "broadcast-control",
        std::time::Duration::from_secs(30),
    )
    .await
    .map_err(|_| PluginCommandError::failed("broadcast service unavailable"))?;
    control::client::prepare_local(&mut client)
        .await
        .map_err(|_| PluginCommandError::failed("broadcast local authorization unavailable"))?;
    let proof = authorization::local_proof(&paths.runtime_dir)
        .map_err(|_| PluginCommandError::failed("broadcast local authorization unavailable"))?;
    control::client::authorize(&mut client, proof)
        .await
        .map_err(|_| PluginCommandError::failed("broadcast local authorization rejected"))?;
    if guided::connected(&guided, &mut client).await? {
        return Ok(bmux_plugin_sdk::EXIT_OK);
    }
    let args = &context.arguments;
    let result = match args.first().map(String::as_str) {
        Some("start") if args.len() == 5 => {
            control::client::start_publication(
                &mut client,
                args[1].clone(),
                args[2].clone(),
                args[3].clone(),
                args[4].clone(),
            )
            .await
        }
        Some("pause") if args.len() == 1 => control::client::pause_publication(&mut client).await,
        Some("resume") if args.len() == 1 => control::client::resume_publication(&mut client).await,
        Some("stop") if args.len() == 1 => control::client::stop_publication(&mut client).await,
        Some("status") if args.len() == 1 => control::client::status(&mut client).await,
        Some("terminal") if args.len() == 8 => {
            let cols = args[6]
                .parse()
                .map_err(|_| PluginCommandError::failed("invalid columns"))?;
            let rows = args[7]
                .parse()
                .map_err(|_| PluginCommandError::failed("invalid rows"))?;
            let tab = switchy_uuid::Uuid::parse_str(&args[2])
                .map_err(|_| PluginCommandError::failed("invalid tab UUID"))?;
            let session = guided::runs_in(&mut client, tab).await;
            control::client::terminal(
                &mut client,
                args[1].clone(),
                session.to_string(),
                args[3].clone(),
                args[4].clone(),
                args[5].clone(),
                cols,
                rows,
            )
            .await
        }
        Some("source") if args.len() == 2 => {
            control::client::source_publication(&mut client, args[1].clone()).await
        }
        _ => {
            return Err(PluginCommandError::failed(
                "usage: broadcast start ENDPOINT CHANNEL CREDENTIAL_FILE SOURCE_UUID | pause | resume | stop | status | source SOURCE_UUID | terminal SOURCE_UUID TAB_UUID ABSOLUTE_EXECUTABLE SHA256 VERSION COLS ROWS",
            ));
        }
    };
    let status = result.map_err(|_| PluginCommandError::failed("broadcast operation rejected"))?;
    if context.invocation_source.is_cli() {
        println!(
            "{}",
            serde_json::to_string(&status)
                .map_err(|_| PluginCommandError::failed("broadcast status unavailable"))?
        );
    }
    Ok(bmux_plugin_sdk::EXIT_OK)
}
// The one definition both bundling and generated dynamic packaging use:
// fresh default author state per created instance.
bmux_plugin_sdk::plugin!(BroadcastPlugin);

pub fn plugin_definition_with_indicator(
    indicator: Arc<dyn IndicatorPort>,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_plugin_sdk::author::definition::<BroadcastPlugin>(
        crate::declaration::PLUGIN_MANIFEST,
        crate::declaration::SERVICE_CONTRACTS,
        move |_| Ok(BroadcastPlugin::with_indicator(Arc::clone(&indicator))),
    )
    .expect("embedded broadcast declaration must be valid")
}

/// Run `future` with the host IO this plugin declares, as its activation
/// scope grants it (tests are the host).
#[cfg(test)]
pub(crate) fn host_io_scope<F: Future>(future: F) -> impl Future<Output = F::Output> {
    bmux_plugin_runtime::background::BackgroundTasks::new()
        .with_host_io(
            [
                HostIo::TcpConnect,
                HostIo::UnixConnect,
                HostIo::UnixListen,
                HostIo::NamedPipeConnect,
                HostIo::NamedPipeListen,
                HostIo::Process,
            ]
            .iter()
            .collect(),
        )
        .scoped(future)
}

#[cfg(test)]
mod canonical_metadata_tests {
    #[test]
    fn embedded_manifest_matches_definition_metadata() {
        let definition = super::plugin_definition();
        definition
            .validate()
            .expect("canonical embedded identity must validate");
    }
}
