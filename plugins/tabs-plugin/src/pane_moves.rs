//! Commands that move running panes: to another place in their tab.

use super::{
    Host, command_session, dispatch_client, option_value, positional_value, resolve_session_id,
    session_scope, typed_service_error,
};
use bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneCommandError;
use bmux_pane_runtime_plugin_api::pane_runtime_layout_v1::{
    self as layout, PaneArrangement, PaneSide, PaneStep,
};
use bmux_plugin_sdk::NativeCommandContext;
use switchy_uuid::Uuid;

/// What the pane runtime refused, as its own words where it gives any.
fn refused(command: &str, error: PaneCommandError) -> String {
    match error {
        PaneCommandError::Denied { reason } | PaneCommandError::Failed { reason } => {
            format!("{command}: {reason}")
        }
        PaneCommandError::SessionNotFound => format!("{command}: session not found"),
        PaneCommandError::PaneNotFound => format!("{command}: pane not found"),
    }
}

/// The pane `--pane-id` names, if it was given.
fn pane_argument(arguments: &[String]) -> Result<Option<Uuid>, String> {
    option_value(arguments, "pane-id")
        .map(|value| {
            Uuid::parse_str(&value).map_err(|error| format!("invalid pane id '{value}': {error}"))
        })
        .transpose()
}

fn parse_side(value: &str) -> Result<PaneSide, String> {
    match value {
        "left" => Ok(PaneSide::Left),
        "right" => Ok(PaneSide::Right),
        "up" => Ok(PaneSide::Up),
        "down" => Ok(PaneSide::Down),
        "next" => Ok(PaneSide::Next),
        "prev" | "previous" => Ok(PaneSide::Previous),
        other => Err(format!(
            "unknown direction '{other}' (expected next/prev/left/right/up/down)"
        )),
    }
}

fn parse_step(value: &str) -> Result<PaneStep, String> {
    match value {
        "next" => Ok(PaneStep::Next),
        "prev" | "previous" => Ok(PaneStep::Previous),
        other => Err(format!("unknown direction '{other}' (expected next/prev)")),
    }
}

fn parse_arrangement(value: &str) -> Result<PaneArrangement, String> {
    match value {
        "equal" => Ok(PaneArrangement::Equal),
        "columns" => Ok(PaneArrangement::Columns),
        "rows" => Ok(PaneArrangement::Rows),
        "main-left" => Ok(PaneArrangement::MainLeft),
        "main-top" => Ok(PaneArrangement::MainTop),
        "grid" => Ok(PaneArrangement::Grid),
        "next" => Ok(PaneArrangement::Next),
        "prev" | "previous" => Ok(PaneArrangement::Previous),
        other => Err(format!(
            "unknown layout '{other}' (expected equal/columns/rows/main-left/main-top/grid/next/prev)"
        )),
    }
}

/// Run `swap-pane`, `rotate-panes` or `select-layout`. A pane already at the edge, or panes that
/// already are so, are no failure.
pub async fn arrange_command(
    caller: &impl Host,
    context: &NativeCommandContext,
) -> Result<(), String> {
    let command = context.command.as_str();
    let (_, arguments) = session_scope::split_argument(&context.arguments)?;
    let direction = option_value(&arguments, "direction");
    let session = command_session(caller, context).await?;
    let mut client = dispatch_client(caller);
    let arranged = match command {
        "swap-pane" => {
            let direction = direction.ok_or_else(|| "--direction is required".to_string())?;
            let side = parse_side(&direction)?;
            let pane = pane_argument(&arguments)?;
            let session = resolve_session_id(caller, session.as_ref()).await?;
            layout::client::swap_pane(&mut client, session, pane, side).await
        }
        "rotate-panes" => {
            let step = direction
                .as_deref()
                .map_or(Ok(PaneStep::Next), parse_step)?;
            let session = resolve_session_id(caller, session.as_ref()).await?;
            layout::client::rotate_panes(&mut client, session, step).await
        }
        _ => {
            let layout = positional_value(&arguments)
                .ok_or_else(|| "missing required LAYOUT argument".to_string())?;
            let arrangement = parse_arrangement(&layout)?;
            let session = resolve_session_id(caller, session.as_ref()).await?;
            layout::client::arrange_panes(&mut client, session, arrangement).await
        }
    };
    arranged
        .map_err(|error| typed_service_error("pane-runtime-layout-v1", error))?
        .map_err(|error| refused(command, error))?;
    Ok(())
}
