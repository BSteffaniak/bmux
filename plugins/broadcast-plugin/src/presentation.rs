//! The broadcast's live indicator on an attachment: the instance the
//! attachment keeps polls the local server and publishes the indicator as a
//! presentation fact through its attach presentation port, bundled or as a
//! dynamic library. Polling is asynchronous and never runs in rendering.
use bmux_broadcast_plugin_api::broadcast_presentation_v1 as presentation;
use bmux_config::ConfigPaths;
use bmux_plugin_sdk::rt;
use std::time::Duration;
/// Owned by the instance an attachment keeps; dropping removes the
/// attachment's indicator.
pub struct BroadcastPresentation {
    task: rt::JoinHandle<()>,
    indicator: std::sync::Arc<crate::indicator::FactIndicator>,
}
impl BroadcastPresentation {
    /// Start with the explicitly selected runtime paths (never default
    /// discovery), publishing the indicator through `port`, the attach
    /// presentation port of the instance the attachment keeps.
    ///
    /// # Errors
    /// Returns an error when no asynchronous runtime is available.
    pub fn install(
        paths: ConfigPaths,
        port: bmux_plugin::attach_presentation_port::AttachPresentationPort,
    ) -> Result<Self, String> {
        if !rt::runtime_available() {
            return Err("broadcast mirror needs runtime".to_owned());
        }
        let indicator = std::sync::Arc::new(crate::indicator::FactIndicator::bound(port));
        let task_indicator = std::sync::Arc::clone(&indicator);
        let task = rt::spawn_named("broadcast-indicator-mirror", async move {
            let indicator = task_indicator;
            let mut client = None;
            let mut mirror = crate::mirror::Mirror::default();
            let mut tick = rt::time::interval(Duration::from_millis(250));
            loop {
                tick.tick().await;
                // A late poll skips the ticks it missed.
                tick.reset();
                if client.is_none() {
                    match rt::time::timeout(
                        Duration::from_secs(1),
                        bmux_client::BmuxClient::connect_with_paths(&paths, "broadcast-indicator"),
                    )
                    .await
                    {
                        Ok(Ok(next)) => {
                            client = Some(next);
                            mirror.reconnect();
                        }
                        _ => {
                            if mirror.established {
                                indicator.update("unavailable", "unknown");
                            } else {
                                indicator.remove();
                            }
                            continue;
                        }
                    }
                }
                let Some(connection) = client.as_mut() else {
                    continue;
                };
                match rt::time::timeout(
                    Duration::from_secs(1),
                    presentation::client::status(connection),
                )
                .await
                {
                    Ok(Ok(status)) => {
                        if !mirror.accept(&status.state, status.revision) {
                            if !["live", "paused", "offline", "unavailable"]
                                .contains(&status.state.as_str())
                            {
                                indicator.update("unavailable", "unknown");
                                client = None;
                            }
                            continue;
                        }
                        match status.state.as_str() {
                            "live" => indicator.update("running", "live"),
                            "paused" => indicator.update("paused", "paused"),
                            "offline" => indicator.update("stopped", "offline"),
                            "unavailable" => indicator.update("unavailable", "unknown"),
                            _ => {
                                indicator.update("unavailable", "unknown");
                                client = None;
                            }
                        }
                    }
                    _ => {
                        if mirror.established {
                            indicator.update("unavailable", "unknown");
                        } else {
                            indicator.remove();
                        }
                        client = None;
                    }
                }
            }
        });
        Ok(Self { task, indicator })
    }
}
impl Drop for BroadcastPresentation {
    fn drop(&mut self) {
        self.task.abort();
        self.indicator.remove();
    }
}
