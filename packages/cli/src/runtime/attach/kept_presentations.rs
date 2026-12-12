//! Plugin presentations an attachment keeps for its lifetime.
//!
//! The attachment declares the presentation extension point
//! (`bmux_attach_input_protocol::extension_points::presentation_v1`) and
//! keeps one instance of every enabled plugin whose manifest contributes to
//! it, bundled or as a dynamic library, in its owned frontends. Each
//! activation is first offered its own attach presentation port
//! (`bmux_plugin::attach_presentation_port`) over this attachment's
//! registries, alerts and presentation facts. What the presentation's own
//! input registry takes reaches the attachment as routes; the attachment's
//! input registry forwards matching input, the space it allocates the
//! presentation's layouts and its acknowledgements through the instance's
//! contribution to the point, one call after another, awaiting each answer
//! it needs. Nothing here knows any plugin or what it shows.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use bmux_attach_input_protocol::extension_points::presentation_v1 as point;
use bmux_plugin::attach_presentation_port::{
    AttachPresentationFacts, AttachPresentationHost, RegistryPresentationHost,
};
use bmux_plugin::layout::PluginLayoutId;
use bmux_plugin::{
    AttachAlerts, AttachInputEndpoint, AttachInputEvent, AttachInputResult,
    AttachPresentationResources, Extension, ExtensionPoints, ExtensionRect, PresentationFuture,
    PresentationInputForwarder, PresentationRoutes,
};
use bmux_plugin_sdk::author::ExtensionPoint;

use crate::runtime::plugin_runtime::{OwnedFrontends, RuntimeCommandState};

type Job = Box<dyn FnOnce(Arc<Extension<point::Point>>) -> PresentationFuture<()> + Send>;

/// Calls on one kept presentation, in the order they were made.
struct Forwarder {
    plugin_id: String,
    jobs: switchy_async::sync::mpsc::UnboundedSender<Job>,
    /// The last allocation sent for each layout: the attachment allocates on
    /// every frame, the presentation hears only of changes.
    allocations: Mutex<BTreeMap<PluginLayoutId, ExtensionRect>>,
}

impl Forwarder {
    /// A forwarder whose calls wait for `extension`: the instance's
    /// contribution, once it activated.
    fn start(
        plugin_id: &str,
        extension: switchy_async::sync::oneshot::Receiver<Arc<Extension<point::Point>>>,
    ) -> (Arc<Self>, switchy_async::task::JoinHandle<()>) {
        let (jobs, mut queued) = switchy_async::sync::mpsc::unbounded_channel::<Job>();
        let task = switchy_async::task::spawn(async move {
            // An instance that never contributed takes nothing: its queued
            // calls end unanswered.
            let Ok(extension) = extension.await else {
                return;
            };
            while let Some(job) = queued.recv().await {
                job(Arc::clone(&extension)).await;
            }
        });
        (
            Arc::new(Self {
                plugin_id: plugin_id.to_owned(),
                jobs,
                allocations: Mutex::default(),
            }),
            task,
        )
    }

    /// Queue `request`, answering with its decoded response (the default
    /// answer, a decline, when the call failed).
    fn ask<R>(&self, request: point::Request) -> PresentationFuture<R>
    where
        R: serde::de::DeserializeOwned + Default + Send + 'static,
    {
        let (answer, answered) = switchy_async::sync::oneshot::channel();
        let plugin_id = self.plugin_id.clone();
        let job: Job = Box::new(move |extension| {
            Box::pin(async move {
                let result = extension.call::<R>(&request).await;
                if let Err(error) = &result {
                    switchy_log::warn!(%plugin_id, %error, "kept presentation call failed");
                }
                let _ = answer.send(result.unwrap_or_default());
            })
        });
        let queued = self.jobs.send(job).is_ok();
        Box::pin(async move {
            if !queued {
                return R::default();
            }
            answered.await.unwrap_or_default()
        })
    }

    /// Queue `request` without waiting for it.
    fn tell(&self, request: point::Request) {
        drop(self.ask::<()>(request));
    }

    fn allocated(&self, layout: PluginLayoutId, rect: ExtensionRect) {
        let changed = self
            .allocations
            .lock()
            .is_ok_and(|mut sent| sent.insert(layout.clone(), rect) != Some(rect));
        if changed {
            self.tell(point::Request::Allocated {
                layout: layout.local_id,
                rect: rect.into(),
            });
        }
    }
}

