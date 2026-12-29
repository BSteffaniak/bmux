//! Cross-plugin use of the tab-bar plugin's typed services.
//!
//! The same implementation is linked statically or packaged as a thin
//! dynamic wrapper. Either way it reaches the tab bar only through the
//! BPDL-generated clients in `bmux_tab_bar_plugin_api`, dispatched through
//! the host services the host bound to the current invocation or
//! activation. The host attributes every call to the plugin that owns the
//! admitted scope, and the tab-bar plugin namespaces items by that id
//! (`example.native`), so ids here never clobber other plugins.

use bmux_plugin::{ServiceCaller, ServiceCallerDispatchClient, block_on_typed_dispatch};
use bmux_plugin_sdk::EXIT_USAGE;
use bmux_plugin_sdk::author::{Call, Subscription};
use bmux_plugin_sdk::definition::PluginHostServices;
use bmux_plugin_sdk::prelude::*;
use bmux_tab_bar_plugin_api::{
    notifications, question_answers::QuestionAnswer, questions, questions_list::Choice,
    status_items, status_items_list::Severity, status_items_state,
};
use std::sync::mpsc;
use std::thread::JoinHandle;

fn parse_severity(value: &str) -> Option<Severity> {
    match value {
        "normal" => Some(Severity::Normal),
        "info" => Some(Severity::Info),
        "success" => Some(Severity::Success),
        "warning" => Some(Severity::Warning),
        "critical" => Some(Severity::Critical),
        _ => None,
    }
}

struct Flags {
    positional: Vec<String>,
    severity: Severity,
    priority: i32,
    ttl_ms: Option<u64>,
    body: Option<String>,
    client: Option<switchy_uuid::Uuid>,
    choices: Vec<Choice>,
}

fn parse_flags(arguments: &[String]) -> Result<Flags, String> {
    let mut flags = Flags {
        positional: Vec::new(),
        severity: Severity::Normal,
        priority: 0,
        ttl_ms: None,
        body: None,
        client: None,
        choices: Vec::new(),
    };
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        let mut value = |name: &str| {
            iter.next()
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match argument.as_str() {
            "--severity" | "-s" => {
                let raw = value("--severity")?;
                flags.severity =
                    parse_severity(&raw).ok_or_else(|| format!("unknown severity '{raw}'"))?;
            }
            "--priority" | "-p" => {
                flags.priority = value("--priority")?
                    .parse()
                    .map_err(|_| "--priority must be an integer".to_string())?;
            }
            "--ttl-ms" => {
                flags.ttl_ms = Some(
                    value("--ttl-ms")?
                        .parse()
                        .map_err(|_| "--ttl-ms must be a positive integer".to_string())?,
                );
            }
            "--client" | "-c" => {
                let id = value("--client")?;
                flags.client = Some(id.parse().map_err(|_| "--client must be a UUID")?);
            }
            // The label is its own id here.
            "--choice" => {
                let label = value("--choice")?;
                flags.choices.push(Choice {
                    id: label.clone(),
                    label,
                });
            }
            "--body" | "-b" => flags.body = Some(value("--body")?),
            _ => flags.positional.push(argument.clone()),
        }
    }
    Ok(flags)
}

/// Host services for a command's onward calls: the invocation's own, else
/// the ones bound into its context.
fn command_host(cx: &Call, context: &NativeCommandContext) -> Option<PluginHostServices> {
    cx.host().or(context.host_service_port.as_ref()).cloned()
}

/// `status-set <id> <text...> [--severity LEVEL] [--priority N]`
///
/// Reports a short status line to the attach UI when run from a keybinding:
/// `Call::set_status_message` returns it with the command outcome.
pub async fn status_set(cx: &Call, context: &NativeCommandContext) -> i32 {
    let flags = match parse_flags(&context.arguments) {
        Ok(flags) => flags,
        Err(error) => {
            eprintln!("example.native status-set: {error}");
            return EXIT_USAGE;
        }
    };
    let Some((id, text)) = flags.positional.split_first() else {
        eprintln!("example.native status-set requires <id> <text>");
        return EXIT_USAGE;
    };
    let text = text.join(" ");
    let Some(host) = command_host(cx, context) else {
        eprintln!("example.native: status-items service unavailable: no host services");
        return EXIT_ERROR;
    };
    match status_items::v1::Client::remote(host)
        .set_status_item(
            id.clone(),
            text.clone(),
            flags.severity,
            flags.priority,
            None,
        )
        .await
    {
        Ok(Ok(())) => {
            println!("status item '{id}' set: {text}");
            cx.set_status_message(format!("status item '{id}' set"));
            EXIT_OK
        }
        Ok(Err(error)) => {
            eprintln!("example.native: tab bar rejected status item: {error:?}");
            EXIT_ERROR
        }
        Err(error) => {
            eprintln!("example.native: status-items service unavailable: {error}");
            EXIT_ERROR
        }
    }
}

