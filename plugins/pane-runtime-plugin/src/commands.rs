use bmux_clients_plugin_api::clients_state;
use bmux_pane_runtime_plugin_api::{
    pane_runtime_commands,
    pane_runtime_state::{self, PanePaddingState},
};
use bmux_plugin::ServiceCallerDispatchClient;
use bmux_plugin::action_dispatch::ActionDispatchPort;
use bmux_plugin::activation_ports::ActivationPorts;
use bmux_plugin_sdk::{
    NativeCommandContext, PluginCommandError, PromptEvent, PromptFormField, PromptFormFieldKind,
    PromptFormSection, PromptFormValue, PromptOption, PromptPolicy, PromptRequest, PromptResponse,
    PromptValue, author::Call,
};
use bmux_sessions_plugin_api::sessions_state;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use switchy_uuid::Uuid;

#[cfg(test)]
thread_local! {
    static TEST_ATOMIC_TEMP_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

use crate::padding::{HorizontalAlignment, PanePaddingSpec, VerticalAlignment};
use crate::runtime::PanePaddingRuntimeHandle;
use bmux_session_models::{ClientId, SessionId};

fn option_value(arguments: &[String], name: &str) -> Option<String> {
    let long = format!("--{name}");
    arguments.iter().enumerate().find_map(|(index, value)| {
        value
            .strip_prefix(&format!("{long}="))
            .map(ToOwned::to_owned)
            .or_else(|| {
                (value == &long)
                    .then(|| arguments.get(index + 1).cloned())
                    .flatten()
            })
    })
}

fn parse_u16(arguments: &[String], name: &str) -> Result<Option<u16>, PluginCommandError> {
    option_value(arguments, name)
        .map(|value| {
            value.parse::<u16>().map_err(|_| {
                PluginCommandError::invalid_arguments(format!("--{name} expects 0..65535"))
            })
        })
        .transpose()
}

enum LimitUpdate {
    Unchanged,
    Clear,
    Set(u16),
}

fn parse_limit(arguments: &[String], name: &str) -> Result<LimitUpdate, PluginCommandError> {
    let Some(value) = option_value(arguments, name) else {
        return Ok(LimitUpdate::Unchanged);
    };
    if value == "none" {
        return Ok(LimitUpdate::Clear);
    }
    let parsed = value.parse::<u16>().map_err(|_| {
        PluginCommandError::invalid_arguments(format!(
            "--{name} expects a positive integer or none"
        ))
    })?;
    if parsed == 0 {
        return Err(PluginCommandError::invalid_arguments(format!(
            "--{name} expects a positive integer or none"
        )));
    }
    Ok(LimitUpdate::Set(parsed))
}

fn target_pane(arguments: &[String]) -> Result<Option<Uuid>, PluginCommandError> {
    option_value(arguments, "pane-id")
        .map(|value| {
            Uuid::parse_str(&value)
                .map_err(|_| PluginCommandError::invalid_arguments("--pane-id expects a UUID"))
        })
        .transpose()
}

fn session_selector(
    arguments: &[String],
) -> Result<Option<sessions_state::SessionSelector>, PluginCommandError> {
    let Some(selector) = option_value(arguments, "session") else {
        return Ok(None);
    };
    let selector = selector.trim();
    if selector.is_empty() {
        return Err(PluginCommandError::invalid_arguments(
            "--session expects a session UUID or name",
        ));
    }
    let parsed_id = Uuid::parse_str(selector).ok();
    Ok(Some(sessions_state::SessionSelector {
        id: parsed_id,
        name: parsed_id.is_none().then(|| selector.to_string()),
    }))
}

async fn selected_session(
    host: &crate::runtime::PaneRuntimeHost,
    context: &NativeCommandContext,
) -> Result<SessionId, PluginCommandError> {
    let mut client = ServiceCallerDispatchClient::new_async(context);
    if let Some(selector) = session_selector(&context.arguments)? {
        let result = sessions_state::client::get_session(&mut client, selector)
            .await
            .map_err(|error| PluginCommandError::failed(format!("session lookup failed: {error}")))?
            .map_err(|error| {
                PluginCommandError::failed(format!("session selector did not resolve: {error:?}"))
            })?;
        return Ok(SessionId(result.id));
    }
    let selected = clients_state::client::current_client(&mut client)
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|current| current.selected_session_id)
        .map(SessionId);
    if let Some(session_id) = selected {
        return Ok(session_id);
    }
    if let Some(client_id) = context.caller_client_id
        && let Ok(session_id) = handle(host)?.session_for_client(ClientId(client_id))
    {
        return Ok(session_id);
    }
    Err(PluginCommandError::failed(
        "current client has no selected or attached session",
    ))
}

/// Size the session the calling client is attached to by that client's last
/// reported viewport (`claim-viewport`).
pub(crate) fn claim_viewport(
    host: &crate::runtime::PaneRuntimeHost,
    context: &NativeCommandContext,
) -> Result<i32, PluginCommandError> {
    let client_id = context
        .caller_client_id
        .map(ClientId)
        .ok_or_else(|| PluginCommandError::failed("claim-viewport needs an attached client"))?;
    let session_id = handle(host)?
        .session_for_client(client_id)
        .map_err(|_| PluginCommandError::failed("claim-viewport needs an attached client"))?;
    crate::runtime::note_viewport_claim(host, session_id, client_id);
    let ownership = crate::runtime::viewport_ownership(host, session_id, client_id)
        .map_err(|error| PluginCommandError::failed(format!("claim-viewport failed: {error:?}")))?;
    if ownership.policy != crate::runtime::viewport_owner::SizingPolicy::Latest {
        return Err(PluginCommandError::failed(
            "this session's size follows the pane runtime's viewport.sizing setting, not the latest client",
        ));
    }
    if !ownership.caller_is_owner {
        return Err(PluginCommandError::failed(
            "this client cannot size the session (view-only, or not attached to it)",
        ));
    }
    Ok(bmux_plugin_sdk::EXIT_OK)
}

fn handle(
    host: &crate::runtime::PaneRuntimeHost,
) -> Result<PanePaddingRuntimeHandle, PluginCommandError> {
    host.pane_padding_handle()
        .ok_or_else(|| PluginCommandError::unavailable("pane runtime unavailable"))
}

fn status_text(state: &PanePaddingState) -> String {
    format!(
        "pane padding: edges {}/{}/{}/{}, max {}x{}, align {}/{}",
        state.effective.left,
        state.effective.right,
        state.effective.top,
        state.effective.bottom,
        state
            .effective
            .max_content_width
            .map_or_else(|| "none".to_string(), |value| value.to_string()),
        state
            .effective
            .max_content_height
            .map_or_else(|| "none".to_string(), |value| value.to_string()),
        state.effective.horizontal_alignment,
        state.effective.vertical_alignment,
    )
}

fn emit_result(cx: &Call, context: &NativeCommandContext, state: PanePaddingState) {
    let status = status_text(&state);
    cx.set_status_message(status.clone());
    if context.invocation_source.is_cli() {
        switchy_process::println!("{status}");
        switchy_process::println!("session: {}", state.session_id);
        switchy_process::println!("pane: {}", state.pane_id);
        switchy_process::println!("source: {}", state.source);
        if let Some(rect) = state.effective_content_rect {
            switchy_process::println!("content: {}x{} at {},{}", rect.w, rect.h, rect.x, rect.y);
        }
    }
}

