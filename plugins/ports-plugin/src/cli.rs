//! `bmux ports list`, `bmux ports expose` and `bmux ports unexpose`, run in the
//! invoking CLI process against the server's ports plugin.
use crate::declaration::provides::{ports_commands, ports_state};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::prelude::NativeCommandContext;
use bmux_ports_plugin_api::ports_types::{Origin, PortsError, Sharing};

fn failed(what: &str, error: impl std::fmt::Display) -> author::Error {
    author::Error::failed(format!("{what}: {error}"))
}

/// The value after `--name`/`-n` style flags, or the `--name=value` form.
fn option<'a>(arguments: &'a [String], long: &str, short: Option<&str>) -> Option<&'a str> {
    let long_eq = format!("{long}=");
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        if argument == long || short.is_some_and(|short| argument == short) {
            return iter.next().map(String::as_str);
        }
        if let Some(value) = argument.strip_prefix(&long_eq) {
            return Some(value);
        }
    }
    None
}

/// Positional arguments: everything that is neither a flag nor a flag's value.
fn positionals<'a>(arguments: &'a [String], valued: &[&str]) -> Vec<&'a str> {
    let mut positionals = Vec::new();
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        if valued.contains(&argument.as_str()) {
            iter.next();
        } else if !argument.starts_with('-') {
            positionals.push(argument.as_str());
        }
    }
    positionals
}

const fn sharing_text(sharing: Sharing) -> &'static str {
    match sharing {
        Sharing::Local => "local",
        Sharing::FullDevices => "full-devices",
        Sharing::AllDevices => "all-devices",
    }
}

pub async fn list(cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
    let host = cx.require_host("ports-state/list-endpoints")?.clone();
    let state = ports_state::v1::Client::remote(host);
    let endpoints = state
        .list_endpoints()
        .await
        .map_err(|error| failed("list apps", error))?;
    if context
        .arguments
        .iter()
        .any(|argument| argument == "--json")
    {
        let json = serde_json::to_string_pretty(&endpoints)
            .map_err(|error| failed("encode apps", error))?;
        println!("{json}");
        return Ok(0);
    }
    let gateway = state
        .gateway()
        .await
        .map_err(|error| failed("read the gateway", error))?;
    if let Some(error) = &gateway.error {
        eprintln!("gateway: {error}");
    }
    if endpoints.is_empty() {
        println!(
            "no apps yet: start a server in a bmux pane, or `bmux ports expose PORT --name NAME`"
        );
        return Ok(0);
    }
    let width = endpoints
        .iter()
        .map(|endpoint| endpoint.url.as_deref().unwrap_or(&endpoint.name).len())
        .max()
        .unwrap_or(0);
    for endpoint in &endpoints {
        let reach = endpoint.url.as_deref().unwrap_or(&endpoint.name);
        let origin = match &endpoint.origin {
            Origin::Pane { command_line, .. } => {
                command_line.as_deref().unwrap_or("pane").to_owned()
            }
            Origin::Exposed => "exposed".to_owned(),
        };
        println!(
            "{reach:<width$}  -> {:<21}  {:<12}  {origin}",
            endpoint.address,
            sharing_text(endpoint.sharing),
        );
    }
    Ok(0)
}

pub async fn expose(cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
    let arguments = &context.arguments;
    let port = positionals(arguments, &["--name", "-n", "--sharing"])
        .first()
        .and_then(|port| port.parse::<u16>().ok())
        .ok_or_else(|| author::Error::failed("expose needs a PORT between 1 and 65535"))?;
    let name = option(arguments, "--name", Some("-n"))
        .ok_or_else(|| author::Error::failed("expose needs --name NAME"))?
        .to_owned();
    let sharing = match option(arguments, "--sharing", None) {
        None => None,
        Some("local") => Some(Sharing::Local),
        Some("full-devices") => Some(Sharing::FullDevices),
        Some("all-devices") => Some(Sharing::AllDevices),
        Some(other) => {
            return Err(author::Error::failed(format!(
                "--sharing is local, full-devices or all-devices, not {other:?}"
            )));
        }
    };
    let host = cx.require_host("ports-commands/expose")?.clone();
    let result = ports_commands::v1::Client::remote(host)
        .expose(port, name, sharing)
        .await
        .map_err(|error| failed("expose", error))?;
    match result {
        Ok(endpoint) => {
            let reach = endpoint.url.as_deref().unwrap_or(&endpoint.name);
            println!("{reach} -> {}", endpoint.address);
            Ok(0)
        }
        Err(error) => {
            eprintln!("{}", describe(&error));
            Ok(1)
        }
    }
}

pub async fn unexpose(cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
    let name = positionals(&context.arguments, &[])
        .first()
        .map(|name| (*name).to_owned())
        .ok_or_else(|| author::Error::failed("unexpose needs a NAME"))?;
    let host = cx.require_host("ports-commands/unexpose")?.clone();
    let result = ports_commands::v1::Client::remote(host)
        .unexpose(name)
        .await
        .map_err(|error| failed("unexpose", error))?;
    match result {
        Ok(()) => Ok(0),
        Err(error) => {
            eprintln!("{}", describe(&error));
            Ok(1)
        }
    }
}

fn describe(error: &PortsError) -> String {
    match error {
        PortsError::InvalidName { reason } => reason.clone(),
        PortsError::NameTaken { name } => format!("{name} already names another port"),
        PortsError::NotFound { name } => format!("no port was named {name} with expose"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn options_and_positionals_are_read_from_raw_arguments() {
        let arguments = args("3000 --name api --sharing local");
        assert_eq!(option(&arguments, "--name", Some("-n")), Some("api"));
        assert_eq!(option(&arguments, "--sharing", None), Some("local"));
        assert_eq!(
            positionals(&arguments, &["--name", "-n", "--sharing"]),
            ["3000"]
        );
        let arguments = args("-n web --name=ignored 8080");
        assert_eq!(option(&arguments, "--name", Some("-n")), Some("web"));
        assert_eq!(positionals(&arguments, &["--name", "-n"]), ["8080"]);
        assert_eq!(option(&args("--name=api"), "--name", None), Some("api"));
        assert_eq!(option(&args("--name"), "--name", None), None);
    }
}
