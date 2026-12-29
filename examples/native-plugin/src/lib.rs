#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/native-plugin.bpdl",
        manifest: true,
        imports: {
            permissions: {
                schema: ::bmux_permissions_plugin_api::export_schema,
                crate_path: ::bmux_permissions_plugin_api,
            },
            tabs: {
                schema: ::bmux_tabs_plugin_api::export_schema,
                crate_path: ::bmux_tabs_plugin_api,
            },
            tabbar: {
                schema: ::bmux_tab_bar_plugin_api::export_schema,
                crate_path: ::bmux_tab_bar_plugin_api,
            },
        },
    }
}

use bmux_cli_output::{Table, TableColumn, write_table};
use bmux_permissions_plugin_api::permissions_commands::CommandAck as PermissionCommandAck;
use bmux_permissions_plugin_api::permissions_commands::client::{
    GrantRequest as GrantPermissionRequest, RevokeRequest as RevokePermissionRequest,
};
use bmux_permissions_plugin_api::permissions_state::client::ListPermissionsRequest;
use bmux_permissions_plugin_api::permissions_state::{self, PermissionEntry as PermissionSummary};
use bmux_permissions_plugin_api::{capabilities, permissions_commands};
use bmux_plugin::ServiceCaller;
use bmux_plugin::activation_ports::ActivationPorts;
use bmux_plugin::prompt::{
    PromptOption, PromptPort, PromptRequest, PromptResponse, PromptSubmitError, PromptValue,
};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::{
    EXIT_ERROR, EXIT_OK, EXIT_USAGE, NativeCommandContext, PluginCommandError, PluginEvent,
    ServiceKind,
};
use bmux_tab_bar_plugin_api::question_answers;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

mod tab_bar;

#[derive(Default)]
pub struct ExamplePlugin {
    /// Background work started by the current activation, if any.
    background: Mutex<Option<tab_bar::BackgroundStatus>>,
    /// The prompt and action ports of an attachment's kept instance, which
    /// runs `prompt-showcase`.
    frontend: ActivationPorts,
}

/// Run one synchronous command body on the host's blocking pool. These
/// commands still make blocking host calls through their context.
async fn run_sync(
    name: &'static str,
    context: NativeCommandContext,
    body: fn(&NativeCommandContext) -> i32,
) -> author::Result<i32> {
    author::blocking(name, move || body(&context)).await
}

macro_rules! sync_command {
    ($name:ident, $body:expr) => {
        async fn $name(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
            run_sync(stringify!($name), context, $body).await
        }
    };
}

// The generated handler trait has one method per command the manifest
// declares; a missing handler does not compile. These commands are BPDL
// `cli-command`s (raw argv), so each takes the raw context and returns an
// exit code.
impl declaration::Commands for ExamplePlugin {
    sync_command!(permissions_list, run_permissions_list);
    sync_command!(permissions_grant, run_permissions_grant);
    sync_command!(permissions_revoke, run_permissions_revoke);
    sync_command!(tabs_list, run_windows_list);
    sync_command!(windows_new, run_windows_new);
    sync_command!(settings_show, run_settings_show);
    sync_command!(storage_put, run_storage_put);
    sync_command!(storage_get, run_storage_get);

    /// The prompts outlive the command: they run on a task of this kept
    /// instance's activation, through the attachment's prompt port.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn prompt_showcase(
        &self,
        _cx: &Call,
        _context: NativeCommandContext,
    ) -> author::Result<i32> {
        Ok(self.run_prompt_showcase_command())
    }
    sync_command!(status_list, tab_bar::run_status_list);
    sync_command!(notify, tab_bar::run_notify);

    async fn ask(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        Ok(tab_bar::ask(cx, &context).await)
    }

    /// Status changes report a short status line with the command outcome.
    async fn status_set(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        Ok(tab_bar::status_set(cx, &context).await)
    }

    async fn status_clear(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        Ok(tab_bar::status_clear(cx, &context).await)
    }

    // Command and event handlers are `async fn(&self, ...)` by signature;
    // this one has nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn hello(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        if context.arguments.is_empty() {
            println!("example.native: hello from bmux plugin");
        } else {
            println!("example.native: hello {}", context.arguments.join(" "));
        }
        Ok(EXIT_OK)
    }
}

