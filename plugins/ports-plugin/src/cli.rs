//! `bmux ports list`, `bmux ports expose` and `bmux ports unexpose`, run in the
//! invoking CLI process against the server's ports plugin, and `bmux ports
//! run`, which needs no server at all.
use crate::declaration::provides::{ports_commands, ports_state};
use crate::declaration::requires::saved_hosts_state;
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::prelude::NativeCommandContext;
use bmux_ports_model::{AppName, Label};
use bmux_ports_plugin_api::ports_types::{Origin, PortsError, ShareExpiry, Sharing};
use std::collections::BTreeSet;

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
        Sharing::Network => "network",
    }
}

pub async fn list(cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
    let host = cx.require_host("ports-state/list-endpoints")?.clone();
    let state = ports_state::v1::Client::remote(host.clone());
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
    let saved = saved_hosts_state::v1::Client::remote(host)
        .list_saved_hosts()
        .await
        // Without remote access, no saved host is known.
        .map(|hosts| hosts.into_iter().map(|host| host.alias).collect())
        .unwrap_or_default();
    let workspaces = endpoints.iter().map(|endpoint| endpoint.name.as_str());
    for workspace in shadowed_workspaces(workspaces, &saved) {
        let here = crate::gateway::this_host()
            .map_or_else(|| "<this machine>".to_owned(), |host| host.to_string());
        eprintln!(
            "warning: workspace '{workspace}' has a saved host's name, so \
             NAME.{workspace}.localhost reaches that host; reach this workspace's \
             apps as NAME.{workspace}.{here}.localhost, or rename one"
        );
    }
    Ok(0)
}

/// The workspaces among the apps `names` (`api.work`) that a saved host
/// alias in `saved` also names: their `NAME.WORKSPACE.localhost` reaches
/// the host.
fn shadowed_workspaces<'a>(
    names: impl IntoIterator<Item = &'a str>,
    saved: &BTreeSet<String>,
) -> BTreeSet<Label> {
    names
        .into_iter()
        .filter_map(|name| name.parse::<AppName>().ok()?.workspace)
        .filter(|workspace| saved.contains(workspace.as_str()))
        .collect()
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
        Some("network") => Some(Sharing::Network),
        Some(other) => {
            return Err(author::Error::failed(format!(
                "--sharing is local, full-devices, all-devices or network, not {other:?}"
            )));
        }
    };
    let udp = arguments.iter().any(|argument| argument == "--udp");
    let transport = udp.then_some(bmux_ports_plugin_api::ports_types::Transport::Udp);
    let host = cx.require_host("ports-commands/expose")?.clone();
    let result = ports_commands::v1::Client::remote(host)
        .expose(port, name, sharing, transport)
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

fn share_error(error: &bmux_ports_plugin_api::ports_types::ShareError) -> String {
    use bmux_ports_plugin_api::ports_types::ShareError;
    match error {
        ShareError::NotConfigured => "sharing is turned off: relay is empty under \
             [plugins.settings.\"bmux.ports\".share]"
            .to_owned(),
        ShareError::NoSuchApp { name } => format!("no app is named {name}"),
        ShareError::NotShared { name } => format!("{name} isn't shared"),
        ShareError::KeptLocal { name } => format!(
            "{name} is kept to this machine (sharing = local); expose it with other sharing to share it"
        ),
        ShareError::Ambiguous { name, candidates } => format!(
            "several workspaces have an app named {name}; give one of {}",
            candidates.join(", ")
        ),
        ShareError::Relay { reason } => format!("the relay: {reason}"),
    }
}

/// What visitors look like to the shared app: on stderr, so the link stays
/// the only line on stdout.
const SHARE_CLIENT_NOTE: &str = "note: visitors connect to the app from loopback and are named in \
     X-Forwarded-For; an app that trusts loopback connections themselves (Django INTERNAL_IPS, \
     PHP REMOTE_ADDR) treats every visitor as local";

