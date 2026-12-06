//! Runs a program in a terminal of its own and shows it inside a right-hand
//! panel of the attach view. The panel's presentation embeds the terminal's
//! content (a `ContentEmbed` item): attach clients compose it as they compose
//! panes, with its colors, cursor and output as it arrives, and the plugin
//! never streams a cell of it.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/terminal-panel-plugin.bpdl",
        manifest: true,
        imports: {
            pane: {
                schema: ::bmux_pane_runtime_plugin_api::export_schema,
                crate_path: ::bmux_pane_runtime_plugin_api,
            },
        },
    }
}

use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4 as execution;
use bmux_pane_runtime_plugin_api::pane_runtime_shared_input_v1 as shared_input;
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use declaration::commands::OPEN;
use declaration::provides::terminal_panel;
use switchy_uuid::Uuid;

/// The retained state kind attach clients draw this plugin's presentation from.
pub const PRESENTATION_KIND: &str = "example.terminal_panel/presentation";

/// The terminal's size: the panel's width, and the rows under its title.
pub const COLUMNS: u16 = 48;
pub const ROWS: u16 = 16;

/// A right-hand panel: a title row over the terminal `content` (a pane id).
#[must_use]
pub fn presentation(title: &str, content: &str) -> serde_json::Value {
    let owner = "example.terminal_panel";
    let layout = serde_json::json!({ "owner_plugin_id": owner, "local_id": "panel" });
    serde_json::json!({
        "revision": 1,
        "layouts": [{
            "id": layout,
            "order": 0,
            "operation": { "Split": { "edge": "Right", "extent": { "Cells": COLUMNS } } },
        }],
        "surfaces": [{
            "id": {
                "owner_plugin_id": owner,
                "local_id": "panel",
                "retained_id": "6578616d-706c-652e-7465-726d696e6101",
            },
            "revision": 1,
            "target": { "Layout": layout },
            "opaque": true,
            "items": [
                {
                    "key": "title",
                    "z": 0,
                    "item": { "Op": { "TextRun": {
                        "x": 0, "y": 0, "text": format!(" {title}"), "style": { "reverse": true },
                    } } },
                },
                {
                    "key": "terminal",
                    "z": 0,
                    "item": { "Embed": {
                        "rect": { "x": 0, "y": 1, "w": COLUMNS, "h": ROWS },
                        "content": content,
                        "interactive": true,
                    } },
                },
            ],
        }],
    })
}

/// The plugin; its server instance holds the host it publishes through.
#[derive(Default)]
pub struct PanelPlugin {
    host: std::sync::OnceLock<PluginHostServices>,
}

impl terminal_panel::v1::TerminalPanel for PanelPlugin {
    async fn show(&self, _cx: &Call, title: String, content: Uuid) -> author::Result<bool> {
        let Some(host) = self.host.get() else {
            return Ok(false);
        };
        let presentation = presentation(&title, &content.to_string());
        host.publish_event(PRESENTATION_KIND, presentation.to_string().as_bytes())?;
        Ok(true)
    }
}

/// `open` runs in the issuing CLI: it starts the terminal on the user's
/// behalf, then asks the server instance to show it.
async fn open(cx: &Call, args: declaration::commands::OpenArgs) -> author::Result<()> {
    const OPERATION: &str = "pane-runtime-execution-v4/new-program-session";
    let host = cx.require_host(OPERATION)?;
    let program = args.program.unwrap_or_else(|| "top".to_owned());
    // A program session is a terminal outside any layout: the plugin sizes it
    // to the cells it embeds it in.
    let terminal = execution::v1::Client::remote(host.clone())
        .new_program_session(
            Some(format!("panel: {program}")),
            execution::TerminalProgramOptions {
                program: program.clone(),
                args: Vec::new(),
                cwd: None,
                env: std::collections::BTreeMap::new(),
                cols: COLUMNS,
                rows: ROWS,
            },
        )
        .await?
        .map_err(|error| author::Error::unavailable(format!("{OPERATION}: {error:?}")))?;
    // Clients that show the panel may type into the terminal.
    shared_input::v1::Client::remote(host.clone())
        .share_input(terminal.clone(), true)
        .await?
        .map_err(|error| author::Error::unavailable(format!("share-input: {error:?}")))?;
    terminal_panel::v1::Client::remote(host.clone())
        .show(program.clone(), terminal.pane_id)
        .await?;
    println!("showing {program} ({})", terminal.pane_id);
    Ok(())
}

impl Plugin for PanelPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn terminal_panel::v1::TerminalPanel>()
            .command(OPEN, open);
    }

    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        let host = cx.host()?;
        host.register_event_channel(PRESENTATION_KIND, true)?;
        let _ = self.host.set(host);
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(PanelPlugin);