impl ExamplePlugin {
    // Event handlers are `async fn(&self, ...)` by signature; this one has
    // nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn observe(&self, event: PluginEvent) -> author::Result<()> {
        println!("example.native: observed event {}", event.kind);
        Ok(())
    }
}

// Commands here are BPDL `cli-command`s (raw argv); the generated
// `declaration::Commands` trait still makes their handlers typed and
// exhaustive. BPDL `command`s would take typed arguments instead.
impl Plugin for ExamplePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.commands::<dyn declaration::Commands>()
            .subscribe::<question_answers::v1::Client>()
            .on_event(Self::observe);
    }

    // Lifecycle diagnostics go to stderr: a command-local activation runs
    // in the issuing CLI process, whose stdout is the command's output.
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        eprintln!("example.native: activated {}", cx.plugin_id());
        // An attachment's kept instance is handed the attachment's prompt and
        // action ports; it only runs `prompt-showcase`.
        if self.frontend.activate(cx.lifecycle()).is_ok() {
            return Ok(());
        }
        // Hand the activation's own host services to background work
        // explicitly. They mint a fresh invocation per call and fail closed
        // once deactivation begins; nothing is ambient.
        let native = cx.native().clone();
        let services = native.host_service_port.clone();
        let background = author::blocking("start-background-status", move || {
            tab_bar::start_background_status(&native, services)
        })
        .await?;
        // The host may have no event bus; then nothing answers.
        if let Ok(answers) = cx
            .events::<question_answers::v1::Client>()?
            .subscribe_question_answer()
            .await
        {
            cx.spawn("answers", tab_bar::show_answers(cx.host()?, answers))?;
        }
        *self
            .background
            .lock()
            .map_err(|_| PluginCommandError::failed("state poisoned"))? = background;
        Ok(())
    }

    async fn deactivate(&self, cx: &mut Deactivation) -> author::Result<()> {
        let kept = self.frontend.ports().is_ok();
        // The host aborted this activation's prompt tasks before this hook.
        self.frontend.close(cx.lifecycle())?;
        self.frontend.drained(cx.lifecycle())?;
        if kept {
            eprintln!("example.native: deactivated {}", cx.plugin_id());
            return Ok(());
        }
        let background = self
            .background
            .lock()
            .map_err(|_| PluginCommandError::failed("state poisoned"))?
            .take();
        author::blocking("stop-background-status", move || {
            tab_bar::stop_background_status(background);
        })
        .await?;
        eprintln!("example.native: deactivated {}", cx.plugin_id());
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(ExamplePlugin);

fn run_permissions_list(context: &NativeCommandContext) -> i32 {
    let Some(session) = context.arguments.first() else {
        eprintln!("example.native permissions-list requires a session name or UUID");
        return EXIT_USAGE;
    };

    let response = match context.call_service::<ListPermissionsRequest, ListPermissionsResponse>(
        capabilities::PERMISSIONS_READ.as_str(),
        ServiceKind::Query,
        permissions_state::INTERFACE_ID.as_str(),
        permissions_state::OP_LIST_PERMISSIONS.as_str(),
        &ListPermissionsRequest {
            session: session.clone(),
        },
    ) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("example.native: failed listing permissions through service: {error}");
            return EXIT_ERROR;
        }
    };

    if response.is_empty() {
        println!("example.native: no explicit role assignments");
    } else {
        println!("example.native permissions:");
        let mut table = Table::new(vec![
            TableColumn::new("CLIENT_ID").min_width(36),
            TableColumn::new("ROLE"),
        ]);
        for permission in response {
            table.push_row(vec![permission.client_id, permission.role]);
        }
        if let Err(error) = write_stdout_table(&table) {
            eprintln!("example.native: failed rendering permissions table: {error}");
            return EXIT_ERROR;
        }
    }

    EXIT_OK
}

