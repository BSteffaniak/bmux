use bmux_cli::attach;
use bmux_client::BmuxClient;
use bmux_error::{Context, Result};
use bmux_sandbox_harness::SandboxHarness;
use switchy_uuid::Uuid;

/// Typed dispatch for `sessions-commands:new-session`. `BmuxClient`
/// no longer exposes a `new_session` convenience method; callers route
/// through the typed sessions-plugin API.
async fn typed_new_session(client: &mut BmuxClient, name: Option<String>) -> Result<Uuid> {
    #[derive(serde::Serialize)]
    struct Args {
        name: Option<String>,
    }
    let payload =
        bmux_codec::to_positional_vec(&Args { name }).context("encoding new-session args")?;
    let bytes = client
        .invoke_service_raw(
            "bmux.sessions.write",
            bmux_ipc::InvokeServiceKind::Command,
            "sessions-commands",
            "new-session",
            payload,
        )
        .await
        .context("new-session invoke failed")?;
    let outcome: std::result::Result<
        bmux_sessions_plugin_api::sessions_commands::SessionAck,
        bmux_sessions_plugin_api::sessions_commands::NewSessionError,
    > = bmux_codec::from_positional_bytes(&bytes).context("decoding new-session response")?;
    outcome
        .map(|ack| ack.id)
        .map_err(|err| bmux_error::err!("new-session failed: {err:?}"))
}

#[switchy_async::main]
async fn main() -> Result<()> {
    let sandbox = SandboxHarness::start()
        .await
        .context("failed to start sandbox harness")?;

    let run_result = run_showcase(&sandbox).await;
    let shutdown_result = sandbox
        .shutdown(false)
        .await
        .context("failed shutting down sandbox harness");

    run_result?;
    shutdown_result
}

async fn run_showcase(sandbox: &SandboxHarness) -> Result<()> {
    let mut attach_client = sandbox
        .connect("bmux-plugin-prompt-showcase")
        .await
        .context("failed connecting to sandbox")?;
    let session_id = typed_new_session(
        &mut attach_client,
        Some("plugin-prompt-showcase".to_string()),
    )
    .await
    .context("failed creating plugin prompt showcase session")?;

    let target = session_id.to_string();

    println!("bmux plugin prompt showcase");
    println!("sandbox root: {}", sandbox.root_dir().display());
    println!("session id: {session_id}");
    println!("prompts are requested from examples/native-plugin");
    println!("detach when done with: Ctrl+b then d");
    println!();

    // This program's own frontend: the attachment below serves its prompt
    // port, through which the plugin's sequence asks.
    let ((prompts, _actions), frontend) =
        attach::EmbedderFrontend::new().context("failed creating the showcase frontend")?;
    let prompt_task = switchy_async::task::spawn(async move {
        bmux_example_native_plugin::run_prompt_showcase_sequence(&prompts).await
    });

    let attach_outcome =
        attach::run_with_client_and_frontend(attach_client, Some(&target), None, false, frontend)
            .await
            .context("attach runtime failed")?;

    let prompt_result = prompt_task
        .await
        .context("plugin prompt sequence task join failed")?;

    println!();
    println!("attach exit reason: {}", attach_outcome.exit_reason.label());

    match prompt_result {
        Ok(lines) => {
            println!("plugin prompt results:");
            for line in lines {
                println!("- {line}");
            }
        }
        Err(error) => {
            println!("plugin prompt sequence ended early: {error}");
        }
    }

    Ok(())
}
