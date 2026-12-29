//! Native queue/reducer fences use the actual observer commit, not a shadow scene.
use super::tests::{
    attach_view_state_with_scrollback_fixture, attach_view_state_with_two_panes_fixture,
    disconnected_focus_test_client,
};
use super::*;
use bmux_frontend_runtime::input::{KeyPhase, Modifiers, PointerButton};
use bmux_frontend_runtime::presentation::PresentationIdentity;

// Not an `async fn`: its future would hold the host, which is not `Sync`.
fn native_attach_input<'a>(
    event: NativeAttachEvent,
    client: &'a mut StreamingBmuxClient,
    view: &'a mut AttachViewState,
    host: &NativeAttachHost,
) -> impl Future<Output = Result<Option<Event>>> + Send + use<'a> {
    let event = admit_native_pointer(event, view, host);
    async move {
        match event {
            Some(event) => super::native_attach_input(event, client, view, true).await,
            None => Ok(None),
        }
    }
}

fn admitted(
    event: &NativeAttachEvent,
    view: &mut AttachViewState,
    host: &NativeAttachHost,
) -> bool {
    admit_native_pointer(event.clone(), view, host).is_some()
}

fn fixture() -> (
    AttachViewState,
    NativeAttachHandle,
    NativeAttachHost,
    AttachLayoutState,
) {
    let fixture = attach_view_state_with_scrollback_fixture();
    let layout = fixture.cached_layout_state.clone().unwrap();
    let mut view = AttachViewState::with_private_presentation(bmux_client::AttachOpenInfo {
        context_id: None,
        session_id: layout.session_id,
        can_write: true,
    });
    view.pane_buffers = fixture.pane_buffers;
    view.cached_layout_state = Some(layout.clone());
    // Test-only authoritative capture-source token fixture; production obtains
    // this through capture_source before/after structured snapshot hydration.
    for pane in view.pane_buffers.keys() {
        view.pane_zoom
            .execution_tokens
            .insert(*pane, Uuid::new_v4());
    }
    view.presentation_only = true;
    let (handle, mut host) = NativeAttachHost::channel(80, 24, 7, |_| Ok(())).unwrap();
    view.set_observer(host.observer.take().unwrap());
    render(&mut view, &layout);
    (view, handle, host, layout)
}

fn render(view: &mut AttachViewState, layout: &AttachLayoutState) {
    view.dirty.mark_full_frame(AttachDirtySource::ManualRedraw);
    render_attach_frame_to_output(
        None,
        view,
        layout,
        &RuntimeAppearance::default(),
        &[],
        &bmux_config::DamageBehaviorConfig::default(),
        u64::MAX,
        &mut DisplayCaptureFanout::default(),
        TerminalGeometry { cols: 80, rows: 24 },
        None,
    )
    .unwrap();
}

fn identity(view: &AttachViewState) -> PresentationIdentity {
    view.observer
        .as_ref()
        .unwrap()
        .committed_prepared_identity()
        .unwrap()
}

#[switchy_async::test]
async fn pane_zoom_requires_verified_execution_and_checks_geometry_before_intent() {
    let (mut view, handle, _host, layout) = fixture();
    let bound = handle.pane_zoom_target(None).unwrap();
    let mut client = disconnected_focus_test_client().await;
    // Image/cache incarnation cannot establish terminal execution continuity.
    view.image_execution_incarnations
        .insert(bound.pane_id, bound.execution_id);
    view.pane_zoom.execution_tokens.remove(&bound.pane_id);
    assert!(
        !super::super::pane_zoom_native::set_target(&mut view, &mut client, bound, 1500)
            .await
            .unwrap()
    );
    render(&mut view, &layout);
    assert!(handle.pane_zoom_target(None).is_none());
    view.pane_zoom
        .execution_tokens
        .insert(bound.pane_id, Uuid::new_v4());
    render(&mut view, &layout);
    assert_eq!(
        handle.refresh_pane_zoom_status(&bound),
        NativePaneZoomRefresh::Gone
    );
    let current = handle.pane_zoom_target(None).unwrap();
    let surface = view.retained_compositor.surfaces()[&current.view_id].clone();
    let mut surfaces = view
        .retained_compositor
        .surfaces()
        .values()
        .cloned()
        .collect::<Vec<_>>();
    let oversized = surfaces
        .iter_mut()
        .find(|surface| surface.id == current.view_id)
        .map(std::sync::Arc::make_mut)
        .unwrap();
    oversized.content_rect = Some(bmux_attach_pipeline::DamageRect::new(0, 0, 2000, 1000));
    view.retained_compositor.replace_surfaces(
        surfaces,
        bmux_attach_pipeline::DamageRect::new(0, 0, 2000, 1000),
        bmux_attach_pipeline::DamageCoalescingPolicy::default(),
    );
    assert!(
        super::super::pane_zoom_native::set_target(&mut view, &mut client, current, 125)
            .await
            .is_err()
    );
    assert!(view.pane_zoom.requested.is_empty());
    assert_eq!(surface.id, current.view_id);
}

#[switchy_async::test]
async fn pane_zoom_status_distinguishes_contention_and_rejected_dequeue() {
    let (mut view, handle, _host, _layout) = fixture();
    let bound = handle.pane_zoom_target(None).unwrap();
    let before = match handle.refresh_pane_zoom_status(&bound) {
        NativePaneZoomRefresh::Ready {
            progress_revision, ..
        } => progress_revision,
        other => panic!("unexpected status: {other:?}"),
    };
    let guard = handle.3.lock().unwrap();
    assert_eq!(
        handle.refresh_pane_zoom_status(&bound),
        NativePaneZoomRefresh::Pending
    );
    drop(guard);
    handle.set_pane_zoom_max_scale(1250).unwrap();
    let refreshed = handle.refresh_pane_zoom_target(&bound).unwrap();
    assert_eq!(refreshed.max_scale_millis, 1250);
    let mut client = disconnected_focus_test_client().await;
    assert!(
        super::super::pane_zoom_native::set_target(&mut view, &mut client, refreshed, 1500)
            .await
            .is_err()
    );
    assert!(view.pane_zoom.requested.is_empty());
    super::super::pane_zoom_native::settle_dequeue(&view);
    match handle.refresh_pane_zoom_status(&bound) {
        NativePaneZoomRefresh::Ready {
            target,
            progress_revision,
        } => {
            assert_eq!(target.identity, bound.identity);
            assert_eq!(target.scale_millis, bound.scale_millis);
            assert!(progress_revision > before);
        }
        other => panic!("unexpected status: {other:?}"),
    }
    let mut gone = bound;
    gone.execution_id = Uuid::new_v4();
    assert_eq!(
        handle.refresh_pane_zoom_status(&gone),
        NativePaneZoomRefresh::Gone
    );
}

#[test]
fn pane_zoom_geometry_transition_refreshes_binding_without_retiring_source() {
    let (_view, handle, _host, _layout) = fixture();
    let bound = handle.pane_zoom_target(None).unwrap();
    let generation = bound.identity.viewport_generation + 1;
    handle
        .1
        .store(generation, std::sync::atomic::Ordering::Release);
    assert_eq!(
        handle.refresh_pane_zoom_status(&bound),
        NativePaneZoomRefresh::Pending
    );
    {
        let mut shared = handle.3.lock().unwrap();
        let current = shared.targets.get_mut(&bound.view_id).unwrap();
        current.identity.viewport_generation = generation;
        shared.identity = Some(current.identity);
    }
    let refreshed = handle.refresh_pane_zoom_target(&bound).unwrap();
    assert_eq!(refreshed.identity.viewport_generation, generation);
    assert_eq!(refreshed.execution_id, bound.execution_id);
    assert_eq!(refreshed.view_id, bound.view_id);
}

