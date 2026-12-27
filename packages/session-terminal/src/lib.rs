//! The standalone terminal a CLI invocation offers its sessions commands.
//!
//! A server-side instance has no process terminal or offline storage
//! authority. The invoking CLI offers its terminal ([`TerminalClient`]) as
//! the host port [`SESSION_TERMINAL_SERVICE`] ([`binder`]), in either
//! packaging mode: in process the plugin runs a command on the client
//! itself; inside a dynamic library it asks the host to run it there.
//!
//! The CLI composes this crate whether or not it bundles the sessions
//! plugin, so a dynamic sessions plugin's terminal commands work with any
//! CLI build.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

mod kill;

use bmux_client::{BmuxClient, ClientError};
use bmux_plugin::host_ports::{self, Route};
use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};
use bmux_plugin_sdk::{
    NativeCommandContext, NativeCommandInvocationSource, PluginCommandError, author,
};
use std::sync::Arc;
use switchy_uuid::Uuid;

/// The activation service a dynamic sessions plugin reaches its invoking
/// CLI's terminal through.
pub const SESSION_TERMINAL_SERVICE: &str = "bmux.sessions.terminal";

type CommandFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = bmux_error::Result<u8>> + Send + 'a>>;

type Attach = dyn Fn(Option<&str>, Option<&str>, bool) -> bmux_error::Result<u8> + Send + Sync;
type Detach = dyn Fn(DetachRequest) -> bmux_error::Result<u8> + Send + Sync;

/// What `detach` was asked to do.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DetachRequest {
    /// The client to act on, instead of the one the server finds.
    pub client: Option<Uuid>,
    /// Detach the other clients, and not this one.
    pub others: bool,
}

#[derive(Clone)]
pub struct TerminalClient {
    /// Poll standalone I/O on the runtime owning the selected transport.
    pub drive: for<'a> fn(CommandFuture<'a>) -> bmux_error::Result<u8>,
    pub connect_if_running:
        Arc<dyn Fn(&'static str) -> bmux_error::Result<Option<BmuxClient>> + Send + Sync>,
    pub attach: Arc<Attach>,
    pub detach: Arc<Detach>,
    pub map_error: fn(ClientError) -> bmux_error::Error,
}

/// Offer `client` as the session terminal port to every activation this
/// binder is bound to.
#[must_use]
pub fn binder(client: TerminalClient) -> Arc<bmux_plugin::ActivationBinder> {
    Arc::new(move |_scope, capabilities| {
        host_ports::offer(
            capabilities,
            SESSION_TERMINAL_SERVICE,
            client.clone(),
            Arc::new(HostTerminal(client.clone())),
        )
        .map_err(|error| bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: error.message,
        })
    })
}

/// This activation's route to its invoking CLI's terminal, if it offered one.
#[must_use]
pub fn take(
    capabilities: &bmux_plugin_sdk::definition::ActivationCapabilities,
) -> Option<Route<TerminalClient>> {
    host_ports::take::<TerminalClient>(capabilities, SESSION_TERMINAL_SERVICE)
}

/// Run one standalone terminal command through `terminal`, on the host's
/// blocking pool: its body drives terminal I/O synchronously.
///
/// # Errors
/// The invocation is not a local process's own, the host offered no
/// terminal, or the command failed.
pub async fn run(
    terminal: Option<Route<TerminalClient>>,
    name: &'static str,
    ctx: NativeCommandContext,
) -> author::Result<i32> {
    if ctx.invocation_source != NativeCommandInvocationSource::LocalProcess
        || ctx.caller_client_id.is_some()
    {
        return Err(unavailable());
    }
    match terminal.ok_or_else(unavailable)? {
        Route::Local(client) => {
            author::blocking(name, move || {
                run_terminal_command(&client, &ctx.command, &ctx.arguments)
            })
            .await?
        }
        Route::Remote { scope } => run_remote(scope, &ctx.command, &ctx.arguments).await,
    }
}

fn unavailable() -> PluginCommandError {
    PluginCommandError::unavailable("session command requires a standalone terminal client")
}

/// Ask the host to run the command on its terminal; its exit code (or
/// failure) is the call's outcome.
async fn run_remote(scope: u64, command: &str, arguments: &[String]) -> author::Result<i32> {
    use bmux_plugin_runtime::rt::services::{StreamItem, open_scope_service};
    let request = bmux_plugin_sdk::encode_service_message(&(command, arguments))
        .map_err(|error| author::Error::failed(error.to_string()))?;
    let mut call =
        open_scope_service(scope, SESSION_TERMINAL_SERVICE, &request, 1).ok_or_else(unavailable)?;
    if call.refused().is_some() {
        return Err(unavailable());
    }
    match call.next().await {
        Ok(StreamItem::Terminal(outcome)) => {
            bmux_plugin_sdk::decode_service_message::<Result<i32, String>>(&outcome)
                .map_err(|error| author::Error::failed(error.to_string()))?
                .map_err(author::Error::failed)
        }
        Ok(StreamItem::Event(_)) | Err(_) => Err(author::Error::failed(
            "the session terminal host ended the call without an outcome",
        )),
    }
}

