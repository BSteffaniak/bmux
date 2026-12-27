//! The commands for floating panes. Without a pane id they mean one that the
//! session shows: the focused one, or else the topmost.

use super::{
    Host, NativeCommandContext, PaneResizeDirection, Selector, command_session, dispatch_client,
    option_value, parse_pane_resize_direction_arg, positional_value, resize_direction_name,
    resolve_session_id, resolve_target_pane_id, selector_by_id, session_scope, typed_service_error,
};
use bmux_pane_runtime_plugin_api::pane_runtime_commands::{FloatingPaneAck, client as commands};
use bmux_pane_runtime_plugin_api::pane_runtime_floating_state_v1::client as shown_floating;
use bmux_pane_runtime_plugin_api::pane_runtime_floating_v1::{
    FloatingLength, FloatingPaneOptions, FloatingPlacement, PanesToggled, client as floating,
};
use bmux_pane_runtime_plugin_api::pane_runtime_state::{self as state, FloatingPaneSummary};
use bmux_tabs_plugin_api::tabs_commands::FloatingPaneMoveDirection;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use switchy_uuid::Uuid;

/// What a new floating pane is to be. The settings give what a command leaves out.
pub struct Options {
    pub placement: FloatingPlacement,
    pub z: Option<i32>,
    pub layer: Option<String>,
    pub scope: Option<String>,
    pub program: Option<String>,
    pub args: Vec<String>,
}

/// Which floating pane a command means.
#[derive(Clone, Copy)]
pub enum Target<'a> {
    Pane(&'a Selector),
    /// The focused one the session shows, or else the topmost.
    Active,
    /// The one after it.
    Next,
}

pub enum Change {
    Focus,
    /// Focus it and raise it above the others.
    Activate,
    Raise,
    Lower,
    Close,
    Place(FloatingPlacement),
    Move(FloatingPaneMoveDirection, u16),
    Resize(PaneResizeDirection, u16),
    Z(i32),
    Layer(String),
}

/// A placement in cells.
pub fn cells(x: Option<u16>, y: Option<u16>, w: Option<u16>, h: Option<u16>) -> FloatingPlacement {
    let cells = |count: Option<u16>| count.map(|count| FloatingLength::Cells { count });
    FloatingPlacement {
        x: cells(x),
        y: cells(y),
        w: cells(w),
        h: cells(h),
    }
}

/// The floating panes of the `requested` session, or of every session, hidden ones too.
pub async fn list(
    caller: &impl Host,
    requested: Option<Uuid>,
) -> Result<Vec<(Uuid, FloatingPaneSummary)>, String> {
    let session_ids = match requested {
        Some(session_id) => BTreeSet::from([session_id]),
        None => session_scope::with_tabs(caller).await?,
    };
    let mut panes = Vec::new();
    for session_id in session_ids {
        let mut client = dispatch_client(caller);
        let result = state::client::list_floating_panes(&mut client, session_id)
            .await
            .map_err(|err| typed_service_error("pane-runtime-state/list-floating-panes", err))?;
        match result {
            Ok(list) => panes.extend(list.panes.into_iter().map(|pane| (session_id, pane))),
            // Of all sessions, one ended while they were listed.
            Err(state::PaneStateError::SessionNotFound) if requested.is_none() => {}
            Err(err) => {
                return Err(format!(
                    "listing the floating panes of session {session_id} failed: {err:?}"
                ));
            }
        }
    }
    Ok(panes)
}

pub async fn create(
    caller: &impl Host,
    session: Option<&Selector>,
    target: Option<&Selector>,
    options: Options,
) -> Result<FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let target = resolve_target_pane_id(caller, session_id, target).await?;
    let mut client = dispatch_client(caller);
    let options = FloatingPaneOptions {
        target,
        placement: options.placement,
        z: options.z,
        layer: options.layer,
        scope: options.scope,
        name: None,
        program: options.program,
        args: options.args,
        cwd: None,
    };
    floating::create_pane(&mut client, session_id, options)
        .await
        .map_err(|err| typed_service_error("pane-runtime-floating-v1/create-pane", err))?
        .map_err(|err| format!("create-floating-pane failed: {err:?}"))
}

