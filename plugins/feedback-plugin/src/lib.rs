#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Feedback to Bcode about what is on screen.
//!
//! `give` (bound to `shift+b` in runtime mode, and the plugin's one command palette entry) is
//! the only way to give feedback. It notes when the person started, gathers facts about the
//! focused pane and opens a draft in the server, which marks that moment in the rolling
//! recording. The person writes the feedback in a prompt; submitting it shows that it is being
//! sent, the server records it in the Bcode feedback store and its intake session through
//! Bcode's session bridge (`bcode_session_bridge_runtime`), and a notification gives the
//! item's id and whether triage is running, queued for Bcode to retry on its own, or blocked.
//! The prompt's answer reaches the server through the internal `submit` and `discard`
//! commands, which are kept out of the command palette.
//!
//! While the intake agent triages, it may call two tools this plugin offers in the intake
//! session: `bmux.recording_timeline`, which says which span of the rolling recording is
//! still available around the feedback, and `bmux.capture_recording`, which cuts the span
//! it chooses (without typed input) and attaches it to the feedback item.
//!
//! The Bcode connection starts with the first submission, so bmux never starts Bcode unless
//! feedback is given, and works on without it. With the `embedded-bcode` feature, Bcode runs
//! inside the bmux server unless an installed one is named (`BCODE_BIN` or the `bcode`
//! setting) or selected (`runtime = "installed"`).

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/feedback-plugin.bpdl",
        manifest: true,
        imports: {
            clients: {
                schema: ::bmux_clients_plugin_api::export_schema,
                crate_path: ::bmux_clients_plugin_api,
            },
            contexts: {
                schema: ::bmux_contexts_plugin_api::export_schema,
                crate_path: ::bmux_contexts_plugin_api,
            },
            pane: {
                schema: ::bmux_pane_runtime_plugin_api::export_schema,
                crate_path: ::bmux_pane_runtime_plugin_api,
            },
            recording: {
                schema: ::bmux_recording_plugin_api::export_schema,
                crate_path: ::bmux_recording_plugin_api,
            },
            tabbar: {
                schema: ::bmux_tab_bar_plugin_api::export_schema,
                crate_path: ::bmux_tab_bar_plugin_api,
            },
        },
    }
}

mod bridge;
mod facets;
mod server;
mod settings;
mod tools;

use std::sync::{Arc, Mutex, PoisonError};

use bmux_plugin::prompt::{
    PromptPolicy, PromptRequest, PromptResponse, PromptValidation, PromptValue,
};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::definition::ComponentRole;
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::rt;
use declaration::provides::feedback_commands;

/// The application id feedback from bmux carries in Bcode, and the namespace of its tools.
pub const APP_ID: &str = "bmux";

/// How long an embedded Bcode gets to stop when the server's plugin deactivates.
#[cfg(feature = "embedded-bcode")]
const EMBEDDED_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The feedback plugin.
#[derive(Default)]
pub struct FeedbackPlugin {
    /// The server instance's drafts and submission queue.
    server: Mutex<Option<Arc<server::Server>>>,
    /// The frontend activation's prompt and action ports (an attachment's
    /// kept instance, which runs `give`).
    frontend: bmux_plugin::activation_ports::ActivationPorts,
    /// Open feedback prompts: plug-rt tasks waiting for the person's answer, stopped with
    /// the frontend activation.
    prompts: Mutex<Vec<rt::JoinHandle<()>>>,
}