fn set_spec(
    arguments: &[String],
    mut spec: PanePaddingSpec,
) -> Result<PanePaddingSpec, PluginCommandError> {
    let mut changed = false;
    if let Some(value) = parse_u16(arguments, "all")? {
        spec.left = value;
        spec.right = value;
        spec.top = value;
        spec.bottom = value;
        changed = true;
    }
    if let Some(value) = parse_u16(arguments, "horizontal")? {
        spec.left = value;
        spec.right = value;
        changed = true;
    }
    if let Some(value) = parse_u16(arguments, "vertical")? {
        spec.top = value;
        spec.bottom = value;
        changed = true;
    }
    for (name, target) in [
        ("left", &mut spec.left),
        ("right", &mut spec.right),
        ("top", &mut spec.top),
        ("bottom", &mut spec.bottom),
    ] {
        if let Some(value) = parse_u16(arguments, name)? {
            *target = value;
            changed = true;
        }
    }
    match parse_limit(arguments, "max-content-width")? {
        LimitUpdate::Unchanged => {}
        LimitUpdate::Clear => {
            spec.max_content_width = None;
            changed = true;
        }
        LimitUpdate::Set(value) => {
            spec.max_content_width = Some(value);
            changed = true;
        }
    }
    match parse_limit(arguments, "max-content-height")? {
        LimitUpdate::Unchanged => {}
        LimitUpdate::Clear => {
            spec.max_content_height = None;
            changed = true;
        }
        LimitUpdate::Set(value) => {
            spec.max_content_height = Some(value);
            changed = true;
        }
    }
    if let Some(value) = option_value(arguments, "horizontal-alignment") {
        spec.horizontal_alignment =
            HorizontalAlignment::parse(&value).map_err(PluginCommandError::invalid_arguments)?;
        changed = true;
    }
    if let Some(value) = option_value(arguments, "vertical-alignment") {
        spec.vertical_alignment =
            VerticalAlignment::parse(&value).map_err(PluginCommandError::invalid_arguments)?;
        changed = true;
    }
    if !changed {
        return Err(PluginCommandError::invalid_arguments(
            "pane-padding set requires at least one padding option",
        ));
    }
    Ok(spec)
}

pub(crate) async fn run(
    host: &crate::runtime::PaneRuntimeHost,
    frontend: &ActivationPorts,
    cx: &Call,
    context: NativeCommandContext,
) -> Result<(), PluginCommandError> {
    if context.command == "pane-padding-configure" {
        // Runs on the attachment's kept frontend instance: it reaches the pane
        // runtime only through typed services, never a local runtime handle.
        return configure(host, frontend, cx, context).await;
    }
    let context = &context;
    let session_id = selected_session(host, context).await?;
    let pane_id = target_pane(&context.arguments)?;
    let handle = handle(host)?;
    match context.command.as_str() {
        "pane-padding-show" => {
            let state = handle
                .state(session_id, pane_id)
                .map_err(|error| PluginCommandError::failed(error.to_string()))?;
            emit_result(cx, context, state.into_api());
        }
        "pane-padding-set" => {
            let current = handle
                .state(session_id, pane_id)
                .map_err(|error| PluginCommandError::failed(error.to_string()))?;
            let spec = set_spec(&context.arguments, current.effective)?;
            let state = handle
                .set_override(session_id, pane_id, Some(spec))
                .map_err(|error| PluginCommandError::failed(error.to_string()))?;
            emit_result(cx, context, state.into_api());
        }
        "pane-padding-reset" => {
            let state = handle
                .set_override(session_id, pane_id, None)
                .map_err(|error| PluginCommandError::failed(error.to_string()))?;
            emit_result(cx, context, state.into_api());
        }
        command => return Err(PluginCommandError::unknown_command(command)),
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigureScope {
    Pane,
    Window,
    Session,
    All,
    Global,
}

impl ConfigureScope {
    fn parse(value: &str) -> Result<Self, PluginCommandError> {
        match value {
            "pane" => Ok(Self::Pane),
            "window" => Ok(Self::Window),
            "session" => Ok(Self::Session),
            "all" => Ok(Self::All),
            "global" => Ok(Self::Global),
            _ => Err(PluginCommandError::invalid_arguments(
                "scope must be pane, window, session, all, or global",
            )),
        }
    }
}

fn select_options(values: &[(&str, &str)]) -> Vec<PromptOption> {
    values
        .iter()
        .map(|(value, label)| PromptOption::new(*value, *label))
        .collect()
}

#[allow(clippy::too_many_lines)] // Keeping the fixed form schema together makes field defaults and sections reviewable.
fn configure_request(
    spec: PanePaddingSpec,
    windows_available: bool,
    target_summary: Option<String>,
) -> PromptRequest {
    let edge = |id, label, value| {
        PromptFormField::new(
            id,
            label,
            PromptFormFieldKind::Integer {
                initial_value: i64::from(value),
                min: Some(0),
                max: Some(i64::from(u16::MAX)),
            },
        )
    };
    let mut scope_options = vec![
        PromptOption::new("pane", "Current pane"),
        PromptOption::new("session", "Current session"),
        PromptOption::new("all", "All open panes"),
        PromptOption::new("global", "Global default"),
    ];
    if windows_available {
        scope_options.insert(1, PromptOption::new("window", "Current window"));
    }
    let mut request = PromptRequest::form(
        "Pane Padding",
        vec![
            PromptFormSection::new(
                "target",
                "Target",
                vec![
                    PromptFormField::new(
                        "scope",
                        "Scope",
                        PromptFormFieldKind::SingleSelect {
                            options: scope_options,
                            default_index: 0,
                        },
                    ),
                    PromptFormField::new(
                        "refresh-targets",
                        "Refresh target selection",
                        PromptFormFieldKind::Bool { default: false },
                    )
                    .description("Toggle to re-resolve the selected scope's open panes"),
                    PromptFormField::new(
                        "use-declarative",
                        "Use declarative settings on apply",
                        PromptFormFieldKind::Bool { default: false },
                    )
                    .description("Clear pane overrides instead of committing this draft"),
                    PromptFormField::new(
                        "lifetime",
                        "Lifetime",
                        PromptFormFieldKind::SingleSelect {
                            options: select_options(&[
                                ("runtime", "Runtime only"),
                                ("snapshot", "Restore with pane"),
                            ]),
                            default_index: 0,
                        },
                    ),
                ],
            ),
            PromptFormSection::new(
                "padding",
                "Padding",
                vec![
                    PromptFormField::new(
                        "preset",
                        "Preset",
                        PromptFormFieldKind::SingleSelect {
                            options: select_options(&[
                                ("custom", "Custom"),
                                ("none", "None"),
                                ("comfortable", "Comfortable"),
                                ("centered-120", "Centered 120"),
                                ("presentation", "Presentation"),
                            ]),
                            default_index: 0,
                        },
                    ),
                    PromptFormField::new(
                        "link-horizontal",
                        "Link left/right",
                        PromptFormFieldKind::Bool { default: false },
                    ),
                    PromptFormField::new(
                        "link-vertical",
                        "Link top/bottom",
                        PromptFormFieldKind::Bool { default: false },
                    ),
                    edge("left", "Left", spec.left),
                    edge("right", "Right", spec.right),
                    edge("top", "Top", spec.top),
                    edge("bottom", "Bottom", spec.bottom),
                    PromptFormField::new(
                        "limit-width",
                        "Limit content width",
                        PromptFormFieldKind::Bool {
                            default: spec.max_content_width.is_some(),
                        },
                    ),
                    PromptFormField::new(
                        "max-content-width",
                        "Maximum content width",
                        PromptFormFieldKind::Integer {
                            initial_value: i64::from(spec.max_content_width.unwrap_or(120)),
                            min: Some(1),
                            max: Some(i64::from(u16::MAX)),
                        },
                    ),
                    PromptFormField::new(
                        "limit-height",
                        "Limit content height",
                        PromptFormFieldKind::Bool {
                            default: spec.max_content_height.is_some(),
                        },
                    ),
                    PromptFormField::new(
                        "max-content-height",
                        "Maximum content height",
                        PromptFormFieldKind::Integer {
                            initial_value: i64::from(spec.max_content_height.unwrap_or(40)),
                            min: Some(1),
                            max: Some(i64::from(u16::MAX)),
                        },
                    ),
                    PromptFormField::new(
                        "horizontal-alignment",
                        "Horizontal alignment",
                        PromptFormFieldKind::SingleSelect {
                            options: select_options(&[
                                ("left", "Left"),
                                ("center", "Center"),
                                ("right", "Right"),
                            ]),
                            default_index: match spec.horizontal_alignment {
                                HorizontalAlignment::Left => 0,
                                HorizontalAlignment::Center => 1,
                                HorizontalAlignment::Right => 2,
                            },
                        },
                    ),
                    PromptFormField::new(
                        "vertical-alignment",
                        "Vertical alignment",
                        PromptFormFieldKind::SingleSelect {
                            options: select_options(&[
                                ("top", "Top"),
                                ("center", "Center"),
                                ("bottom", "Bottom"),
                            ]),
                            default_index: match spec.vertical_alignment {
                                VerticalAlignment::Top => 0,
                                VerticalAlignment::Center => 1,
                                VerticalAlignment::Bottom => 2,
                            },
                        },
                    ),
                ],
            ),
        ],
    );
    request = request
        .message("Changes preview live. Enter applies; Esc restores the previous geometry.")
        .policy(PromptPolicy::RejectIfBusy)
        .width_range(52, 88)
        .form_live_preview(true)
        .form_resettable(true)
        .form_paged_on_small(true);
    if let Some(summary) = target_summary {
        request = request.message(summary);
    }
    request
}

fn integer_value(values: &BTreeMap<String, PromptFormValue>, key: &str) -> Option<u16> {
    let PromptFormValue::Integer(value) = values.get(key)? else {
        return None;
    };
    u16::try_from(*value).ok()
}

fn bool_value(values: &BTreeMap<String, PromptFormValue>, key: &str) -> Option<bool> {
    let PromptFormValue::Bool(value) = values.get(key)? else {
        return None;
    };
    Some(*value)
}

fn single_value<'a>(values: &'a BTreeMap<String, PromptFormValue>, key: &str) -> Option<&'a str> {
    let PromptFormValue::Single(value) = values.get(key)? else {
        return None;
    };
    Some(value)
}

