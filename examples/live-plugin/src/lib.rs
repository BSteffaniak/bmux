//! Reference for a plugin that a running host can replace.
//!
//! Everything it starts belongs to its activation, so the host's teardown
//! ends it, and nothing it holds outlives the instance: that is what
//! `live-reload` in its BPDL promises.
//!
//! It has two parts. The backend runs in the server; the frontend shows a
//! panel naming its edition in every attached client, which follows the
//! change of version on its own.
//!
//! It takes changed settings while it runs. There is one, `label`, which the
//! panel shows. The server's part checks it and may refuse it; the frontend is
//! started again with it. Four labels misbehave on purpose: `refused` is not
//! taken by either part, `unshown` not by the frontend, `unwanted` not by the
//! server's part while it runs, and for `unanswered` that part never gives an
//! answer.
//!
//! `BMUX_LIVE_PLUGIN_EDITION`, read when the crate is built, names the
//! library, so tests can tell one build from another. Two names misbehave on
//! purpose: `broken` fails to activate and `stuck` never lets go. Only
//! `listening` handles the host's events, and names each on standard error. It
//! keeps the list of sessions: it reads all of it when the server started,
//! when one comes or goes and when the host says that events were missed, and
//! says how many there are.
//! The one without a name has nothing to do and never wakes; all others tick,
//! so that a reload has work to end.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

/// Plugin declaration and manifest generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/live.bpdl",
        manifest: true,
        imports: {
            attach_input: {
                schema: ::bmux_attach_input_protocol::export_schema,
                crate_path: ::bmux_attach_input_protocol,
            },
            sessions: {
                schema: ::bmux_sessions_plugin_api::export_schema,
                crate_path: ::bmux_sessions_plugin_api,
            },
        },
    }
}

use bmux_attach_input_protocol::extension_points::presentation_v1;
use bmux_attach_input_protocol::kept::{KeptPresentation, KeptSlot, PresentationContributor};
use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
use bmux_plugin::surface::PluginSurfaceTarget;
use bmux_plugin::{HostRuntimeApi, RenderStyle};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::host_points::host_events_commands;
use bmux_plugin_sdk::host_points::host_plugins_commands;
use bmux_plugin_sdk::{CoreCliCommandRequest, PluginCliCommandRequest, PluginEvent};
use bmux_plugin_ui::{Effects, Element, Mount, MountedUi, PluginUi, ViewCx};
use declaration::commands::{EDITION as EDITION_COMMAND, EditionArgs, PASS_ON, PassOnArgs};
use declaration::provides::{live_commands, live_events, live_state};
use declaration::requires::sessions_state;
use std::collections::BTreeSet;
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// The edition this library was built as.
pub const EDITION: &str = match option_env!("BMUX_LIVE_PLUGIN_EDITION") {
    Some(edition) => edition,
    None => UNNAMED,
};
const UNNAMED: &str = "default";

/// The `label` that `settings` have, checked.
fn label(settings: Option<&bmux_toml::Value>) -> author::Result<String> {
    let label = settings.and_then(|settings| settings.get("label"));
    match label.map(|label| label.as_str().ok_or(label)) {
        None => Ok(String::new()),
        Some(Ok("refused")) => Err(author::Error::failed("label: \"refused\" is not taken")),
        Some(Ok(label)) => Ok(label.to_owned()),
        Some(Err(_)) => Err(author::Error::failed("label: it is not a text")),
    }
}

/// What an attached client shows of the plugin.
pub struct Panel {
    label: String,
}

impl PluginUi for Panel {
    type Msg = ();

    fn view(&self, _cx: &ViewCx) -> Element<()> {
        let text = format!("panel {EDITION} {}", self.label);
        Element::text(text.trim_end(), RenderStyle::new().bold())
    }

    fn update(&mut self, (): (), _fx: &mut Effects) {}
}

impl Panel {
    fn mount(self, plugin_id: &str, presentation: &KeptPresentation) -> MountedUi<Self> {
        let layout = PluginLayoutId::new(plugin_id, "panel");
        MountedUi::mount(
            &presentation.scope(),
            self,
            Mount::new(
                plugin_id,
                "panel",
                PluginSurfaceTarget::Layout(layout.clone()),
            )
            .input(bmux_attach_input_protocol::endpoint("example.live.input")),
            Some(PluginLayoutRequest::split(
                layout,
                0,
                LayoutEdge::Right,
                LayoutExtent::Cells(18),
            )),
        )
    }
}

/// Say `what` this edition does where the server's errors go, in one piece: its log goes there too,
/// and may write in between.
fn say(what: &str) {
    let line = format!("live: {EDITION} {what}\n");
    let _ = std::io::stderr().write_all(line.as_bytes());
}

#[derive(Default)]
pub struct Live {
    value: AtomicU64,
    label: Mutex<String>,
    /// Whom to ask for the sessions, and those it knows of.
    sessions: Mutex<(Option<sessions_state::v1::Client>, BTreeSet<String>)>,
    /// The panel of the attachment that keeps this instance.
    panel: KeptSlot<MountedUi<Panel>>,
}

impl Live {
    fn set_label(&self, label: String) {
        *self.label.lock().unwrap_or_else(PoisonError::into_inner) = label;
    }

    async fn heard(&self, event: PluginEvent) -> author::Result<()> {
        say(&format!("heard {}", event.kind));
        match event.kind.as_str() {
            // Everything the server starts with is there now, also what it
            // restored, which no event tells one by one.
            "bmux.core/server_started"
            | "bmux.core/session_created"
            | "bmux.core/session_removed" => self.read_sessions().await,
            _ => Ok(()),
        }
    }