#[switchy_async::test]
async fn pane_zoom_refresh_stays_bound_and_only_observes_commits() {
    let (mut view, handle, _host, layout) = fixture();
    let bound = handle.pane_zoom_target(None).unwrap();
    let mut client = disconnected_focus_test_client().await;
    super::super::pane_zoom_native::set_target(&mut view, &mut client, bound, 1500)
        .await
        .unwrap();
    assert_eq!(handle.refresh_pane_zoom_target(&bound), Some(bound));
    render(&mut view, &layout);
    let latest = handle.refresh_pane_zoom_target(&bound).unwrap();
    assert_eq!(latest.scale_millis, 1500);
    assert_ne!(latest.identity.revision, bound.identity.revision);
    // Refresh never resolves another focused/hovered view or execution.
    let mut changed = bound;
    changed.view_id = Uuid::new_v4();
    assert!(handle.refresh_pane_zoom_target(&changed).is_none());
    changed = bound;
    changed.execution_id = Uuid::new_v4();
    assert!(handle.refresh_pane_zoom_target(&changed).is_none());
    changed = bound;
    changed.identity.epoch = Uuid::new_v4();
    assert!(handle.refresh_pane_zoom_target(&changed).is_none());
    let guard = handle.3.lock().unwrap();
    assert!(handle.refresh_pane_zoom_target(&bound).is_none());
    drop(guard);
    handle.1.store(
        bound.identity.viewport_generation + 1,
        std::sync::atomic::Ordering::Release,
    );
    assert!(handle.refresh_pane_zoom_target(&bound).is_none());
}

#[switchy_async::test]
async fn pane_zoom_two_native_views_keep_independent_scale_and_alternate_mode() {
    let (mut view, handle, _host, mut layout) = fixture();
    let mut second = layout.scene.surfaces[0].clone();
    second.id = Uuid::new_v4();
    second.rect.x += 20;
    second.content_rect.x += 20;
    second.cursor_owner = false;
    layout.scene.surfaces.push(second.clone());
    render(&mut view, &layout);
    let first = handle.pane_zoom_target(None).unwrap();
    let other = handle
        .pane_zoom_target(Some([
            f64::from(second.content_rect.x) + 0.25,
            f64::from(second.content_rect.y) + 0.25,
        ]))
        .unwrap();
    // Two retained views share one authoritative execution, not separate image
    // incarnations. Only their local presentation identity/state is distinct.
    assert_ne!(first.view_id, other.view_id);
    assert_eq!(first.pane_id, other.pane_id);
    assert_eq!(first.execution_id, other.execution_id);
    assert_eq!(
        first.execution_id,
        view.pane_zoom.execution_tokens[&first.pane_id]
    );
    let mut client = disconnected_focus_test_client().await;
    super::super::pane_zoom_native::set_target(&mut view, &mut client, first, 1500)
        .await
        .unwrap();
    render(&mut view, &layout);
    assert_eq!(
        handle
            .refresh_pane_zoom_target(&first)
            .unwrap()
            .scale_millis,
        1500
    );
    assert_eq!(
        handle
            .refresh_pane_zoom_target(&other)
            .unwrap()
            .scale_millis,
        1000
    );
    let grid = &mut view
        .pane_buffers
        .get_mut(&first.pane_id)
        .unwrap()
        .terminal_grid;
    let before = (grid.grid().width(), grid.grid().height());
    grid.process(b"\x1b[?1049hpositioned");
    render(&mut view, &layout);
    let grid = view.pane_buffers[&first.pane_id].terminal_grid.grid();
    assert_eq!(grid.mode(), bmux_terminal_grid::GridMode::Alternate);
    assert_eq!((grid.width(), grid.height()), before);
    assert!(view.pane_zoom.committed.contains_key(&first.view_id));
    view.pane_buffers
        .get_mut(&first.pane_id)
        .unwrap()
        .terminal_grid
        .process(b"\x1b[?1049l");
    render(&mut view, &layout);
    assert_eq!(
        view.pane_buffers[&first.pane_id]
            .terminal_grid
            .grid()
            .mode(),
        bmux_terminal_grid::GridMode::Main
    );
}

#[switchy_async::test]
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
async fn pane_zoom_native_images_share_local_grid_and_do_not_duplicate_root() {
    use bmux_attach_image_protocol::{AttachImageProtocol, AttachPaneImage, CompressionId};
    let (mut view, handle, _host, layout) = fixture();
    let initial = handle.pane_zoom_target(None).unwrap();
    view.pane_buffers
        .get_mut(&initial.pane_id)
        .unwrap()
        .terminal_grid
        .process(b"\x1b[2J\x1b[Habcd");
    view.pane_images.insert(
        initial.pane_id,
        vec![AttachPaneImage {
            id: 1,
            protocol: AttachImageProtocol::KittyGraphics,
            raw_data: vec![
                137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0,
                2, 8, 6, 0, 0, 0, 114, 182, 13, 36, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 248,
                207, 192, 0, 66, 64, 12, 36, 64, 44, 0, 67, 206, 7, 249, 19, 116, 7, 229, 0, 0, 0,
                0, 73, 69, 78, 68, 174, 66, 96, 130,
            ]
            .into(),
            compression: CompressionId::None,
            pixel_width: 2,
            pixel_height: 2,
            cell_cols: 1,
            cell_rows: 1,
            position_col: 0,
            position_row: 0,
        }],
    );
    render(&mut view, &layout);
    let target = handle.pane_zoom_target(None).unwrap();
    let mut client = disconnected_focus_test_client().await;
    super::super::pane_zoom_native::set_target(&mut view, &mut client, target, 1500)
        .await
        .unwrap();
    render(&mut view, &layout);
    assert_eq!(
        handle
            .refresh_pane_zoom_target(&target)
            .unwrap()
            .scale_millis,
        1500
    );
    let grids = view.presentation.grid_fragments();
    let local = grids
        .iter()
        .find(|grid| grid.id().starts_with("pane-zoom:"))
        .unwrap();
    assert_eq!(local.images().len(), 1);
    assert_eq!(
        local.images()[0].destination,
        bmux_tui::geometry::Rect::new(0, 0, 1, 1)
    );
}

#[switchy_async::test]
async fn pane_zoom_uses_committed_target_and_keeps_replica_geometry() {
    let (mut view, handle, _host, layout) = fixture();
    let target = handle
        .pane_zoom_target(None)
        .expect("committed focused pane");
    let before = view.pane_buffers[&target.pane_id]
        .terminal_grid
        .grid()
        .snapshot(0, 24);
    let mut client = disconnected_focus_test_client().await;
    super::super::pane_zoom_native::set_target(&mut view, &mut client, target, 2000)
        .await
        .unwrap();
    // Intent is not visible to the handle until complete delivery.
    assert_eq!(handle.pane_zoom_target(None), Some(target));
    render(&mut view, &layout);
    let committed = handle.pane_zoom_target(None).unwrap();
    assert_eq!(committed.scale_millis, 2000);
    assert_ne!(committed.identity, target.identity);
    assert_eq!(
        view.pane_buffers[&target.pane_id]
            .terminal_grid
            .grid()
            .snapshot(0, 24),
        before
    );
    assert_ne!(view.presentation.grid_fragments(), []);
    assert!(
        view.pane_buffers[&target.pane_id]
            .local_zoom
            .preserve_execution_geometry
    );
    super::super::pane_zoom_native::set_target(&mut view, &mut client, target, 3000)
        .await
        .unwrap();
    assert_eq!(view.pane_zoom.requested[&target.view_id].1, 2000);
}

