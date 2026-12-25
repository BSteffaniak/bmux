//! Plugins' host lifecycle work, in both packaging modes.
//!
//! A host declares the `bmux.host.lifecycle/v1` extension point
//! ([`declare`]); plugins contribute to it and implement its behavior. Once
//! their contributions are in, the host hands them to its own runners
//! ([`register`]): a contribution's startup step joins the host's
//! [`StartupRegistry`], which runs after every plugin is active and before
//! the host reports itself ready, and its shutdown step joins the
//! [`ShutdownRegistry`] in the phase it names. Each step calls the
//! contribution's behavior through its instance's extension port, in
//! process or across a dynamic library's boundary. Nothing here knows what
//! any step does.
use std::future::Future;
use std::pin::Pin;
use switchy_thread::sync::Arc;

use bmux_plugin_runtime::shutdown::{ShutdownParticipant, ShutdownPhase, ShutdownRegistry};
use bmux_plugin_runtime::startup::{StartupRegistry, StartupStep};
use bmux_plugin_sdk::host_points::extension_points::lifecycle_v1 as lifecycle;
use bmux_plugin_sdk::host_points::host_lifecycle_types::ShutdownPhase as Phase;

use crate::{Extension, ExtensionPoints};

/// Offer the host lifecycle extension point.
///
/// # Errors
/// It is already declared.
pub fn declare(points: &ExtensionPoints) -> bmux_plugin_sdk::Result<()> {
    points.declare::<lifecycle::Point>()
}

/// Hand every lifecycle contribution in `points` to the host's runners.
///
/// # Errors
/// The point is not declared, a contribution's data no longer decodes, or a
/// runner refused a step (a duplicate plugin, or the run already started).
pub fn register(
    points: &ExtensionPoints,
    startup: &StartupRegistry,
    shutdown: &ShutdownRegistry,
) -> bmux_plugin_sdk::Result<()> {
    for extension in points.set::<lifecycle::Point>()?.snapshot()? {
        let (at_startup, at_shutdown) = steps(extension);
        if let Some(step) = at_startup {
            startup.register(step).map_err(failure)?;
        }
        if let Some(step) = at_shutdown {
            shutdown.register(step).map_err(failure)?;
        }
    }
    Ok(())
}

/// Bring one plugin into a host that already started: run its startup step
/// now, then register its shutdown step.
///
/// # Errors
/// The point is not declared, the startup step failed, or the host is
/// already shutting down.
pub async fn join(
    points: &ExtensionPoints,
    plugin_id: &str,
    shutdown: &ShutdownRegistry,
) -> bmux_plugin_sdk::Result<()> {
    for extension in points.set::<lifecycle::Point>()?.snapshot()? {
        if extension.plugin_id != plugin_id {
            continue;
        }
        let (at_startup, at_shutdown) = steps(extension);
        if let Some(step) = at_startup {
            step.run().await.map_err(failure)?;
        }
        if let Some(step) = at_shutdown {
            shutdown.register(step).map_err(failure)?;
        }
    }
    Ok(())
}

/// Take one plugin out of a host that keeps running: run its shutdown step
/// now, and never again at the host's own shutdown.
///
/// # Errors
/// The step failed, or the host is already shutting down and runs it itself.
pub async fn leave(plugin_id: &str, shutdown: &ShutdownRegistry) -> bmux_plugin_sdk::Result<()> {
    if let Some(step) = shutdown.take(plugin_id).map_err(failure)? {
        step.shutdown().await.map_err(failure)?;
    }
    Ok(())
}

const fn failure(details: String) -> bmux_plugin_sdk::PluginError {
    bmux_plugin_sdk::PluginError::ServiceProtocol { details }
}

/// The startup and shutdown steps one contribution asks for.
fn steps(extension: Extension<lifecycle::Point>) -> (Option<Arc<Hook>>, Option<Arc<Hook>>) {
    let phase = extension.data.shutdown.map(|phase| match phase {
        Phase::Persist => ShutdownPhase::Persist,
        Phase::Release => ShutdownPhase::Release,
        Phase::Clear => ShutdownPhase::Clear,
    });
    let runs_at_startup = extension.data.startup;
    let extension = Arc::new(extension);
    let hook = |phase| {
        Arc::new(Hook {
            extension: Arc::clone(&extension),
            phase,
        })
    };
    (
        runs_at_startup.then(|| hook(None)),
        phase.map(|phase| hook(Some(phase))),
    )
}