    /// The host may have lost events, or something was replaced as a whole.
    async fn missed(&self, count: u64) -> author::Result<()> {
        say(&format!("missed {count}"));
        self.read_sessions().await
    }

    /// Read all that it keeps, whatever it knew.
    async fn read_sessions(&self) -> author::Result<()> {
        let client = self.sessions().0.clone();
        let Some(client) = client else {
            return Ok(());
        };
        let listed = client.list_sessions().await?;
        let mut sessions = self.sessions();
        sessions.1 = listed
            .into_iter()
            .map(|session| session.id.to_string())
            .collect();
        say(&format!("knows {} sessions", sessions.1.len()));
        drop(sessions);
        Ok(())
    }

    fn sessions(&self) -> MutexGuard<'_, (Option<sessions_state::v1::Client>, BTreeSet<String>)> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[allow(clippy::unused_async)] // As handlers are written.
    async fn settings_changed(&self, settings: Option<bmux_toml::Value>) -> author::Result<()> {
        let label = label(settings.as_ref())?;
        if label == "unwanted" {
            return Err(author::Error::failed("label: the server does not want it"));
        }
        if label == "unanswered" {
            std::thread::sleep(Duration::from_secs(3600));
        }
        self.set_label(label);
        Ok(())
    }
}

impl PresentationContributor for Live {
    fn kept_presentation(&self) -> Option<std::sync::Arc<KeptPresentation>> {
        self.panel.presentation()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        say("is gone");
    }
}

impl live_state::v1::LiveState for Live {
    async fn edition(&self, _cx: &Call) -> author::Result<String> {
        Ok(EDITION.to_owned())
    }

    async fn label(&self, _cx: &Call) -> author::Result<String> {
        let label = self.label.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(label.clone())
    }
}

impl live_commands::v1::LiveCommands for Live {
    async fn bump(&self, cx: &Call) -> author::Result<u64> {
        let value = self.value.fetch_add(1, Ordering::SeqCst) + 1;
        cx.emit(live_events::v1::Counted {
            edition: EDITION.to_owned(),
            value,
        })?;
        Ok(value)
    }

    async fn hold(&self, _cx: &Call, millis: u64) -> author::Result<String> {
        bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(millis)).await;
        Ok(EDITION.to_owned())
    }

    async fn change_plugins(&self, cx: &Call, plugin_id: String) -> author::Result<String> {
        let host = cx.require_host("change-plugins")?.clone();
        let change = host_plugins_commands::v1::Client::remote(host)
            .sync(plugin_id, false)
            .await?;
        Ok(format!("{change:?}"))
    }

    async fn tell_others(&self, cx: &Call) -> author::Result<()> {
        let host = cx.require_host("tell-others")?.clone();
        host_events_commands::v1::Client::remote(host)
            .state_replaced()
            .await?;
        Ok(())
    }
}

async fn edition(_cx: &Call, _args: EditionArgs) -> author::Result<()> {
    println!("live: {EDITION}");
    Ok(())
}

async fn pass_on(cx: &Call, args: PassOnArgs) -> author::Result<()> {
    let host = cx.require_host("pass-on")?.clone();
    let words = args.line.split(' ').map(str::to_owned).collect::<Vec<_>>();
    let refusal = match words.split_first() {
        Some((first, operation)) if first == "invoke" => {
            let path = vec!["plugin".to_owned(), first.clone()];
            let request = CoreCliCommandRequest::new(path, operation.to_vec());
            host.core_cli_command_run_path(&request)?.error
        }
        Some((plugin, [command, arguments @ ..])) => {
            let request =
                PluginCliCommandRequest::new(plugin.clone(), command.clone(), arguments.to_vec());
            host.plugin_command_run(&request)?.error
        }
        _ => Some("line: it names no command".to_owned()),
    };
    refusal.map_or(Ok(()), |refusal| Err(author::Error::failed(refusal)))
}

impl Plugin for Live {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn live_state::v1::LiveState>()
            .provide::<dyn live_commands::v1::LiveCommands>()
            .emits::<live_events::v1::Counted>()
            .command(EDITION_COMMAND, edition)
            .command(PASS_ON, pass_on)
            .extend::<presentation_v1::Point>()
            .require::<sessions_state::v1::Client>()
            .on_settings(Self::settings_changed);
        if EDITION == "listening" {
            d.on_event(Self::heard).on_events_missed(Self::missed);
        }
    }

    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        if EDITION == "broken" {
            return Err(author::Error::failed("this edition does not start"));
        }
        let label = label(cx.settings())?;
        self.set_label(label.clone());
        if EDITION == "listening" {
            self.sessions().0 = Some(cx.service()?);
        }
        if EDITION == "stuck" {
            // Blocking work cannot be cancelled, only waited for.
            drop(bmux_plugin_sdk::rt::spawn_blocking(|| {
                std::thread::sleep(Duration::from_secs(3600));
            }));
        }
        if let Some(presentation) =
            KeptPresentation::for_activation(cx.plugin_id(), cx.capabilities())
        {
            if label == "unshown" {
                return Err(author::Error::failed("the panel does not show this label"));
            }
            let panel = Panel { label }.mount(cx.plugin_id(), &presentation);
            self.panel.set(presentation, panel);
        }
        // Work that would go on forever, but ends with the activation.
        cx.spawn("tick", async {
            if EDITION == UNNAMED {
                std::future::pending::<()>().await;
            }
            loop {
                bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(20)).await;
            }
        })
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        self.panel.clear();
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(Live);