/// The pane `target` means among those the session shows, as they are now.
async fn shown(
    caller: &impl Host,
    session_id: Uuid,
    next: bool,
) -> Result<FloatingPaneSummary, String> {
    let mut client = dispatch_client(caller);
    let panes = shown_floating::shown_panes(&mut client, session_id)
        .await
        .map_err(|err| typed_service_error("pane-runtime-floating-state-v1/shown-panes", err))?
        .map_err(|err| format!("listing the shown floating panes failed: {err:?}"))?;
    pick(&panes, next)
        .cloned()
        .ok_or_else(|| "no floating panes found".to_string())
}

/// The focused pane or, without one, the topmost; `next`: the one after the focused.
fn pick(panes: &[FloatingPaneSummary], next: bool) -> Option<&FloatingPaneSummary> {
    let focused = panes.iter().position(|pane| pane.cursor_owner);
    match focused {
        Some(focused) if next => panes.get((focused + 1) % panes.len()),
        Some(focused) => panes.get(focused),
        None => panes.iter().max_by_key(|pane| pane.z),
    }
}

/// Where a pane is `cells` further.
fn moved(
    pane: &FloatingPaneSummary,
    direction: FloatingPaneMoveDirection,
    by: u16,
) -> FloatingPlacement {
    let (x, y) = (Some(pane.x), Some(pane.y));
    match direction {
        FloatingPaneMoveDirection::Left => cells(Some(pane.x.saturating_sub(by)), y, None, None),
        FloatingPaneMoveDirection::Right => cells(Some(pane.x.saturating_add(by)), y, None, None),
        FloatingPaneMoveDirection::Up => cells(x, Some(pane.y.saturating_sub(by)), None, None),
        FloatingPaneMoveDirection::Down => cells(x, Some(pane.y.saturating_add(by)), None, None),
    }
}

pub async fn change(
    caller: &impl Host,
    session: Option<&Selector>,
    target: Target<'_>,
    change: Change,
) -> Result<FloatingPaneAck, String> {
    let session_id = resolve_session_id(caller, session).await?;
    let (pane_id, pane) = match target {
        Target::Pane(selector) => {
            let pane_id = resolve_target_pane_id(caller, session_id, Some(selector))
                .await?
                .ok_or_else(|| "floating pane target did not resolve".to_string())?;
            (pane_id, None)
        }
        Target::Active | Target::Next => {
            let pane = shown(caller, session_id, matches!(target, Target::Next)).await?;
            (pane.pane_id, Some(pane))
        }
    };
    let client = &mut dispatch_client(caller);
    let changed = match change {
        Change::Focus => commands::focus_floating_pane(client, session_id, pane_id).await,
        Change::Activate => floating::activate_pane(client, session_id, pane_id).await,
        Change::Raise => commands::raise_floating_pane(client, session_id, pane_id).await,
        Change::Lower => commands::lower_floating_pane(client, session_id, pane_id).await,
        Change::Close => commands::close_floating_pane(client, session_id, pane_id).await,
        Change::Place(placement) => {
            floating::place_pane(client, session_id, pane_id, placement).await
        }
        Change::Move(direction, by) => {
            let Some(pane) = pane else {
                return Err("only a shown floating pane can be moved by steps".to_string());
            };
            let placement = moved(&pane, direction, by.max(1));
            floating::place_pane(client, session_id, pane_id, placement).await
        }
        Change::Resize(direction, by) => {
            let direction = resize_direction_name(direction).to_string();
            commands::resize_pane(client, session_id, Some(pane_id), direction, by.max(1))
                .await
                .map(|resized| {
                    resized.map(|_| FloatingPaneAck {
                        session_id,
                        pane_id,
                        surface_id: pane.map_or(Uuid::nil(), |pane| pane.id),
                    })
                })
        }
        Change::Z(z) => commands::set_floating_pane_z(client, session_id, pane_id, z).await,
        Change::Layer(layer) => {
            commands::set_floating_pane_layer(client, session_id, pane_id, layer).await
        }
    };
    changed
        .map_err(|err| typed_service_error("floating-pane", err))?
        .map_err(|err| format!("changing floating pane {pane_id} failed: {err:?}"))
}