impl FeedbackPlugin {
    fn server(&self) -> author::Result<Arc<server::Server>> {
        self.server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| PluginCommandError::unavailable("feedback is served by the bmux server"))
    }

    /// In the server instance, keep drafts and start the worker that holds the Bcode
    /// connection; other instances only run commands.
    fn serve(&self, cx: &Activation) -> author::Result<()> {
        let scope = &cx.lifecycle().scope;
        if scope.role == ComponentRole::Frontend
            && let Err(error) = self.frontend.activate(cx.lifecycle())
        {
            switchy_log::debug!(error = %error.message, "feedback frontend has no prompt ports");
        }
        if scope.role != ComponentRole::Backend || scope.cli_command.is_some() {
            return Ok(());
        }
        let settings =
            settings::Settings::parse(cx.settings()).map_err(PluginCommandError::failed)?;
        let (server, jobs) = server::Server::new();
        cx.spawn("feedback-bridge", server::run(cx.host()?, settings, jobs))?;
        *self.server.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(server));
        Ok(())
    }

    /// `give`: open a draft now, then ask for the feedback on a plug-rt task, so the attach
    /// loop is not blocked while the person writes.
    async fn open(&self, cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
        let ports = self.frontend.ports().map_err(|error| {
            PluginCommandError::unavailable(format!(
                "feedback needs an attachment's prompt host: {}",
                error.message
            ))
        })?;
        if !rt::runtime_available() {
            return Err(PluginCommandError::unavailable(
                "feedback needs the attach client's runtime",
            ));
        }
        let host = cx.require_host(&context.command)?;
        let opened_epoch_ms = server::epoch_millis();
        let facets = facets::collect(host, context).await;
        let draft = feedback_commands::v1::Client::remote(host.clone())
            .begin(opened_epoch_ms, facets)
            .await
            .map_err(|error| {
                PluginCommandError::unavailable(format!("feedback is unavailable: {error}"))
            })?;
        // The prompt answers after this command returns, when its host route is gone, so the
        // answer is sent as a command of its own.
        let mut prompts = self.prompts.lock().unwrap_or_else(PoisonError::into_inner);
        prompts.retain(|prompt| !prompt.is_finished());
        prompts.push(rt::spawn_named("feedback-prompt", ask(ports, draft)));
        drop(prompts);
        Ok(EXIT_OK)
    }

    /// `submit --draft N --text T` and `discard --draft N`.
    async fn finish(cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
        let draft = option_value(&context.arguments, "draft")
            .and_then(|draft| draft.parse::<u64>().ok())
            .ok_or_else(|| PluginCommandError::invalid_arguments("--draft takes a draft id"))?;
        let client =
            feedback_commands::v1::Client::remote(cx.require_host(&context.command)?.clone());
        let known = if context.command == "submit" {
            let text = option_value(&context.arguments, "text")
                .ok_or_else(|| PluginCommandError::invalid_arguments("--text is required"))?;
            client.submit(draft, text).await
        } else {
            client.discard(draft).await
        }
        .map_err(|error| {
            PluginCommandError::unavailable(format!("feedback is unavailable: {error}"))
        })?;
        if !known {
            // The text was still sent; only the pane's facts were lost.
            switchy_log::info!(
                draft,
                command = %context.command,
                "bmux.feedback: the feedback prompt outlived its draft"
            );
        }
        Ok(EXIT_OK)
    }
}

/// The feedback prompt's title.
const PROMPT_TITLE: &str = "Give feedback";
/// What the prompt asks for, and what is sent with the answer.
const PROMPT_MESSAGE: &str = "What's wrong or what would you change? Submitting saves it to \
Bcode's feedback list with details of the focused pane; while triaging, Bcode may attach a \
clip of the screen from just before you opened this (never what you type).";
/// The prompt's submit button.
const PROMPT_SUBMIT: &str = "Submit";

/// The feedback prompt.
fn prompt_request() -> PromptRequest {
    PromptRequest::text_input(PROMPT_TITLE)
        .message(PROMPT_MESSAGE)
        .submit_label(PROMPT_SUBMIT)
        .owner_plugin_id("bmux.feedback")
        .modal_id("feedback")
        .policy(PromptPolicy::Enqueue)
        .input_required(true)
        .input_validation(PromptValidation::NonEmpty)
}

/// Ask for the feedback of `draft`, then submit or discard it.
async fn ask((prompt, actions): bmux_plugin::activation_ports::Ports, draft: u64) {
    let action = match prompt.request(prompt_request()).await {
        Ok(PromptResponse::Submitted(PromptValue::Text(text))) => submit_action(draft, &text),
        Ok(_) => format!("plugin:bmux.feedback:discard --draft {draft}"),
        Err(error) => {
            switchy_log::warn!(%error, "bmux.feedback: the feedback prompt did not open");
            format!("plugin:bmux.feedback:discard --draft {draft}")
        }
    };
    if let Err(error) = actions.dispatch(action) {
        switchy_log::warn!(%error, "bmux.feedback: could not deliver the feedback prompt's answer");
    }
}