fn run_permissions_grant(context: &NativeCommandContext) -> i32 {
    let Some(session) = context.arguments.first() else {
        eprintln!("example.native permissions-grant requires a session name or UUID");
        return EXIT_USAGE;
    };

    let mut client_id = None;
    let mut role = None;
    let mut args = context.arguments.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--client" | "-c" => client_id = args.next().cloned(),
            "--role" | "-r" => role = args.next().cloned(),
            other => {
                eprintln!("example.native permissions-grant does not accept argument '{other}'");
                return EXIT_USAGE;
            }
        }
    }

    let Some(client_id) = client_id else {
        eprintln!("example.native permissions-grant requires --client <uuid>");
        return EXIT_USAGE;
    };
    let Ok(client_id) = switchy_uuid::Uuid::parse_str(&client_id) else {
        eprintln!("example.native permissions-grant received invalid client id");
        return EXIT_USAGE;
    };
    let Some(role) = role else {
        eprintln!("example.native permissions-grant requires --role <role>");
        return EXIT_USAGE;
    };
    let Some(role) = parse_role(&role) else {
        eprintln!("example.native permissions-grant received invalid role '{role}'");
        return EXIT_USAGE;
    };

    let _response = match context.call_service::<GrantPermissionRequest, PermissionCommandAck>(
        capabilities::PERMISSIONS_WRITE.as_str(),
        ServiceKind::Command,
        permissions_commands::INTERFACE_ID.as_str(),
        permissions_commands::OP_GRANT.as_str(),
        &GrantPermissionRequest {
            session: session.clone(),
            client_id: client_id.to_string(),
            role: session_role_name(role).to_string(),
        },
    ) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("example.native: failed granting role through service: {error}");
            return EXIT_ERROR;
        }
    };

    println!(
        "granted role {} to client {}",
        session_role_name(role),
        client_id
    );
    EXIT_OK
}

fn run_permissions_revoke(context: &NativeCommandContext) -> i32 {
    let Some(session) = context.arguments.first() else {
        eprintln!("example.native permissions-revoke requires a session name or UUID");
        return EXIT_USAGE;
    };

    let mut client_id = None;
    let mut args = context.arguments.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--client" | "-c" => client_id = args.next().cloned(),
            other => {
                eprintln!("example.native permissions-revoke does not accept argument '{other}'");
                return EXIT_USAGE;
            }
        }
    }

    let Some(client_id) = client_id else {
        eprintln!("example.native permissions-revoke requires --client <uuid>");
        return EXIT_USAGE;
    };
    let Ok(client_id) = switchy_uuid::Uuid::parse_str(&client_id) else {
        eprintln!("example.native permissions-revoke received invalid client id");
        return EXIT_USAGE;
    };

    let _response = match context.call_service::<RevokePermissionRequest, PermissionCommandAck>(
        capabilities::PERMISSIONS_WRITE.as_str(),
        ServiceKind::Command,
        permissions_commands::INTERFACE_ID.as_str(),
        permissions_commands::OP_REVOKE.as_str(),
        &RevokePermissionRequest {
            session: session.clone(),
            client_id: client_id.to_string(),
        },
    ) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("example.native: failed revoking role through service: {error}");
            return EXIT_ERROR;
        }
    };

    println!("revoked explicit role for client {client_id}");
    EXIT_OK
}

