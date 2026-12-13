//! A process plugin's UI painting a projected picture, published on its presentation stream,
//! reaches a native attach view (bterm's) as a native draw and a terminal attach view as the
//! cells it received before pictures crossed the stream.
use super::super::published_streams::{Followed, StreamFollower, StreamPictures};
use super::tests::attach_view_state_with_scrollback_fixture;
use super::*;
use bmux_client::AttachOpenInfo;
use bmux_plugin::surface::{
    PluginSurfaceTarget, PresentationFrame, PresentationFrameBody, PresentationStreamHello,
};
use bmux_plugin_ui::{Effects, Element, Mount, PluginUi, StreamedUi, ViewCx};
use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutNode, LogicalSize};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::PictureRecording;
use bmux_tui::presentation::PreparedPresentation;
use bmux_tui::projection::Projection;
use bmux_tui::style::{Color, Style};
use bmux_tui::text::Line;

const OWNER: &str = "test.picture-stream";
const PROJECTIVE: PictureCapabilities = PictureCapabilities::native(NativeProjections::Projective);
/// Where the plugin's surface is placed.
const PLACED: ExtensionRect = ExtensionRect::new(2, 1, 30, 10);

/// A field of dots with a card drawn scaled, panned `pan` cells.
struct Board {
    pan: i64,
}

impl Component for Board {
    fn layout(&self, _: Constraints, _: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf("board".into(), LogicalSize::new(30, 10))
    }

    fn paint(&self, _: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.fill(
            LocalRect::new(0, 0, 30, 10),
            ".",
            Style::new().fg(Color::Red),
        );
        let card = PictureRecording::new(Rect::new(0, 0, 8, 3))
            .record(|cx| {
                cx.fill(
                    LocalRect::new(0, 0, 8, 3),
                    " ",
                    Style::new().bg(Color::Blue),
                );
                cx.write_line(LocalRect::new(1, 1, 6, 1), &Line::from("card"));
            })
            .expect("the card records");
        let projection = Projection::scale(1.5)
            .expect("a scale")
            .offset_by(2 + self.pan, 1);
        cx.draw_picture_projected(&card, &projection)
            .expect("a projected draw");
    }
}

/// The process plugin's UI: the board, as `bmux_plugin_ui` paints components.
struct Plane {
    pan: i64,
}

impl PluginUi for Plane {
    type Msg = ();

    fn view(&self, cx: &ViewCx) -> Element<()> {
        bmux_plugin_ui::tui::component_for(cx, &Board { pan: self.pan }, 30, 10, |_| None)
    }

    fn update(&mut self, (): (), _: &mut Effects) {}
}

fn plugin() -> StreamedUi<Plane> {
    let mut ui = StreamedUi::new(
        Plane { pan: 0 },
        Mount::new(OWNER, "plane", PluginSurfaceTarget::Explicit(PLACED)),
        None,
        11,
    );
    let _ = ui.resize(PLACED.w, PLACED.h);
    ui
}

/// An attach view whose presenter declared `capabilities` (bterm's window declares projective
/// pictures; a terminal declares none), and the frames delivered to it.
fn attach_view(
    capabilities: PictureCapabilities,
) -> (
    AttachViewState,
    AttachLayoutState,
    Arc<Mutex<Vec<Arc<PreparedPresentation>>>>,
) {
    let fixture = attach_view_state_with_scrollback_fixture();
    let layout = fixture.cached_layout_state.clone().unwrap();
    let mut view = AttachViewState::with_private_presentation(AttachOpenInfo {
        context_id: None,
        session_id: layout.session_id,
        can_write: true,
    });
    view.pane_buffers = fixture.pane_buffers;
    view.presentation_only = true;
    let frames = Arc::new(Mutex::new(Vec::new()));
    let delivered = Arc::clone(&frames);
    let mut publisher = super::super::observer::AttachObserverPublisher::for_prepared_delivery(
        1,
        move |delivery| {
            delivered.lock().unwrap().push(delivery.prepared);
            Ok(())
        },
    );
    publisher.set_picture_capabilities(capabilities);
    view.set_observer(publisher);
    (view, layout, frames)
}