#[switchy_async::test]
async fn pane_zoom_failed_delivery_retains_query_and_mapping_authority() {
    use switchy_thread::sync::atomic::{AtomicBool, Ordering};
    let fixture = attach_view_state_with_scrollback_fixture();
    let layout = fixture.cached_layout_state.clone().unwrap();
    let rejected = Arc::new(AtomicBool::new(false));
    let reject = rejected.clone();
    let (handle, mut host) = NativeAttachHost::channel(80, 24, 7, move |_| {
        bmux_error::ensure!(
            !reject.load(Ordering::Acquire),
            "injected zoom delivery failure"
        );
        Ok(())
    })
    .unwrap();
    let mut view = AttachViewState::with_private_presentation(bmux_client::AttachOpenInfo {
        context_id: None,
        session_id: layout.session_id,
        can_write: true,
    });
    view.pane_buffers = fixture.pane_buffers;
    // Test-only authoritative capture-source token fixture; production obtains
    // this through capture_source before/after structured snapshot hydration.
    for pane in view.pane_buffers.keys() {
        view.pane_zoom
            .execution_tokens
            .insert(*pane, Uuid::new_v4());
    }
    view.presentation_only = true;
    view.set_observer(host.observer.take().unwrap());
    render(&mut view, &layout);
    let target = handle.pane_zoom_target(None).unwrap();
    let mut client = disconnected_focus_test_client().await;
    super::super::pane_zoom_native::set_target(&mut view, &mut client, target, 2000)
        .await
        .unwrap();
    rejected.store(true, Ordering::Release);
    render(&mut view, &layout); // Browser rejection is recoverable, never commit.
    assert_eq!(handle.pane_zoom_target(None), Some(target));
    assert!(view.pane_zoom.committed.is_empty());
    rejected.store(false, Ordering::Release);
    render(&mut view, &layout);
    assert_eq!(handle.pane_zoom_target(None).unwrap().scale_millis, 2000);
    assert!(!view.pane_zoom.committed.is_empty());
}

#[switchy_async::test]
async fn pane_zoom_selection_uses_logical_cells_and_rejects_changed_source() {
    let (mut view, handle, _host, layout) = fixture();
    let initial = handle.pane_zoom_target(None).unwrap();
    let grid = &mut view
        .pane_buffers
        .get_mut(&initial.pane_id)
        .unwrap()
        .terminal_grid;
    grid.process("\x1b[2J\x1b[Hab界cd".as_bytes());
    render(&mut view, &layout);
    let target = handle.pane_zoom_target(None).unwrap();
    let mut client = disconnected_focus_test_client().await;
    super::super::pane_zoom_native::set_target(&mut view, &mut client, target, 2000)
        .await
        .unwrap();
    render(&mut view, &layout);
    let target = handle.pane_zoom_target(None).unwrap();
    let surface = view.retained_compositor.surfaces()[&target.view_id].clone();
    let transform = surface.content_transform.unwrap();
    let event = |kind| bmux_terminal::event::MouseEvent {
        kind,
        column: surface.rect.x,
        row: surface.rect.y,
        modifiers: bmux_terminal::event::KeyModifiers::empty(),
    };
    // The fixed two-row allocation displays the reflowed tail: the wide glyph
    // begins at local column zero, despite execution column two.
    view.pane_zoom.shared_pointer_root = Some(transform.project([0.25, 0.25]));
    assert!(super::super::pane_zoom_native::begin_selection(
        &mut view,
        target.pane_id,
        event(MouseEventKind::Down(MouseButton::Left))
    ));
    view.pane_zoom.shared_pointer_root = Some(transform.project([1.25, 0.25]));
    assert!(super::super::pane_zoom_native::drag_selection(
        &mut view,
        event(MouseEventKind::Up(MouseButton::Left))
    ));
    assert_eq!(
        super::super::pane_zoom_native::selected_text(&view).as_deref(),
        Some("界")
    );
    view.pane_buffers
        .get_mut(&target.pane_id)
        .unwrap()
        .terminal_grid
        .process(b"!");
    assert!(
        super::super::pane_zoom_native::execution_at(
            &view,
            transform.project([2.25, 0.25]),
            target.pane_id
        )
        .is_none()
    );
    render(&mut view, &layout);
    assert!(view.pane_zoom.selection.is_none());
}

#[test]
fn fractional_native_pointer_is_preserved_until_retained_inverse() {
    let (view, handle, _host, _layout) = fixture();
    let target = handle.pane_zoom_target(None).unwrap();
    assert!(handle.pane_zoom_target(Some([f64::NAN, 0.0])).is_none());
    let event = super::super::pane_zoom_native::expand_pointer(
        target.identity,
        [1.75, 2.25],
        NativePanePointer::Motion {
            drag: None,
            modifiers: Modifiers::default(),
        },
    )
    .unwrap();
    assert!(matches!(
        event,
        NativeAttachEvent::Motion {
            column: 1,
            row: 2,
            ..
        }
    ));
    assert!(view.pane_zoom.shared.is_some());
}

fn mouse(identity: PresentationIdentity) -> NativeAttachEvent {
    NativeAttachEvent::Mouse {
        identity,
        column: 1,
        row: 1,
        button: PointerButton::Left,
        phase: KeyPhase::Press,
        modifiers: Modifiers::default(),
    }
}

async fn pop(host: &mut NativeAttachHost) -> NativeAttachEvent {
    let Some(AttachHostEvent::Native(event)) = host.next_event().await.unwrap() else {
        panic!("expected native event");
    };
    event
}

#[switchy_async::test]
async fn queued_resize_blocks_projection_until_latest_geometry_is_applied() {
    let (_view, handle, mut host, _) = fixture();
    assert!(!host.viewport_update_pending());
    for (generation, columns) in [(8, 100), (9, 120)] {
        handle
            .try_send(NativeAttachEvent::Resize {
                columns,
                rows: 30,
                viewport_generation: generation,
            })
            .unwrap();
    }
    assert!(host.viewport_update_pending());
    let _superseded = pop(&mut host).await;
    assert!(host.viewport_update_pending());
    let NativeAttachEvent::Resize {
        columns,
        rows,
        viewport_generation,
    } = pop(&mut host).await
    else {
        panic!("expected latest resize");
    };
    host.native_resize(columns, rows, viewport_generation)
        .unwrap();
    assert!(!host.viewport_update_pending());
    assert_eq!(host.geometry().cols, 120);
    assert_eq!(host.viewport_generation(), Some(9));
}