/// When a share ends, for people: `until 15:04 UTC (in 2h)`.
fn until(expires_at: Option<u64>) -> String {
    let Some(at) = expires_at else {
        return "until unshared".to_owned();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let left = at.saturating_sub(now);
    let (hours, minutes) = (left / 3600, (left % 3600) / 60);
    if hours > 0 {
        format!("for {hours}h {minutes}m more")
    } else {
        format!("for {}m more", minutes.max(1))
    }
}

pub async fn share(cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
    let app = positionals(&context.arguments, &["--for"])
        .first()
        .copied()
        .ok_or_else(|| failed("ports share", "give an app's name"))?
        .to_owned();
    let no_expiry = context
        .arguments
        .iter()
        .any(|argument| argument == "--no-expiry");
    let expiry = match (option(&context.arguments, "--for", None), no_expiry) {
        (Some(_), true) => {
            return Err(failed("--no-expiry", "give --for or --no-expiry, not both"));
        }
        (None, true) => Some(ShareExpiry::Never),
        (None, false) => None,
        (Some(text), false) => Some(ShareExpiry::After {
            seconds: bmux_ports_model::grants::parse_duration(text).ok_or_else(|| {
                failed(
                    "--for",
                    format!("{text:?} is not a duration such as 30m, 2h or 7d"),
                )
            })?,
        }),
    };
    let host = cx.require_host("ports-commands/share")?.clone();
    let result = ports_commands::v1::Client::remote(host)
        .share(app, expiry)
        .await
        .map_err(|error| failed("share", error))?;
    match result {
        Ok(share) => {
            println!(
                "{} ({})",
                share.url.as_deref().unwrap_or("(no link yet)"),
                until(share.expires_at)
            );
            eprintln!("{SHARE_CLIENT_NOTE}");
            Ok(0)
        }
        Err(error) => {
            eprintln!("{}", share_error(&error));
            Ok(1)
        }
    }
}

pub async fn unshare(cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
    let app = positionals(&context.arguments, &[])
        .first()
        .copied()
        .ok_or_else(|| failed("ports unshare", "give an app's name"))?
        .to_owned();
    let host = cx.require_host("ports-commands/unshare")?.clone();
    let result = ports_commands::v1::Client::remote(host)
        .unshare(app)
        .await
        .map_err(|error| failed("unshare", error))?;
    match result {
        Ok(()) => Ok(0),
        Err(error) => {
            eprintln!("{}", share_error(&error));
            Ok(1)
        }
    }
}

pub async fn shares(cx: &Call, _context: &NativeCommandContext) -> author::Result<i32> {
    let host = cx.require_host("ports-commands/share-links")?.clone();
    // With their links where this caller may manage shares; without them
    // (a view-only device) where it may only look.
    let shares = match ports_commands::v1::Client::remote(host.clone())
        .share_links()
        .await
    {
        Ok(shares) => shares,
        Err(_) => ports_state::v1::Client::remote(host)
            .list_shares()
            .await
            .map_err(|error| failed("list shares", error))?,
    };
    if shares.is_empty() {
        println!("nothing is shared: `bmux ports share APP` makes a public link");
    }
    for share in shares {
        println!(
            "{:<20} {}  ({})",
            share.app,
            share.url.as_deref().unwrap_or("(no link shown)"),
            until(share.expires_at)
        );
    }
    Ok(0)
}

/// `bmux ports open NAME`: the app's URL through the gateway, opened with
/// this machine's opener (`open`, `xdg-open` or `start`). The URL is the
/// server's gateway, so this opens it on the machine running the command.
pub async fn open(cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
    let name = positionals(&context.arguments, &[])
        .first()
        .copied()
        .ok_or_else(|| failed("ports open", "give an app's name"))?
        .to_owned();
    let host = cx.require_host("ports-state/list-endpoints")?.clone();
    let endpoints = ports_state::v1::Client::remote(host)
        .list_endpoints()
        .await
        .map_err(|error| failed("list apps", error))?;
    let wanted: bmux_ports_model::AppName = name
        .parse()
        .map_err(|_| failed("ports open", format!("{name:?} is not an app name")))?;
    let endpoint = match bmux_ports_model::pick(
        endpoints
            .iter()
            .filter_map(|endpoint| Some((endpoint.name.parse().ok()?, endpoint))),
        &wanted,
    ) {
        bmux_ports_model::Pick::One(endpoint) => endpoint,
        bmux_ports_model::Pick::None => {
            return Err(failed("ports open", format!("no app is named {name}")));
        }
        bmux_ports_model::Pick::Several(names) => {
            return Err(failed(
                "ports open",
                crate::forward::several(&wanted, &names),
            ));
        }
    };
    let url = endpoint
        .url
        .clone()
        .ok_or_else(|| failed("ports open", "the gateway isn't running"))?;
    let mut opener = opener(&url);
    let status = opener
        .status()
        .map_err(|error| failed(&format!("open {url}"), error))?;
    if !status.success() {
        eprintln!("could not open {url}");
        return Ok(status.code().unwrap_or(1));
    }
    println!("{url}");
    Ok(0)
}

/// This system's command for opening a URL.
fn opener(url: &str) -> std::process::Command {
    #[cfg(target_os = "macos")]
    let opener = {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(windows)]
    let opener = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let opener = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    opener
}

/// `bmux ports run [--name NAME] [--] COMMAND...`: the name and the command.
fn run_arguments(arguments: &[String]) -> Result<(Option<String>, Vec<String>), String> {
    let mut name = None;
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        match argument.as_str() {
            "--" => break,
            "--name" | "-n" => {
                name = Some(iter.next().ok_or("--name needs a value")?.clone());
            }
            flag if flag.starts_with("--name=") => {
                name = Some(flag["--name=".len()..].to_owned());
            }
            _ => {
                let command: Vec<String> = std::iter::once(argument.clone())
                    .chain(iter.cloned())
                    .collect();
                return Ok((name, command));
            }
        }
    }
    let command: Vec<String> = iter.cloned().collect();
    if command.is_empty() {
        return Err("give a command to run, as in `bmux ports run -- npm run dev`".to_owned());
    }
    Ok((name, command))
}

