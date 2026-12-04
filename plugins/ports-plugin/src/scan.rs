//! Finding ports listening in panes.
//!
//! Each pass asks the pane runtime for every pane's process and last signals,
//! reads the machine's listening sockets and process tree once (on the
//! blocking pool), and hands the registry every port a pane's tree listens
//! on. A port is named after what it serves: the listening process's working
//! directory (usually the project), else the directory the pane's shell last
//! reported (OSC 7), else the pane's title, else the listening program.
//! Sockets of this process (the gateway itself) are never apps.
use crate::declaration::requires::pane_runtime_state;
use crate::registry::{Found, Registry};
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::rt;
use bmux_ports_discovery::Snapshot;
use bmux_ports_model::Label;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use switchy_uuid::Uuid;

/// Scan every `interval` until the activation ends.
pub async fn run(host: PluginHostServices, registry: Arc<Registry>, interval: Duration) {
    let panes = pane_runtime_state::v1::Client::remote(host);
    let mut ticks = rt::time::interval(interval);
    // The last failure, so a lasting one is reported once, not every pass.
    let mut failing: Option<String> = None;
    loop {
        ticks.tick().await;
        match scan(&panes).await {
            Ok(found) => {
                if failing.take().is_some() {
                    switchy_log::info!("ports.scan_recovered");
                }
                registry.set_found(found);
            }
            Err(error) => {
                if failing.as_ref() != Some(&error) {
                    switchy_log::warn!(error = %error, "ports.scan_failed");
                    failing = Some(error);
                }
            }
        }
        // A pass that ran long is not followed by a burst of catch-up passes.
        ticks.reset();
    }
}

/// One pass: every port listening in a pane's tree.
async fn scan(panes: &pane_runtime_state::v1::Client) -> Result<Vec<Found>, String> {
    let processes = panes
        .list_pane_processes()
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:?}"))?;
    // Signals only improve names; a pane runtime without them still scans.
    let signals: HashMap<(Uuid, Uuid), (Option<String>, Option<String>)> = panes
        .list_pane_signals()
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
        .into_iter()
        .map(|signals| {
            (
                (signals.session_id, signals.pane_id),
                (signals.working_directory, signals.title),
            )
        })
        .collect();
    let roots: HashMap<u32, (Uuid, Uuid)> = processes
        .panes
        .iter()
        .filter_map(|pane| Some((pane.pid?, (pane.session_id, pane.pane_id))))
        .collect();
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let pids: Vec<u32> = roots.keys().copied().collect();
    let found = rt::spawn_blocking_named("ports-scan", move || {
        Snapshot::read().map(|snapshot| snapshot.under(&pids))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    let own = std::process::id();
    Ok(found
        .into_iter()
        .filter(|found| found.pid != own)
        .filter_map(|found| {
            let (session, pane) = *roots.get(&found.root)?;
            let (directory, title) = signals.get(&(session, pane)).cloned().unwrap_or_default();
            Some(Found {
                session,
                pane,
                address: found.address,
                wish: wish(
                    found.directory.as_deref().and_then(std::path::Path::to_str),
                    directory.as_deref(),
                    title.as_deref(),
                    found.command.as_deref(),
                ),
                command: found.command,
            })
        })
        .collect())
}

/// The name a pane's port asks for.
fn wish(
    process_directory: Option<&str>,
    directory: Option<&str>,
    title: Option<&str>,
    command: Option<&str>,
) -> Label {
    process_directory
        .and_then(last_component)
        .and_then(Label::derive)
        .or_else(|| directory.and_then(last_component).and_then(Label::derive))
        .or_else(|| title.and_then(Label::derive))
        .or_else(|| command.and_then(program).and_then(Label::derive))
        .unwrap_or_else(|| Label::new("app").expect("`app` is a label"))
}

/// The last path component of an OSC 7 working directory
/// (`file://host/path/to/dir`) or a plain path.
fn last_component(directory: &str) -> Option<&str> {
    let path = directory.strip_prefix("file://").map_or(directory, |rest| {
        rest.find('/').map_or("", |slash| &rest[slash..])
    });
    path.split('/').rfind(|component| !component.is_empty())
}

/// A command line's program name, without its directory.
fn program(command: &str) -> Option<&str> {
    let program = command.split_whitespace().next()?;
    program.rsplit('/').next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_named_for_the_directory_then_title_then_program() {
        assert_eq!(
            wish(
                Some("/Users/me/src/api"),
                Some("file://h/Users/me"),
                Some("vim"),
                None
            )
            .as_str(),
            "api"
        );
        assert_eq!(
            wish(
                None,
                Some("file://mac.local/Users/me/src/my_site/"),
                Some("vim"),
                Some("node")
            )
            .as_str(),
            "my-site"
        );
        assert_eq!(
            wish(Some("/"), None, Some("API server"), Some("node")).as_str(),
            "api-server"
        );
        assert_eq!(
            wish(
                None,
                None,
                None,
                Some("/usr/local/bin/python3 -m http.server")
            )
            .as_str(),
            "python3"
        );
        assert_eq!(
            wish(None, Some("file://host/"), Some("!!"), None).as_str(),
            "app"
        );
    }

    #[test]
    fn working_directories_give_their_last_component() {
        assert_eq!(last_component("file://host/a/b"), Some("b"));
        assert_eq!(last_component("file:///a/b/"), Some("b"));
        assert_eq!(last_component("/plain/path"), Some("path"));
        assert_eq!(last_component("file://host"), None);
        assert_eq!(last_component("/"), None);
    }
}