fn run_windows_list(context: &NativeCommandContext) -> i32 {
    let Some(session) = context.arguments.first() else {
        eprintln!("example.native tabs-list requires a session name or UUID");
        return EXIT_USAGE;
    };

    let windows = match context.call_service::<ListWindowsRequest, Vec<TabEntry>>(
        "bmux.tabs.read",
        ServiceKind::Query,
        "tabs-state",
        "list-tabs",
        &ListWindowsRequest {
            session: Some(session.clone()),
        },
    ) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("example.native: failed listing windows through service: {error}");
            return EXIT_ERROR;
        }
    };

    if windows.is_empty() {
        println!("example.native: no windows");
    } else {
        println!("example.native windows:");
        let mut table = Table::new(vec![
            TableColumn::new("ID").min_width(36),
            TableColumn::new("WINDOW"),
            TableColumn::new("ACTIVE"),
        ]);
        for window in windows {
            table.push_row(vec![
                window.id,
                window.name,
                if window.active {
                    "yes".to_string()
                } else {
                    "no".to_string()
                },
            ]);
        }
        if let Err(error) = write_stdout_table(&table) {
            eprintln!("example.native: failed rendering windows table: {error}");
            return EXIT_ERROR;
        }
    }

    EXIT_OK
}

fn run_windows_new(context: &NativeCommandContext) -> i32 {
    let mut args = context.arguments.iter();
    let Some(session) = args.next() else {
        eprintln!("example.native windows-new requires a session name or UUID");
        return EXIT_USAGE;
    };
    let mut name = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--name" | "-n" => name = args.next().cloned(),
            other => {
                eprintln!("example.native windows-new does not accept argument '{other}'");
                return EXIT_USAGE;
            }
        }
    }

    let _ = session; // No longer scoped per-session in the typed command.
    let ack = match context.call_service::<NewWindowRequest, TabAck>(
        "bmux.tabs.write",
        ServiceKind::Command,
        "tabs-commands",
        "new-tab",
        &NewWindowRequest { name },
    ) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("example.native: failed creating window through service: {error}");
            return EXIT_ERROR;
        }
    };

    println!(
        "created window: ok={} id={}",
        ack.ok,
        ack.id.as_deref().unwrap_or("(none)"),
    );
    EXIT_OK
}

fn run_settings_show(context: &NativeCommandContext) -> i32 {
    let response = match context.call_service::<PluginSettingsRequest, PluginSettingsResponse>(
        "bmux.config.read",
        ServiceKind::Query,
        "config-query/v1",
        "plugin_settings",
        &PluginSettingsRequest {
            plugin_id: context.plugin_id.clone(),
        },
    ) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("example.native: failed reading settings through service: {error}");
            return EXIT_ERROR;
        }
    };

    if response.settings.is_empty() {
        println!("example.native: no configured settings");
        return 0;
    }

    println!("example.native settings:");
    let mut table = Table::new(vec![TableColumn::new("SETTING")]);
    for (key, value) in response.settings {
        table.push_row(vec![format!("{key} = {value}")]);
    }
    if let Err(error) = write_stdout_table(&table) {
        eprintln!("example.native: failed rendering settings table: {error}");
        return EXIT_ERROR;
    }
    EXIT_OK
}

fn run_storage_put(context: &NativeCommandContext) -> i32 {
    let Some(key) = context.arguments.first() else {
        eprintln!("example.native storage-put requires a key");
        return EXIT_USAGE;
    };
    if context.arguments.len() < 2 {
        eprintln!("example.native storage-put requires a value");
        return EXIT_USAGE;
    }
    let value = context.arguments[1..].join(" ").into_bytes();

    let result = context.call_service::<StorageSetRequest, ()>(
        "bmux.storage",
        ServiceKind::Command,
        "storage-command/v1",
        "set",
        &StorageSetRequest {
            key: key.clone(),
            value,
        },
    );
    if let Err(error) = result {
        eprintln!("example.native: failed writing storage through service: {error}");
        return EXIT_ERROR;
    }

    println!("stored key: {key}");
    EXIT_OK
}

