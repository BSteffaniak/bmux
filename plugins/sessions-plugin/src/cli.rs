use super::{NativeCommandContext, PluginCommandError, sessions_commands, sessions_state};
use bmux_plugin_sdk::author::Call;

// These shell commands emit tables/status lines; an attach keybinding must
// never write them into a terminal currently owned by the attach renderer.
fn require_cli(ctx: &NativeCommandContext) -> Result<(), PluginCommandError> {
    if ctx.invocation_source.is_cli() {
        Ok(())
    } else {
        Err(PluginCommandError::failed(
            "command requires a standalone CLI invocation",
        ))
    }
}

pub async fn new(
    cx: &Call,
    ctx: &NativeCommandContext,
    name: Option<String>,
) -> Result<i32, PluginCommandError> {
    require_cli(ctx)?;
    let host = cx.require_host("sessions-commands/new-session")?.clone();
    let result = sessions_commands::v1::Client::remote(host)
        .new_session(name)
        .await
        .map_err(|error| {
            PluginCommandError::failed(format!(
                "sessions-commands new-session dispatch failed: {error}"
            ))
        })?;
    match result {
        Ok(ack) => {
            switchy_process::println!("created session: {}", ack.id);
            Ok(0)
        }
        Err(err) => {
            switchy_process::eprintln!("failed to create session: {err:?}");
            Ok(1)
        }
    }
}

pub async fn list(cx: &Call, ctx: &NativeCommandContext) -> Result<i32, PluginCommandError> {
    require_cli(ctx)?;
    let as_json = ctx.arguments.iter().any(|arg| arg == "--json");
    let host = cx.require_host("sessions-state/list-sessions")?.clone();
    let sessions = sessions_state::v1::Client::remote(host)
        .list_sessions()
        .await
        .map_err(|error| {
            PluginCommandError::failed(format!(
                "sessions-state list-sessions dispatch failed: {error}"
            ))
        })?;
    if as_json {
        switchy_process::println!(
            "{}",
            serde_json::to_string_pretty(&sessions).map_err(|error| PluginCommandError::failed(
                format!("failed to encode sessions json: {error}")
            ))?
        );
        return Ok(0);
    }

    if sessions.is_empty() {
        switchy_process::println!("no sessions");
        return Ok(0);
    }

    switchy_process::println!("ID                                   NAME            CLIENTS");
    for session in sessions {
        let name = session.name.unwrap_or_else(|| "-".to_string());
        switchy_process::println!("{:<36} {:<15} {}", session.id, name, session.client_count);
    }

    Ok(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn grouped_create_preserves_positional_name_without_changing_flag_create() {
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        let grouped = manifest
            .commands
            .iter()
            .find(|c| c.name == "session-new")
            .unwrap();
        assert_eq!(grouped.path, ["session", "new"]);
        assert_eq!(grouped.arguments.len(), 1);
        assert_eq!(grouped.arguments[0].position, Some(0));
        assert!(!grouped.arguments[0].required);
        let root = manifest
            .commands
            .iter()
            .find(|c| c.name == "new-session")
            .unwrap();
        assert!(
            root.arguments
                .iter()
                .any(|a| a.long.as_deref() == Some("name") && a.short == Some('n'))
        );
    }
}
