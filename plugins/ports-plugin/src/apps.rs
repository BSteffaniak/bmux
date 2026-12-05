//! The `ports-apps` state channel: every app found in a pane, published after
//! every change to the registry, so views (the tabs plugin, then the
//! sidebar) show a pane's apps without asking.
use crate::gateway;
use crate::registry::Registry;
use bmux_plugin_sdk::PluginHostServices;
use bmux_ports_model::{Origin, Route};
use bmux_ports_plugin_api::ports_apps::{AppsSnapshot, PaneApp, STATE_KIND};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Publishes the registry's pane apps on the host's event bus.
pub struct Publisher {
    host: PluginHostServices,
    registry: Arc<Registry>,
    gateway: Arc<gateway::Shared>,
    revision: AtomicU64,
}

impl Publisher {
    /// Register the channel, publish what the registry holds now, and
    /// publish again after every change.
    ///
    /// # Errors
    ///
    /// Fails when the host refuses the channel.
    pub fn start(
        host: PluginHostServices,
        registry: &Arc<Registry>,
        gateway: Arc<gateway::Shared>,
    ) -> bmux_plugin_sdk::Result<Arc<Self>> {
        host.register_event_channel(STATE_KIND.as_str(), true)?;
        let publisher = Arc::new(Self {
            host,
            registry: Arc::clone(registry),
            gateway,
            revision: AtomicU64::new(0),
        });
        publisher.publish();
        let weak = Arc::downgrade(&publisher);
        registry.on_change(Arc::new(move || {
            if let Some(publisher) = weak.upgrade() {
                publisher.publish();
            }
        }));
        Ok(publisher)
    }

    /// The registry's pane apps now.
    pub fn snapshot(&self) -> AppsSnapshot {
        let port = self.gateway.get().address.map(|address| address.port());
        AppsSnapshot {
            apps: self
                .registry
                .endpoints()
                .into_iter()
                .filter_map(|endpoint| match endpoint.origin {
                    Origin::Pane { session, pane, .. } => Some(PaneApp {
                        session_id: session,
                        pane_id: pane,
                        url: port.map(|port| {
                            Route {
                                app: endpoint.name.clone(),
                                host: None,
                            }
                            .url(false, port)
                        }),
                        name: endpoint.name.to_string(),
                    }),
                    Origin::Process { .. } | Origin::Exposed => None,
                })
                .collect(),
            revision: self.revision.fetch_add(1, Ordering::Relaxed) + 1,
        }
    }

    fn publish(&self) {
        let published = serde_json::to_vec(&self.snapshot())
            .map_err(|error| error.to_string())
            .and_then(|payload| {
                self.host
                    .publish_event(STATE_KIND.as_str(), &payload)
                    .map_err(|error| error.to_string())
            });
        if let Err(error) = published {
            switchy_log::debug!(error = %error, "ports.apps.publish_failed");
        }
    }
}
