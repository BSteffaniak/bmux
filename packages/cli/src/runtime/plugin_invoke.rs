//! `bmux plugin invoke`: call one operation of a plugin's BPDL service with
//! JSON.
//!
//! Generated providers take checked typed-stable frames. The plugin's own
//! manifest (the bundled definition's, or the packaged dylib's) carries each
//! provided interface's contract, and `bmux_plugin_schema::json_bridge`
//! converts the JSON request to the exact frame the operation expects and
//! the response back, refusing whatever the contract refuses. Nothing here
//! knows any plugin's domain.

use std::path::Path;

use bmux_error::{Context, Result, bail};
use bmux_plugin_schema::json_bridge::{ManifestService, manifest_service};

use super::plugin_runtime::RuntimeCommandState;
use crate::connection::{ConnectionContext, ConnectionPolicyScope, connect_with_context};

/// Parsed `plugin invoke` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InvokeArguments {
    pub plugin: String,
    pub interface: String,
    pub operation: String,
    /// The JSON request text; `None` sends `null` (an operation without
    /// parameters).
    pub payload: Option<String>,
}

const USAGE: &str =
    "usage: bmux plugin invoke <plugin> <interface> <operation> [JSON] [--payload-file PATH]";

/// Parse `<plugin> <interface> <operation> [JSON] [--payload-file PATH]`.
///
/// # Errors
/// Missing or extra positionals, an unknown flag, or both a JSON argument
/// and a payload file.
pub(super) fn parse_arguments(arguments: &[String]) -> Result<InvokeArguments> {
    let mut positionals = Vec::new();
    let mut payload_file = None;
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        if let Some(path) = argument.strip_prefix("--payload-file=") {
            payload_file = Some(path.to_owned());
        } else if argument == "--payload-file" {
            payload_file = Some(iter.next().context("--payload-file needs a path")?.clone());
        } else if argument == "--" {
            positionals.extend(iter.by_ref().cloned());
        } else if argument.starts_with("--") {
            bail!("unknown option `{argument}`\n{USAGE}");
        } else {
            positionals.push(argument.clone());
        }
    }
    let mut positionals = positionals.into_iter();
    let (Some(plugin), Some(interface), Some(operation)) =
        (positionals.next(), positionals.next(), positionals.next())
    else {
        bail!("{USAGE}");
    };
    let inline = positionals.next();
    if positionals.next().is_some() {
        bail!("too many arguments\n{USAGE}");
    }
    let payload = match (inline, payload_file) {
        (Some(_), Some(_)) => {
            bail!("pass the JSON request inline or with --payload-file, not both")
        }
        (Some(text), None) => Some(text),
        (None, Some(path)) => Some(
            switchy_fs::sync::read_to_string(Path::new(&path))
                .with_context(|| format!("failed reading payload file {path}"))?,
        ),
        (None, None) => None,
    };
    Ok(InvokeArguments {
        plugin,
        interface,
        operation,
        payload,
    })
}

/// The JSON request value of `payload` (`null` when absent).
fn request_json(payload: Option<&str>) -> Result<serde_json::Value> {
    payload.map_or(Ok(serde_json::Value::Null), |text| {
        serde_json::from_str(text).context("the request is not valid JSON")
    })
}

/// A prepared invocation: the route and the checked frame to send.
#[derive(Debug)]
pub(super) struct PreparedInvocation {
    pub service: ManifestService,
    pub frame: Vec<u8>,
}

/// Convert `request` for `operation` of `interface` using the contract in
/// `manifest_toml` and bind it to the contract's identity.
///
/// # Errors
/// The manifest lacks the service or its schema, or the contract refuses the
/// request.
pub(super) fn prepare(
    manifest_toml: &str,
    interface: &str,
    operation: &str,
    request: &serde_json::Value,
) -> Result<PreparedInvocation> {
    let service =
        manifest_service(manifest_toml, interface).map_err(|error| bmux_error::err!("{error}"))?;
    let payload = service
        .schema
        .encode_request(operation, request)
        .map_err(|error| {
            bmux_error::err!("request refused by `{interface}` `{operation}`: {error}")
        })?;
    let frame = bmux_plugin_sdk::service_contract::encode(interface, &service.contract, &payload)
        .map_err(|error| bmux_error::err!("{error}"))?;
    Ok(PreparedInvocation { service, frame })
}