fn apply_preset(
    values: &BTreeMap<String, PromptFormValue>,
    spec: PanePaddingSpec,
) -> PanePaddingSpec {
    match single_value(values, "preset") {
        Some("none") => PanePaddingSpec {
            left: 0,
            right: 0,
            top: 0,
            bottom: 0,
            max_content_width: None,
            max_content_height: None,
            horizontal_alignment: HorizontalAlignment::Left,
            vertical_alignment: VerticalAlignment::Top,
        },
        Some("comfortable") => PanePaddingSpec {
            left: 1,
            right: 1,
            top: 1,
            bottom: 1,
            ..spec
        },
        Some("centered-120") => PanePaddingSpec {
            max_content_width: Some(120),
            horizontal_alignment: HorizontalAlignment::Center,
            ..spec
        },
        Some("presentation") => PanePaddingSpec {
            max_content_width: Some(100),
            max_content_height: Some(34),
            horizontal_alignment: HorizontalAlignment::Center,
            vertical_alignment: VerticalAlignment::Center,
            ..spec
        },
        _ => {
            // Preserve the current draft for the custom option.
            spec
        }
    }
}

fn spec_from_form(
    values: &BTreeMap<String, PromptFormValue>,
    spec: PanePaddingSpec,
) -> Result<PanePaddingSpec, PluginCommandError> {
    let mut spec = apply_preset(values, spec);
    if !matches!(single_value(values, "preset"), Some("custom") | None) {
        return Ok(spec);
    }
    for (key, target) in [
        ("left", &mut spec.left),
        ("right", &mut spec.right),
        ("top", &mut spec.top),
        ("bottom", &mut spec.bottom),
    ] {
        if let Some(value) = integer_value(values, key) {
            *target = value;
        }
    }
    if let Some(enabled) = bool_value(values, "limit-width") {
        spec.max_content_width = if enabled {
            Some(integer_value(values, "max-content-width").ok_or_else(|| {
                PluginCommandError::invalid_arguments("maximum content width must be 1..65535")
            })?)
        } else {
            None
        };
    }
    if let Some(enabled) = bool_value(values, "limit-height") {
        spec.max_content_height = if enabled {
            Some(integer_value(values, "max-content-height").ok_or_else(|| {
                PluginCommandError::invalid_arguments("maximum content height must be 1..65535")
            })?)
        } else {
            None
        };
    }
    if let Some(value) = single_value(values, "horizontal-alignment") {
        spec.horizontal_alignment =
            HorizontalAlignment::parse(value).map_err(PluginCommandError::invalid_arguments)?;
    }
    if let Some(value) = single_value(values, "vertical-alignment") {
        spec.vertical_alignment =
            VerticalAlignment::parse(value).map_err(PluginCommandError::invalid_arguments)?;
    }
    Ok(spec)
}

fn apply_linked_edge(
    values: &BTreeMap<String, PromptFormValue>,
    changed_field: &str,
    mut spec: PanePaddingSpec,
) -> PanePaddingSpec {
    if bool_value(values, "link-horizontal") == Some(true) {
        match changed_field {
            "left" => spec.right = spec.left,
            "right" => spec.left = spec.right,
            _ => {}
        }
    }
    if bool_value(values, "link-vertical") == Some(true) {
        match changed_field {
            "top" => spec.bottom = spec.top,
            "bottom" => spec.top = spec.bottom,
            _ => {}
        }
    }
    spec
}

fn non_empty_targets(targets: Vec<Uuid>) -> Result<Vec<Uuid>, PluginCommandError> {
    if targets.is_empty() {
        Err(PluginCommandError::failed(
            "selected pane-padding scope contains no open panes",
        ))
    } else {
        Ok(targets)
    }
}

/// Async service route captured from the issuing command. Detached configure
/// work holds this, never the command's context or its host route.
type ConfigureRoute = bmux_plugin::AsyncServiceClient;

fn route_error(error: impl std::fmt::Display) -> PluginCommandError {
    PluginCommandError::failed(error.to_string())
}

async fn padding_target_panes(
    route: &mut ConfigureRoute,
    session: Option<Uuid>,
) -> Result<Vec<Uuid>, PluginCommandError> {
    pane_runtime_state::client::padding_target_panes(route, session)
        .await
        .map_err(route_error)?
        .map_err(|error| {
            PluginCommandError::failed(format!("padding targets unavailable: {error:?}"))
        })
}

async fn resolve_scope(
    route: &mut ConfigureRoute,
    windows_available: bool,
    session_id: SessionId,
    pane_id: Uuid,
    scope: ConfigureScope,
) -> Result<Vec<Uuid>, PluginCommandError> {
    let targets = match scope {
        ConfigureScope::Pane => vec![pane_id],
        ConfigureScope::Session => padding_target_panes(route, Some(session_id.0)).await?,
        ConfigureScope::All | ConfigureScope::Global => padding_target_panes(route, None).await?,
        ConfigureScope::Window => {
            if !windows_available {
                return Err(PluginCommandError::unavailable(
                    "current-window scope requires the windows plugin",
                ));
            }
            bmux_tabs_plugin_api::tabs_state::client::active_tab_panes(route)
                .await
                .map_err(|error| {
                    PluginCommandError::failed(format!("window target lookup failed: {error}"))
                })?
                .map_err(|error| {
                    PluginCommandError::failed(format!("window target unavailable: {error:?}"))
                })?
                .pane_ids
        }
    };
    non_empty_targets(targets)
}