/// The commands [`run`] runs.
pub fn is_command(command: &str) -> bool {
    command.contains("floating")
}

/// Run a floating pane command. What it prints.
pub async fn run(caller: &impl Host, context: &NativeCommandContext) -> Result<String, String> {
    let arguments = context.arguments.as_slice();
    let session = command_session(caller, context).await?;
    let session = session.as_ref();
    let mut printed = String::new();
    let (target, change_to) = match context.command.as_str() {
        "create-floating-pane" => {
            let mut options = settings(context.settings.as_ref())?;
            options.take_arguments(arguments)?;
            let pane = create(caller, session, None, options).await?;
            let _ = writeln!(printed, "created floating pane: {}", pane.pane_id);
            return Ok(printed);
        }
        "list-floating-panes" => {
            for (session_id, pane) in list(caller, session.and_then(|session| session.id)).await? {
                let _ = writeln!(
                    printed,
                    "{} session={session_id} scope={} layer={} z={} rect={}x{}+{}+{} visible={}",
                    pane.pane_id,
                    pane.scope,
                    pane.layer,
                    pane.z,
                    pane.w,
                    pane.h,
                    pane.x,
                    pane.y,
                    pane.visible
                );
            }
            return Ok(printed);
        }
        "toggle-floating-panes" => {
            let session_id = resolve_session_id(caller, session).await?;
            let mut client = dispatch_client(caller);
            let toggled = floating::toggle_panes(&mut client, session_id)
                .await
                .map_err(|err| typed_service_error("pane-runtime-floating-v1/toggle-panes", err))?
                .map_err(|err| format!("toggle-floating-panes failed: {err:?}"))?;
            if toggled == PanesToggled::Empty {
                let options = settings(context.settings.as_ref())?;
                create(caller, session, None, options).await?;
            }
            return Ok(printed);
        }
        "toggle-pane-floating" => {
            let session_id = resolve_session_id(caller, session).await?;
            let pane_id = pane_id_argument(arguments)?;
            let mut client = dispatch_client(caller);
            floating::toggle_pane_floating(&mut client, session_id, pane_id)
                .await
                .map_err(|err| {
                    typed_service_error("pane-runtime-floating-v1/toggle-pane-floating", err)
                })?
                .map_err(|err| format!("toggle-pane-floating failed: {err:?}"))?;
            return Ok(printed);
        }
        "focus-next-floating-pane" => (Target::Next, Change::Activate),
        "raise-active-floating-pane" => (Target::Active, Change::Raise),
        "lower-active-floating-pane" => (Target::Active, Change::Lower),
        "close-active-floating-pane" => (Target::Active, Change::Close),
        "move-active-floating-pane" => {
            let direction = move_direction(&required(arguments, "direction")?)?;
            (Target::Active, Change::Move(direction, steps(arguments)?))
        }
        "resize-active-floating-pane" => {
            let direction = option_value(arguments, "direction");
            let direction = direction.as_deref().map_or(
                Ok(PaneResizeDirection::Increase),
                parse_pane_resize_direction_arg,
            )?;
            (Target::Active, Change::Resize(direction, steps(arguments)?))
        }
        command => {
            let pane_id = pane_id_argument(arguments)?
                .ok_or_else(|| "missing floating pane id (pass --pane-id <uuid>)".to_string())?;
            change(
                caller,
                session,
                Target::Pane(&selector_by_id(pane_id)),
                change_by_id(command, arguments)?,
            )
            .await?;
            return Ok(printed);
        }
    };
    change(caller, session, target, change_to).await?;
    Ok(printed)
}