/// The JSON of a checked response frame.
///
/// # Errors
/// The provider did not accept the contract, or the payload is not the
/// operation's response type.
pub(super) fn response_json(
    service: &ManifestService,
    operation: &str,
    response: &[u8],
) -> Result<serde_json::Value> {
    let accepted = bmux_plugin_sdk::service_contract::decode_response(response)
        .map_err(|error| bmux_error::err!("{error}"))?;
    service
        .schema
        .decode_response(operation, accepted)
        .map_err(|error| bmux_error::err!("unexpected response: {error}"))
}

/// The manifest the host registered for `plugin_id`: a bundled definition's
/// embedded manifest, or the packaged dylib's on disk.
fn plugin_manifest(state: &RuntimeCommandState, plugin_id: &str) -> Result<String> {
    let plugin = state.registry.get(plugin_id).with_context(|| {
        format!("plugin '{plugin_id}' was not found; run 'bmux plugin list' to inspect available plugins")
    })?;
    if plugin.bundled_static
        && let Some(manifest) = super::plugin_runtime::registered_bundled_manifest(plugin_id)?
    {
        return Ok(manifest);
    }
    switchy_fs::sync::read_to_string(&plugin.manifest_path).with_context(|| {
        format!(
            "failed reading the manifest of '{plugin_id}' at {}",
            plugin.manifest_path.display()
        )
    })
}

/// Run `plugin invoke` on the selected command state, for the plugin `caller`
/// or a person.
///
/// # Errors
/// Invalid arguments, an unknown plugin or service, a refused request, or a
/// failed invocation.
pub(super) fn run(
    state: &RuntimeCommandState,
    arguments: &[String],
    caller: Option<&str>,
) -> Result<i32> {
    let arguments = parse_arguments(arguments)?;
    let manifest = plugin_manifest(state, &arguments.plugin)?;
    let request = request_json(arguments.payload.as_deref())?;
    let prepared = prepare(
        &manifest,
        &arguments.interface,
        &arguments.operation,
        &request,
    )?;
    let target = state.connection_target().map(str::to_owned);
    let run = async {
        let mut client = connect_with_context(
            ConnectionPolicyScope::Normal,
            "bmux-plugin-invoke",
            ConnectionContext::new(target.as_deref()),
        )
        .await?;
        let kind = match prepared.service.kind {
            bmux_plugin_schema::ir::ServiceKind::Query => bmux_ipc::InvokeServiceKind::Query,
            _ => bmux_ipc::InvokeServiceKind::Command,
        };
        client
            .invoke_service_raw_as(
                caller,
                prepared.service.capability.clone(),
                kind,
                arguments.interface.clone(),
                arguments.operation.clone(),
                prepared.frame.clone(),
            )
            .await
            .map_err(|error| bmux_error::err!("{error}"))
    };
    let response = match switchy_async::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == switchy_async::RuntimeFlavor::MultiThread => {
            super::nested_wait::block_on_in_place(&handle, run)?
        }
        Ok(_) => bail!("plugin invoke requires a blocking execution context"),
        Err(_) => switchy_async::runtime::Builder::new_current_thread()
            .build()
            .context("failed building the invoke runtime")?
            .block_on(run)?,
    };
    let value = response_json(&prepared.service, &arguments.operation, &response)?;
    switchy_process::println!(
        "{}",
        serde_json::to_string_pretty(&value).context("failed rendering the response")?
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn parses_inline_and_file_payloads() {
        let parsed = parse_arguments(&args(&["p", "i/v1", "op", "{\"a\":1}"])).unwrap();
        assert_eq!(parsed.payload.as_deref(), Some("{\"a\":1}"));
        let parsed = parse_arguments(&args(&["p", "i/v1", "op"])).unwrap();
        assert_eq!(parsed.payload, None);
        assert!(parse_arguments(&args(&["p", "i/v1"])).is_err());
        assert!(parse_arguments(&args(&["p", "i", "op", "{}", "extra"])).is_err());
        assert!(parse_arguments(&args(&["p", "i", "op", "--nope"])).is_err());
        assert!(parse_arguments(&args(&["p", "i", "op", "{}", "--payload-file", "x"])).is_err());
        let parsed = parse_arguments(&args(&["p", "i", "op", "--", "-1"])).unwrap();
        assert_eq!(parsed.payload.as_deref(), Some("-1"));
    }

    #[test]
    fn absent_request_is_null() {
        assert_eq!(request_json(None).unwrap(), serde_json::Value::Null);
        assert!(request_json(Some("{")).is_err());
    }
}