/// The host side of [`SESSION_TERMINAL_SERVICE`]: runs a dynamic plugin's
/// command on the invoking CLI's terminal.
struct HostTerminal(TerminalClient);

impl ScopeServices for HostTerminal {
    fn provides(&self, name: &str) -> bool {
        name == SESSION_TERMINAL_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, _events: StreamEvents) -> Option<ServiceOutcome> {
        if name != SESSION_TERMINAL_SERVICE {
            return None;
        }
        let client = self.0.clone();
        Some(Box::pin(async move {
            let outcome =
                match bmux_plugin_sdk::decode_service_message::<(String, Vec<String>)>(&request) {
                    Ok((command, arguments)) => author::blocking("session-terminal", move || {
                        run_terminal_command(&client, &command, &arguments)
                    })
                    .await
                    .map_err(|error| error.message)
                    .and_then(|result| result.map_err(|error| error.message)),
                    Err(error) => Err(error.to_string()),
                };
            bmux_plugin_sdk::encode_service_message(&outcome).unwrap_or_default()
        }))
    }
}

fn detach_request(args: &[String]) -> Result<DetachRequest, PluginCommandError> {
    let mut request = DetachRequest::default();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--others" => request.others = true,
            "--client" => {
                let id = args.next().unwrap_or_default();
                let id = Uuid::parse_str(id).map_err(|_| {
                    PluginCommandError::invalid_arguments(format!(
                        "--client must be a UUID, got '{id}'"
                    ))
                })?;
                request.client = Some(id);
            }
            _ => {
                return Err(PluginCommandError::invalid_arguments(format!(
                    "unexpected argument '{arg}'"
                )));
            }
        }
    }
    Ok(request)
}

/// Run one standalone terminal command (synchronous: it drives terminal I/O).
fn run_terminal_command(
    client: &TerminalClient,
    command: &str,
    args: &[String],
) -> Result<i32, PluginCommandError> {
    let result = match command {
        "session-attach" => {
            let mut target = None;
            let mut follow = None;
            let mut global = false;
            let mut iter = args.iter().map(String::as_str);
            while let Some(arg) = iter.next() {
                match arg {
                    "--follow" => {
                        follow = Some(iter.next().ok_or_else(|| {
                            PluginCommandError::invalid_arguments("--follow requires a client UUID")
                        })?);
                    }
                    "--global" => global = true,
                    _ if target.is_none() => target = Some(arg),
                    _ => {
                        return Err(PluginCommandError::invalid_arguments(
                            "unexpected attach argument",
                        ));
                    }
                }
            }
            if global && follow.is_none() {
                return Err(PluginCommandError::invalid_arguments(
                    "--global requires --follow",
                ));
            }
            (client.attach)(target, follow, global)
        }
        "detach" => (client.detach)(detach_request(args)?),
        "kill-session" | "kill-all-sessions" => {
            let force = args.iter().any(|s| s == "--force-local");
            (client.drive)(Box::pin(async {
                if command == "kill-all-sessions" {
                    kill::run_session_kill_all(force, client).await
                } else {
                    let target = args
                        .iter()
                        .find(|s| s.as_str() != "--force-local")
                        .ok_or_else(|| bmux_error::err!("missing session target"))?;
                    kill::run_session_kill(target, force, client).await
                }
            }))
        }
        other => return Err(PluginCommandError::unknown_command(other)),
    };
    result
        .map(i32::from)
        .map_err(|error| PluginCommandError::failed(format!("{error:#}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detach_takes_a_client_and_others() {
        let parse = |args: &[&str]| {
            detach_request(&args.iter().map(ToString::to_string).collect::<Vec<_>>())
        };
        let id = Uuid::from_u128(7);
        assert_eq!(parse(&[]).unwrap(), DetachRequest::default());
        assert_eq!(
            parse(&["--others", "--client", &id.to_string()]).unwrap(),
            DetachRequest {
                client: Some(id),
                others: true,
            }
        );
        // Never "no client given".
        for refused in [&["--client"][..], &["--client", "me"], &["--other"]] {
            parse(refused).unwrap_err();
        }
    }
}