#[switchy_async::test]
async fn queued_pointer_is_rejected_after_resize_admission_before_resize_dequeue() {
    let (mut view, handle, mut host, _) = fixture();
    let id = identity(&view);
    assert!(admitted(&mouse(id), &mut view, &host));
    handle.try_send(mouse(id)).unwrap();
    handle
        .try_send(NativeAttachEvent::Resize {
            columns: 90,
            rows: 30,
            viewport_generation: 8,
        })
        .unwrap();
    let mut client = disconnected_focus_test_client().await;
    let event = pop(&mut host).await;
    assert!(
        native_attach_input(event, &mut client, &mut view, &host)
            .await
            .unwrap()
            .is_none()
    );
    // The observer still describes the old displayed frame: FIFO alone would
    // have accepted it. The live viewport fence has already advanced.
    assert_eq!(identity(&view), id);
    assert_eq!(host.geometry().cols, 80);
    assert_eq!(host.viewport_generation(), Some(8));
}

fn button(
    identity: PresentationIdentity,
    phase: KeyPhase,
    (column, row): (u16, u16),
) -> NativeAttachEvent {
    NativeAttachEvent::Mouse {
        identity,
        column,
        row,
        button: PointerButton::Left,
        phase,
        modifiers: Modifiers::default(),
    }
}

fn drag(identity: PresentationIdentity, (column, row): (u16, u16)) -> NativeAttachEvent {
    NativeAttachEvent::Motion {
        identity,
        column,
        row,
        drag: Some(PointerButton::Left),
        modifiers: Modifiers::default(),
    }
}

/// A panel in the top left corner with one row to click, called `label`.
fn publish_row(view: &mut AttachViewState, revision: u64, label: &str) {
    use bmux_plugin::surface::{
        PluginSurface, PluginSurfaceId, PluginSurfaceRegion, PluginSurfaceSnapshot,
        PluginSurfaceTarget,
    };
    let owner = "test.panel";
    view.presentation_surfaces
        .publish(
            owner,
            PluginSurfaceSnapshot {
                revision,
                surfaces: vec![PluginSurface {
                    links: bmux_plugin::RenderLinks::new(),
                    text_cursor: None,
                    passive_focus: false,
                    items: Vec::new(),
                    id: PluginSurfaceId::new(owner, "list", Uuid::from_u128(0x11)),
                    revision,
                    target: PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 12, 3)),
                    clip_rect: None,
                    metadata: None,
                    interactive_regions: vec![
                        PluginSurfaceRegion::new("row-1", ExtensionRect::new(0, 1, 12, 1))
                            .endpoint(bmux_plugin::AttachInputEndpoint {
                                capability: owner.into(),
                                interface_id: owner.into(),
                                operation: "input".into(),
                            }),
                    ],
                    accepts_input: true,
                    layer: 50,
                    z: 0,
                    opaque: true,
                    modal: false,
                    visible: true,
                    ops: vec![bmux_plugin::RenderOp::text_run(
                        0,
                        1,
                        label,
                        bmux_plugin::RenderStyle::new(),
                    )],
                }],
            },
        )
        .unwrap();
    // As the loop does when a producer published.
    view.dirty
        .mark_retained_surfaces_dirty(AttachDirtySource::SceneChanged);
}

#[switchy_async::test]
async fn a_click_on_a_frame_a_newer_one_followed_still_counts() {
    let (mut view, handle, mut host, layout) = fixture();
    publish_row(&mut view, 1, "| build");
    render(&mut view, &layout);
    let id = identity(&view);
    handle
        .try_send(NativeAttachEvent::Scroll {
            identity: id,
            column: 1,
            row: 1,
            delta_x: 0,
            delta_y: 2,
            modifiers: Modifiers::default(),
        })
        .unwrap();
    let mut client = disconnected_focus_test_client().await;
    let first = pop(&mut host).await;
    assert!(admitted(&first, &mut view, &host));
    // Only the row's spinner turned meanwhile, twice.
    for (revision, label) in [(2, "/ build"), (3, "- build")] {
        publish_row(&mut view, revision, label);
        render(&mut view, &layout);
    }
    assert!(identity(&view).revision > id.revision);
    let second = pop(&mut host).await;
    assert!(
        admitted(&second, &mut view, &host),
        "the wheel burst goes on"
    );
    for phase in [KeyPhase::Press, KeyPhase::Release] {
        assert!(
            native_attach_input(button(id, phase, (1, 1)), &mut client, &mut view, &host)
                .await
                .unwrap()
                .is_some(),
            "{phase:?}"
        );
    }
}

#[test]
fn a_click_on_something_the_user_did_not_see_there_is_dropped() {
    let (mut view, _handle, host, layout) = fixture();
    publish_row(&mut view, 1, "| build");
    render(&mut view, &layout);
    let id = identity(&view);
    // The row under the pointer became another one, under the same region name.
    publish_row(&mut view, 2, "| deploy");
    render(&mut view, &layout);
    assert!(!admitted(
        &button(id, KeyPhase::Press, (1, 1)),
        &mut view,
        &host
    ));
    assert!(
        !admitted(&button(id, KeyPhase::Release, (1, 1)), &mut view, &host),
        "the release of a dropped press is dropped with it"
    );
    assert!(!admitted(&drag(id, (2, 1)), &mut view, &host));
    let now = identity(&view);
    assert!(admitted(
        &button(now, KeyPhase::Press, (1, 1)),
        &mut view,
        &host
    ));

    // Where the panel was, there is a pane now: neither a click nor the wheel means it.
    let (mut view, _handle, host, layout) = fixture();
    publish_row(&mut view, 1, "| build");
    render(&mut view, &layout);
    let id = identity(&view);
    view.presentation_surfaces.remove_owner("test.panel");
    view.dirty
        .mark_retained_surfaces_dirty(AttachDirtySource::SceneChanged);
    render(&mut view, &layout);
    assert!(!admitted(
        &button(id, KeyPhase::Press, (1, 1)),
        &mut view,
        &host
    ));
    assert!(!admitted(
        &NativeAttachEvent::Scroll {
            identity: id,
            column: 1,
            row: 1,
            delta_x: 0,
            delta_y: 1,
            modifiers: Modifiers::default(),
        },
        &mut view,
        &host
    ));
}

/// Windows and touch screens report how the content moves: right and down for a positive
/// delta, which shows what is further left and up.
#[switchy_async::test]
async fn a_scroll_goes_the_way_the_window_says() {
    let (mut view, _handle, _host, _) = fixture();
    let mut client = disconnected_focus_test_client().await;
    let identity = identity(&view);
    for (delta_x, delta_y, expected) in [
        (0, 1, MouseEventKind::ScrollUp),
        (0, -1, MouseEventKind::ScrollDown),
        (1, 0, MouseEventKind::ScrollLeft),
        (-1, 0, MouseEventKind::ScrollRight),
    ] {
        let event = NativeAttachEvent::Scroll {
            identity,
            column: 1,
            row: 1,
            delta_x,
            delta_y,
            modifiers: Modifiers::default(),
        };
        let Some(Event::Mouse(mouse)) =
            super::native_attach_input(event, &mut client, &mut view, true)
                .await
                .unwrap()
        else {
            panic!("a scroll is a mouse event");
        };
        assert_eq!(mouse.kind, expected, "{delta_x} {delta_y}");
    }
}