fn result(
    answer: PresentationFuture<Option<bmux_attach_input_protocol::attach_input::InputResult>>,
) -> PresentationFuture<Option<AttachInputResult>> {
    Box::pin(async move { answer.await.map(Into::into) })
}

impl PresentationInputForwarder for Forwarder {
    fn input(
        &self,
        endpoint: AttachInputEndpoint,
        event: AttachInputEvent,
    ) -> PresentationFuture<Option<AttachInputResult>> {
        result(self.ask(point::Request::Input {
            endpoint: endpoint.into(),
            event: (&event).into(),
        }))
    }

    fn shortcut(&self, event: AttachInputEvent) -> PresentationFuture<Option<AttachInputResult>> {
        result(self.ask(point::Request::Shortcut {
            event: (&event).into(),
        }))
    }

    fn paste(
        &self,
        endpoint: AttachInputEndpoint,
        hook: String,
        text: String,
    ) -> PresentationFuture<Option<AttachInputResult>> {
        result(self.ask(point::Request::Paste {
            endpoint: endpoint.into(),
            hook,
            text,
        }))
    }

    fn focus_changed(
        &self,
        endpoint: AttachInputEndpoint,
        hook: String,
        focused: bool,
    ) -> PresentationFuture<bool> {
        self.ask::<bool>(point::Request::FocusChanged {
            endpoint: endpoint.into(),
            hook,
            focused,
        })
    }

    fn focus_lost(&self, endpoint: AttachInputEndpoint, hook: String) -> PresentationFuture<bool> {
        self.ask::<bool>(point::Request::FocusLost {
            endpoint: endpoint.into(),
            hook,
        })
    }

    fn committed(&self, endpoint: AttachInputEndpoint, revision: u64) {
        self.tell(point::Request::Committed {
            endpoint: endpoint.into(),
            revision,
        });
    }

    fn response(
        &self,
        endpoint: AttachInputEndpoint,
        payload: Vec<u8>,
    ) -> PresentationFuture<Option<AttachInputResult>> {
        result(self.ask(point::Request::Response {
            endpoint: endpoint.into(),
            payload,
        }))
    }

    fn command(
        &self,
        name: String,
        arguments: Vec<String>,
    ) -> PresentationFuture<Option<AttachInputResult>> {
        result(self.ask(point::Request::RunCommand { name, arguments }))
    }
}

/// The presentations one attachment keeps. Dropping it takes down what they
/// published and stops forwarding to them; their instances are deactivated
/// with the attachment's other owned frontends.
pub struct KeptPresentations {
    hosts: Vec<Arc<RegistryPresentationHost>>,
    tasks: Vec<switchy_async::task::JoinHandle<()>>,
}

impl KeptPresentations {
    /// Keep the presentation of each of `plugin_ids` (in order) in
    /// `frontends`, over `resources`, with the `attachment`'s configuration
    /// and directories. A presentation that fails to start is reported and
    /// left out.
    pub async fn start(
        plugin_ids: &[String],
        state: Option<&RuntimeCommandState>,
        frontends: Option<&Arc<OwnedFrontends>>,
        attachment: (&bmux_config::BmuxConfig, &bmux_config::ConfigPaths),
        resources: &AttachPresentationResources,
        alerts: &Arc<RwLock<AttachAlerts>>,
    ) -> Self {
        let mut kept = Self {
            hosts: Vec::new(),
            tasks: Vec::new(),
        };
        if plugin_ids.is_empty() {
            return kept;
        }
        let (Some(state), Some(frontends)) = (state, frontends) else {
            switchy_log::warn!("attach keeps no plugin instances; no plugin presents in it");
            return kept;
        };
        let facts = match AttachPresentationFacts::new(Arc::clone(&resources.events)) {
            Ok(facts) => Arc::new(facts),
            Err(error) => {
                switchy_log::warn!(%error, "attach presentation facts unavailable");
                return kept;
            }
        };
        let points = ExtensionPoints::new();
        if let Err(error) = points.declare::<point::Point>() {
            switchy_log::warn!(%error, "attach presentation point unavailable");
            return kept;
        }
        for (order, plugin_id) in plugin_ids.iter().enumerate() {
            let order = i64::try_from(order).unwrap_or(i64::MAX);
            let (contributed, extension) = switchy_async::sync::oneshot::channel();
            let (forwarder, task) = Forwarder::start(plugin_id, extension);
            kept.tasks.push(task);
            let host = Arc::new(port_host(
                plugin_id, order, &forwarder, resources, alerts, &facts,
            ));
            kept.hosts.push(Arc::clone(&host));
            let Some(instance) = keep(state, frontends, attachment, plugin_id, host).await else {
                continue;
            };
            if let Err(error) = instance.contribute_extensions(&points).await {
                switchy_log::warn!(%plugin_id, %error, "presentation contributions refused");
                continue;
            }
            let extension = points
                .set::<point::Point>()
                .and_then(|set| set.snapshot())
                .ok()
                .and_then(|extensions| {
                    extensions
                        .into_iter()
                        .find(|extension| extension.plugin_id == *plugin_id)
                });
            if let Some(extension) = extension {
                let _ = contributed.send(Arc::new(extension));
            } else {
                switchy_log::warn!(
                    %plugin_id,
                    point = point::Point::ID,
                    "kept instance does not contribute its presentation"
                );
            }
        }
        kept
    }
}

