//! Presentations published by plugins that do not run inside the attach client.
//!
//! A plugin publishes its whole presentation (layout requests and surfaces) as
//! retained JSON state on `<plugin id>/presentation`, declared in its manifest
//! with `forward_to_streaming_clients = true`. The server forwards it to every
//! streaming client; this companion lowers each snapshot into the same layout
//! and surface registries in-process presentations publish into, under the
//! publishing plugin's own id. Input on a published region becomes an
//! invocation of `handle-input` at the region's endpoint: the publisher's
//! provider of the `@provider-scoped` attach input contract
//! (`bmux_attach_input_protocol`), its request encoded through the generated
//! endpoint. The host runs it asynchronously like any other surface action.

use std::collections::{BTreeMap, BTreeSet};
use switchy_thread::sync::{Arc, Mutex};

use bmux_plugin::layout::{PluginLayoutId, PluginLayoutPublishError, PluginLayoutSnapshot};
use bmux_plugin::surface::{PluginSurfaceSnapshot, PublishedPresentation, presentation_event_kind};
use bmux_plugin::{
    AttachInputEndpoint, AttachInputEvent, AttachInputResult, AttachInputServiceInvocation,
    AttachPresentationResources, ExtensionRect, PluginEventKind,
};

pub type Endpoints = Arc<Mutex<BTreeMap<String, BTreeSet<AttachInputEndpoint>>>>;

/// The registries a published presentation is lowered into.
#[derive(Clone)]
pub struct Registries {
    pub layouts: Arc<bmux_plugin::layout::PluginLayoutRegistry>,
    pub surfaces: Arc<bmux_plugin::surface::PluginSurfaceRegistry>,
    pub input: Arc<bmux_plugin::AttachPresentationInputRegistry>,
    pub allocations: Arc<bmux_plugin::layout::AllocationRegistry>,
    pub feedback: Arc<switchy_thread::sync::RwLock<AllocationFeedback>>,
}

impl Registries {
    /// The registries of `resources`, with the attach runtime's allocation
    /// `feedback`.
    #[must_use]
    pub fn of(
        resources: &AttachPresentationResources,
        feedback: &Arc<switchy_thread::sync::RwLock<AllocationFeedback>>,
    ) -> Self {
        Self {
            layouts: resources.layouts.clone(),
            surfaces: resources.surfaces.clone(),
            input: resources.input.clone(),
            allocations: resources.allocations.clone(),
            feedback: Arc::clone(feedback),
        }
    }
}

/// The space the host allocates published UIs' layouts, sent to each as an
/// `allocation` input event at the endpoint its presentation declares: a UI
/// outside the attach client cannot read the host's allocations.
#[derive(Default)]
pub struct AllocationFeedback {
    endpoints: BTreeMap<String, AttachInputEndpoint>,
    layouts: BTreeMap<String, Vec<PluginLayoutId>>,
    sent: BTreeMap<PluginLayoutId, ExtensionRect>,
    pending: Vec<AttachInputServiceInvocation>,
    /// Wakes the attach loop to send what is pending.
    wake: Arc<switchy_async::sync::Notify>,
}

impl AllocationFeedback {
    /// What waits to be sent, taken.
    pub fn take(&mut self) -> Vec<AttachInputServiceInvocation> {
        std::mem::take(&mut self.pending)
    }

    /// What the attach loop waits on to send.
    #[must_use]
    pub fn wake(&self) -> Arc<switchy_async::sync::Notify> {
        self.wake.clone()
    }

    fn allocated(&mut self, owner: &str, layout: &PluginLayoutId, rect: ExtensionRect) {
        if self.sent.get(layout) == Some(&rect) {
            return;
        }
        let Some(endpoint) = self.endpoints.get(owner) else {
            return;
        };
        let event = AttachInputEvent::of(bmux_plugin::AttachInput::Allocation(rect));
        let invocation = match bmux_attach_input_protocol::invocation(endpoint, &event) {
            Ok(invocation) => invocation,
            Err(error) => {
                switchy_log::debug!(owner, error = error.as_str(), "allocation not sent");
                return;
            }
        };
        self.sent.insert(layout.clone(), rect);
        self.pending.push(invocation);
        self.wake.notify_one();
    }
}