#[test]
fn a_click_seen_before_a_pane_border_moved_does_not_drag_it() {
    let (mut view, _handle, host, mut layout) = fixture();
    let id = identity(&view);
    layout.scene.surfaces[0].rect.x += 5;
    layout.scene.surfaces[0].content_rect.x += 5;
    view.cached_layout_state = Some(layout.clone());
    render(&mut view, &layout);
    let at = (
        layout.scene.surfaces[0].rect.x,
        layout.scene.surfaces[0].rect.y,
    );
    assert!(!admitted(
        &button(id, KeyPhase::Press, at),
        &mut view,
        &host
    ));
    let now = identity(&view);
    assert!(admitted(
        &button(now, KeyPhase::Press, at),
        &mut view,
        &host
    ));
}

/// The panes' programs report the mouse, and the button is down in the focused one.
fn pressed_in_a_pane<'a>(
    view: &'a mut AttachViewState,
    host: &NativeAttachHost,
    client: &'a mut StreamingBmuxClient,
) -> impl Future<Output = (Uuid, AttachRect)> + Send + use<'a> {
    let pane = focused_attach_pane_id(view).unwrap();
    view.pane_buffers
        .get_mut(&pane)
        .unwrap()
        .terminal_grid
        .process(b"\x1b[?1002h\x1b[?1006h");
    view.pane_mouse_protocol_hints.insert(
        pane,
        bmux_attach_layout_protocol::AttachMouseProtocolState {
            mode: bmux_attach_layout_protocol::AttachMouseProtocolMode::ButtonMotion,
            encoding: bmux_attach_layout_protocol::AttachMouseProtocolEncoding::Sgr,
        },
    );
    let rect = attach_scene_pane_content_rect(view, pane).unwrap();
    let press = button(identity(view), KeyPhase::Press, (rect.x + 1, rect.y + 1));
    let press = admit_native_pointer(press, view, host).expect("the press counts");
    async move {
        let press = super::native_attach_input(press, client, view, true)
            .await
            .unwrap()
            .expect("a mouse event");
        let Event::Mouse(press) = press else {
            panic!("a mouse event");
        };
        // The test's client has no server: the write fails after the pane was chosen.
        let _ =
            maybe_forward_attach_mouse_event(client, view, press, Some(pane), true, false).await;
        assert_eq!(view.mouse.pane_presses.len(), 1);
        (pane, rect)
    }
}

#[switchy_async::test]
async fn a_release_after_a_resize_ends_the_drag_inside_the_new_grid() {
    let (mut view, handle, mut host, _layout) = fixture();
    let mut client = disconnected_focus_test_client().await;
    let (pane, rect) = pressed_in_a_pane(&mut view, &host, &mut client).await;
    let old = identity(&view);
    handle
        .try_send(NativeAttachEvent::Resize {
            columns: 40,
            rows: 12,
            viewport_generation: 8,
        })
        .unwrap();
    let _resize = pop(&mut host).await;
    host.native_resize(40, 12, 8).unwrap();
    // Nothing of the new size was shown yet; the window still sends the old geometry.
    assert!(!admitted(
        &button(old, KeyPhase::Press, (1, 1)),
        &mut view,
        &host
    ));
    for (event, last) in [
        (drag(old, (79, 23)), false),
        (button(old, KeyPhase::Release, (79, 23)), true),
    ] {
        let Some(Event::Mouse(mouse)) = native_attach_input(event, &mut client, &mut view, &host)
            .await
            .unwrap()
        else {
            panic!("a held button's events count");
        };
        assert_eq!((mouse.column, mouse.row), (39, 11));
        // It is the pane's, at its nearest cell, and nothing else hears of it.
        let sent =
            continue_pane_press(&mut client, &mut view, mouse, switchy_time::instant_now()).await;
        assert!(sent.is_err(), "it was sent (to a client without a server)");
        if last {
            assert!(view.mouse.pane_presses.is_empty());
        } else {
            let press = view.mouse.pane_presses[0];
            assert_eq!(press.pane, pane);
            let nearest = (
                39_u16.min(rect.x + rect.w - 1) - rect.x,
                11_u16.min(rect.y + rect.h - 1) - rect.y,
            );
            assert_eq!(press.cell, nearest);
        }
    }
    // The release is spent: another one is nobody's.
    assert!(!admitted(
        &button(old, KeyPhase::Release, (1, 1)),
        &mut view,
        &host
    ));
}

/// The right pane's program was told both buttons are down, and the left one's release was
/// lost. Returns the view, whose left pane has the focus and does not report the mouse.
fn lost_release() -> AttachViewState {
    let (mut view, _left, right) = attach_view_state_with_two_panes_fixture();
    // The panes share a border.
    view.cached_layout_state.as_mut().unwrap().scene.surfaces[0]
        .rect
        .w = 10;
    view.pane_mouse_protocol_hints.insert(
        right,
        bmux_attach_layout_protocol::AttachMouseProtocolState {
            mode: bmux_attach_layout_protocol::AttachMouseProtocolMode::ButtonMotion,
            encoding: bmux_attach_layout_protocol::AttachMouseProtocolEncoding::Sgr,
        },
    );
    for button in [MouseButton::Left, MouseButton::Right] {
        view.mouse
            .pane_presses
            .push(super::super::state::PanePress {
                button,
                session: view.attached_id,
                pane: right,
                cell: (2, 2),
            });
    }
    view
}

/// The left button's event through the whole reducer. Fails if a pane was sent it: the test's
/// client has no server.
pub(super) async fn left_button(
    client: &mut StreamingBmuxClient,
    view: &mut AttachViewState,
    kind: MouseEventKind,
    (column, row): (u16, u16),
) {
    let event = Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    });
    let mut processor =
        InputProcessor::new(attach_keymap_from_config(&BmuxConfig::default()), false);
    handle_attach_terminal_event(
        client,
        AttachTerminalEvent::from_terminal(
            event,
            switchy_time::instant_now(),
            TerminalGeometry { cols: 80, rows: 24 },
        ),
        &mut processor,
        view,
        &mut DisplayCaptureFanout::default(),
        None,
    )
    .await
    .unwrap_or_else(|error| panic!("{kind:?} was sent to a pane: {error:#}"));
}

fn assert_only_the_right_button_is_held(view: &AttachViewState) {
    let held = &view.mouse.pane_presses;
    assert_eq!(held.len(), 1);
    assert_eq!((held[0].button, held[0].cell), (MouseButton::Right, (2, 2)));
}

#[switchy_async::test]
async fn after_a_lost_release_a_border_drag_is_the_borders() {
    let mut view = lost_release();
    let mut client = disconnected_focus_test_client().await;
    let down = MouseEventKind::Down(MouseButton::Left);
    left_button(&mut client, &mut view, down, (9, 3)).await;
    assert_only_the_right_button_is_held(&view);
    assert!(view.mouse.resize_drag.is_some(), "the border was taken");
    let drag = MouseEventKind::Drag(MouseButton::Left);
    left_button(&mut client, &mut view, drag, (7, 3)).await;
    let border = view.mouse.resize_drag.expect("the border is still held");
    assert_eq!(border.latest_column, 7, "it follows the pointer");
    let up = MouseEventKind::Up(MouseButton::Left);
    left_button(&mut client, &mut view, up, (7, 3)).await;
    assert!(view.mouse.resize_drag.is_none(), "the border is let go");
    assert_only_the_right_button_is_held(&view);
}

