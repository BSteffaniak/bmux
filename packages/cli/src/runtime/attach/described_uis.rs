//! Described UIs of plugins that do not run inside the attach client.
//!
//! A plugin that publishes a UI description (`<plugin id>/ui`, declared with
//! `stream` delivery) sends whole [`Description`]s; this client runs each as
//! a [`DescribedUi`] mounted on its own presentation, so it is laid out,
//! painted and hit-tested here as Rust UIs are. Handler firings go back to
//! the plugin on `<plugin id>/ui/input`; on joining, the client asks for the
//! description on `<plugin id>/ui/resync`.

use std::sync::{Arc, Mutex};

use bmux_plugin::AttachPresentationResources;
use bmux_plugin::surface::{PluginSurfaceTarget, stream_input_kind};
use bmux_plugin_ui::described::{DescribedInput, DescribedUi, Description, ui_description_kind};
use bmux_plugin_ui::{Mount, MountedUi};

use super::published_streams::ResyncRequests;

/// Handler firings waiting for the attach loop to send them: the event kind
/// and the encoded [`DescribedInput`].
#[derive(Default)]
pub struct Fired {
    pending: Mutex<Vec<(String, Vec<u8>)>>,
    wake: Arc<switchy_async::sync::Notify>,
}

impl Fired {
    /// What fired since the last take, in order.
    pub fn take(&self) -> Vec<(String, Vec<u8>)> {
        self.pending
            .lock()
            .map(|mut pending| std::mem::take(&mut *pending))
            .unwrap_or_default()
    }

    /// What the attach loop waits on to send what fired.
    #[must_use]
    pub fn wake(&self) -> Arc<switchy_async::sync::Notify> {
        self.wake.clone()
    }

    fn push(&self, kind: String, input: &DescribedInput) {
        let Ok(payload) = bmux_plugin_sdk::encode_service_message(input) else {
            return;
        };
        if let Ok(mut pending) = self.pending.lock() {
            pending.push((kind, payload));
        }
        self.wake.notify_one();
    }
}

/// Follows the described UIs of every installed plugin that has one.
pub struct DescribedUis {
    tasks: Vec<switchy_async::task::JoinHandle<()>>,
    fired: Arc<Fired>,
}

impl DescribedUis {
    /// Follow the described UI of each of `plugin_ids`, asking for their
    /// descriptions through `resyncs`.
    #[must_use]
    pub fn install(
        plugin_ids: &[String],
        resources: &AttachPresentationResources,
        resyncs: &ResyncRequests,
    ) -> Self {
        let fired = Arc::new(Fired::default());
        let mut tasks = Vec::new();
        for owner in plugin_ids {
            let stream = ui_description_kind(owner);
            let kind = bmux_plugin::PluginEventKind::from(stream.clone());
            if let Err(error) = resources.events.register_bytes_channel(kind.clone()) {
                switchy_log::warn!(%owner, %error, "cannot follow described UI");
                continue;
            }
            let Ok(mut frames) = resources
                .events
                .subscribe::<bmux_plugin_sdk::EventBytes>(&kind)
            else {
                continue;
            };
            if let Ok(mut pending) = resyncs.lock() {
                pending.insert(format!("{stream}/resync"));
            }
            let owner = owner.clone();
            let resources = resources.clone();
            let input_kind = stream_input_kind(&stream);
            let fired = fired.clone();
            tasks.push(switchy_async::task::spawn(async move {
                let mut mounted: Option<MountedUi<DescribedUi>> = None;
                loop {
                    let bytes = match frames.recv().await {
                        Ok(bytes) => bytes,
                        // A later description replaces what was missed.
                        Err(switchy_async::sync::broadcast::error::RecvError::Lagged(_)) => {
                            continue;
                        }
                        Err(switchy_async::sync::broadcast::error::RecvError::Closed) => return,
                    };
                    let description =
                        match bmux_plugin_sdk::decode_service_message::<Description>(&bytes.0) {
                            Ok(description) => description,
                            Err(error) => {
                                switchy_log::warn!(%owner, %error, "malformed UI description");
                                continue;
                            }
                        };
                    if let Some(ui) = &mounted {
                        ui.handle().update_if(|ui| ui.describe(description));
                    } else {
                        let layout = description.layout.clone();
                        let fired = fired.clone();
                        let input_kind = input_kind.clone();
                        let mut ui = DescribedUi::with_sink(Arc::new(move |input| {
                            fired.push(input_kind.clone(), &input);
                        }));
                        ui.describe(description);
                        mounted = Some(MountedUi::mount(
                            &resources,
                            ui,
                            Mount::new(
                                owner.clone(),
                                layout.id.local_id.clone(),
                                PluginSurfaceTarget::Layout(layout.id.clone()),
                            ),
                            Some(layout),
                        ));
                    }
                }
            }));
        }
        Self { tasks, fired }
    }

    /// The handler firings to send.
    #[must_use]
    pub fn fired(&self) -> Arc<Fired> {
        self.fired.clone()
    }
}

impl Drop for DescribedUis {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