/// Run a command with a free port in `PORT` and, with `--name`, the name in
/// [`bmux_ports_discovery::NAME_VARIABLE`] (see
/// [`bmux_ports_discovery::launch`]). In a bmux pane the server finds the
/// port as soon as the command listens, under that name (or its
/// directory's), and forgets it when the command ends.
pub fn run(context: &NativeCommandContext) -> author::Result<i32> {
    let (name, command) =
        run_arguments(&context.arguments).map_err(|error| failed("ports run", error))?;
    if let Some(name) = &name {
        bmux_ports_model::Label::new(name).map_err(|error| failed("--name", error))?;
    }
    bmux_ports_discovery::launch::exec(name.as_deref(), &command)
        .map_err(|error| failed(&format!("run {}", command[0]), error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspaces_named_like_a_saved_host_are_shadowed() {
        let saved = BTreeSet::from(["desk".to_owned(), "laptop".to_owned()]);
        let shadowed =
            shadowed_workspaces(["api.desk", "web.desk", "api.work", "desk", "docs"], &saved);
        let shadowed: Vec<&str> = shadowed.iter().map(Label::as_str).collect();
        assert_eq!(shadowed, ["desk"]);
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|&word| word.to_owned()).collect()
    }

    #[test]
    fn run_takes_a_name_then_the_command_verbatim() {
        assert_eq!(
            run_arguments(&strings(&["--name", "api", "--", "npm", "run", "dev"])),
            Ok((Some("api".to_owned()), strings(&["npm", "run", "dev"])))
        );
        // The command's own flags are its own, even ones that look like ours.
        assert_eq!(
            run_arguments(&strings(&["-n=x", "vite", "--name", "y"])),
            Ok((None, strings(&["-n=x", "vite", "--name", "y"])))
        );
        assert_eq!(
            run_arguments(&strings(&["--name=web", "vite", "--port", "1"])),
            Ok((Some("web".to_owned()), strings(&["vite", "--port", "1"])))
        );
        assert!(run_arguments(&strings(&["--name", "api"])).is_err());
        assert!(run_arguments(&strings(&["--"])).is_err());
    }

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