/// Stop sending `owners` their allocations.
pub fn forget_allocations(owners: &[String], resources: &Registries) {
    let Ok(mut feedback) = resources.feedback.write() else {
        return;
    };
    for owner in owners {
        feedback.endpoints.remove(owner);
        for id in feedback.layouts.remove(owner).into_iter().flatten() {
            feedback.sent.remove(&id);
            resources.allocations.remove(&id);
        }
    }
}

/// Send `owner`'s allocations of `layouts` to `endpoint` (none: send none).
/// A new snapshot (`fresh`) may be a restarted plugin: it is sent its
/// allocations again.
fn follow_allocations(
    owner: &str,
    layouts: &[bmux_plugin::layout::PluginLayoutRequest],
    endpoint: Option<AttachInputEndpoint>,
    fresh: bool,
    resources: &Registries,
) {
    let ids = layouts
        .iter()
        .map(|request| request.id.clone())
        .filter(|id| id.owner_plugin_id == owner)
        .collect::<Vec<_>>();
    let Ok(mut feedback) = resources.feedback.write() else {
        return;
    };
    let previous = feedback.layouts.insert(owner.to_owned(), ids.clone());
    for id in previous.into_iter().flatten() {
        if !ids.contains(&id) || fresh {
            feedback.sent.remove(&id);
        }
        if !ids.contains(&id) {
            resources.allocations.remove(&id);
        }
    }
    match endpoint {
        Some(endpoint) => {
            feedback.endpoints.insert(owner.to_owned(), endpoint);
        }
        None if fresh => {
            feedback.endpoints.remove(owner);
        }
        None => {}
    }
    drop(feedback);
    for id in ids {
        let feedback = resources.feedback.clone();
        let owner = owner.to_owned();
        let layout = id.clone();
        resources.allocations.register(
            id,
            Arc::new(move |rect| {
                if let Ok(mut feedback) = feedback.write() {
                    feedback.allocated(&owner, &layout, rect);
                }
            }),
        );
    }
}

/// Lowers every installed plugin's published presentation for one attach view.
pub struct PublishedPresentations {
    owners: Vec<String>,
    tasks: Vec<switchy_async::task::JoinHandle<()>>,
    registries: Registries,
    endpoints: Endpoints,
}

impl PublishedPresentations {
    /// Follow the presentation of each of `plugin_ids`.
    #[must_use]
    pub fn install(
        plugin_ids: &[String],
        resources: &AttachPresentationResources,
        registries: &Registries,
    ) -> Self {
        let endpoints: Endpoints = Arc::default();
        let mut tasks = Vec::new();
        for owner in plugin_ids {
            let kind = PluginEventKind::from(presentation_event_kind(owner));
            if let Err(error) = resources.events.register_json_state_channel(kind.clone()) {
                switchy_log::warn!(%owner, %error, "cannot follow published presentation");
                continue;
            }
            let Ok((_, mut updates)) = resources.events.subscribe_state::<serde_json::Value>(&kind)
            else {
                continue;
            };
            let owner = owner.clone();
            let registries = registries.clone();
            let endpoints = endpoints.clone();
            tasks.push(switchy_async::task::spawn(async move {
                while updates.changed().await.is_ok() {
                    let value = updates.borrow_and_update().clone();
                    if value.is_null() {
                        continue;
                    }
                    match serde_json::from_value::<PublishedPresentation>(value.as_ref().clone()) {
                        Ok(presentation) => {
                            if let Err(error) = apply(&owner, presentation, &registries, &endpoints)
                            {
                                switchy_log::warn!(%owner, %error, "rejected published presentation");
                            }
                        }
                        Err(error) => {
                            switchy_log::warn!(%owner, %error, "malformed published presentation");
                        }
                    }
                }
            }));
        }
        Self {
            owners: plugin_ids.to_vec(),
            tasks,
            registries: registries.clone(),
            endpoints,
        }
    }
}