fn run_storage_get(context: &NativeCommandContext) -> i32 {
    let Some(key) = context.arguments.first() else {
        eprintln!("example.native storage-get requires a key");
        return EXIT_USAGE;
    };
    let response = match context.call_service::<StorageGetRequest, StorageGetResponse>(
        "bmux.storage",
        ServiceKind::Query,
        "storage-query/v1",
        "get",
        &StorageGetRequest { key: key.clone() },
    ) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("example.native: failed reading storage through service: {error}");
            return EXIT_ERROR;
        }
    };

    match response.value {
        Some(value) => {
            let text = String::from_utf8_lossy(&value);
            println!("{key} = {text}");
        }
        None => println!("{key} is not set"),
    }
    EXIT_OK
}

impl ExamplePlugin {
    fn run_prompt_showcase_command(&self) -> i32 {
        if !bmux_plugin_sdk::rt::runtime_available() {
            eprintln!("example.native: prompt showcase needs the host runtime");
            return EXIT_ERROR;
        }
        let (prompts, _actions) = match self.frontend.ports() {
            Ok(ports) => ports,
            Err(error) => {
                eprintln!(
                    "example.native: prompt showcase needs an attachment's prompt host: {}",
                    error.message
                );
                return EXIT_ERROR;
            }
        };
        // Runs on the host's runtime through plug-rt, owned by this kept
        // activation; plugins never build a runtime of their own.
        drop(bmux_plugin_sdk::rt::spawn_named(
            "example.native.prompt-showcase",
            async move {
                print_prompt_showcase_result(run_prompt_showcase_sequence(&prompts).await);
            },
        ));
        println!("example.native: prompt showcase task started");
        EXIT_OK
    }
}

/// Run the plugin-provided prompt showcase sequence through `prompts`.
///
/// # Errors
/// Returns an error string when the attach prompt host disconnects, closes,
/// or refuses a prompt.
pub async fn run_prompt_showcase_sequence(
    prompts: &PromptPort,
) -> std::result::Result<Vec<String>, String> {
    let mut lines = Vec::new();

    let confirm = request_prompt(prompts, || {
        PromptRequest::confirm("Plugin Prompt Showcase")
            .message("These prompts are requested from example.native plugin code.")
            .submit_label("Continue")
            .cancel_label("Stop")
            .confirm_default(true)
            .confirm_labels("Continue", "Stop")
    })
    .await?;
    lines.push(format_prompt_result_line("confirm", &confirm));

    if !prompt_response_is_confirmed(&confirm) {
        lines.push("showcase cancelled before running remaining prompt types".to_string());
        return Ok(lines);
    }

    let text_input = request_prompt(prompts, || {
        PromptRequest::text_input("Plugin Label")
            .message("Enter a short label for this plugin-driven prompt run.")
            .input_placeholder("plugin-demo")
            .input_required(true)
            .submit_label("Save")
            .cancel_label("Skip")
    })
    .await?;
    lines.push(format_prompt_result_line("text_input", &text_input));

    let single_select = request_prompt(prompts, || {
        PromptRequest::single_select(
            "Plugin Theme",
            vec![
                PromptOption::new("classic", "Classic"),
                PromptOption::new("compact", "Compact"),
                PromptOption::new("focus", "Focus"),
            ],
        )
        .message("Pick a display mode for this plugin demo.")
        .single_default_index(0)
        .submit_label("Select")
        .cancel_label("Skip")
    })
    .await?;
    lines.push(format_prompt_result_line("single_select", &single_select));

    let multi_toggle = request_prompt(prompts, || {
        PromptRequest::multi_toggle(
            "Plugin Flags",
            vec![
                PromptOption::new("clipboard", "Clipboard sync"),
                PromptOption::new("activity", "Activity hints"),
                PromptOption::new("notifications", "Notifications"),
                PromptOption::new("autofocus", "Auto focus new panes"),
            ],
        )
        .message("Toggle one or more plugin-managed flags.")
        .multi_defaults(vec![0, 1])
        .multi_min_selected(1)
        .submit_label("Apply")
        .cancel_label("Skip")
    })
    .await?;
    lines.push(format_prompt_result_line("multi_toggle", &multi_toggle));

    let done = request_prompt(prompts, || {
        PromptRequest::confirm("Plugin Showcase Complete")
            .message("Plugin-provided prompts are complete. Press Ctrl+b then d to detach.")
            .submit_label("Done")
            .cancel_label("Repeat")
            .confirm_default(true)
            .confirm_labels("Done", "Repeat")
    })
    .await?;
    lines.push(format_prompt_result_line("completion", &done));

    Ok(lines)
}