fn padding_settings_value(
    existing: Option<&bmux_toml::Value>,
    spec: PanePaddingSpec,
) -> bmux_toml::Value {
    let mut settings = existing
        .and_then(bmux_toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    let mut padding = settings
        .remove("padding")
        .and_then(|value| value.as_table().cloned())
        .unwrap_or_default();
    padding.insert(
        "left".to_string(),
        bmux_toml::Value::Integer(i64::from(spec.left)),
    );
    padding.insert(
        "right".to_string(),
        bmux_toml::Value::Integer(i64::from(spec.right)),
    );
    padding.insert(
        "top".to_string(),
        bmux_toml::Value::Integer(i64::from(spec.top)),
    );
    padding.insert(
        "bottom".to_string(),
        bmux_toml::Value::Integer(i64::from(spec.bottom)),
    );
    if let Some(value) = spec.max_content_width {
        padding.insert(
            "max_content_width".to_string(),
            bmux_toml::Value::Integer(i64::from(value)),
        );
    }
    if let Some(value) = spec.max_content_height {
        padding.insert(
            "max_content_height".to_string(),
            bmux_toml::Value::Integer(i64::from(value)),
        );
    }
    padding.insert(
        "horizontal_alignment".to_string(),
        bmux_toml::Value::String(spec.horizontal_alignment.as_str().to_string()),
    );
    padding.insert(
        "vertical_alignment".to_string(),
        bmux_toml::Value::String(spec.vertical_alignment.as_str().to_string()),
    );
    settings.insert("padding".to_string(), bmux_toml::Value::Table(padding));
    bmux_toml::Value::Table(settings)
}

fn set_padding_document(
    source: &str,
    spec: PanePaddingSpec,
) -> Result<bmux_toml::edit::Document, PluginCommandError> {
    let mut document = if source.trim().is_empty() {
        bmux_toml::edit::Document::new()
    } else {
        source
            .parse::<bmux_toml::edit::Document>()
            .map_err(|error| {
                PluginCommandError::failed(format!("cannot parse bmux.toml: {error}"))
            })?
    };
    let padding = &mut document["plugins"]["settings"]["bmux.pane_runtime"]["padding"];
    padding["left"] = bmux_toml::edit::value(i64::from(spec.left));
    padding["right"] = bmux_toml::edit::value(i64::from(spec.right));
    padding["top"] = bmux_toml::edit::value(i64::from(spec.top));
    padding["bottom"] = bmux_toml::edit::value(i64::from(spec.bottom));
    if let Some(value) = spec.max_content_width {
        padding["max_content_width"] = bmux_toml::edit::value(i64::from(value));
    } else {
        padding.remove("max_content_width");
    }
    if let Some(value) = spec.max_content_height {
        padding["max_content_height"] = bmux_toml::edit::value(i64::from(value));
    } else {
        padding.remove("max_content_height");
    }
    padding["horizontal_alignment"] = bmux_toml::edit::value(spec.horizontal_alignment.as_str());
    padding["vertical_alignment"] = bmux_toml::edit::value(spec.vertical_alignment.as_str());
    Ok(document)
}

fn config_path(context: &NativeCommandContext) -> PathBuf {
    context
        .connection
        .probe_config_file("bmux.toml")
        .unwrap_or_else(|| PathBuf::from(&context.connection.config_dir).join("bmux.toml"))
}

fn atomic_replace(path: &Path, contents: &[u8]) -> Result<(), PluginCommandError> {
    let parent = path
        .parent()
        .ok_or_else(|| PluginCommandError::failed("invalid config path"))?;
    switchy_fs::sync::create_dir_all(parent).map_err(|error| {
        PluginCommandError::failed(format!("cannot create config dir: {error}"))
    })?;
    #[cfg(test)]
    let temporary = TEST_ATOMIC_TEMP_PATH
        .with(|slot| slot.borrow_mut().take())
        .unwrap_or_else(|| parent.join(format!(".bmux.toml.{}.tmp", crate::ids::new_uuid())));
    #[cfg(not(test))]
    let temporary = parent.join(format!(".bmux.toml.{}.tmp", crate::ids::new_uuid()));
    let result = (|| {
        let mut file = switchy_fs::sync::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .map_err(|error| {
                PluginCommandError::failed(format!("cannot create config temp file: {error}"))
            })?;
        file.write_all(contents)
            .and_then(|()| file.sync_all())
            .map_err(|error| PluginCommandError::failed(format!("cannot flush config: {error}")))?;
        switchy_fs::sync::rename(&temporary, path)
            .map_err(|error| PluginCommandError::failed(format!("cannot replace config: {error}")))
    })();
    if result.is_err() {
        let _ = switchy_fs::sync::remove_file(&temporary);
    }
    result
}

async fn persist_and_install_global_padding(
    path: &Path,
    original: &[u8],
    edited: &[u8],
    install: impl std::future::Future<Output = Result<(), PluginCommandError>>,
) -> Result<(), PluginCommandError> {
    atomic_replace(path, edited)?;
    if let Err(error) = install.await {
        atomic_replace(path, original).map_err(|rollback| {
            PluginCommandError::failed(format!(
                "{error}; additionally failed restoring bmux.toml: {rollback}"
            ))
        })?;
        return Err(error);
    }
    Ok(())
}

fn verify_config_unchanged(path: &Path, original: &[u8]) -> Result<(), PluginCommandError> {
    if switchy_fs::sync::read(path).unwrap_or_default() == original {
        Ok(())
    } else {
        Err(PluginCommandError::failed(
            "bmux.toml changed while pane padding was being applied",
        ))
    }
}

async fn install_global_padding(
    route: &mut ConfigureRoute,
    plugin_settings: Option<&bmux_toml::Value>,
    path: &Path,
    spec: PanePaddingSpec,
) -> Result<(), PluginCommandError> {
    let settings = padding_settings_value(plugin_settings, spec);
    crate::padding::PanePaddingConfig::parse(Some(&settings))
        .map_err(PluginCommandError::invalid_arguments)?;
    let original = switchy_fs::sync::read(path).unwrap_or_default();
    let source = String::from_utf8(original.clone())
        .map_err(|_| PluginCommandError::failed("bmux.toml is not valid UTF-8"))?;
    let edited = set_padding_document(&source, spec)?
        .to_string()
        .into_bytes();
    verify_config_unchanged(path, &original)?;
    persist_and_install_global_padding(path, &original, &edited, async {
        pane_runtime_commands::client::set_global_pane_padding(route, preview_spec(spec))
            .await
            .map_err(route_error)?
            .map_err(|error| {
                PluginCommandError::failed(format!(
                    "failed installing live pane padding: {error:?}"
                ))
            })
    })
    .await
}

const NUMERIC_PREVIEW_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(60);

fn numeric_preview_deadline(
    now: bmux_plugin_sdk::rt::time::Instant,
) -> bmux_plugin_sdk::rt::time::Instant {
    now + NUMERIC_PREVIEW_DEBOUNCE
}

fn is_numeric_configure_field(field_id: &str) -> bool {
    matches!(
        field_id,
        "left" | "right" | "top" | "bottom" | "max-content-width" | "max-content-height"
    )
}

fn preview_feedback(states: &[PanePaddingState]) -> String {
    let Some(first) = states.first() else {
        return "Targets: 0 panes".to_string();
    };
    let mixed = states
        .iter()
        .skip(1)
        .any(|state| state.effective != first.effective);
    let constrained = states
        .iter()
        .filter(|state| state.effective_content_rect != state.base_content_rect)
        .count();
    let clamped = states
        .iter()
        .filter(|state| {
            state
                .effective_content_rect
                .as_ref()
                .is_some_and(|rect| rect.w <= 1 || rect.h <= 1)
        })
        .count();
    format!(
        "Targets: {} pane{} | {} constrained | {} unchanged | {} clamped | Values: {}",
        states.len(),
        if states.len() == 1 { "" } else { "s" },
        constrained,
        states.len().saturating_sub(constrained),
        clamped,
        if mixed { "mixed" } else { "uniform" },
    )
}

/// Cancels an open preview through the captured route unless disarmed.
pub(crate) struct PreviewCancelGuard {
    route: Option<ConfigureRoute>,
    token: Uuid,
}

impl PreviewCancelGuard {
    pub(crate) const fn new(route: ConfigureRoute, token: Uuid) -> Self {
        Self {
            route: Some(route),
            token,
        }
    }

    fn disarm(&mut self) {
        self.route = None;
    }
}

impl Drop for PreviewCancelGuard {
    fn drop(&mut self) {
        let Some(mut route) = self.route.take() else {
            return;
        };
        let token = self.token;
        if bmux_plugin_sdk::rt::runtime_available() {
            drop(bmux_plugin_sdk::rt::spawn(async move {
                let result =
                    pane_runtime_commands::client::cancel_pane_padding_preview(&mut route, token)
                        .await;
                if !matches!(result, Ok(Ok(_))) {
                    switchy_log::warn!(?result, "abandoned pane padding preview requires recovery");
                }
            }));
        } else {
            switchy_log::warn!("abandoned pane padding preview requires recovery");
        }
    }
}

fn preview_spec(spec: PanePaddingSpec) -> pane_runtime_state::PanePaddingSpec {
    crate::padding_api::spec_to_api(spec)
}

fn rect_size(rect: Option<&pane_runtime_state::PanePaddingRect>) -> String {
    rect.map_or_else(|| "?".to_string(), |rect| format!("{}x{}", rect.w, rect.h))
}

/// Open the live configurator. Everything the detached transaction needs is
/// gathered here while this command's host route is live; the transaction then
/// holds only the captured async route, so it never blocks on a route the
/// attach loop serves only while a command runs, and it outlives the command.
///
/// The command runs on the attachment's kept frontend instance
/// (`host-instance`), whose activation holds the attachment's prompt and
/// action ports; the prompt is submitted through them before the command
/// returns, so a host that supplied none refuses the command.
///
/// The host carries the command's async route into the command's callback
/// entry, so it is captured inside one (`blocking_entered`).
async fn configure(
    host: &crate::runtime::PaneRuntimeHost,
    frontend: &ActivationPorts,
    cx: &Call,
    context: NativeCommandContext,
) -> Result<(), PluginCommandError> {
    let (prompt, actions) = frontend.ports().map_err(|error| {
        PluginCommandError::unavailable(format!(
            "pane padding configurator needs an attachment's prompt host: {}",
            error.message
        ))
    })?;
    let route = cx
        .blocking_entered("pane-padding-configure-route", || {
            bmux_plugin::capture_async_command_route(bmux_plugin::ASYNC_SERVICE_ROUTE_V1)
        })
        .await?
        .map_err(|error| {
            PluginCommandError::unavailable(format!(
                "pane padding configurator requires an attach service route: {error}"
            ))
        })?
        .with_backpressure();
    if !bmux_plugin_sdk::rt::runtime_available() {
        return Err(PluginCommandError::unavailable(
            "pane padding configurator requires the attach runtime",
        ));
    }
    let context = &context;
    let session_id = selected_session(host, context).await?;
    let explicit_pane = target_pane(&context.arguments)?;
    let mut client = ServiceCallerDispatchClient::new_async(context);
    let current =
        pane_runtime_state::client::pane_padding(&mut client, session_id.0, explicit_pane)
            .await
            .map_err(|error| {
                PluginCommandError::failed(format!("pane padding lookup failed: {error}"))
            })?
            .map_err(|error| {
                PluginCommandError::failed(format!("pane padding unavailable: {error:?}"))
            })?;
    let pane_id = current.pane_id;
    let initial_spec = crate::padding_api::spec_from_api(&current.effective)
        .map_err(PluginCommandError::failed)?;
    let windows_available = context
        .available_capabilities
        .iter()
        .any(|capability| capability == "bmux.tabs.read");
    let target_summary = format!(
        "Targets: 1 pane | Outer: {} | Base: {} | Content/PTY: {} | Source: {}",
        rect_size(current.outer_rect.as_ref()),
        rect_size(current.base_content_rect.as_ref()),
        rect_size(current.effective_content_rect.as_ref()),
        match current.source.as_str() {
            "runtime_override" => "runtime override",
            other => other,
        },
    );
    let started = pane_runtime_commands::client::begin_pane_padding_preview(
        &mut client,
        vec![pane_id],
        preview_spec(initial_spec),
    )
    .await
    .map_err(|error| PluginCommandError::failed(format!("padding preview failed: {error}")))?
    .map_err(|error| PluginCommandError::failed(format!("padding preview rejected: {error:?}")))?;
    // Armed until the transaction settles; dropping it (including on a failed
    // submission below) cancels the preview through the async route.
    let guard = PreviewCancelGuard::new(route.clone(), started.token);
    cx.set_status_message(preview_feedback(&started.panes));
    let request = configure_request(initial_spec, windows_available, Some(target_summary));
    let (event_tx, events) = switchy_async::sync::mpsc::channel(CONFIGURE_EVENT_CAPACITY);
    let responses = prompt
        .submit_with_events(request, Some(event_tx))
        .map_err(|error| PluginCommandError::unavailable(error.to_string()))?;
    let transaction = ConfigureTransaction {
        route,
        actions,
        guard,
        token: started.token,
        session_id,
        pane_id,
        windows_available,
        spec: initial_spec,
        targets: vec![pane_id],
        scope: ConfigureScope::Pane,
        refresh: false,
        plugin_settings: context.settings.clone(),
        config_path: config_path(context),
    };
    drop(bmux_plugin_sdk::rt::spawn(
        transaction.run(responses, events),
    ));
    Ok(())
}

/// Live form changes the configurator may leave unread before the prompt
/// host treats it as gone.
const CONFIGURE_EVENT_CAPACITY: usize = 64;

/// One configurator session after its command returned.
struct ConfigureTransaction {
    route: ConfigureRoute,
    /// Reports the applied result as a command of its own.
    actions: ActionDispatchPort,
    guard: PreviewCancelGuard,
    token: Uuid,
    session_id: SessionId,
    pane_id: Uuid,
    windows_available: bool,
    spec: PanePaddingSpec,
    targets: Vec<Uuid>,
    scope: ConfigureScope,
    refresh: bool,
    plugin_settings: Option<bmux_toml::Value>,
    config_path: PathBuf,
}

impl ConfigureTransaction {
    async fn run(
        mut self,
        mut responses: switchy_async::sync::oneshot::Receiver<PromptResponse>,
        mut events: switchy_async::sync::mpsc::BoundedReceiver<PromptEvent>,
    ) {
        let mut events_open = true;
        let mut pending_numeric: Option<(String, BTreeMap<String, PromptFormValue>)> = None;
        let mut numeric_debounce =
            Box::pin(bmux_plugin_sdk::rt::time::sleep(std::time::Duration::MAX));
        loop {
            switchy_async::select! {
                response = &mut responses => {
                    // `inject_yields` cannot see inside `select!`: these yield by hand.
                    switchy_async::task::yield_after(self.finish(response.ok())).await;
                    return;
                }
                () = &mut numeric_debounce, if pending_numeric.is_some() => {
                    let Some((field_id, values)) = pending_numeric.take() else {
                        continue;
                    };
                    let Ok(parsed_spec) = spec_from_form(&values, self.spec) else {
                        continue;
                    };
                    let next_spec = apply_linked_edge(&values, &field_id, parsed_spec);
                    if switchy_async::task::yield_after(self.update(self.targets.clone(), next_spec)).await {
                        self.spec = next_spec;
                    }
                }
                event = events.recv(), if events_open => {
                    let Some(event) = event else {
                        events_open = false;
                        continue;
                    };
                    let PromptEvent::FormChanged { field_id, values, .. } = event else {
                        continue;
                    };
                    if is_numeric_configure_field(&field_id) {
                        pending_numeric = Some((field_id, values));
                        numeric_debounce.set(bmux_plugin_sdk::rt::time::sleep_until(
                            numeric_preview_deadline(bmux_plugin_sdk::rt::time::Instant::now()),
                        ));
                        continue;
                    }
                    pending_numeric = None;
                    switchy_async::task::yield_after(self.form_changed(&field_id, &values)).await;
                }
            }
        }
    }

    async fn form_changed(&mut self, field_id: &str, values: &BTreeMap<String, PromptFormValue>) {
        let Ok(parsed_spec) = spec_from_form(values, self.spec) else {
            return;
        };
        let next_spec = apply_linked_edge(values, field_id, parsed_spec);
        let next_scope = single_value(values, "scope")
            .and_then(|value| ConfigureScope::parse(value).ok())
            .unwrap_or(self.scope);
        let next_refresh = bool_value(values, "refresh-targets").unwrap_or(self.refresh);
        let next_targets = if next_scope == self.scope && next_refresh == self.refresh {
            self.targets.clone()
        } else {
            let Ok(resolved) = self.resolve(next_scope).await else {
                return;
            };
            resolved
        };
        if self.update(next_targets.clone(), next_spec).await {
            self.scope = next_scope;
            self.refresh = next_refresh;
            self.spec = next_spec;
            self.targets = next_targets;
        }
    }

    async fn resolve(&mut self, scope: ConfigureScope) -> Result<Vec<Uuid>, PluginCommandError> {
        resolve_scope(
            &mut self.route,
            self.windows_available,
            self.session_id,
            self.pane_id,
            scope,
        )
        .await
    }

    async fn update(&mut self, targets: Vec<Uuid>, spec: PanePaddingSpec) -> bool {
        // Awaited outside `matches!`, where `inject_yields` can see it.
        let updated = pane_runtime_commands::client::update_pane_padding_preview(
            &mut self.route,
            self.token,
            targets,
            preview_spec(spec),
        )
        .await;
        matches!(updated, Ok(Ok(_)))
    }

    async fn cancel(&mut self) -> bool {
        let cancelled =
            pane_runtime_commands::client::cancel_pane_padding_preview(&mut self.route, self.token)
                .await;
        matches!(cancelled, Ok(Ok(_)))
    }

    async fn finish(mut self, response: Option<PromptResponse>) {
        let outcome = if let Some(PromptResponse::Submitted(PromptValue::Form(values))) = response {
            self.apply(&values).await.map(|()| true)
        } else {
            self.cancel().await;
            Ok(false)
        };
        // Every path above settled the preview explicitly.
        self.guard.disarm();
        match outcome {
            // Report the applied result as its own command: this transaction's
            // command has returned, so it has no outcome to record into.
            Ok(true) => {
                let show = format!(
                    "plugin:bmux.pane_runtime:pane-padding-show --pane-id {}",
                    self.pane_id
                );
                if let Err(error) = self.actions.dispatch(show) {
                    switchy_log::warn!(%error, "applied pane padding could not be reported");
                }
            }
            Ok(false) => {}
            Err(error) => {
                switchy_log::warn!(%error, "pane padding configuration was not applied");
            }
        }
    }

    async fn apply(
        &mut self,
        values: &BTreeMap<String, PromptFormValue>,
    ) -> Result<(), PluginCommandError> {
        let final_spec = spec_from_form(values, self.spec).unwrap_or(self.spec);
        let final_scope = single_value(values, "scope")
            .and_then(|value| ConfigureScope::parse(value).ok())
            .unwrap_or(self.scope);
        let final_targets = match self.resolve(final_scope).await {
            Ok(targets) => targets,
            Err(_) => self.targets.clone(),
        };
        if (final_targets != self.targets || final_spec != self.spec)
            && !self.update(final_targets.clone(), final_spec).await
        {
            self.cancel().await;
            return Err(PluginCommandError::failed(
                "final pane padding preview update was rejected",
            ));
        }
        let lifetime = if single_value(values, "lifetime") == Some("snapshot") {
            pane_runtime_commands::PanePaddingPersistence::Snapshot
        } else {
            pane_runtime_commands::PanePaddingPersistence::Runtime
        };
        if bool_value(values, "use-declarative") == Some(true) {
            if self.cancel().await {
                pane_runtime_commands::client::clear_pane_padding_overrides(
                    &mut self.route,
                    final_targets,
                )
                .await
                .map_err(route_error)?
                .map_err(|error| {
                    PluginCommandError::failed(format!("clearing overrides failed: {error:?}"))
                })?;
            }
        } else if final_scope == ConfigureScope::Global {
            if self.cancel().await {
                install_global_padding(
                    &mut self.route,
                    self.plugin_settings.as_ref(),
                    &self.config_path,
                    final_spec,
                )
                .await?;
            }
        } else {
            pane_runtime_commands::client::commit_pane_padding_preview(
                &mut self.route,
                self.token,
                lifetime,
            )
            .await
            .map_err(route_error)?
            .map_err(|error| {
                PluginCommandError::failed(format!("padding commit failed: {error:?}"))
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_sdk::{COMMAND_OUTCOME_STATUS_MESSAGE_KEY, NativeCommandInvocationSource};
    use switchy_fs::sync as fs;

    #[test]
    fn attach_outcome_records_status_without_cli_output_path() {
        let state = PanePaddingState {
            session_id: crate::ids::new_uuid(),
            pane_id: crate::ids::new_uuid(),
            declarative: bmux_pane_runtime_plugin_api::pane_runtime_state::PanePaddingSpec {
                left: 0,
                right: 0,
                top: 0,
                bottom: 0,
                max_content_width: None,
                max_content_height: None,
                horizontal_alignment: "left".to_string(),
                vertical_alignment: "top".to_string(),
            },
            matched_rule_index: None,
            runtime_override: None,
            effective: bmux_pane_runtime_plugin_api::pane_runtime_state::PanePaddingSpec {
                left: 1,
                right: 1,
                top: 0,
                bottom: 0,
                max_content_width: Some(80),
                max_content_height: None,
                horizontal_alignment: "center".to_string(),
                vertical_alignment: "top".to_string(),
            },
            source: "global".to_string(),
            outer_rect: None,
            base_content_rect: None,
            effective_content_rect: None,
            persist_runtime_overrides: true,
        };
        let context = test_context(NativeCommandInvocationSource::AttachKeybinding);
        let cx = Call::detached().with_outcome();

        emit_result(&cx, &context, state);

        assert_eq!(
            cx.outcome_metadata()
                .get(COMMAND_OUTCOME_STATUS_MESSAGE_KEY)
                .and_then(serde_json::Value::as_str),
            Some("pane padding: edges 1/1/0/0, max 80xnone, align center/top")
        );
    }

    fn test_context(invocation_source: NativeCommandInvocationSource) -> NativeCommandContext {
        use bmux_plugin_sdk::{
            CURRENT_PLUGIN_ABI_VERSION, CURRENT_PLUGIN_API_VERSION, HostConnectionInfo,
            HostMetadata,
        };
        NativeCommandContext {
            host_service_port: None,
            plugin_id: "bmux.pane_runtime".to_string(),
            command: "pane-padding-show".to_string(),
            arguments: Vec::new(),
            required_capabilities: Vec::new(),
            provided_capabilities: Vec::new(),
            services: Vec::new(),
            available_capabilities: Vec::new(),
            enabled_plugins: Vec::new(),
            plugin_search_roots: Vec::new(),
            registered_plugins: Vec::new(),
            active_keybindings: Vec::new(),
            host: HostMetadata {
                product_name: "bmux".to_string(),
                product_version: "test".to_string(),
                plugin_api_version: CURRENT_PLUGIN_API_VERSION,
                plugin_abi_version: CURRENT_PLUGIN_ABI_VERSION,
            },
            connection: HostConnectionInfo {
                config_dir: "/tmp".to_string(),
                config_dir_candidates: Vec::new(),
                runtime_dir: "/tmp".to_string(),
                data_dir: "/tmp".to_string(),
                state_dir: "/tmp".to_string(),
            },
            settings: None,
            plugin_settings_map: std::collections::BTreeMap::new(),
            caller_client_id: None,
            invocation_source,
            host_kernel_bridge: None,
        }
    }

    #[test]
    fn preview_feedback_reports_mixed_constraint_and_clamp_counts() {
        let session_id = crate::ids::new_uuid();
        let first = crate::padding_api::RuntimePanePaddingState {
            session_id,
            pane_id: crate::ids::new_uuid(),
            declarative: PanePaddingSpec::default(),
            matched_rule_index: None,
            runtime_override: None,
            effective: PanePaddingSpec::default(),
            outer_rect: bmux_attach_layout_protocol::AttachRect {
                x: 0,
                y: 0,
                w: 100,
                h: 40,
            },
            base_content_rect: bmux_attach_layout_protocol::AttachRect {
                x: 1,
                y: 1,
                w: 98,
                h: 38,
            },
            effective_content_rect: bmux_attach_layout_protocol::AttachRect {
                x: 1,
                y: 1,
                w: 98,
                h: 38,
            },
            persist_runtime_overrides: true,
        };
        let second = crate::padding_api::RuntimePanePaddingState {
            pane_id: crate::ids::new_uuid(),
            effective: PanePaddingSpec {
                left: 20,
                ..PanePaddingSpec::default()
            },
            effective_content_rect: bmux_attach_layout_protocol::AttachRect {
                x: 20,
                y: 1,
                w: 1,
                h: 38,
            },
            ..first
        };

        let feedback = preview_feedback(&[first.into_api(), second.into_api()]);

        assert_eq!(
            feedback,
            "Targets: 2 panes | 1 constrained | 1 unchanged | 1 clamped | Values: mixed"
        );
    }

    fn test_route() -> (
        ConfigureRoute,
        switchy_async::sync::mpsc::BoundedReceiver<bmux_plugin::AsyncServiceRequest>,
    ) {
        let (sender, receiver) = switchy_async::sync::mpsc::channel(4);
        (
            bmux_plugin::AsyncServiceClient::bind(bmux_plugin::ASYNC_SERVICE_ROUTE_V1, sender)
                .unwrap(),
            receiver,
        )
    }

    #[switchy_async::test]
    async fn dropped_preview_guard_cancels_through_the_captured_route() {
        let (route, mut requests) = test_route();
        let token = crate::ids::new_uuid();

        drop(PreviewCancelGuard::new(route, token));

        let request = requests.recv().await.expect("cancel request");
        assert_eq!(request.interface_id, "pane-runtime-commands");
        assert_eq!(request.operation, "cancel-pane-padding-preview");
        let args = bmux_plugin_sdk::decode_service_message::<
            crate::handlers::padding::PreviewTokenArgs,
        >(&request.payload)
        .unwrap();
        assert_eq!(args.token, token);
    }

    #[switchy_async::test]
    async fn disarmed_preview_guard_sends_nothing() {
        let (route, mut requests) = test_route();
        let mut guard = PreviewCancelGuard::new(route, crate::ids::new_uuid());
        guard.disarm();
        drop(guard);
        switchy_async::task::yield_now().await;
        assert!(requests.try_recv().is_err());
    }

    #[switchy_async::test]
    async fn numeric_preview_deadline_waits_for_the_settle_window() {
        let start = bmux_plugin_sdk::rt::time::Instant::now();
        let deadline = numeric_preview_deadline(start);
        assert_eq!(deadline.duration_since(start), NUMERIC_PREVIEW_DEBOUNCE);
        bmux_plugin_sdk::rt::time::sleep_until(deadline).await;
        assert!(bmux_plugin_sdk::rt::time::Instant::now() >= deadline);
    }

    #[test]
    fn external_global_config_edit_is_rejected() {
        let temp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = temp.path().join("bmux.toml");
        let original = b"# original\n";
        fs::write(&path, original).unwrap();
        fs::write(&path, b"# externally changed\n").unwrap();

        let error = verify_config_unchanged(&path, original).expect_err("conflict must fail");

        assert!(error.to_string().contains("changed while pane padding"));
        assert_eq!(fs::read(&path).unwrap(), b"# externally changed\n");
    }

    #[test]
    fn missing_global_config_creates_focused_padding_table() {
        let edited = set_padding_document(
            "",
            PanePaddingSpec {
                left: 2,
                max_content_width: Some(90),
                ..PanePaddingSpec::default()
            },
        )
        .unwrap()
        .to_string();

        assert!(edited.contains("plugins = { settings ="));
        assert!(edited.contains("\"bmux.pane_runtime\""));
        assert!(edited.contains("padding = { left = 2"));
        assert!(edited.contains("max_content_width = 90"));
    }

    #[test]
    fn invalid_global_config_is_not_overwritten() {
        let temp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = temp.path().join("bmux.toml");
        let invalid = b"[plugins.settings\n";
        fs::write(&path, invalid).unwrap();

        let source = String::from_utf8(fs::read(&path).unwrap()).unwrap();
        set_padding_document(&source, PanePaddingSpec::default())
            .expect_err("invalid TOML must fail before persistence");

        assert_eq!(fs::read(&path).unwrap(), invalid);
    }

    #[test]
    fn temporary_write_failure_preserves_original_config() {
        let temp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = temp.path().join("bmux.toml");
        let original = b"# original\n";
        fs::write(&path, original).unwrap();
        let blocked_temp = temp.path().join("blocked-temp");
        fs::create_dir(&blocked_temp).unwrap();
        TEST_ATOMIC_TEMP_PATH.with(|slot| *slot.borrow_mut() = Some(blocked_temp));

        atomic_replace(&path, b"# edited\n").expect_err("temp creation must fail");

        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn atomic_replace_creates_and_replaces_config() {
        let temp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = temp.path().join("bmux.toml");

        atomic_replace(&path, b"first\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first\n");
        atomic_replace(&path, b"second\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second\n");
    }

    #[switchy_async::test]
    async fn global_padding_install_restores_file_when_live_install_fails() {
        let temp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = temp.path().join("bmux.toml");
        let original = b"# original\n";
        fs::write(&path, original).unwrap();

        let error = persist_and_install_global_padding(&path, original, b"# edited\n", async {
            Err(PluginCommandError::failed("injected install failure"))
        })
        .await
        .expect_err("install should fail");

        assert!(error.to_string().contains("injected install failure"));
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn global_padding_edit_preserves_unrelated_content() {
        let source = r#"# keep this comment
[ui]
status = true

[plugins.settings."bmux.pane_runtime".padding]
left = 9 # old value

[plugins.settings."bmux.other"]
enabled = true
"#;
        let spec = PanePaddingSpec {
            left: 2,
            right: 3,
            top: 1,
            bottom: 4,
            max_content_width: Some(100),
            horizontal_alignment: HorizontalAlignment::Center,
            ..PanePaddingSpec::default()
        };

        let edited = set_padding_document(source, spec).unwrap().to_string();

        assert!(edited.contains("# keep this comment"));
        assert!(edited.contains("[ui]"));
        assert!(edited.contains("[plugins.settings.\"bmux.other\"]"));
        assert!(edited.contains("left = 2"));
        assert!(edited.contains("max_content_width = 100"));
        assert!(edited.contains("horizontal_alignment = \"center\""));
    }

    #[test]
    fn form_limits_and_presets_produce_complete_specs() {
        let values = BTreeMap::from([
            (
                "preset".to_string(),
                PromptFormValue::Single("custom".to_string()),
            ),
            ("limit-width".to_string(), PromptFormValue::Bool(true)),
            (
                "max-content-width".to_string(),
                PromptFormValue::Integer(88),
            ),
            ("limit-height".to_string(), PromptFormValue::Bool(false)),
        ]);
        let spec = spec_from_form(&values, PanePaddingSpec::default()).unwrap();
        assert_eq!(spec.max_content_width, Some(88));
        assert_eq!(spec.max_content_height, None);

        let preset = BTreeMap::from([(
            "preset".to_string(),
            PromptFormValue::Single("presentation".to_string()),
        )]);
        let spec = spec_from_form(&preset, PanePaddingSpec::default()).unwrap();
        assert_eq!((spec.left, spec.right, spec.top, spec.bottom), (0, 0, 0, 0));
        assert_eq!(spec.max_content_width, Some(100));
        assert_eq!(spec.max_content_height, Some(34));
        assert_eq!(spec.horizontal_alignment, HorizontalAlignment::Center);
        assert_eq!(spec.vertical_alignment, VerticalAlignment::Center);

        let centered = BTreeMap::from([(
            "preset".to_string(),
            PromptFormValue::Single("centered-120".to_string()),
        )]);
        let spec = spec_from_form(&centered, PanePaddingSpec::default()).unwrap();
        assert_eq!(spec.max_content_width, Some(120));
        assert_eq!(spec.horizontal_alignment, HorizontalAlignment::Center);
    }

    #[test]
    fn configurator_debounces_only_numeric_fields() {
        for field in [
            "left",
            "right",
            "top",
            "bottom",
            "max-content-width",
            "max-content-height",
        ] {
            assert!(is_numeric_configure_field(field), "{field}");
        }
        for field in [
            "scope",
            "lifetime",
            "preset",
            "link-horizontal",
            "limit-width",
            "horizontal-alignment",
        ] {
            assert!(!is_numeric_configure_field(field), "{field}");
        }
    }

    #[test]
    fn form_linked_edges_follow_the_changed_field() {
        let values = BTreeMap::from([
            (
                "preset".to_string(),
                PromptFormValue::Single("custom".to_string()),
            ),
            ("link-horizontal".to_string(), PromptFormValue::Bool(true)),
            ("link-vertical".to_string(), PromptFormValue::Bool(true)),
            ("left".to_string(), PromptFormValue::Integer(7)),
            ("right".to_string(), PromptFormValue::Integer(2)),
            ("top".to_string(), PromptFormValue::Integer(3)),
            ("bottom".to_string(), PromptFormValue::Integer(9)),
        ]);

        let horizontal = apply_linked_edge(
            &values,
            "left",
            spec_from_form(&values, PanePaddingSpec::default()).unwrap(),
        );
        assert_eq!((horizontal.left, horizontal.right), (7, 7));

        let vertical = apply_linked_edge(
            &values,
            "bottom",
            spec_from_form(&values, PanePaddingSpec::default()).unwrap(),
        );
        assert_eq!((vertical.top, vertical.bottom), (9, 9));
    }

    #[test]
    fn form_omits_window_scope_when_windows_capability_is_missing() {
        fn scope_values(request: &PromptRequest) -> Vec<&str> {
            let bmux_plugin_sdk::PromptField::Form { sections, .. } = &request.field else {
                panic!("configure request must be a form");
            };
            let PromptFormFieldKind::SingleSelect { options, .. } = &sections[0].fields[0].kind
            else {
                panic!("scope must be a single select");
            };
            options.iter().map(|option| option.value.as_str()).collect()
        }

        let without_windows = configure_request(PanePaddingSpec::default(), false, None);
        let with_windows = configure_request(PanePaddingSpec::default(), true, None);
        assert!(!scope_values(&without_windows).contains(&"window"));
        assert!(scope_values(&with_windows).contains(&"window"));

        let bmux_plugin_sdk::PromptField::Form { sections, .. } = with_windows.field else {
            panic!("configure request must be a form");
        };
        assert!(
            sections[0]
                .fields
                .iter()
                .any(|field| field.id == "refresh-targets")
        );
    }

    #[test]
    fn status_text_reports_effective_edges_limits_and_alignment() {
        let state = PanePaddingState {
            session_id: crate::ids::new_uuid(),
            pane_id: crate::ids::new_uuid(),
            declarative: bmux_pane_runtime_plugin_api::pane_runtime_state::PanePaddingSpec {
                left: 0,
                right: 0,
                top: 0,
                bottom: 0,
                max_content_width: None,
                max_content_height: None,
                horizontal_alignment: "left".to_string(),
                vertical_alignment: "top".to_string(),
            },
            matched_rule_index: None,
            runtime_override: None,
            effective: bmux_pane_runtime_plugin_api::pane_runtime_state::PanePaddingSpec {
                left: 1,
                right: 2,
                top: 3,
                bottom: 4,
                max_content_width: Some(120),
                max_content_height: None,
                horizontal_alignment: "center".to_string(),
                vertical_alignment: "bottom".to_string(),
            },
            source: "runtime_override".to_string(),
            outer_rect: None,
            base_content_rect: None,
            effective_content_rect: None,
            persist_runtime_overrides: true,
        };

        assert_eq!(
            status_text(&state),
            "pane padding: edges 1/2/3/4, max 120xnone, align center/bottom"
        );
    }

    #[test]
    fn manifest_owns_nested_padding_commands_and_declares_arguments() {
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .expect("pane-runtime manifest parses");
        assert!(manifest.owns_namespaces.contains("pane-padding"));
        let commands = manifest
            .commands
            .iter()
            .map(|command| (command.name.as_str(), command))
            .collect::<std::collections::BTreeMap<_, _>>();
        for (name, leaf) in [
            ("pane-padding-show", "show"),
            ("pane-padding-set", "set"),
            ("pane-padding-reset", "reset"),
        ] {
            let command = commands.get(name).expect("padding command declared");
            assert_eq!(command.path, ["pane-padding", leaf]);
            assert!(command.expose_in_cli);
            assert!(
                command
                    .arguments
                    .iter()
                    .any(|argument| argument.name == "session")
            );
            assert!(
                command
                    .arguments
                    .iter()
                    .any(|argument| argument.name == "pane-id")
            );
        }
        let set = commands["pane-padding-set"];
        for argument in [
            "left",
            "right",
            "top",
            "bottom",
            "horizontal",
            "vertical",
            "all",
            "max-content-width",
            "max-content-height",
            "horizontal-alignment",
            "vertical-alignment",
        ] {
            assert!(set.arguments.iter().any(|entry| entry.name == argument));
        }
    }

    #[test]
    fn option_precedence_covers_axes_and_individual_edges() {
        let args = vec![
            "--all".into(),
            "1".into(),
            "--horizontal".into(),
            "2".into(),
            "--vertical=4".into(),
            "--left".into(),
            "3".into(),
            "--bottom=5".into(),
        ];
        let spec = set_spec(&args, PanePaddingSpec::default()).unwrap();
        assert_eq!((spec.left, spec.right, spec.top, spec.bottom), (3, 2, 4, 5));
    }

    #[test]
    fn session_selector_normalizes_uuid_name_and_rejects_blank() {
        let id = crate::ids::new_uuid();
        let by_id = session_selector(&[format!("--session={id}")])
            .unwrap()
            .expect("UUID selector");
        assert_eq!(by_id.id, Some(id));
        assert_eq!(by_id.name, None);
        let by_name = session_selector(&["--session".into(), "work".into()])
            .unwrap()
            .expect("name selector");
        assert_eq!(by_name.id, None);
        assert_eq!(by_name.name.as_deref(), Some("work"));
        assert!(session_selector(&["--session=  ".into()]).is_err());
        assert_eq!(session_selector(&[]).unwrap(), None);
    }

    #[test]
    fn target_and_numeric_arguments_are_normalized_and_validated() {
        let pane_id = crate::ids::new_uuid();
        assert_eq!(
            target_pane(&[format!("--pane-id={pane_id}")]).unwrap(),
            Some(pane_id)
        );
        assert!(target_pane(&["--pane-id".into(), "not-a-uuid".into()]).is_err());
        assert_eq!(
            parse_u16(&["--left=65535".into()], "left").unwrap(),
            Some(u16::MAX)
        );
        assert!(parse_u16(&["--left=-1".into()], "left").is_err());
        assert!(parse_limit(&["--max-content-width=0".into()], "max-content-width").is_err());
    }

    #[test]
    fn alignments_and_limits_update_complete_effective_spec() {
        let changed = set_spec(
            &[
                "--max-content-width=120".into(),
                "--max-content-height".into(),
                "40".into(),
                "--horizontal-alignment=center".into(),
                "--vertical-alignment".into(),
                "bottom".into(),
            ],
            PanePaddingSpec::default(),
        )
        .unwrap();
        assert_eq!(changed.max_content_width, Some(120));
        assert_eq!(changed.max_content_height, Some(40));
        assert_eq!(changed.horizontal_alignment, HorizontalAlignment::Center);
        assert_eq!(changed.vertical_alignment, VerticalAlignment::Bottom);
        assert!(set_spec(&["--horizontal-alignment=middle".into()], changed).is_err());
        assert!(set_spec(&["--vertical-alignment=middle".into()], changed).is_err());
    }

    #[test]
    fn none_clears_maximum_and_empty_set_is_rejected() {
        let spec = PanePaddingSpec {
            max_content_width: Some(100),
            ..PanePaddingSpec::default()
        };
        let changed = set_spec(&["--max-content-width=none".into()], spec).unwrap();
        assert_eq!(changed.max_content_width, None);
        assert!(set_spec(&[], spec).is_err());
    }
}
