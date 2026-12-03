//! Optional server-owned live publisher. CLI callers only invoke typed services.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_broadcast_plugin_api::export_schema,
            crate_path: ::bmux_broadcast_plugin_api,
        },
    }
}

pub mod authorization;
#[cfg(test)]
#[path = "service_tests.rs"]
mod service_tests;

mod committed_output;
pub use committed_output::authorize_committed_output;
mod controller;
mod deploy;
mod diagnostics;
mod indicator;
mod mirror;
mod platform;
mod presentation;
mod profiles;
pub use controller::{DeliveryCounters, IndicatorPort};
pub use presentation::BroadcastPresentation;
mod guided;
mod identity;
mod inline_ui;
mod relay;
mod setup_ui;
mod start_identity;
mod startup_ui;
pub mod terminal;
use bmux_broadcast_plugin_api::{
    broadcast_control_v1 as control, broadcast_output_v1 as output, broadcast_turnkey_v1 as turnkey,
};
use bmux_plugin::activation_ports::ActivationPorts;
use bmux_plugin::prompt::PromptPort;
use bmux_plugin_sdk::author::{self, Activation, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::definition::ComponentRole;
use bmux_plugin_sdk::{
    NativeCommandContext, NativeServiceContext, PluginCommandError, ServiceResponse,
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
fn error(code: &'static str) -> ServiceResponse {
    ServiceResponse::error(code, "broadcast operation rejected")
}
#[derive(Clone)]
pub struct BroadcastPlugin {
    registry: Arc<Mutex<Registry>>,
    authorization: Arc<authorization::Authorization>,
    indicator: Arc<dyn IndicatorPort>,
    /// Set for the default composition: bound to the activation's fact host.
    activation_indicator: Option<Arc<indicator::FactIndicator>>,
    /// The frontend activation's prompt and action ports (an attachment's
    /// kept instance, which runs the guided commands an attachment invokes).
    frontend: Arc<ActivationPorts>,
    /// Whether this is a frontend instance: it binds the ports and owns no
    /// controller, and its attachment's presentation companion, not it,
    /// publishes the indicator.
    is_frontend: Arc<AtomicBool>,
}
impl Default for BroadcastPlugin {
    fn default() -> Self {
        let indicator = Arc::new(indicator::FactIndicator::default());
        let mut plugin = Self::with_indicator(indicator.clone());
        plugin.activation_indicator = Some(indicator);
        plugin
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
            activation_indicator: None,
            frontend: Arc::new(ActivationPorts::default()),
            is_frontend: Arc::new(AtomicBool::new(false)),
        }
    }
    fn frontend_only(&self) -> bool {
        self.is_frontend.load(Ordering::Acquire)
    }
    fn controller(&self) -> Result<Arc<controller::Controller>, ServiceResponse> {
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
    fn authenticated(
        &self,
        context: &NativeServiceContext,
    ) -> Result<switchy_uuid::Uuid, ServiceResponse> {
        self.authorization
            .check(
                context
                    .caller_client_id
                    .ok_or_else(|| error("authentication_required"))?,
            )
            .map_err(error)
    }
    fn activate_owner(&self) -> Result<(), PluginCommandError> {
        self.registry
            .lock()
            .map_err(|_| PluginCommandError::failed("broadcast activation unavailable"))?
            .enabled = true;
        self.indicator.update("stopped", "offline");
        Ok(())
    }
    fn deactivate_owner(&self) -> Result<(), PluginCommandError> {
        let controller = {
            let mut registry = self
                .registry
                .lock()
                .map_err(|_| PluginCommandError::failed("broadcast shutdown unavailable"))?;
            registry.enabled = false;
            registry.controller.clone()
        };
        // Retain the controller and relay on unacknowledged stop.
        if let Some(controller) = controller {
            controller
                .shutdown_checked()
                .map_err(PluginCommandError::failed)?;
        }
        self.authorization
            .revoke()
            .map_err(PluginCommandError::failed)?;
        self.registry
            .lock()
            .map_err(|_| PluginCommandError::failed("broadcast shutdown unavailable"))?
            .controller = None;
        self.indicator.update("stopped", "offline");
        self.indicator.remove();
        Ok(())
    }
}
impl Plugin for BroadcastPlugin {
    /// A frontend instance (an attachment's kept instance) only binds the
    /// attachment's prompt and action ports.
    fn activate(
        &self,
        cx: &mut Activation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        let bound = if cx.lifecycle().scope.role == ComponentRole::Frontend {
            self.is_frontend.store(true, Ordering::Release);
            self.frontend.activate(cx.lifecycle())
        } else {
            Ok(())
        };
        std::future::ready(bound)
    }
    /// The host aborted this activation's tasks before this hook.
    fn deactivate(
        &self,
        cx: &mut Deactivation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        let released = if self.frontend_only() {
            self.frontend
                .close(cx.lifecycle())
                .and_then(|()| self.frontend.drained(cx.lifecycle()))
        } else {
            Ok(())
        };
        std::future::ready(released)
    }
    fn declare(d: &mut Declarations<Self>) {
        d.blocking_activate(Self::activate)
            .blocking_deactivate(Self::deactivate)
            .blocking_command("broadcast", Self::run_command)
            .blocking_command("broadcast-start", Self::run_command)
            .blocking_command("broadcast-pause", Self::run_command)
            .blocking_command("broadcast-resume", Self::run_command)
            .blocking_command("broadcast-stop", Self::run_command)
            .blocking_command("broadcast-setup", Self::run_command)
            .blocking_command("broadcast-doctor", Self::run_command)
            .blocking_services(Self::invoke_service, None);
    }
}

impl BroadcastPlugin {
    fn activate(
        &self,
        context: &bmux_plugin_sdk::NativeLifecycleContext,
        _tasks: Option<bmux_plugin_sdk::HostAsyncHandle>,
    ) -> std::result::Result<(), PluginCommandError> {
        if self.frontend_only() {
            return Ok(());
        }
        if let Some(indicator) = &self.activation_indicator {
            let states = bmux_plugin::activation_state_registry(context);
            indicator.bind(Some(indicator::fact_host(&states)));
        }
        self.activate_owner()?;
        Ok(())
    }
    fn deactivate(
        &self,
        _context: &bmux_plugin_sdk::NativeLifecycleContext,
    ) -> std::result::Result<(), PluginCommandError> {
        if self.frontend_only() {
            return Ok(());
        }
        self.deactivate_owner()?;
        Ok(())
    }
    fn invoke_service(&self, context: &NativeServiceContext) -> ServiceResponse {
        self.service(context)
    }
    fn run_command(&self, context: &NativeCommandContext) -> Result<i32, PluginCommandError> {
        // The workflow runs on its own thread or blocking task.
        let context = context.clone();
        if context.invocation_source
            == bmux_plugin_sdk::NativeCommandInvocationSource::AttachKeybinding
        {
            // An attachment runs these commands on its kept frontend instance
            // (`host-instance`), whose activation holds the attachment's
            // prompt port; the workflow's prompts and its failure notice go
            // through it.
            let prompts = self.frontend.ports().ok().map(|(prompts, _)| prompts);
            let handle = tokio::runtime::Handle::try_current().map_err(|_| {
                PluginCommandError::failed("broadcast prompts require attach runtime")
            })?;
            handle.spawn_blocking(move || {
                if let Err(error) = run_command(context, prompts.as_ref()) {
                    report_failure(prompts, &error);
                }
            });
            return Ok(bmux_plugin_sdk::EXIT_OK);
        }
        std::thread::scope(|scope| {
            scope
                .spawn(move || run_command(context, None))
                .join()
                .map_err(|_| PluginCommandError::failed("broadcast caller failed"))?
        })
    }
}
/// Show a failed attachment-invoked workflow through the attachment's prompt
/// port, or log it when the host supplied none.
fn report_failure(prompts: Option<PromptPort>, error: &PluginCommandError) {
    let text = format!("Broadcast action failed: {error}");
    let Some(prompts) = prompts else {
        switchy_log::warn!(%text, "broadcast failure has no prompt host to report to");
        return;
    };
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            let _ = prompts
                .request(
                    bmux_plugin::prompt::PromptRequest::confirm(text).confirm_labels("OK", "Close"),
                )
                .await;
        });
    }
}
impl BroadcastPlugin {
    fn service(&self, context: &NativeServiceContext) -> ServiceResponse {
        bmux_plugin_sdk::route_service!(context, {
            "broadcast-diagnostics-v1", "status" => |_r: (), ctx| { self.authenticated(ctx)?; self.controller()?.diagnostics().map_err(error) },
            "broadcast-diagnostics-v1", "events" => |r: bmux_broadcast_plugin_api::broadcast_diagnostics_v1::client::EventsRequest, ctx| { self.authenticated(ctx)?; self.controller()?.events(r.last).map_err(error) },
            "broadcast-presentation-v1", "status" => |_r: (), _ctx| { Ok::<_, ServiceResponse>(self.indicator.status()) },
            "broadcast-turnkey-v1", "register" => |r: turnkey::client::RegisterRequest, ctx| { let owner = self.authenticated(ctx)?; self.controller()?.register_label(owner, &r.source_id, &r.label).map_err(error) },
            "broadcast-turnkey-v1", "sources" => |_r: (), ctx| { self.authenticated(ctx)?; self.controller()?.sources().map_err(error) },
            "broadcast-turnkey-v1", "status" => |_r: (), ctx| { self.authenticated(ctx)?; self.controller()?.turnkey_status().map_err(error) },
            "broadcast-turnkey-v1", "start-profile" => |r: turnkey::client::StartProfileRequest, ctx| {
                let owner = self.authenticated(ctx)?;
                let profile = profiles::selected(std::path::Path::new(&ctx.connection.config_dir), r.profile.as_deref()).map_err(error)?;
                let relay = relay::Relay::new(&profile.endpoint, &profile.channel, &profile.credential_file).map_err(error)?;
                let url = guided::viewer_url(&profile.endpoint, &profile.channel).map_err(error)?;
                self.controller()?.start_owned(owner, &r.source_id, r.profile, relay, url, std::path::Path::new(&ctx.connection.state_dir)).map_err(error)
            },
            "broadcast-turnkey-v1", "start-profile-publication" => |r: turnkey::client::StartProfilePublicationRequest, ctx| {
                self.authenticated(ctx)?;
                let profile = profiles::selected(std::path::Path::new(&ctx.connection.config_dir), r.profile.as_deref()).map_err(error)?;
                let relay = relay::Relay::new(&profile.endpoint, &profile.channel, &profile.credential_file).map_err(error)?;
                let url = guided::viewer_url(&profile.endpoint, &profile.channel).map_err(error)?;
                self.controller()?.start_profile_publication(&r.source_id, relay, url, std::path::Path::new(&ctx.connection.state_dir)).map_err(error)
            },
            "broadcast-turnkey-v1", "stop-owned" => |r: turnkey::client::StopOwnedRequest, ctx| { let owner = self.authenticated(ctx)?; self.controller()?.stop_owned(owner, &r.token).map_err(error) },
            "broadcast-control-v1", "prepare-local" => |_r: (), ctx| {
                if ctx.caller_client_id.is_none() { return Err(error("authentication_required")); }
                if !self.registry.lock().map_err(|_| error("controller_unavailable"))?.enabled { return Err(error("controller_stopped")); }
                self.authorization.initialize(std::path::Path::new(&ctx.connection.runtime_dir)).map_err(error)?;
                Ok::<_, ServiceResponse>(true)
            },
            "broadcast-control-v1", "authorize" => |r: control::client::AuthorizeRequest, ctx| {
                let caller = ctx.caller_client_id.ok_or_else(|| error("authentication_required"))?;
                if !self.registry.lock().map_err(|_| error("controller_unavailable"))?.enabled { return Err(error("controller_stopped")); }
                self.authorization.authorize(caller, &r.local_proof).map_err(error)
            },
            "broadcast-control-v1", "start" => |r: control::client::StartRequest, ctx| {
                let owner = self.authenticated(ctx)?;
                let relay = relay::Relay::new(&r.endpoint, &r.channel, std::path::Path::new(&r.credential_file)).map_err(error)?;
                self.controller()?.control_owned(owner, controller::Control::Start(Box::new(relay), r.source_id)).map_err(error)
            },
            "broadcast-control-v1", "pause" => |_r: (), ctx| { let owner = self.authenticated(ctx)?; self.controller()?.control_owned(owner, controller::Control::Pause).map_err(error) },
            "broadcast-control-v1", "resume" => |_r: (), ctx| { let owner = self.authenticated(ctx)?; self.controller()?.control_owned(owner, controller::Control::Resume).map_err(error) },
            "broadcast-control-v1", "stop" => |_r: (), ctx| { let owner = self.authenticated(ctx)?; self.controller()?.control_owned(owner, controller::Control::Stop).map_err(error) },
            "broadcast-control-v1", "start-publication" => |r: control::client::StartPublicationRequest, ctx| {
                self.authenticated(ctx)?;
                let relay = relay::Relay::new(&r.endpoint, &r.channel, std::path::Path::new(&r.credential_file)).map_err(error)?;
                self.controller()?.control_publication(controller::Control::Start(Box::new(relay), r.source_id)).map_err(error)
            },
            "broadcast-control-v1", "pause-publication" => |_r: (), ctx| { self.authenticated(ctx)?; self.controller()?.control_publication(controller::Control::Pause).map_err(error) },
            "broadcast-control-v1", "resume-publication" => |_r: (), ctx| { self.authenticated(ctx)?; self.controller()?.control_publication(controller::Control::Resume).map_err(error) },
            "broadcast-control-v1", "stop-publication" => |_r: (), ctx| { self.authenticated(ctx)?; self.controller()?.control_publication(controller::Control::Stop).map_err(error) },
            "broadcast-control-v1", "source-publication" => |r: control::client::SourcePublicationRequest, ctx| { self.authenticated(ctx)?; self.controller()?.control_publication(controller::Control::Source(r.source_id)).map_err(error) },
            "broadcast-control-v1", "status" => |_r: (), ctx| { self.authenticated(ctx)?; self.controller()?.status().map_err(error) },
            "broadcast-control-v1", "terminal" => |r: control::client::TerminalRequest, ctx| {
                let owner = self.authenticated(ctx)?;
                let target = switchy_uuid::Uuid::parse_str(&r.session_id).map_err(|_| error("invalid_target"))?;
                let cols = u16::try_from(r.cols).map_err(|_| error("viewport_bound"))?;
                let rows = u16::try_from(r.rows).map_err(|_| error("viewport_bound"))?;
                let selection = terminal::RuntimeSelection { executable: r.executable.into(), sha256: r.sha256, version: r.runtime_version, paths: bmux_config::ConfigPaths::new(ctx.connection.config_dir.clone().into(), ctx.connection.runtime_dir.clone().into(), ctx.connection.data_dir.clone().into(), ctx.connection.state_dir.clone().into()) };
                let controller = self.controller()?;
                std::thread::scope(|scope| scope.spawn(move || controller.terminal(owner, r.source_id, selection, target, cols, rows)).join().map_err(|_| "executor_unavailable")?).map_err(error)
            },
            "broadcast-control-v1", "source" => |r: control::client::SourceRequest, ctx| { let owner = self.authenticated(ctx)?; self.controller()?.control_owned(owner, controller::Control::Source(r.source_id)).map_err(error) },
            "broadcast-output-v1", "register" => |r: output::client::RegisterRequest, ctx| { let owner = self.authenticated(ctx)?; self.controller()?.source(owner, &r.source_id, true).map_err(error) },
            "broadcast-output-v1", "poll" => |r: output::client::PollRequest, ctx| { let owner = self.authenticated(ctx)?; self.controller()?.source(owner, &r.source_id, false).map_err(error) },
            "broadcast-output-v1", "publish" => |r: output::client::PublishRequest, ctx| { let owner = self.authenticated(ctx)?; self.controller()?.publish(owner, &r.source_id, r.refresh, r.frame).map_err(error) },
            "broadcast-output-v1", "unregister" => |r: output::client::UnregisterRequest, ctx| { let owner = self.authenticated(ctx)?; self.controller()?.unregister(owner, &r.source_id).map_err(error) },
        })
    }
}
fn run_command(
    mut context: NativeCommandContext,
    prompts: Option<&PromptPort>,
) -> Result<i32, PluginCommandError> {
    if let Some(action) = context.command.strip_prefix("broadcast-") {
        context.arguments.insert(0, action.to_owned());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| PluginCommandError::failed("broadcast caller unavailable"))?;
    runtime.block_on(async {
        if context.arguments.first().is_some_and(|arg| arg == "deploy") { return deploy::run(&context, &context.arguments[1..]).await; }
        let guided = guided::Guided::new(&context, prompts);
        if guided::local(&guided).await? { return Ok(bmux_plugin_sdk::EXIT_OK); }
        let paths = bmux_config::ConfigPaths::new(context.connection.config_dir.clone().into(), context.connection.runtime_dir.clone().into(), context.connection.data_dir.clone().into(), context.connection.state_dir.clone().into());
        let mut client = bmux_client::BmuxClient::connect_with_paths_and_timeout(&paths, "broadcast-control", std::time::Duration::from_secs(30)).await.map_err(|_| PluginCommandError::failed("broadcast service unavailable"))?;
        control::client::prepare_local(&mut client).await.map_err(|_| PluginCommandError::failed("broadcast local authorization unavailable"))?;
        let proof = authorization::local_proof(&paths.runtime_dir).map_err(|_| PluginCommandError::failed("broadcast local authorization unavailable"))?;
        control::client::authorize(&mut client, proof).await.map_err(|_| PluginCommandError::failed("broadcast local authorization rejected"))?;
        if guided::connected(&guided, &mut client).await? { return Ok(bmux_plugin_sdk::EXIT_OK); }
        let args = &context.arguments;
        let result = match args.first().map(String::as_str) {
            Some("start") if args.len() == 5 => control::client::start_publication(&mut client, args[1].clone(), args[2].clone(), args[3].clone(), args[4].clone()).await,
            Some("pause") if args.len() == 1 => control::client::pause_publication(&mut client).await,
            Some("resume") if args.len() == 1 => control::client::resume_publication(&mut client).await,
            Some("stop") if args.len() == 1 => control::client::stop_publication(&mut client).await,
            Some("status") if args.len() == 1 => control::client::status(&mut client).await,
            Some("terminal") if args.len() == 8 => {
                let cols = args[6].parse().map_err(|_| PluginCommandError::failed("invalid columns"))?;
                let rows = args[7].parse().map_err(|_| PluginCommandError::failed("invalid rows"))?;
                control::client::terminal(&mut client, args[1].clone(), args[2].clone(), args[3].clone(), args[4].clone(), args[5].clone(), cols, rows).await
            },
            Some("source") if args.len() == 2 => control::client::source_publication(&mut client, args[1].clone()).await,
            _ => return Err(PluginCommandError::failed("usage: broadcast start ENDPOINT CHANNEL CREDENTIAL_FILE SOURCE_UUID | pause | resume | stop | status | source SOURCE_UUID | terminal SOURCE_UUID SESSION_UUID ABSOLUTE_EXECUTABLE SHA256 VERSION COLS ROWS")),
        };
        let status = result.map_err(|_| PluginCommandError::failed("broadcast operation rejected"))?;
        if context.invocation_source.is_cli() { println!("{}", serde_json::to_string(&status).map_err(|_| PluginCommandError::failed("broadcast status unavailable"))?); }
        Ok(bmux_plugin_sdk::EXIT_OK)
    })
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