/// The keymap action submitting `text` for `draft`, quoted for the action parser.
fn submit_action(draft: u64, text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for ch in text.chars() {
        if matches!(ch, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    format!("plugin:bmux.feedback:submit --draft {draft} --text {quoted}")
}

/// The value of `--name VALUE` or `--name=VALUE`.
fn option_value(arguments: &[String], name: &str) -> Option<String> {
    let long = format!("--{name}");
    let prefix = format!("--{name}=");
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if let Some(value) = argument.strip_prefix(&prefix) {
            return Some(value.to_owned());
        }
        if *argument == long {
            return arguments.next().cloned();
        }
    }
    None
}

impl feedback_commands::v1::FeedbackCommands for FeedbackPlugin {
    async fn begin(
        &self,
        cx: &Call,
        opened_epoch_ms: u64,
        facets: Vec<feedback_commands::Facet>,
    ) -> author::Result<u64> {
        let server = self.server()?;
        let draft = server.open(opened_epoch_ms, facets);
        if let Some(host) = cx.host() {
            server::mark_opened(host, draft, opened_epoch_ms).await;
        }
        Ok(draft)
    }

    fn submit(
        &self,
        _cx: &Call,
        draft: u64,
        text: String,
    ) -> impl std::future::Future<Output = author::Result<bool>> + Send {
        std::future::ready(self.server().map(|server| server.submit(draft, text)))
    }

    fn discard(
        &self,
        _cx: &Call,
        draft: u64,
    ) -> impl std::future::Future<Output = author::Result<bool>> + Send {
        std::future::ready(self.server().map(|server| server.discard(draft)))
    }
}

impl declaration::Commands for FeedbackPlugin {
    async fn give(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.open(cx, &context).await
    }

    async fn submit(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        Self::finish(cx, &context).await
    }

    async fn discard(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        Self::finish(cx, &context).await
    }
}

impl Plugin for FeedbackPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn feedback_commands::v1::FeedbackCommands>();
        d.commands::<dyn declaration::Commands>();
        // The installed Bcode's session bridge is a child process.
        d.host_io(rt::io::HostIo::Process);
    }

    fn activate(
        &self,
        cx: &mut Activation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        std::future::ready(self.serve(cx))
    }

    async fn deactivate(&self, cx: &mut Deactivation) -> author::Result<()> {
        let frontend = cx.lifecycle().scope.role == ComponentRole::Frontend;
        if frontend {
            self.frontend.close(cx.lifecycle())?;
        }
        let prompts =
            std::mem::take(&mut *self.prompts.lock().unwrap_or_else(PoisonError::into_inner));
        for prompt in prompts {
            prompt.abort();
            let _ = prompt.await;
        }
        let served = self
            .server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // An embedded Bcode releases its sessions and plugins before the server exits.
        #[cfg(feature = "embedded-bcode")]
        if served.is_some() {
            bcode_session_bridge_embedded::shutdown(EMBEDDED_STOP_WAIT).await;
        }
        drop(served);
        if frontend {
            self.frontend.drained(cx.lifecycle())?;
        }
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(FeedbackPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submissions_quote_the_text_for_the_action_parser() {
        assert_eq!(
            submit_action(7, r#"the "pane" \ froze"#),
            r#"plugin:bmux.feedback:submit --draft 7 --text "the \"pane\" \\ froze""#
        );
    }

    #[test]
    fn options_are_read_in_both_spellings() {
        let arguments = ["--draft", "3", "--text=hi there"].map(String::from);
        assert_eq!(option_value(&arguments, "draft").as_deref(), Some("3"));
        assert_eq!(
            option_value(&arguments, "text").as_deref(),
            Some("hi there")
        );
        assert_eq!(option_value(&arguments, "missing"), None);
    }

    /// The prompt says what happens on submit and what is captured, and no person-facing
    /// text mentions drafts.
    #[test]
    fn the_prompt_describes_what_submitting_saves() {
        let request = prompt_request();
        assert_eq!(request.title, "Give feedback");
        let message = request.message.as_deref().unwrap_or_default();
        assert!(message.contains("Bcode's feedback list"), "{message}");
        assert!(message.contains("focused pane"), "{message}");
        assert!(message.contains("never what you type"), "{message}");
        assert!(!message.to_lowercase().contains("draft"), "{message}");
    }

    /// The command palette offers one way to give feedback: the plumbing that delivers the
    /// prompt's answer is internal.
    #[test]
    fn only_give_is_a_command_for_people() {
        let definition = plugin_definition();
        let commands = definition.declarations().expect("declarations").commands;
        let offered = commands
            .iter()
            .filter(|command| !command.internal)
            .map(|command| (command.name.as_str(), command.summary.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(offered, [("give", "Give feedback about what's on screen")]);
        assert!(
            commands
                .iter()
                .filter(|command| command.internal)
                .all(|command| !command.expose_in_cli)
        );
    }

    #[test]
    fn the_definition_matches_its_declaration() {
        let definition = plugin_definition();
        assert_eq!(definition.metadata.plugin_id, "bmux.feedback");
        definition
            .validate()
            .expect("embedded declaration must match metadata");
    }
}