/// The host side of `plugin_id`'s port over the attachment's `resources`:
/// allocations and routes go to `forwarder`, offered shortcuts at `order`.
fn port_host(
    plugin_id: &str,
    order: i64,
    forwarder: &Arc<Forwarder>,
    resources: &AttachPresentationResources,
    alerts: &Arc<RwLock<AttachAlerts>>,
    facts: &Arc<AttachPresentationFacts>,
) -> RegistryPresentationHost {
    let allocated = {
        let forwarder = Arc::downgrade(forwarder);
        Arc::new(move |layout, rect| {
            if let Some(forwarder) = forwarder.upgrade() {
                forwarder.allocated(layout, rect);
            }
        })
    };
    let routes = {
        let input = Arc::downgrade(&resources.input);
        let forwarder = Arc::clone(forwarder);
        let plugin_id = plugin_id.to_owned();
        Arc::new(move |routes: PresentationRoutes| {
            if let Some(input) = input.upgrade() {
                input.forward(
                    plugin_id.clone(),
                    order,
                    routes,
                    Arc::clone(&forwarder) as Arc<dyn PresentationInputForwarder>,
                );
            }
        })
    };
    RegistryPresentationHost::new(
        plugin_id,
        resources,
        Arc::clone(alerts),
        Arc::clone(facts),
        allocated,
        routes,
    )
}

/// Keep `plugin_id`'s instance in `frontends`, offering it `host` as its
/// presentation port; `None` (reported) when it did not activate.
async fn keep(
    state: &RuntimeCommandState,
    frontends: &Arc<OwnedFrontends>,
    attachment: (&bmux_config::BmuxConfig, &bmux_config::ConfigPaths),
    plugin_id: &str,
    host: Arc<RegistryPresentationHost>,
) -> Option<crate::runtime::plugin_runtime::ProductionPlugin> {
    let port: Arc<bmux_plugin::ActivationBinder> = Arc::new(move |_scope, capabilities| {
        bmux_plugin::attach_presentation_port::offer(
            capabilities,
            Arc::clone(&host) as Arc<dyn AttachPresentationHost>,
        )
        .map_err(|error| bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: error.message,
        })
    });
    let state = state.clone();
    let frontends = Arc::clone(frontends);
    let id = plugin_id.to_owned();
    let (config, paths) = (attachment.0.clone(), attachment.1.clone());
    // Activation settles synchronously.
    let activation = switchy_async::task::spawn_blocking(move || {
        crate::runtime::plugin_runtime::keep_attach_presentation(
            &state, &frontends, &id, port, &config, &paths,
        )
    })
    .await;
    match activation {
        Ok(Ok(instance)) => Some(instance),
        Ok(Err(error)) => {
            switchy_log::warn!(%plugin_id, error = %format!("{error:#}"), "presentation not kept");
            None
        }
        Err(error) => {
            switchy_log::warn!(%plugin_id, %error, "presentation not kept");
            None
        }
    }
}

impl Drop for KeptPresentations {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        for host in &self.hosts {
            host.withdraw();
        }
    }
}