impl Drop for PublishedPresentations {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        for owner in &self.owners {
            self.registries.layouts.remove_owner(owner);
            self.registries.surfaces.remove_owner(owner);
        }
        forget_allocations(&self.owners, &self.registries);
        if let Ok(endpoints) = self.endpoints.lock() {
            for endpoint in endpoints.values().flatten() {
                self.registries.input.remove(endpoint);
            }
        }
    }
}

/// Lower one published snapshot into the registries under `owner`.
///
/// # Errors
/// Returns the registries' validation failures (foreign ownership, limits).
pub fn apply(
    owner: &str,
    presentation: PublishedPresentation,
    resources: &Registries,
    endpoints: &Endpoints,
) -> Result<(), String> {
    let revision = presentation.revision.max(1);
    follow_allocations(
        owner,
        &presentation.layouts,
        presentation.input.clone(),
        true,
        resources,
    );
    let layouts = PluginLayoutSnapshot {
        revision,
        requests: presentation.layouts,
    };
    match resources.layouts.publish(owner, layouts.clone()) {
        Ok(_) => {}
        // A restarted plugin counts its revisions from the start again.
        Err(PluginLayoutPublishError::ConflictingRevision) => {
            resources.layouts.remove_owner(owner);
            resources
                .layouts
                .publish(owner, layouts)
                .map_err(|error| format!("layouts: {error:?}"))?;
        }
        Err(error) => return Err(format!("layouts: {error:?}")),
    }
    let mut surfaces = presentation.surfaces;
    for surface in &mut surfaces {
        surface.revision = revision;
    }
    resources
        .surfaces
        .publish_advancing(owner, PluginSurfaceSnapshot { revision, surfaces })
        .map_err(|error| format!("surfaces: {error:?}"))?;
    follow_endpoints(owner, resources, endpoints)
}

/// Apply one stream frame's changes under `owner`: its layout requests when
/// they changed, and its surfaces' change set.
///
/// # Errors
/// Returns the registries' validation failures; the stream must resync.
pub fn apply_changes(
    owner: &str,
    layouts: Option<Vec<bmux_plugin::layout::PluginLayoutRequest>>,
    publication: bmux_plugin::surface::PluginSurfacePublication,
    resources: &Registries,
    endpoints: &Endpoints,
) -> Result<(), String> {
    if let Some(requests) = layouts {
        follow_allocations(owner, &requests, None, false, resources);
        let revision = resources
            .layouts
            .owner_revision(owner)
            .unwrap_or(0)
            .saturating_add(1);
        resources
            .layouts
            .publish(owner, PluginLayoutSnapshot { revision, requests })
            .map_err(|error| format!("layouts: {error:?}"))?;
    }
    resources
        .surfaces
        .apply(owner, publication)
        .map_err(|error| format!("surfaces: {error:?}"))?;
    follow_endpoints(owner, resources, endpoints)
}

/// Route input on `owner`'s regions to their endpoints, and stop routing it
/// to endpoints no region names any more.
fn follow_endpoints(
    owner: &str,
    resources: &Registries,
    endpoints: &Endpoints,
) -> Result<(), String> {
    let wanted = resources
        .surfaces
        .owner_surface_arcs(owner)
        .map_or_default(|(_, surfaces)| surfaces)
        .iter()
        .flat_map(|surface| surface.interactive_regions.clone())
        .filter_map(|region| region.endpoint)
        .collect::<BTreeSet<_>>();
    let mut endpoints = endpoints.lock().map_err(|_| "endpoint lock poisoned")?;
    let held = endpoints.entry(owner.to_string()).or_default();
    for endpoint in held.difference(&wanted) {
        resources.input.remove(endpoint);
    }
    for endpoint in wanted.difference(held) {
        let target = endpoint.clone();
        resources.input.register(
            endpoint.clone(),
            Arc::new(move |event| forward(&target, event)),
        );
    }
    *held = wanted;
    drop(endpoints);
    Ok(())
}