async fn request_prompt<F>(
    prompts: &PromptPort,
    build: F,
) -> std::result::Result<PromptResponse, String>
where
    F: Fn() -> PromptRequest,
{
    prompts.request(build()).await.map_err(|error| match error {
        PromptSubmitError::HostUnavailable => "prompt host unavailable".to_string(),
        PromptSubmitError::HostDisconnected => {
            "prompt host disconnected while running plugin showcase".to_string()
        }
        PromptSubmitError::Full => "prompt host queue is full".to_string(),
        PromptSubmitError::TooLarge => "prompt request exceeds host limits".to_string(),
        PromptSubmitError::OwnerClosed => "prompt owner has closed".to_string(),
    })
}

const fn prompt_response_is_confirmed(response: &PromptResponse) -> bool {
    matches!(
        response,
        PromptResponse::Submitted(PromptValue::Confirm(true))
    )
}

fn format_prompt_result_line(label: &str, response: &PromptResponse) -> String {
    let value = match response {
        PromptResponse::Submitted(PromptValue::Confirm(value)) => format!("confirm={value}"),
        PromptResponse::Submitted(PromptValue::Text(value)) => format!("text={value}"),
        PromptResponse::Submitted(PromptValue::Single(value)) => format!("single={value}"),
        PromptResponse::Submitted(PromptValue::Multi(values)) => {
            format!("multi={}", values.join(", "))
        }
        PromptResponse::Submitted(PromptValue::Form(values)) => format!("form={}", values.len()),
        PromptResponse::Cancelled => "cancelled".to_string(),
        PromptResponse::RejectedBusy => "rejected_busy".to_string(),
    };
    format!("{label}: {value}")
}

fn print_prompt_showcase_result(result: std::result::Result<Vec<String>, String>) {
    match result {
        Ok(lines) => {
            println!("example.native: prompt showcase completed");
            for line in lines {
                println!("example.native: {line}");
            }
        }
        Err(error) => {
            eprintln!("example.native: prompt showcase failed: {error}");
        }
    }
}

fn write_stdout_table(table: &Table) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    write_table(&mut stdout, table)
}

type ListPermissionsResponse = Vec<PermissionSummary>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SessionRole {
    Owner,
    Writer,
    Observer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ListWindowsRequest {
    session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct NewWindowRequest {
    name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TabAck {
    ok: bool,
    #[serde(default)]
    id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TabEntry {
    id: String,
    name: String,
    active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PluginSettingsRequest {
    plugin_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PluginSettingsResponse {
    settings: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StorageSetRequest {
    key: String,
    value: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StorageGetRequest {
    key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StorageGetResponse {
    value: Option<Vec<u8>>,
}

const fn session_role_name(role: SessionRole) -> &'static str {
    match role {
        SessionRole::Owner => "owner",
        SessionRole::Writer => "writer",
        SessionRole::Observer => "observer",
    }
}

fn parse_role(value: &str) -> Option<SessionRole> {
    match value {
        "owner" => Some(SessionRole::Owner),
        "writer" => Some(SessionRole::Writer),
        "observer" => Some(SessionRole::Observer),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn manifest_parses_and_validates() {
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .expect("manifest should parse");
        assert_eq!(manifest.id, "example.native");
        assert_eq!(manifest.commands.len(), 14);
        let declaration = manifest.to_declaration().expect("manifest should validate");
        assert_eq!(declaration.id.as_str(), "example.native");
    }
}