#[switchy_async::test]
async fn after_a_lost_release_a_selection_is_the_other_panes() {
    let mut view = lost_release();
    let mut client = disconnected_focus_test_client().await;
    let down = MouseEventKind::Down(MouseButton::Left);
    left_button(&mut client, &mut view, down, (2, 1)).await;
    assert_only_the_right_button_is_held(&view);
    assert!(view.mouse.selection_drag.is_some_and(|drag| !drag.active));
    let drag = MouseEventKind::Drag(MouseButton::Left);
    left_button(&mut client, &mut view, drag, (4, 2)).await;
    assert!(view.mouse.selection_drag.is_some_and(|drag| drag.active));
    let up = MouseEventKind::Up(MouseButton::Left);
    left_button(&mut client, &mut view, up, (4, 2)).await;
    assert!(view.mouse.selection_drag.is_none(), "the selection is done");
    assert_only_the_right_button_is_held(&view);
}

/// A resize or the loss of the focus ends a selection drag in a terminal, where nothing else
/// tells that the button is still down: the pane beside it, whose program listens to the mouse,
/// hears of no drag and no release without a press, and does not take the focus.
#[switchy_async::test]
async fn what_is_left_of_an_ended_selection_drag_is_nobodys() {
    for resized in [true, false] {
        let mut view = lost_release();
        view.mouse.pane_presses.clear();
        let left = view.focused_pane_id().unwrap();
        let mut client = disconnected_focus_test_client().await;
        let drag = MouseEventKind::Drag(MouseButton::Left);
        let up = MouseEventKind::Up(MouseButton::Left);
        let down = MouseEventKind::Down(MouseButton::Left);
        left_button(&mut client, &mut view, down, (2, 1)).await;
        left_button(&mut client, &mut view, drag, (4, 2)).await;
        if resized {
            for rows in [4, 14] {
                let mut window = super::selection_copy_tests::window(0, None);
                window.screen_rows = rows;
                publish_scrollback_window(&mut view, left, window);
            }
        } else {
            view.mouse.clear_pointer_gestures();
        }
        assert_eq!(view.mouse.selection_drag, None);

        // Fails if the event is sent: the test's client has no server.
        let mut over_the_right_pane = async |view: &mut AttachViewState, kind| {
            let event = MouseEvent {
                kind,
                column: 13,
                row: 2,
                modifiers: KeyModifiers::NONE,
            };
            let geometry = TerminalGeometry { cols: 80, rows: 24 };
            handle_attach_mouse_event_at(
                &mut client,
                event,
                view,
                None,
                switchy_time::instant_now(),
                geometry,
            )
            .await
        };
        for kind in [drag, up] {
            let left_alone = over_the_right_pane(&mut view, kind).await;
            left_alone.unwrap_or_else(|error| panic!("{kind:?} was sent: {error}"));
        }
        // The next press is the right pane's.
        assert!(over_the_right_pane(&mut view, down).await.is_err());
    }
}

#[test]
fn a_press_that_closed_what_it_was_on_goes_no_further() {
    let (mut view, _handle, host, layout) = fixture();
    publish_row(&mut view, 1, "| build");
    render(&mut view, &layout);
    let menu = identity(&view);
    assert!(admitted(
        &button(menu, KeyPhase::Press, (1, 1)),
        &mut view,
        &host
    ));
    view.presentation_surfaces.remove_owner("test.panel");
    view.dirty
        .mark_retained_surfaces_dirty(AttachDirtySource::SceneChanged);
    render(&mut view, &layout);
    // The user sees the pane that was under it, whose program knows of no press.
    let pane = identity(&view);
    assert_ne!(pane, menu);
    assert!(!admitted(&drag(pane, (2, 1)), &mut view, &host));
    assert!(!admitted(
        &button(pane, KeyPhase::Release, (2, 1)),
        &mut view,
        &host
    ));
    // The next press is the pane's.
    for event in [
        button(pane, KeyPhase::Press, (2, 1)),
        drag(pane, (3, 1)),
        button(pane, KeyPhase::Release, (3, 1)),
    ] {
        assert!(admitted(&event, &mut view, &host));
    }
}