/// `status-clear [<id>]` — clear one item, or every item this plugin owns.
pub async fn status_clear(cx: &Call, context: &NativeCommandContext) -> i32 {
    let Some(host) = command_host(cx, context) else {
        eprintln!("example.native: status-items service unavailable: no host services");
        return EXIT_ERROR;
    };
    let client = status_items::v1::Client::remote(host);
    let result = match context.arguments.first() {
        Some(id) => client
            .clear_status_item(id.clone())
            .await
            .map(|removed| format!("status item '{id}' removed: {removed}")),
        None => client
            .clear_status_items()
            .await
            .map(|count| format!("removed {count} status item(s)")),
    };
    match result {
        Ok(message) => {
            println!("{message}");
            cx.set_status_message(message);
            EXIT_OK
        }
        Err(error) => {
            eprintln!("example.native: status-items service unavailable: {error}");
            EXIT_ERROR
        }
    }
}

/// `notify <title...> [--body TEXT] [--severity LEVEL] [--ttl-ms N]`
pub fn run_notify(context: &NativeCommandContext) -> i32 {
    let flags = match parse_flags(&context.arguments) {
        Ok(flags) => flags,
        Err(error) => {
            eprintln!("example.native notify: {error}");
            return EXIT_USAGE;
        }
    };
    if flags.positional.is_empty() {
        eprintln!("example.native notify requires a title");
        return EXIT_USAGE;
    }
    let mut client = ServiceCallerDispatchClient::new(context);
    match block_on_typed_dispatch(notifications::client::notify(
        &mut client,
        flags.positional.join(" "),
        flags.body,
        flags.severity,
        flags.ttl_ms,
    )) {
        Ok(Ok(id)) => {
            println!("toast queued: {id}");
            EXIT_OK
        }
        Ok(Err(error)) => {
            eprintln!("example.native: tab bar rejected toast: {error:?}");
            EXIT_ERROR
        }
        Err(error) => {
            eprintln!("example.native: notifications service unavailable: {error}");
            EXIT_ERROR
        }
    }
}

/// `ask <title...> --client UUID --choice LABEL... [--body TEXT] [--severity LEVEL]`
///
/// Only that client shows the question. [`show_answers`] hears the answer.
pub async fn ask(cx: &Call, context: &NativeCommandContext) -> i32 {
    let flags = match parse_flags(&context.arguments) {
        Ok(flags) => flags,
        Err(error) => {
            eprintln!("example.native ask: {error}");
            return EXIT_USAGE;
        }
    };
    // From a key binding, the client the key was pressed in.
    let Some(client) = flags.client.or_else(|| cx.caller_client_id()) else {
        eprintln!("example.native ask requires --client <uuid>");
        return EXIT_USAGE;
    };
    let Some(host) = command_host(cx, context) else {
        eprintln!("example.native: questions service unavailable: no host services");
        return EXIT_ERROR;
    };
    let asked = questions::v1::Client::remote(host)
        .ask(
            client,
            flags.positional.join(" "),
            flags.body,
            flags.severity,
            flags.choices,
        )
        .await;
    match asked {
        Ok(Ok(id)) => {
            println!("asked: {id}");
            EXIT_OK
        }
        Ok(Err(error)) => {
            eprintln!("example.native: tab bar rejected question: {error:?}");
            EXIT_ERROR
        }
        Err(error) => {
            eprintln!("example.native: questions service unavailable: {error}");
            EXIT_ERROR
        }
    }
}

/// Shows each answer to a question of this plugin as its status item `answer`.
pub async fn show_answers(host: PluginHostServices, mut answers: Subscription<QuestionAnswer>) {
    let bar = status_items::v1::Client::remote(host);
    while let Some(answer) = answers.next().await {
        let Ok(answer) = answer else { continue };
        if answer.owner != "example.native" {
            continue;
        }
        let text = answer.choice.unwrap_or_else(|| "dismissed".to_owned());
        let shown = bar
            .set_status_item("answer".into(), text, Severity::Info, 0, None)
            .await;
        if !matches!(shown, Ok(Ok(()))) {
            eprintln!("example.native: the answer is not shown: {shown:?}");
        }
    }
}

