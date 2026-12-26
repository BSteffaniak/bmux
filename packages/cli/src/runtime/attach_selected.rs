//! Pinned executors for `attach` and `connect` on the selected command path.
//!
//! A plugin reaching these through the core CLI bridge already runs inside an
//! explicitly selected runtime. The executors attach against that runtime's
//! config and paths instead of re-resolving ambient process configuration.

use bmux_client::BmuxClient;
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_error::Result;
use std::time::Duration;

use super::plugin_runtime::RuntimeCommandState;

/// Run a selected `attach` against `state`, reaching the server through
/// `connection_target` (the parsed global `--target`) when one is given.
///
/// # Errors
/// Returns parse-shape, connection, or attachment failures.
pub(super) fn run_selected_with_target(
    state: &RuntimeCommandState,
    command: &bmux_cli_schema::Command,
    connection_target: Option<&str>,
) -> Result<i32> {
    let run = async {
        match command {
            bmux_cli_schema::Command::Attach {
                target,
                follow,
                global,
                observer_socket,
                web,
                web_assets,
                web_only,
                ..
            } => {
                bmux_error::ensure!(
                    observer_socket.is_none() && !*web && !*web_only && web_assets.is_none(),
                    "attach observer and browser mirroring are not available on the selected command path; run `bmux attach` directly"
                );
                Box::pin(run_attach(
                    state,
                    connection_target,
                    target.as_deref(),
                    follow.as_deref(),
                    *global,
                ))
                .await
            }
            _ => bmux_error::bail!("selected attach executor received another command"),
        }
    };
    match switchy_async::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == switchy_async::RuntimeFlavor::MultiThread => {
            switchy_async::task::block_in_place(|| handle.block_on(run)).map(i32::from)
        }
        Ok(_) => {
            bmux_error::bail!("selected attach executor requires a blocking execution context")
        }
        Err(_) => switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(run)
            .map(i32::from),
    }
}

/// Attach to `target` (or follow a client) on the selected runtime.
///
/// Provider-owned targets open without a local server. Every other target
/// attaches through `connection_target`'s transport connector when one is
/// given (a connector-backed attachment resumes after a dropped connection),
/// and otherwise to the selected runtime's local server.
pub(super) async fn run_attach(
    state: &RuntimeCommandState,
    connection_target: Option<&str>,
    target: Option<&str>,
    follow: Option<&str>,
    global: bool,
) -> Result<u8> {
    let (config, paths) = (&state.config, &state.paths);
    let provider = super::attach::provider::resolve(target)?;
    let connection_target = connection_target
        .map(str::trim)
        .filter(|target| !target.is_empty() && *target != "local");
    if let Some(connection_target) = connection_target
        && provider.requires_fallback_client()
    {
        let mut client = crate::connection::connect_raw_with_context(
            "bmux-cli-attach",
            crate::connection::ConnectionContext::new(Some(connection_target)),
        )
        .await?;
        // `connect <host>` without a session attaches the way bare
        // `bmux --target <host>` does: the host's default session.
        let default_session;
        let target = if target.is_none() && follow.is_none() {
            default_session = super::bootstrap::resolve_default_attach_target(&mut client)
                .await?
                .to_string();
            Some(default_session.as_str())
        } else {
            target
        };
        // The target may name this machine's server, whose client carries no
        // connector to reconnect through.
        let reconnect = super::bootstrap::explicit_attach_reconnect(&client);
        return Box::pin(
            super::attach::runtime::run_session_attach_with_client_options(
                client,
                target,
                follow,
                global,
                super::attach::runtime::ClientAttachOptions {
                    config: Some(config.clone()),
                    command_state: Some(state.clone()),
                    reconnect: Some(reconnect),
                    ..super::attach::runtime::ClientAttachOptions::default()
                },
            ),
        )
        .await
        .map(|outcome| outcome.status_code);
    }
    let fallback_client = if provider.requires_fallback_client() {
        Some(connect_local(config, paths, "bmux-cli-attach").await?)
    } else {
        None
    };
    // Reconnects to the same runtime; never starts a server.
    let reconnect = local_attach_reconnect(config.clone(), paths.clone());
    let reopen = provider.reopener(Some(&reconnect));
    let session = provider
        .open(
            None,
            bmux_client::AttachProviderOpenContext {
                fallback_client,
                endpoint_connector: Some(std::sync::Arc::new(
                    crate::connection::CliAttachEndpointConnector,
                )),
                viewport: bmux_terminal::terminal::size().ok(),
            },
        )
        .await?;
    Box::pin(
        super::attach::runtime::run_session_attach_with_provider_session_config(
            session,
            target,
            follow,
            global,
            None,
            Some(config.clone()),
            // Caller-process plugin commands run with this selected runtime
            // (and its owner), carried explicitly into the attachment.
            Some(state.clone()),
            Some(reconnect),
            reopen,
        ),
    )
    .await
    .map(|outcome| outcome.status_code)
}

/// Reconnect an attachment to the selected runtime's local server.
pub(super) fn local_attach_reconnect(
    config: BmuxConfig,
    paths: ConfigPaths,
) -> super::attach::reconnect::AttachReconnect {
    super::attach::reconnect::AttachReconnect::new(move |_| {
        let (config, paths) = (config.clone(), paths.clone());
        async move {
            Ok(connect_local(&config, &paths, "bmux-cli-attach-reconnect")
                .await?
                .into())
        }
    })
}

/// Connect to the selected runtime's local server.
pub(super) async fn connect_local(
    config: &BmuxConfig,
    paths: &ConfigPaths,
    client_name: &'static str,
) -> Result<BmuxClient> {
    BmuxClient::connect_with_paths_and_timeout(
        paths,
        client_name,
        Duration::from_millis(config.general.server_timeout.max(1)),
    )
    .await
    .map_err(super::map_attach_client_error)
}