/// Deliver `event` to the plugin by invoking `handle-input` at `endpoint`.
/// Pointer moves are not forwarded: a remote round trip per motion event would
/// flood the plugin.
fn forward(endpoint: &AttachInputEndpoint, event: &AttachInputEvent) -> Option<AttachInputResult> {
    if let bmux_plugin::AttachInput::Pointer(pointer) = event.input()
        && matches!(
            pointer.phase,
            bmux_plugin::AttachPointerPhase::Move | bmux_plugin::AttachPointerPhase::Drag
        )
    {
        return None;
    }
    let invocation = bmux_attach_input_protocol::invocation(endpoint, event)
        .map_err(|error| {
            switchy_log::debug!(
                capability = endpoint.capability.as_str(),
                error = error.as_str(),
                "published input not forwarded"
            );
        })
        .ok()?;
    Some(AttachInputResult {
        consumed: true,
        service_invocation: Some(invocation),
        ..AttachInputResult::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin::RenderOp;
    use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
    use bmux_plugin::surface::{PluginSurface, PluginSurfaceId, PluginSurfaceRegion};
    use bmux_plugin::{ExtensionRect, RenderStyle};
    use switchy_uuid::Uuid;

    const OWNER: &str = "example.remote";

    fn endpoint() -> AttachInputEndpoint {
        bmux_attach_input_protocol::endpoint("example.remote.input")
    }

    /// The event a `handle-input` request carries.
    fn sent_event(payload: &[u8]) -> AttachInputEvent {
        use bmux_attach_input_protocol::attach_input;
        let body = bmux_plugin_sdk::service_contract::decode_for(
            attach_input::INTERFACE_ID.as_str(),
            attach_input::SERVICE_CONTRACT,
            payload,
        )
        .expect("a checked attach-input request");
        bmux_plugin_sdk::decode_service_message::<attach_input::client::HandleInputRequest>(body)
            .expect("a handle-input request")
            .event
            .into()
    }

    fn presentation(revision: u64, label: &str) -> PublishedPresentation {
        let layout = PluginLayoutId::new(OWNER, "panel");
        PublishedPresentation {
            revision,
            layouts: vec![PluginLayoutRequest::split(
                layout.clone(),
                0,
                LayoutEdge::Right,
                LayoutExtent::Cells(10),
            )],
            surfaces: vec![
                PluginSurface::layout(
                    PluginSurfaceId::new(OWNER, "panel", Uuid::from_u128(1)),
                    0,
                    layout,
                    vec![RenderOp::text_run(0, 0, label, RenderStyle::new())],
                )
                .interactive_region(
                    PluginSurfaceRegion::new("button", ExtensionRect::new(0, 0, 10, 1))
                        .endpoint(endpoint()),
                ),
            ],
            input: None,
        }
    }

    fn event(phase: &str) -> AttachInputEvent {
        AttachInputEvent {
            click_count: 0,
            target: None,
            hook_id: String::new(),
            event_kind: "pointer".into(),
            phase: phase.into(),
            button: Some("left".into()),
            key: None,
            col: Some(1),
            row: Some(0),
            wheel_delta: 0,
            modifiers: bmux_plugin::AttachInputModifiers::default(),
            focused_pane: None,
            hovered_pane: None,
            screen_col: None,
            screen_row: None,
            allocation: None,
        }
    }

    /// `resources`' registries, with allocation feedback of their own.
    fn registries(resources: &AttachPresentationResources) -> Registries {
        Registries::of(resources, &Arc::default())
    }

    #[switchy_async::test]
    async fn published_snapshots_reach_the_registries_and_input_becomes_invocations() {
        let resources = AttachPresentationResources::isolated(64);
        let installed = PublishedPresentations::install(
            &[OWNER.to_string()],
            &resources,
            &registries(&resources),
        );
        let kind = PluginEventKind::from(presentation_event_kind(OWNER));
        resources
            .events
            .emit_json(
                &kind,
                &serde_json::to_value(presentation(1, "first")).unwrap(),
            )
            .unwrap();
        // The companion applies forwarded state asynchronously.
        bmux_test_support::wait::until_async(
            "the companion to lower the published surfaces",
            || resources.surfaces.owner_snapshot(OWNER).is_some(),
            || switchy_async::time::sleep(bmux_test_support::wait::POLL_INTERVAL),
        )
        .await;
        let surfaces = resources
            .surfaces
            .owner_snapshot(OWNER)
            .expect("surfaces lowered");
        assert_eq!(surfaces.surfaces.len(), 1);
        assert_eq!(resources.layouts.requests().len(), 1);

        let down = resources
            .input
            .invoke(&endpoint(), &event("down"))
            .await
            .unwrap();
        assert!(down.consumed);
        let invocation = down.service_invocation.unwrap();
        assert_eq!(invocation.endpoint, endpoint());
        assert_eq!(sent_event(&invocation.payload), event("down"));
        assert!(
            resources
                .input
                .invoke(&endpoint(), &event("move"))
                .await
                .is_none()
        );

        // A restarted plugin starting its revisions over still replaces the view.
        let endpoints = Endpoints::default();
        apply(
            OWNER,
            presentation(1, "again"),
            &registries(&resources),
            &endpoints,
        )
        .unwrap();
        drop(installed);
        assert!(resources.surfaces.owner_snapshot(OWNER).is_none());
        assert_eq!(resources.layouts.requests().len(), 0);
    }

    #[test]
    fn foreign_surfaces_are_rejected() {
        let resources = AttachPresentationResources::isolated(64);
        let mut foreign = presentation(1, "x");
        foreign.surfaces[0].id = PluginSurfaceId::new("someone.else", "panel", Uuid::from_u128(1));
        assert!(
            apply(
                OWNER,
                foreign,
                &registries(&resources),
                &Endpoints::default()
            )
            .is_err()
        );
    }

    #[test]
    fn a_published_ui_is_sent_the_space_its_layout_is_given_once_per_change() {
        let resources = AttachPresentationResources::isolated(64);
        let registries = registries(&resources);
        let layout = PluginLayoutId::new(OWNER, "panel");
        let mut published = presentation(1, "x");
        published.input = Some(endpoint());
        apply(OWNER, published, &registries, &Endpoints::default()).unwrap();
        let rect = ExtensionRect::new(70, 0, 10, 24);
        resources.allocations.notify(&layout, rect);
        resources.allocations.notify(&layout, rect);
        let sent = registries.feedback.write().unwrap().take();
        assert_eq!(sent.len(), 1, "an unchanged allocation is sent once");
        assert_eq!(sent[0].endpoint, endpoint());
        assert_eq!(
            sent_event(&sent[0].payload).input(),
            bmux_plugin::AttachInput::Allocation(rect)
        );
        // A new snapshot may be a restarted plugin: it is told again.
        let mut again = presentation(1, "x");
        again.input = Some(endpoint());
        apply(OWNER, again, &registries, &Endpoints::default()).unwrap();
        resources.allocations.notify(&layout, rect);
        assert_eq!(registries.feedback.write().unwrap().take().len(), 1);
        // A presentation that declares no input is sent nothing.
        apply(
            OWNER,
            presentation(2, "x"),
            &registries,
            &Endpoints::default(),
        )
        .unwrap();
        resources
            .allocations
            .notify(&layout, ExtensionRect::new(60, 0, 20, 24));
        assert_eq!(registries.feedback.write().unwrap().take().len(), 0);
    }
}