/// `status-list` — list every plugin's status items as `owner/id: text`.
///
/// The owner column is assigned by the host, so it shows which plugin the
/// tab bar attributed each item to (this plugin's items show
/// `example.native`).
pub fn run_status_list(context: &NativeCommandContext) -> i32 {
    let mut client = ServiceCallerDispatchClient::new(context);
    match block_on_typed_dispatch(status_items_state::client::list_status_items(
        &mut client,
        context.arguments.first().cloned(),
    )) {
        Ok(items) => {
            if items.is_empty() {
                println!("no status items");
            }
            for item in items {
                println!("{}/{}: {}", item.owner, item.id, item.text);
            }
            EXIT_OK
        }
        Err(error) => {
            eprintln!("example.native: status-items-state service unavailable: {error}");
            EXIT_ERROR
        }
    }
}

fn set_item<C: ServiceCaller + Sync>(caller: &C, id: &str, text: &str) -> Result<(), String> {
    let mut client = ServiceCallerDispatchClient::new(caller);
    match block_on_typed_dispatch(status_items::client::set_status_item(
        &mut client,
        id.to_string(),
        text.to_string(),
        Severity::Info,
        0,
        None,
    )) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!("{error:?}")),
        Err(error) => Err(error.to_string()),
    }
}

/// Background thread started from `activate` that owns the activation's
/// host services, the pattern a plugin uses for periodic status updates.
/// The plugin instance owns it; nothing is process-global.
pub struct BackgroundStatus {
    stop: mpsc::Sender<()>,
    thread: JoinHandle<String>,
}

/// Opt-in demo (`[plugins.settings."example.native"] background_status =
/// true`): publish a status item from `activate` itself and another from a
/// background thread that was handed the activation's host services.
///
/// `services` is the activation-scoped handle the host bound for this
/// activation. Both calls are attributed to this plugin by the host. The
/// handle fails closed once deactivation begins, which the thread reports
/// when `deactivate` stops it. Without a bound handle the demo does nothing:
/// there is no ambient fallback to reach the host.
pub fn start_background_status(
    context: &NativeLifecycleContext,
    services: Option<bmux_plugin_sdk::PluginHostServices>,
) -> Option<BackgroundStatus> {
    // Compare the rendered value so this example need not depend on `toml`.
    let enabled = context
        .settings
        .as_ref()
        .and_then(|settings| settings.get("background_status"))
        .is_some_and(|value| value.to_string() == "true");
    if !enabled {
        return None;
    }
    let Some(services) = services else {
        eprintln!("example.native: no activation host services bound; background demo disabled");
        return None;
    };
    match set_item(&services, "activate", "set during activate") {
        Ok(()) => eprintln!("example.native: status item set during activate"),
        Err(error) => eprintln!("example.native: status item during activate failed: {error}"),
    }
    let (stop, stopped) = mpsc::channel::<()>();
    let thread = std::thread::spawn(move || {
        match set_item(&services, "background", "set from a background thread") {
            Ok(()) => eprintln!("example.native: status item set from background thread"),
            Err(error) => {
                eprintln!("example.native: background status item failed: {error}");
            }
        }
        let _ = stopped.recv();
        match set_item(&services, "background", "set after deactivation") {
            Ok(()) => "was accepted".to_string(),
            Err(error) => format!("was rejected: {error}"),
        }
    });
    Some(BackgroundStatus { stop, thread })
}

/// Stop the background thread and report whether its post-deactivation call
/// went through. Runs from `deactivate`, after the host closed the
/// activation scope, so the thread's retained handle must be rejected.
pub fn stop_background_status(background: Option<BackgroundStatus>) {
    if let Some(BackgroundStatus { stop, thread }) = background {
        let _ = stop.send(());
        match thread.join() {
            Ok(outcome) => {
                eprintln!("example.native: background call after deactivation {outcome}");
            }
            Err(_) => eprintln!("example.native: background status thread panicked"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_parse_severity_priority_and_ttl() {
        let arguments = [
            "build",
            "--severity",
            "warning",
            "-p",
            "7",
            "ok",
            "--ttl-ms",
            "900",
        ]
        .map(String::from);
        let flags = parse_flags(&arguments).unwrap();
        assert_eq!(flags.positional, ["build", "ok"]);
        assert_eq!(flags.severity, Severity::Warning);
        assert_eq!(flags.priority, 7);
        assert_eq!(flags.ttl_ms, Some(900));
        assert!(parse_flags(&["--severity".into(), "loud".into()]).is_err());
        assert!(parse_flags(&["--priority".into()]).is_err());
    }
}
