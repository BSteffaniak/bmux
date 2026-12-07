//! Described UIs of plugins that do not run inside the attach client.
//!
//! A plugin that publishes a UI description (`<plugin id>/ui`, declared with
//! `stream` delivery) sends whole [`Description`]s; this client runs each of
//! their surfaces as a [`DescribedUi`] mounted on its own presentation, so it
//! is laid out, painted and hit-tested here as Rust UIs are. Handler firings
//! go back to the plugin as [`Fired`] frames on `<plugin id>/ui/input`; on
//! joining, the client asks for the description on `<plugin id>/ui/resync`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bmux_plugin::AttachPresentationResources;
use bmux_plugin::ExtensionRect;
use bmux_plugin::surface::{PluginSurfaceTarget, stream_input_kind};
use bmux_plugin_ui::described::{
    DescribedUi, Description, Fired as FiredInput, SurfaceDescription, ui_description_kind,
};
use bmux_plugin_ui::{Mount, MountedUi};

use super::published_streams::ResyncRequests;

/// Handler firings waiting for the attach loop to send them: the event kind
/// and the encoded [`FiredInput`].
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

    fn push(&self, kind: String, fired: &FiredInput) {
        let Ok(payload) = bmux_plugin_sdk::encode_service_message(fired) else {
            return;
        };
        if let Ok(mut pending) = self.pending.lock() {
            pending.push((kind, payload));
        }
        self.wake.notify_one();
    }
}

/// A described surface shown here, and where it was mounted.
struct Mounted {
    ui: MountedUi<DescribedUi>,
    target: PluginSurfaceTarget,
}

