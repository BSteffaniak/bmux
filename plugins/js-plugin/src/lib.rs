#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The `bmux.js` plugin: `bmux js`, as [`bmux_js_cli`] runs it.

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/js-plugin.bpdl",
        manifest: true,
    }
}

mod settings;

use std::ffi::OsString;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::rt::io::HostIo;
use bmux_plugin_sdk::rt::signal::{Signal, SignalKind};
use bmux_plugin_sdk::{NativeCommandContext, NativeCommandInvocationSource};
use switchy_async::sync::oneshot;

/// Stateless: each command brings its own arguments.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsPlugin;

impl Plugin for JsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.commands::<dyn declaration::Commands>()
            .host_io(HostIo::Signal);
    }
}

impl declaration::Commands for JsPlugin {
    async fn js(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        // Elsewhere the terminal is drawn by someone else, or is not the person's.
        if context.invocation_source != NativeCommandInvocationSource::LocalProcess {
            return Err(author::Error::failed(
                "`bmux js` needs a terminal of its own: run it in a shell",
            ));
        }
        let mut settings =
            settings::read(context.settings.as_ref()).map_err(author::Error::failed)?;
        settings.data = Some(context.connection.data_dir.into());
        let arguments: Vec<OsString> = std::iter::once("bmux js".to_string())
            .chain(context.arguments)
            .map(OsString::from)
            .collect();
        let (opened, prompt) = oneshot::channel();
        let run = author::blocking("js", move || {
            // Until a prompt opens, signals do what they do to any program.
            bmux_js_cli::run_with(arguments, &settings, move |interrupted| {
                let _ = opened.send(interrupted);
            })
        });
        let signals = async {
            if let Ok(interrupted) = prompt.await {
                // Without listeners Ctrl-C ends the process, as elsewhere.
                let _ = pass_on_signals(&interrupted).await;
            }
            std::future::pending().await
        };
        switchy_async::select! {
            code = run => Ok(i32::from(code?)),
            never = signals => never,
        }
    }
}

/// Sets `interrupted` at each Ctrl-C, and gives the terminal back before a signal ends the
/// process.
async fn pass_on_signals(interrupted: &Arc<AtomicBool>) -> io::Result<()> {
    let mut interrupt = Signal::new(SignalKind::Interrupt)?;
    let mut terminate = Signal::new(SignalKind::Terminate)?;
    let mut hangup = Signal::new(SignalKind::Hangup)?;
    let number = loop {
        switchy_async::select! {
            Some(()) = interrupt.recv() => interrupted.store(true, Ordering::Relaxed),
            Some(()) = terminate.recv() => break 15,
            Some(()) = hangup.recv() => break 1,
            else => return Ok(()),
        }
    };
    bmux_js_cli::restore_terminal();
    // The script's thread waits for keys, which nothing else can end.
    std::process::exit(128 + number)
}

bmux_plugin_sdk::plugin!(JsPlugin);