/// Dragged off its pane, a selection still gets the drag and scrolls the pane; once it has
/// ended, the rest of the gesture is nobody's.
#[test]
fn a_drag_past_an_edge_counts_only_while_its_selection_goes_on() {
    for ended in [false, true] {
        let (mut view, _handle, host, _layout) = fixture();
        let shown = identity(&view);
        let pane = focused_attach_pane_id(&view).unwrap();
        let event = |kind, row| MouseEvent {
            kind,
            column: 3,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let press = button(shown, KeyPhase::Press, (3, 2));
        assert!(admitted(&press, &mut view, &host));
        assert!(maybe_begin_attach_mouse_selection_drag(
            &mut view,
            Some(pane),
            event(MouseEventKind::Down(MouseButton::Left), 2),
        ));
        assert!(admitted(&drag(shown, (3, 10)), &mut view, &host));
        assert!(handle_attach_mouse_selection_drag_at(
            &mut view,
            event(MouseEventKind::Drag(MouseButton::Left), 10),
            switchy_time::instant_now(),
        ));
        assert!(view.mouse.selection_drag.unwrap().scroll.is_some());
        if ended {
            view.mouse.clear_pointer_gestures();
        }
        assert_eq!(admitted(&drag(shown, (3, 11)), &mut view, &host), !ended);
        let release = button(shown, KeyPhase::Release, (3, 11));
        assert_eq!(admitted(&release, &mut view, &host), !ended);
    }
}

#[test]
fn a_late_release_does_not_reach_what_appeared_under_the_pointer() {
    let (mut view, _handle, host, layout) = fixture();
    let id = identity(&view);
    assert!(admitted(
        &button(id, KeyPhase::Press, (1, 1)),
        &mut view,
        &host
    ));
    publish_row(&mut view, 1, "| build");
    render(&mut view, &layout);
    assert!(!admitted(
        &button(id, KeyPhase::Release, (1, 1)),
        &mut view,
        &host
    ));
}

#[switchy_async::test]
async fn suspend_invalidates_pending_scroll_and_handle_clones_share_fence() {
    let (mut view, handle, mut host, _) = fixture();
    let id = identity(&view);
    handle
        .try_send(NativeAttachEvent::Scroll {
            identity: id,
            column: 1,
            row: 1,
            delta_x: 2,
            delta_y: 0,
            modifiers: Modifiers::default(),
        })
        .unwrap();
    assert!(admitted(&pop(&mut host).await, &mut view, &host));
    handle
        .clone()
        .try_send(NativeAttachEvent::Suspend {
            viewport_generation: 8,
        })
        .unwrap();
    assert!(!admitted(&pop(&mut host).await, &mut view, &host));
}

#[switchy_async::test]
async fn non_passthrough_binding_mode_blocks_committed_text_without_pty_io() {
    let (mut view, _, _, _) = fixture();
    let mut config = BmuxConfig::default();
    config.keybindings.modes.insert(
        "native-command".into(),
        bmux_config::keybind::ModeBindingConfig {
            label: "Command".into(),
            passthrough: false,
            bindings: BTreeMap::new(),
        },
    );
    assert!(!native_text_passthrough(&config, Some("native-command")));
    assert!(native_text_passthrough(&config, None));
    let mut client = disconnected_focus_test_client().await;
    // An attempted pane write on this disconnected client would fail.
    native_committed_text(&mut client, &mut view, "committed", false)
        .await
        .unwrap();
}

#[switchy_async::test]
async fn native_committed_text_failure_is_recoverable_and_reported() {
    let (mut view, _, _, layout) = fixture();
    view.cached_layout_state = Some(layout);
    let mut client = disconnected_focus_test_client().await;
    native_committed_text(&mut client, &mut view, "i", true)
        .await
        .expect("input rejection must not terminate the native host");
    assert!(
        view.transient_status
            .as_ref()
            .is_some_and(|status| status.starts_with("input failed:"))
    );
}

#[test]
fn lifecycle_backpressure_fails_closed_for_already_queued_pointer() {
    let (mut view, handle, mut host, _) = fixture();
    let id = identity(&view);
    for _ in 0..256 {
        handle.try_send(mouse(id)).unwrap();
    }
    assert!(
        handle
            .try_send(NativeAttachEvent::Suspend {
                viewport_generation: 8
            })
            .is_err()
    );
    assert_eq!(host.viewport_generation(), Some(8));
    let queued = host.events.try_recv().unwrap();
    assert!(!admitted(&queued.event, &mut view, &host));
}

#[switchy_async::test]
async fn stale_hover_and_reconnected_epoch_are_rejected_by_reducer() {
    let (mut view, handle, mut host, layout) = fixture();
    let old = identity(&view);
    handle
        .try_send(NativeAttachEvent::Motion {
            identity: old,
            column: 1,
            row: 1,
            drag: None,
            modifiers: Modifiers::default(),
        })
        .unwrap();
    // Rebinding creates a new observer epoch, even with equal target, generation,
    // and first revision. The old queued cell position is not authoritative.
    let (_, mut replacement) = NativeAttachHost::channel(80, 24, 7, |_| Ok(())).unwrap();
    view.set_observer(replacement.observer.take().unwrap());
    render(&mut view, &layout);
    assert_ne!(identity(&view).epoch, old.epoch);
    let mut client = disconnected_focus_test_client().await;
    assert!(
        native_attach_input(pop(&mut host).await, &mut client, &mut view, &replacement)
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn epoch_target_generation_revision_and_receipt_must_all_match() {
    let (mut view, _, host, _) = fixture();
    let id = identity(&view);
    for stale in [
        PresentationIdentity {
            epoch: Uuid::new_v4(),
            ..id
        },
        PresentationIdentity {
            attached_id: Uuid::new_v4(),
            ..id
        },
        PresentationIdentity {
            viewport_generation: 8,
            ..id
        },
        PresentationIdentity {
            revision: id.revision + 1,
            ..id
        },
        PresentationIdentity { revision: 0, ..id },
    ] {
        assert!(!admitted(&mouse(stale), &mut view, &host));
    }
    host.accepted_revision
        .store(0, std::sync::atomic::Ordering::Release);
    assert!(!admitted(&mouse(id), &mut view, &host));
    host.accepted_revision
        .store(id.revision, std::sync::atomic::Ordering::Release);
    // Changing the live target invalidates old input even before new output.
    view.attached_id = Uuid::new_v4();
    assert!(!admitted(&mouse(id), &mut view, &host));
}

async fn reduce_paste(
    view: &mut AttachViewState,
    client: &mut StreamingBmuxClient,
    text: &str,
    normalized: bool,
) -> Result<AttachLoopControl> {
    let raw = Event::Paste(text.into());
    let mut event = AttachTerminalEvent::from_terminal(
        raw,
        switchy_time::instant_now(),
        TerminalGeometry { cols: 80, rows: 24 },
    );
    if !normalized {
        event.normalized = None;
    }
    let mut processor =
        InputProcessor::new(attach_keymap_from_config(&BmuxConfig::default()), false);
    handle_attach_terminal_event(
        client,
        event,
        &mut processor,
        view,
        &mut DisplayCaptureFanout::default(),
        None,
    )
    .await
}

#[switchy_async::test]
async fn native_paste_reaches_shared_reducer_without_outer_capture() {
    for requested in [false, true] {
        let mut view = attach_view_state_with_scrollback_fixture();
        view.outer_paste_capture_enabled = false;
        view.can_write = true;
        let pane = focused_attach_pane_id(&view).unwrap();
        view.pane_input_mode_hints.insert(
            pane,
            bmux_attach_layout_protocol::AttachInputModeState {
                bracketed_paste: requested,
                ..Default::default()
            },
        );
        let text = "native\n世界";
        assert_eq!(
            pane_paste_bytes(&view, text).unwrap(),
            encode_bracketed_paste(text, requested)
        );
        let mut client = disconnected_focus_test_client().await;
        // A disconnected sink must report the attempted send, not silently drop
        // an event because capture is disabled. The same path enforces read-only.
        assert!(
            reduce_paste(&mut view, &mut client, text, true)
                .await
                .is_err()
        );
        view.can_write = false;
        assert!(
            reduce_paste(&mut view, &mut client, text, true)
                .await
                .is_ok()
        );
    }
}

#[switchy_async::test]
async fn a_suspended_attachment_sends_nothing_to_panes_until_retargeted() {
    let mut view = attach_view_state_with_scrollback_fixture();
    view.can_write = true;
    view.attached_context_id = Some(Uuid::from_u128(7));
    let attached = view.attached_id;
    let mut client = disconnected_focus_test_client().await;
    // Before: a send is attempted (and fails on the disconnected sink).
    assert!(
        reduce_paste(&mut view, &mut client, "typed", true)
            .await
            .is_err()
    );

    suspend_attach_input_target(&mut view);
    assert!(view.input_suspended);
    assert_eq!(view.attached_context_id, None);
    // No pane is shown any more, and no server view event targets it.
    assert!(view.cached_layout_state.as_ref().is_some_and(|layout| {
        layout
            .scene
            .surfaces
            .iter()
            .all(|surface| surface.pane_id.is_none())
    }));
    assert!(!attach_view_event_matches_target(&view, None, attached));
    // Typed, pasted and committed text, queued or new, is dropped without a
    // send attempt.
    assert!(
        reduce_paste(&mut view, &mut client, "typed", true)
            .await
            .is_ok()
    );
    assert!(
        send_attach_bytes_to_focused(&mut client, &mut view, b"queued".to_vec())
            .await
            .is_ok()
    );
    assert!(
        native_committed_text(&mut client, &mut view, "ime", true)
            .await
            .is_ok()
    );
    // Dropped input is not reported as a failure.
    assert_eq!(view.transient_status.as_deref(), Some("no input target"));
    // Suspending again changes nothing.
    suspend_attach_input_target(&mut view);
    assert!(view.input_suspended);
}

#[switchy_async::test]
async fn native_text_plugin_capture_has_one_owner_and_never_falls_through_to_pty() {
    use bmux_plugin::surface::{
        PluginSurface, PluginSurfaceId, PluginSurfaceRegion, PluginSurfaceSnapshot,
        PluginSurfaceTarget,
    };
    let (mut view, _, _, layout) = fixture();
    let endpoint = bmux_plugin::AttachInputEndpoint {
        capability: "native-text-test".into(),
        interface_id: "input".into(),
        operation: "edit".into(),
    };
    let mut surface = PluginSurface::layout(
        PluginSurfaceId::new("native-text-test", "edit", Uuid::from_u128(702)),
        1,
        bmux_plugin::layout::PluginLayoutId::new("native-text-test", "layout"),
        vec![RenderOp::text_run(
            0,
            0,
            "edit",
            bmux_plugin::RenderStyle::new(),
        )],
    )
    .interactive_region(
        PluginSurfaceRegion::new("field", ExtensionRect::new(0, 0, 4, 1))
            .endpoint(endpoint.clone())
            .focusable(bmux_plugin::surface::PluginSurfaceCursor::Text),
    );
    surface.modal = true;
    surface.layer = 100;
    surface.target = PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 4, 1));
    view.presentation_surfaces
        .publish(
            "native-text-test",
            PluginSurfaceSnapshot {
                revision: 1,
                surfaces: vec![surface],
            },
        )
        .unwrap();
    view.dirty
        .mark_retained_surfaces_dirty(AttachDirtySource::SceneChanged);
    render(&mut view, &layout);
    let hit = view.retained_compositor.hit_test(0, 0).unwrap();
    view.plugin_focus.focus_hit(&view.retained_compositor, &hit);
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    view.presentation_input.register_paste(
        endpoint.clone(),
        Arc::new(move |hook, text| {
            sink.lock()
                .unwrap()
                .push((hook.to_owned(), text.to_owned()));
            bmux_plugin::AttachInputResult {
                consumed: true,
                ..Default::default()
            }
        }),
    );
    let mut client = disconnected_focus_test_client().await;
    native_committed_text(&mut client, &mut view, "日本語", true)
        .await
        .unwrap();
    assert_eq!(
        *received.lock().unwrap(),
        vec![(
            "native-text-test:edit:field".to_owned(),
            "日本語".to_owned()
        )]
    );
    view.outer_paste_capture_enabled = false;
    for normalized in [false, true] {
        reduce_paste(&mut view, &mut client, "clipboard\n世界", normalized)
            .await
            .unwrap();
    }
    assert_eq!(received.lock().unwrap().len(), 3);
    // An unconsumed edit in a modal scope cannot fall through to a pane.
    view.presentation_input.register_paste(
        endpoint,
        Arc::new(|_, _| bmux_plugin::AttachInputResult::default()),
    );
    native_committed_text(&mut client, &mut view, "modal-blocked", true)
        .await
        .unwrap();
    for normalized in [false, true] {
        reduce_paste(&mut view, &mut client, "modal-paste-blocked", normalized)
            .await
            .unwrap();
    }
    view.set_help_open(true);
    assert!(native_capture_committed_text(&mut view, "blocked").await);
    assert_eq!(received.lock().unwrap().len(), 3);
}

/// A native host's keys answer a modal connection banner exactly as a
/// terminal's do: one table for both, in the loop and while reconnecting.
#[test]
fn native_and_terminal_keys_answer_the_banner_alike() {
    use bmux_frontend_runtime::input::{
        InputEvent, KeyEvent as NativeKey, LogicalKey, PhysicalKey,
    };
    let native = |character: &str, phase, modifiers| {
        AttachHostEvent::Native(NativeAttachEvent::Input(InputEvent::Key(NativeKey {
            physical: PhysicalKey::Unidentified,
            location: bmux_frontend_runtime::input::KeyLocation::Standard,
            unmodified: None,
            logical: LogicalKey::Character(character.into()),
            phase,
            modifiers,
            text: Some(character.into()),
        })))
    };
    let terminal = |character, kind, modifiers| {
        AttachHostEvent::Terminal(Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char(character),
            modifiers,
            kind,
        )))
    };
    for key in ['q', 'd', 'r'] {
        let text = key.to_string();
        assert_eq!(
            banner_input(&native(&text, KeyPhase::Press, Modifiers::default())),
            BannerInput::Key(key)
        );
        assert_eq!(
            banner_input(&terminal(key, KeyEventKind::Press, KeyModifiers::NONE)),
            BannerInput::Key(key)
        );
    }
    // Releases and chords are not banner keys on either host; a chord is typed all the same.
    assert_eq!(
        banner_input(&native("q", KeyPhase::Release, Modifiers::default())),
        BannerInput::Drop
    );
    assert_eq!(
        banner_input(&native(
            "q",
            KeyPhase::Press,
            Modifiers {
                control: true,
                ..Modifiers::default()
            }
        )),
        BannerInput::Typed
    );
    assert_eq!(
        banner_input(&terminal('q', KeyEventKind::Press, KeyModifiers::CONTROL)),
        BannerInput::Typed
    );
    assert_eq!(
        banner_input(&terminal('q', KeyEventKind::Release, KeyModifiers::NONE)),
        BannerInput::Drop
    );
    // Shift, pressed by itself, types nothing.
    assert_eq!(
        banner_input(&AttachHostEvent::Terminal(Event::Key(KeyEvent::new(
            KeyCode::Modifier(bmux_terminal::event::ModifierKeyCode::LeftShift),
            KeyModifiers::SHIFT,
        )))),
        BannerInput::Drop
    );
    assert_eq!(
        banner_input(&AttachHostEvent::Terminal(Event::Paste("q".to_owned()))),
        BannerInput::Typed
    );
    assert_eq!(
        banner_input(&AttachHostEvent::Native(NativeAttachEvent::Close)),
        BannerInput::Close
    );
    assert_eq!(
        banner_input(&AttachHostEvent::Native(NativeAttachEvent::Resize {
            columns: 80,
            rows: 24,
            viewport_generation: 2,
        })),
        BannerInput::Repaint
    );
    assert_eq!(
        banner_input(&AttachHostEvent::Native(
            NativeAttachEvent::PasteFromClipboard
        )),
        BannerInput::Typed
    );
}