/// What a command that names its pane changes.
fn change_by_id(command: &str, arguments: &[String]) -> Result<Change, String> {
    Ok(match command {
        "focus-floating-pane" => Change::Focus,
        "raise-floating-pane" => Change::Raise,
        "lower-floating-pane" => Change::Lower,
        "close-floating-pane" => Change::Close,
        "move-floating-pane" => Change::Place(FloatingPlacement {
            x: Some(length(&required(arguments, "x")?, "x")?),
            y: Some(length(&required(arguments, "y")?, "y")?),
            ..cells(None, None, None, None)
        }),
        "resize-floating-pane" => Change::Place(FloatingPlacement {
            w: Some(length(&required(arguments, "w")?, "w")?),
            h: Some(length(&required(arguments, "h")?, "h")?),
            ..cells(None, None, None, None)
        }),
        "set-floating-pane-z" => Change::Z(number(&required(arguments, "z")?, "z")?),
        "set-floating-pane-layer" => Change::Layer(required(arguments, "layer")?),
        other => return Err(format!("unknown floating pane command '{other}'")),
    })
}

fn required(arguments: &[String], name: &str) -> Result<String, String> {
    option_value(arguments, name).ok_or_else(|| format!("--{name} is required"))
}

fn number<T: std::str::FromStr>(value: &str, name: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("invalid --{name} value '{value}'"))
}

/// A length in cells (`80`) or as a share of the area (`60%`).
fn length(value: &str, name: &str) -> Result<FloatingLength, String> {
    let Some(share) = value.strip_suffix('%') else {
        return number(value, name).map(|count| FloatingLength::Cells { count });
    };
    share
        .parse()
        .ok()
        .filter(|share| *share <= 100)
        .map(|share| FloatingLength::Percent { share })
        .ok_or_else(|| format!("invalid --{name} value '{value}'"))
}

fn steps(arguments: &[String]) -> Result<u16, String> {
    option_value(arguments, "cells").map_or(Ok(1), |value| number(&value, "cells"))
}

fn pane_id_argument(arguments: &[String]) -> Result<Option<Uuid>, String> {
    let (_, arguments) = session_scope::split_argument(arguments)?;
    option_value(&arguments, "pane-id")
        .or_else(|| option_value(&arguments, "pane"))
        .or_else(|| positional_value(&arguments))
        .map(|raw| raw.parse().map_err(|_| format!("invalid pane id '{raw}'")))
        .transpose()
}

fn move_direction(value: &str) -> Result<FloatingPaneMoveDirection, String> {
    match value.to_ascii_lowercase().as_str() {
        "left" => Ok(FloatingPaneMoveDirection::Left),
        "right" => Ok(FloatingPaneMoveDirection::Right),
        "up" => Ok(FloatingPaneMoveDirection::Up),
        "down" => Ok(FloatingPaneMoveDirection::Down),
        other => Err(format!(
            "unknown floating pane move direction '{other}' (expected left/right/up/down)"
        )),
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            placement: cells(None, None, None, None),
            z: None,
            layer: None,
            scope: None,
            program: None,
            args: Vec::new(),
        }
    }
}

impl Options {
    fn take_arguments(&mut self, arguments: &[String]) -> Result<(), String> {
        let FloatingPlacement { x, y, w, h } = &mut self.placement;
        for (name, taken) in [("x", x), ("y", y), ("w", w), ("h", h)] {
            if let Some(value) = option_value(arguments, name) {
                *taken = Some(length(&value, name)?);
            }
        }
        if let Some(value) = option_value(arguments, "z") {
            self.z = Some(number(&value, "z")?);
        }
        for (name, taken) in [("layer", &mut self.layer), ("scope", &mut self.scope)] {
            if let Some(value) = option_value(arguments, name) {
                *taken = Some(value);
            }
        }
        if let Some(program) = option_value(arguments, "program") {
            self.program = Some(program);
        }
        Ok(())
    }
}