/// What the client does with one stream frame: its pictures resolved, then applied.
fn receive(view: &AttachViewState, pictures: &mut StreamPictures, bytes: &[u8]) {
    let frame: PresentationFrame =
        bmux_plugin_sdk::decode_service_message(bytes).expect("a stream frame");
    let registries = super::super::published_presentations::Registries {
        layouts: view.presentation_layouts.clone(),
        surfaces: view.presentation_surfaces.clone(),
        input: view.presentation_input.clone(),
        allocations: Arc::default(),
        feedback: Arc::default(),
    };
    let endpoints = Arc::default();
    match frame.body {
        PresentationFrameBody::Snapshot(mut presentation) => {
            pictures.snapshot(&mut presentation.surfaces).unwrap();
            super::super::published_presentations::apply(
                OWNER,
                presentation,
                &registries,
                &endpoints,
            )
            .unwrap();
        }
        PresentationFrameBody::Changes {
            layouts,
            mut publication,
        } => {
            pictures.changes(&mut publication).unwrap();
            super::super::published_presentations::apply_changes(
                OWNER,
                layouts,
                publication,
                &registries,
                &endpoints,
            )
            .unwrap();
        }
    }
}

fn render(view: &mut AttachViewState, layout: &AttachLayoutState) {
    view.dirty
        .mark_retained_surfaces_dirty(AttachDirtySource::SceneChanged);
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

/// The cells of the plugin's surface in a delivered frame, as text and styles.
fn surface_cells(prepared: &PreparedPresentation) -> Vec<(String, bmux_tui::style::Style)> {
    let buffer = prepared.buffer();
    let mut cells = Vec::new();
    for y in PLACED.y..PLACED.bottom() {
        for x in PLACED.x..PLACED.right() {
            let cell = buffer.get(Point::new(x, y)).expect("a cell");
            cells.push((cell.symbol.as_str().to_owned(), cell.style));
        }
    }
    cells
}

fn hello(capabilities: PictureCapabilities) -> Vec<u8> {
    PresentationStreamHello::new(capabilities).encode()
}

#[test]
fn a_streamed_projected_picture_is_native_for_bterm_and_unchanged_cells_for_terminals() {
    // Before: a terminal client (version 1, an empty hello) of the same plugin.
    let (mut before, layout, before_frames) = attach_view(PictureCapabilities::CELLS_ONLY);
    let mut before_pictures = StreamPictures::default();
    let mut old = plugin();
    receive(&before, &mut before_pictures, &old.resync(&[]));
    render(&mut before, &layout);
    let expected = surface_cells(before_frames.lock().unwrap().last().unwrap());
    assert!(
        expected.iter().any(|(symbol, _)| symbol == "c"),
        "the fallback shows the card"
    );

    // Now: one plugin, a bterm client and a terminal client following its stream.
    let mut producer = plugin();
    let (mut bterm, _, bterm_frames) = attach_view(PROJECTIVE);
    let (mut terminal, _, terminal_frames) = attach_view(PictureCapabilities::CELLS_ONLY);
    let (mut bterm_pictures, mut terminal_pictures) =
        (StreamPictures::default(), StreamPictures::default());
    // Each says hello; the stream answers the last with a snapshot both apply.
    let _ = producer.resync(&hello(PictureCapabilities::CELLS_ONLY));
    let snapshot = producer.resync(&hello(PROJECTIVE));
    receive(&bterm, &mut bterm_pictures, &snapshot);
    receive(&terminal, &mut terminal_pictures, &snapshot);
    render(&mut bterm, &layout);
    render(&mut terminal, &layout);

    let terminal_frame = Arc::clone(terminal_frames.lock().unwrap().last().unwrap());
    assert_eq!(terminal_frame.native_pictures().len(), 0);
    assert_eq!(
        surface_cells(&terminal_frame),
        expected,
        "terminals see today's cells"
    );

    let bterm_frame = Arc::clone(bterm_frames.lock().unwrap().last().unwrap());
    assert_eq!(
        surface_cells(&bterm_frame),
        expected,
        "bterm's cells hold the fallback"
    );
    let [draw] = bterm_frame.native_pictures() else {
        panic!(
            "one native draw, found {}",
            bterm_frame.native_pictures().len()
        );
    };
    let placed = Projection::scale(1.5)
        .unwrap()
        .offset_by(2 + i64::from(PLACED.x), 1 + i64::from(PLACED.y));
    assert_eq!(draw.mapping().terminal_projection(), &placed);
    // It shows where the card's fallback replaced the dots, not over the dots, and not under
    // the pane the view stacks over the plugin's surface (its top left cells).
    assert!(draw.shows(Point::new(PLACED.x + 10, PLACED.y + 2)));
    assert!(!draw.shows(Point::new(PLACED.x + 3, PLACED.y + 2)));
    assert!(!draw.shows(Point::new(PLACED.x + 20, PLACED.y + 8)));

    // A pan: the picture is named, not resent, and the draw moves.
    let pan = producer
        .update(|plane| plane.pan = 4)
        .expect("the pan shows");
    receive(&bterm, &mut bterm_pictures, &pan);
    receive(&terminal, &mut terminal_pictures, &pan);
    render(&mut bterm, &layout);
    render(&mut terminal, &layout);
    let bterm_frame = Arc::clone(bterm_frames.lock().unwrap().last().unwrap());
    let [moved] = bterm_frame.native_pictures() else {
        panic!("one native draw after the pan");
    };
    assert_eq!(
        moved.mapping().terminal_projection(),
        &Projection::scale(1.5)
            .unwrap()
            .offset_by(6 + i64::from(PLACED.x), 1 + i64::from(PLACED.y))
    );
    assert!(moved.same_picture(draw), "the pan reuses the picture");
    // The terminal still sees exactly what a version 1 stream shows after the same pan.
    let old_pan = old.update(|plane| plane.pan = 4).expect("the pan shows");
    receive(&before, &mut before_pictures, &old_pan);
    render(&mut before, &layout);
    assert_eq!(
        surface_cells(terminal_frames.lock().unwrap().last().unwrap()),
        surface_cells(before_frames.lock().unwrap().last().unwrap())
    );
    let after_pan = Arc::clone(terminal_frames.lock().unwrap().last().unwrap());
    assert_eq!(after_pan.native_pictures().len(), 0);
}

/// A frame that only repaints something else keeps the native draw: draws live one frame, so
/// every frame lists them.
#[test]
fn the_native_draw_survives_frames_that_do_not_repaint_the_surface() {
    let mut producer = plugin();
    let (mut bterm, layout, frames) = attach_view(PROJECTIVE);
    let mut pictures = StreamPictures::default();
    receive(&bterm, &mut pictures, &producer.resync(&hello(PROJECTIVE)));
    render(&mut bterm, &layout);
    assert_eq!(
        frames
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .native_pictures()
            .len(),
        1
    );
    bterm.dirty.mark_full_frame(AttachDirtySource::ManualRedraw);
    render(&mut bterm, &layout);
    assert_eq!(
        frames
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .native_pictures()
            .len(),
        1
    );
}

/// A live declaration (the union of a browser feed's viewers) is read before each frame: the
/// CLI's browser attach prepares frames for what its viewers negotiated.
#[test]
fn a_live_declaration_reaches_the_frame_authority() {
    let demand = Arc::new(Mutex::new(PictureCapabilities::CELLS_ONLY));
    let (mut publisher, _observer) = super::super::observer::attach_observer_channel();
    let read = Arc::clone(&demand);
    publisher.set_picture_capabilities_source(move || *read.lock().unwrap());
    let mut view = AttachViewState::with_private_presentation(AttachOpenInfo {
        context_id: None,
        session_id: Uuid::from_u128(703),
        can_write: true,
    });
    view.set_observer(publisher);
    assert_eq!(
        view.presentation.picture_capabilities(),
        PictureCapabilities::CELLS_ONLY
    );
    *demand.lock().unwrap() = PROJECTIVE;
    view.apply_observer_picture_capabilities();
    assert_eq!(view.presentation.picture_capabilities(), PROJECTIVE);
    *demand.lock().unwrap() = PictureCapabilities::CELLS_ONLY;
    view.apply_observer_picture_capabilities();
    assert_eq!(
        view.presentation.picture_capabilities(),
        PictureCapabilities::CELLS_ONLY
    );
}

fn registries(view: &AttachViewState) -> super::super::published_presentations::Registries {
    super::super::published_presentations::Registries {
        layouts: view.presentation_layouts.clone(),
        surfaces: view.presentation_surfaces.clone(),
        input: view.presentation_input.clone(),
        allocations: Arc::default(),
        feedback: Arc::default(),
    }
}

fn native_draws(frames: &Mutex<Vec<Arc<PreparedPresentation>>>) -> usize {
    frames
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .native_pictures()
        .len()
}

/// The request for a presentation stream's snapshot carries the view's hello; any other
/// request (a terminal's output) stays empty.
#[test]
fn a_presentation_resync_carries_the_view_s_hello_and_other_requests_stay_empty() {
    let (mut view, _, _) = attach_view(PROJECTIVE);
    let stream = bmux_plugin::surface::presentation_resync_kind(OWNER);
    let output = format!("{OWNER}/terminal-output/resync");
    view.stream_resyncs
        .lock()
        .unwrap()
        .extend([stream.clone(), output.clone()]);
    let requests = stream_resync_requests(&mut view);
    assert_eq!(
        requests,
        vec![(stream, hello(PROJECTIVE)), (output, Vec::new())]
    );
    assert_eq!(
        PresentationStreamHello::decode(&requests[0].1).map(PresentationStreamHello::capabilities),
        Some(PROJECTIVE)
    );
    assert!(stream_resync_requests(&mut view).is_empty(), "sent once");
}

/// A browser viewer that negotiates pictures after the attach began (its first hello said
/// cells only) makes the view ask its streams again with the new hello, and the plugin's
/// picture then reaches the viewer as a native draw.
#[test]
fn a_viewer_negotiating_pictures_later_asks_the_streams_again_and_gets_native_draws() {
    let fixture = attach_view_state_with_scrollback_fixture();
    let layout = fixture.cached_layout_state.clone().unwrap();
    let mut view = AttachViewState::with_private_presentation(AttachOpenInfo {
        context_id: None,
        session_id: layout.session_id,
        can_write: true,
    });
    view.pane_buffers = fixture.pane_buffers;
    view.presentation_only = true;
    let frames = Arc::new(Mutex::new(Vec::new()));
    let delivered = Arc::clone(&frames);
    let mut publisher = super::super::observer::AttachObserverPublisher::for_prepared_delivery(
        1,
        move |delivery| {
            delivered.lock().unwrap().push(delivery.prepared);
            Ok(())
        },
    );
    // The browser feed's viewers, as `BrowserPublisher::picture_capabilities` reports them.
    let viewers = Arc::new(Mutex::new(PictureCapabilities::CELLS_ONLY));
    let read = Arc::clone(&viewers);
    publisher.set_picture_capabilities_source(move || *read.lock().unwrap());
    view.set_observer(publisher);

    let stream = bmux_plugin::surface::presentation_resync_kind(OWNER);
    view.stream_hellos.follow(std::slice::from_ref(&stream));
    view.stream_resyncs.lock().unwrap().insert(stream.clone());
    let mut producer = plugin();
    let mut follower = StreamFollower::new(OWNER.to_owned());
    let endpoints = Arc::default();
    // The attach loop: frames rendered, then the resync requests answered by the plugin.
    let mut exchange = |view: &mut AttachViewState, producer: &mut StreamedUi<Plane>| {
        let mut answered = 0;
        for (kind, payload) in stream_resync_requests(view) {
            assert_eq!(kind, stream);
            let snapshot = producer.resync(&payload);
            assert_eq!(
                follower.receive(&snapshot, &registries(view), &endpoints),
                Followed::Kept
            );
            answered += 1;
        }
        answered
    };

    assert_eq!(exchange(&mut view, &mut producer), 1);
    render(&mut view, &layout);
    assert_eq!(native_draws(&frames), 0, "no viewer draws pictures yet");
    assert_eq!(exchange(&mut view, &mut producer), 0, "nothing changed");

    // A viewer that draws pictures joins; nothing else changes.
    *viewers.lock().unwrap() = PROJECTIVE;
    assert_eq!(
        exchange(&mut view, &mut producer),
        1,
        "the stream is asked again"
    );
    assert_eq!(producer.picture_capabilities(), PROJECTIVE);
    render(&mut view, &layout);
    assert_eq!(native_draws(&frames), 1);
}

/// A draw naming a picture the stream never sent, or a snapshot holding more pictures than a
/// client keeps, is refused, and the follower asks for a snapshot.
#[test]
fn a_follower_resyncs_on_pictures_it_cannot_resolve_or_keep() {
    let (view, _, _) = attach_view(PROJECTIVE);
    let registries = registries(&view);
    let endpoints = Arc::default();
    let mut producer = plugin();
    let snapshot = producer.resync(&hello(PROJECTIVE));
    // The follower applies the snapshot without its draw, then a pan names the picture.
    let mut frame: PresentationFrame = bmux_plugin_sdk::decode_service_message(&snapshot).unwrap();
    let PresentationFrameBody::Snapshot(presentation) = &mut frame.body else {
        panic!("a snapshot");
    };
    let template = presentation.surfaces[0].clone();
    for surface in &mut presentation.surfaces {
        surface
            .items
            .retain(|item| !matches!(item.item, bmux_plugin::RenderLayerItem::Picture(_)));
    }
    let stripped = bmux_plugin_sdk::encode_service_message(&frame).unwrap();
    let mut follower = StreamFollower::new(OWNER.to_owned());
    assert_eq!(
        follower.receive(&stripped, &registries, &endpoints),
        Followed::Kept
    );
    let pan = producer
        .update(|plane| plane.pan = 2)
        .expect("the pan shows");
    assert_eq!(
        follower.receive(&pan, &registries, &endpoints),
        Followed::Resync
    );
    // A snapshot answers; it applies.
    assert_eq!(
        follower.receive(
            &producer.resync(&hello(PROJECTIVE)),
            &registries,
            &endpoints
        ),
        Followed::Kept
    );

    // More distinct pictures than a stream keeps, spread over surfaces.
    let draw = template
        .items
        .iter()
        .find_map(|item| match &item.item {
            bmux_plugin::RenderLayerItem::Picture(draw) => Some((**draw).clone()),
            _ => None,
        })
        .expect("the plugin's draw");
    let PresentationFrameBody::Snapshot(presentation) = &mut frame.body else {
        unreachable!();
    };
    presentation.surfaces = (0..5_u16)
        .map(|index| {
            let mut surface = template.clone();
            surface.items = (0..64_u16)
                .map(|item| {
                    let mut draw = draw.clone();
                    draw.id.0[..2].copy_from_slice(&(index * 64 + item).to_le_bytes());
                    bmux_plugin::RenderSceneItem {
                        key: bmux_plugin::RenderSceneItemKey::new(format!("{item:03}")),
                        z: 0,
                        item: bmux_plugin::RenderLayerItem::Picture(Box::new(draw)),
                    }
                })
                .collect();
            surface
        })
        .collect();
    frame.sequence += 100;
    let over = bmux_plugin_sdk::encode_service_message(&frame).unwrap();
    assert_eq!(
        follower.receive(&over, &registries, &endpoints),
        Followed::Resync
    );
}

/// A UI whose two components paint more pictures than a surface carries reaches both a native
/// and a terminal attach view: the surface is applied, never refused.
#[test]
fn more_pictures_than_a_surface_carries_still_reach_every_client() {
    struct Many;
    impl Component for Many {
        fn layout(&self, _: Constraints, _: &mut LayoutCx) -> LayoutNode {
            LayoutNode::leaf("many".into(), LogicalSize::new(15, 10))
        }

        fn paint(&self, _: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
            for index in 0..40_u8 {
                let card = PictureRecording::new(Rect::new(0, 0, 1, 1))
                    .record(|cx| {
                        cx.fill(
                            LocalRect::new(0, 0, 1, 1),
                            "x",
                            Style::new().bg(Color::Rgb(index, 0, 0)),
                        );
                    })
                    .expect("a card");
                let projection = Projection::scale(1.5)
                    .unwrap()
                    .offset_by(i64::from(index % 5) * 3, i64::from(index / 5));
                cx.draw_picture_projected(&card, &projection).unwrap();
            }
        }
    }
    struct Two;
    impl PluginUi for Two {
        type Msg = ();

        fn view(&self, cx: &ViewCx) -> Element<()> {
            Element::place(vec![
                (
                    ExtensionRect::new(0, 0, 15, 10),
                    bmux_plugin_ui::tui::component_for(cx, &Many, 15, 10, |_| None),
                ),
                (
                    ExtensionRect::new(15, 0, 15, 10),
                    bmux_plugin_ui::tui::component_for(cx, &Many, 15, 10, |_| None),
                ),
            ])
        }

        fn update(&mut self, (): (), _: &mut Effects) {}
    }
    let mut producer = StreamedUi::new(
        Two,
        Mount::new(OWNER, "plane", PluginSurfaceTarget::Explicit(PLACED)),
        None,
        3,
    );
    let _ = producer.resize(PLACED.w, PLACED.h);
    let _ = producer.resync(&hello(PictureCapabilities::CELLS_ONLY));
    let snapshot = producer.resync(&hello(PROJECTIVE));
    for capabilities in [PROJECTIVE, PictureCapabilities::CELLS_ONLY] {
        let (view, _, _) = attach_view(capabilities);
        let mut follower = StreamFollower::new(OWNER.to_owned());
        assert_eq!(
            follower.receive(&snapshot, &registries(&view), &Arc::default()),
            Followed::Kept
        );
    }
}