fn native_key(character: &str, phase: KeyPhase, modifiers: Modifiers) -> AttachHostEvent {
    use bmux_frontend_runtime::input::{
        InputEvent, KeyEvent as NativeKey, LogicalKey, PhysicalKey,
    };
    AttachHostEvent::Native(NativeAttachEvent::Input(InputEvent::Key(NativeKey {
        physical: PhysicalKey::Unidentified,
        location: bmux_frontend_runtime::input::KeyLocation::Standard,
        unmodified: None,
        logical: LogicalKey::Character(character.into()),
        phase,
        modifiers,
        text: Some(character.into()),
    })))
}

/// Native (bterm) keys join a plain-key burst as terminal keys do, releases included, so a
/// press/release stream coalesces into one write; a chord or anything else ends the burst.
#[test]
fn native_plain_keys_coalesce_like_terminal_keys() {
    let plain = Modifiers::default();
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    let ctrl = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    for (index, (event, expected)) in [
        (native_key("a", KeyPhase::Press, plain), Some('a')),
        (native_key("a", KeyPhase::Repeat, plain), Some('a')),
        (native_key("a", KeyPhase::Release, plain), Some('a')),
        (native_key("A", KeyPhase::Press, shift), Some('A')),
        (native_key("a", KeyPhase::Press, ctrl), None),
        (
            AttachHostEvent::Terminal(Event::Key(KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::NONE,
            ))),
            Some('x'),
        ),
        (
            AttachHostEvent::Terminal(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))),
            None,
        ),
        (AttachHostEvent::Native(NativeAttachEvent::Close), None),
    ]
    .into_iter()
    .enumerate()
    {
        let key = super::coalesceable_host_key(&event).map(|key| key.code);
        assert_eq!(key, expected.map(KeyCode::Char), "case {index}");
    }
}