/// `floating_pane.defaults` (or `floating_pane`) of the plugin's settings.
fn settings(settings: Option<&bmux_toml::Value>) -> Result<Options, String> {
    let section = settings.and_then(|settings| {
        let floating = settings
            .get("floating_pane")
            .or_else(|| settings.get("floating-pane"))?;
        floating.get("defaults").or(Some(floating))
    });
    let Some(section) = section else {
        return Ok(Options::default());
    };
    // A number, or a string of one.
    let text = |key: &str| match section.get(key) {
        None => Ok(None),
        Some(bmux_toml::Value::String(value)) => Ok(Some(value.clone())),
        Some(bmux_toml::Value::Integer(value)) => Ok(Some(value.to_string())),
        Some(_) => Err(format!(
            "invalid floating_pane.{key}: expected a number or a string"
        )),
    };
    let invalid = |key: &str| format!("invalid floating_pane.{key}");
    let sized = |key: &str| {
        text(key)?
            .map(|value| length(&value, key).map_err(|_| invalid(key)))
            .transpose()
    };
    let args = match section.get("args") {
        None => Vec::new(),
        Some(bmux_toml::Value::Array(values)) => values
            .iter()
            .map(|value| match value {
                bmux_toml::Value::String(value) => Ok(value.clone()),
                _ => Err(invalid("args")),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid("args")),
    };
    Ok(Options {
        placement: FloatingPlacement {
            x: sized("x")?,
            y: sized("y")?,
            w: sized("w")?,
            h: sized("h")?,
        },
        z: text("z")?
            .map(|value| number(&value, "z").map_err(|_| invalid("z")))
            .transpose()?,
        layer: text("layer")?,
        scope: text("scope")?,
        program: text("program")?,
        args,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(id: u128, z: i32, focused: bool) -> FloatingPaneSummary {
        FloatingPaneSummary {
            id: Uuid::from_u128(id),
            pane_id: Uuid::from_u128(id),
            anchor_pane_id: None,
            context_id: None,
            client_id: None,
            x: 3,
            y: 0,
            w: 20,
            h: 10,
            scope: "per_window".to_string(),
            layer: "floating_pane".to_string(),
            z,
            visible: true,
            opaque: true,
            accepts_input: true,
            cursor_owner: focused,
        }
    }

    #[test]
    fn the_active_pane_is_the_focused_one_or_else_the_topmost() {
        let picked = |panes: &[FloatingPaneSummary], next| {
            pick(panes, next).map(|pane| pane.pane_id.as_u128())
        };
        let focused = [pane(1, 9, false), pane(2, 1, true), pane(3, 4, false)];
        assert_eq!(picked(&focused, false), Some(2));
        assert_eq!(picked(&focused, true), Some(3));
        let tiled = [pane(1, 9, false), pane(2, 1, false)];
        assert_eq!(picked(&tiled, false), Some(1));
        assert_eq!(picked(&tiled, true), Some(1));
        assert_eq!(picked(&[pane(1, 0, true)], true), Some(1));
        assert_eq!(picked(&[], true), None);
    }

    #[test]
    fn moving_past_the_edge_stops_there() {
        let at = pane(1, 0, true);
        assert_eq!(
            moved(&at, FloatingPaneMoveDirection::Left, 5),
            cells(Some(0), Some(0), None, None)
        );
        assert_eq!(
            moved(&at, FloatingPaneMoveDirection::Down, 5),
            cells(Some(3), Some(5), None, None)
        );
    }

    #[test]
    fn settings_and_arguments_take_cells_and_shares() {
        let toml: bmux_toml::Value = bmux_toml::from_str::<bmux_toml::Table>(
            "[floating_pane.defaults]\nw = \"50%\"\nh = 12\nscope = \"session\"\nargs = [\"-l\"]\n",
        )
        .unwrap()
        .into();
        let mut options = settings(Some(&toml)).unwrap();
        let arguments = ["--h", "40%", "--x", "7", "--z", "-2"].map(String::from);
        options.take_arguments(&arguments).unwrap();
        assert_eq!(
            options.placement,
            FloatingPlacement {
                x: Some(FloatingLength::Cells { count: 7 }),
                y: None,
                w: Some(FloatingLength::Percent { share: 50 }),
                h: Some(FloatingLength::Percent { share: 40 }),
            }
        );
        assert_eq!(options.z, Some(-2));
        assert_eq!(options.scope.as_deref(), Some("session"));
        assert_eq!(options.args, ["-l"]);
        for wrong in ["101%", "-1", "1.5", "%", "wide"] {
            length(wrong, "w").unwrap_err();
        }
    }
}