/// One contribution's step.
struct Hook {
    extension: Arc<Extension<lifecycle::Point>>,
    phase: Option<ShutdownPhase>,
}

impl Hook {
    fn call(
        &self,
        request: &lifecycle::Request,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>> {
        let call = self.extension.call::<()>(request);
        Box::pin(async move { call.await.map_err(|error| error.to_string()) })
    }
}

impl StartupStep for Hook {
    fn id(&self) -> &str {
        &self.extension.plugin_id
    }

    fn run(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>> {
        self.call(&lifecycle::Request::Startup {})
    }
}

impl ShutdownParticipant for Hook {
    fn id(&self) -> &str {
        &self.extension.plugin_id
    }

    fn phase(&self) -> ShutdownPhase {
        self.phase.unwrap_or(ShutdownPhase::Persist)
    }

    fn shutdown(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>> {
        let phase = match self.phase() {
            ShutdownPhase::Persist => Phase::Persist,
            ShutdownPhase::Release => Phase::Release,
            ShutdownPhase::Clear => Phase::Clear,
        };
        self.call(&lifecycle::Request::Shutdown { phase })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExtensionInvoker;
    use bmux_plugin_sdk::definition::PluginFuture;
    use std::sync::Mutex;

    /// Records each behavior request it receives.
    struct Recorder(&'static str, Arc<Mutex<Vec<String>>>);
    impl ExtensionInvoker for Recorder {
        fn invoke(
            &self,
            _: &str,
            payload: Vec<u8>,
        ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
            let request: lifecycle::Request =
                bmux_plugin_sdk::decode_service_message(&payload).unwrap();
            self.1
                .lock()
                .unwrap()
                .push(format!("{}:{request:?}", self.0));
            Box::pin(async { bmux_plugin_sdk::encode_service_message(&()) })
        }
    }

    fn contribute(
        points: &ExtensionPoints,
        plugin: &'static str,
        data: &lifecycle::Data,
        calls: &Arc<Mutex<Vec<String>>>,
    ) {
        points
            .contribute(
                plugin,
                <lifecycle::Point as bmux_plugin_sdk::author::ExtensionPoint>::ID,
                &bmux_plugin_sdk::encode_service_message(data).unwrap(),
                Arc::new(Recorder(plugin, Arc::clone(calls))),
            )
            .unwrap();
    }

    #[switchy_async::test]
    async fn contributions_run_at_startup_and_in_their_shutdown_phase() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let points = ExtensionPoints::new();
        declare(&points).unwrap();
        contribute(
            &points,
            "a.persist",
            &lifecycle::Data {
                startup: true,
                shutdown: Some(Phase::Persist),
            },
            &calls,
        );
        contribute(
            &points,
            "b.release",
            &lifecycle::Data {
                startup: false,
                shutdown: Some(Phase::Release),
            },
            &calls,
        );
        let startup = StartupRegistry::default();
        let shutdown = ShutdownRegistry::default();
        register(&points, &startup, &shutdown).unwrap();
        assert_eq!(startup.run().await, Vec::<String>::new());
        assert_eq!(*calls.lock().unwrap(), ["a.persist:Startup"]);
        shutdown.run().await.unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "a.persist:Startup",
                "a.persist:Shutdown { phase: Persist }",
                "b.release:Shutdown { phase: Release }",
            ]
        );
    }

    #[switchy_async::test]
    async fn a_plugin_joins_and_leaves_a_running_host() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let points = ExtensionPoints::new();
        declare(&points).unwrap();
        let shutdown = ShutdownRegistry::default();
        let data = lifecycle::Data {
            startup: true,
            shutdown: Some(Phase::Release),
        };
        // Twice: leaving frees the id for the plugin's next instance.
        for _ in 0..2 {
            contribute(&points, "a.live", &data, &calls);
            contribute(&points, "b.other", &data, &calls);
            join(&points, "a.live", &shutdown).await.unwrap();
            leave("a.live", &shutdown).await.unwrap();
            points.withdraw("a.live");
            points.withdraw("b.other");
        }
        let once = ["a.live:Startup", "a.live:Shutdown { phase: Release }"];
        assert_eq!(*calls.lock().unwrap(), [once, once].concat());
        shutdown.run().await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 4, "no step is left behind");
    }
}