/// Where `surface` is mounted: in its layout, or nowhere of its own (only its
/// layers show).
fn target(surface: &SurfaceDescription) -> PluginSurfaceTarget {
    surface.layout.as_ref().map_or(
        PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 0, 0)),
        |layout| PluginSurfaceTarget::Layout(layout.id.clone()),
    )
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
                let mut mounted = BTreeMap::<String, Mounted>::new();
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
                    // Surfaces no longer described come down with their mounts.
                    mounted.retain(|name, _| {
                        description
                            .surfaces
                            .iter()
                            .any(|surface| &surface.name == name)
                    });
                    for surface in description.surfaces {
                        let target = target(&surface);
                        match mounted.get(&surface.name) {
                            Some(current) if current.target == target => {
                                current.ui.handle().update_if(|ui| ui.describe(surface));
                            }
                            _ => {
                                let name = surface.name.clone();
                                let fired = fired.clone();
                                let input_kind = input_kind.clone();
                                let sink_surface = name.clone();
                                let mut ui = DescribedUi::with_sink(Arc::new(move |input| {
                                    let fired_input = FiredInput {
                                        surface: sink_surface.clone(),
                                        input,
                                    };
                                    fired.push(input_kind.clone(), &fired_input);
                                }));
                                let layout = surface.layout.clone();
                                ui.describe(surface);
                                // A remount replaces the old one, which drops first.
                                mounted.remove(&name);
                                let ui = MountedUi::mount(
                                    &resources,
                                    ui,
                                    Mount::new(owner.clone(), name.clone(), target.clone()),
                                    layout,
                                );
                                mounted.insert(name, Mounted { ui, target });
                            }
                        }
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

#[cfg(test)]
mod tests {
    use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
    use bmux_plugin::{AttachInputEvent, AttachInputTarget, RenderStyle};
    use bmux_plugin_ui::Layer;
    use bmux_plugin_ui::described::{DescribedInput, Handler, Node, NodeKind};

    use super::*;

    const OWNER: &str = "test.described";

    fn text(text: &str) -> Node {
        Node::new(NodeKind::Text {
            text: text.to_owned(),
            style: RenderStyle::default(),
        })
    }

    fn panel() -> SurfaceDescription {
        let mut button = text(" + ");
        button.id = Some("plus".to_owned());
        button.handlers = vec![Handler::Click];
        SurfaceDescription {
            name: "panel".to_owned(),
            layout: Some(PluginLayoutRequest::split(
                PluginLayoutId::new(OWNER, "panel"),
                0,
                LayoutEdge::Right,
                LayoutExtent::Cells(10),
            )),
            root: Node::new(NodeKind::Column(vec![text("count"), button])),
            keys: false,
            paste: false,
        }
    }

    fn popup() -> SurfaceDescription {
        SurfaceDescription {
            name: "popup".to_owned(),
            layout: None,
            root: Node::new(NodeKind::Layer {
                layer: Layer::anchored("menu", bmux_presentation_scene::scene::Anchor::Center)
                    .modal(true),
                child: Box::new(text(" menu ")),
            }),
            keys: false,
            paste: false,
        }
    }

    fn resources() -> AttachPresentationResources {
        AttachPresentationResources {
            layouts: Arc::new(bmux_plugin::layout::PluginLayoutRegistry::new(8)),
            allocations: Arc::default(),
            surfaces: Arc::new(bmux_plugin::surface::PluginSurfaceRegistry::new(8)),
            input: Arc::default(),
            events: Arc::new(bmux_plugin::EventBus::new()),
            facts: std::sync::Arc::default(),
            alerts: std::sync::Arc::default(),
            plugin_settings: Arc::default(),
            local_state_dir: None,
        }
    }

    fn publish(resources: &AttachPresentationResources, surfaces: Vec<SurfaceDescription>) {
        let kind = bmux_plugin::PluginEventKind::from(ui_description_kind(OWNER));
        let bytes = bmux_plugin_sdk::encode_service_message(&Description { surfaces }).unwrap();
        resources.events.emit_from_bytes(&kind, &bytes).unwrap();
    }

    /// Wait until the registry's surfaces satisfy `done`.
    async fn until(
        resources: &AttachPresentationResources,
        done: impl Fn(&[String]) -> bool + Send + Sync,
    ) {
        switchy_async::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let names = resources
                    .surfaces
                    .surface_arcs()
                    .iter()
                    .map(|surface| surface.id.local_id.clone())
                    .collect::<Vec<_>>();
                if done(&names) {
                    return;
                }
                switchy_async::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the surfaces settle: {:?}",
                resources
                    .surfaces
                    .surface_arcs()
                    .iter()
                    .map(|surface| surface.id.clone())
                    .collect::<Vec<_>>()
            )
        });
    }

    /// Each described surface is mounted here; one dropped from a later
    /// description comes down; a click fires back framed with its surface.
    #[switchy_async::test(real_time)]
    async fn described_surfaces_mount_and_fire_back() {
        let resources = resources();
        let resyncs = ResyncRequests::default();
        let uis = DescribedUis::install(&[OWNER.to_owned()], &resources, &resyncs);
        assert!(
            resyncs
                .lock()
                .unwrap()
                .contains(&format!("{OWNER}/ui/resync")),
            "joining asks for the description"
        );
        publish(&resources, vec![panel(), popup()]);
        until(&resources, |names| {
            names.iter().any(|name| name == "panel") && names.iter().any(|name| name == "menu")
        })
        .await;

        let panel_surface = resources
            .surfaces
            .surface_arcs()
            .into_iter()
            .find(|surface| surface.id.local_id == "panel")
            .unwrap();
        let region = panel_surface
            .interactive_regions
            .iter()
            .find(|region| region.local_id == "plus")
            .expect("the button's region");
        let endpoint = region.endpoint.clone().expect("a runtime endpoint");
        let click = AttachInputEvent {
            event_kind: "pointer".to_owned(),
            phase: "down".to_owned(),
            button: Some("left".to_owned()),
            click_count: 1,
            target: Some(AttachInputTarget {
                surface: "panel".to_owned(),
                region: "plus".to_owned(),
                revision: panel_surface.revision,
                key: None,
            }),
            ..AttachInputEvent::default()
        };
        assert!(matches!(
            resources.input.dispatch(&endpoint, &click),
            bmux_plugin::AttachPresentationInputDispatch::Handled(result) if result.consumed
        ));
        let fired = uis.fired().take();
        let [(kind, payload)] = &fired[..] else {
            panic!("one firing: {fired:?}");
        };
        assert_eq!(kind, &format!("{OWNER}/ui/input"));
        let fired: FiredInput = bmux_plugin_sdk::decode_service_message(payload).unwrap();
        assert_eq!(fired.surface, "panel");
        assert_eq!(
            fired.input,
            DescribedInput::Click {
                id: "plus".to_owned()
            }
        );

        // The popup is no longer described: its menu comes down.
        publish(&resources, vec![panel()]);
        until(&resources, |names| {
            names.iter().any(|name| name == "panel") && !names.iter().any(|name| name == "menu")
        })
        .await;
    }
}
