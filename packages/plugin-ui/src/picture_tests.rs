//! Projected pictures across the stream: negotiated per hello, cells unchanged, reused by
//! identity.

use bmux_plugin::surface::{
    PluginSurface, PluginSurfaceChange, PluginSurfaceItemChange, PluginSurfaceTarget,
    PresentationFrame, PresentationFrameBody, PresentationStreamHello,
};
use bmux_plugin::{ExtensionRect, RenderLayerItem};
use bmux_presentation_scene::picture::PictureDraw;
use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutNode, LogicalSize};
use bmux_tui::geometry::Rect;
use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::PictureRecording;
use bmux_tui::projection::Projection;
use bmux_tui::style::{Color, Style};
use bmux_tui::text::Line;

use crate::{Effects, Element, Mount, PluginUi, StreamedUi, ViewCx};

const OWNER: &str = "test.pictures";
const PROJECTIVE: PictureCapabilities = PictureCapabilities::native(NativeProjections::Projective);

/// A field of dots with a card drawn scaled at `pan`.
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

struct Plane {
    pan: i64,
}

impl PluginUi for Plane {
    type Msg = ();

    fn view(&self, cx: &ViewCx) -> Element<()> {
        crate::tui::component_for(cx, &Board { pan: self.pan }, 30, 10, |_| None)
    }

    fn update(&mut self, (): (), _: &mut Effects) {}
}

fn streamed() -> StreamedUi<Plane> {
    let mut ui = StreamedUi::new(
        Plane { pan: 0 },
        Mount::new(
            OWNER,
            "plane",
            PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 30, 10)),
        ),
        None,
        7,
    );
    let _ = ui.resize(30, 10);
    ui
}

fn decode(bytes: &[u8]) -> PresentationFrame {
    bmux_plugin_sdk::decode_service_message(bytes).expect("a frame")
}

fn snapshot_surfaces(bytes: &[u8]) -> Vec<PluginSurface> {
    let PresentationFrameBody::Snapshot(presentation) = decode(bytes).body else {
        panic!("a snapshot");
    };
    presentation.surfaces
}

fn draws(surfaces: &[PluginSurface]) -> Vec<PictureDraw> {
    surfaces
        .iter()
        .flat_map(|surface| &surface.items)
        .filter_map(|item| match &item.item {
            RenderLayerItem::Picture(draw) => Some((**draw).clone()),
            _ => None,
        })
        .collect()
}

fn hello(capabilities: PictureCapabilities) -> Vec<u8> {
    PresentationStreamHello::new(capabilities).encode()
}

/// Version 1 clients, and clients whose presenters draw only cells, receive exactly the bytes
/// a stream sent before pictures crossed it.
#[test]
fn clients_that_do_not_draw_pictures_receive_todays_bytes() {
    let before = streamed().snapshot();
    assert_eq!(draws(&snapshot_surfaces(&before)).len(), 0);
    assert_eq!(streamed().resync(&[]), before);
    assert_eq!(
        streamed().resync(&hello(PictureCapabilities::CELLS_ONLY)),
        before
    );
    // A payload that is not a hello is a version 1 client.
    assert_eq!(streamed().resync(b"not a hello"), before);
}

/// A client drawing pictures gets the draws beside the same cells; a pan resends the draw's
/// projection, never its cells; a version 1 client then keeps the stream to cells.
#[test]
fn a_picture_client_gets_draws_beside_the_same_cells_and_reuse_by_identity() {
    let cells = snapshot_surfaces(&streamed().snapshot());
    let mut ui = streamed();
    let native = snapshot_surfaces(&ui.resync(&hello(PROJECTIVE)));
    assert_eq!(ui.picture_capabilities(), PROJECTIVE);
    let shown = draws(&native);
    assert_eq!(shown.len(), 1);
    let draw = &shown[0];
    assert!(draw.picture.is_some(), "a snapshot carries the cells");
    assert_eq!(draw.validate(), Ok(()));
    assert_eq!(
        draw.matrix(),
        Projection::scale(1.5).unwrap().offset_by(2, 1).matrix()
    );
    // Everything but the draw is what the cells-only stream sends.
    let without = |surfaces: &[PluginSurface]| {
        surfaces
            .iter()
            .map(|surface| {
                let mut surface = surface.clone();
                surface
                    .items
                    .retain(|item| !matches!(item.item, RenderLayerItem::Picture(_)));
                surface
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(without(&native), without(&cells));

    // Pan: the draw moves, its cells are not resent.
    let frame = decode(&ui.update(|plane| plane.pan = 3).expect("the pan shows"));
    let PresentationFrameBody::Changes {
        mut publication, ..
    } = frame.body
    else {
        panic!("changes after the snapshot");
    };
    let moved: Vec<_> = bmux_plugin::surface::publication_picture_draws(&mut publication)
        .map(|draw| draw.clone())
        .collect();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].id, draw.id);
    assert!(moved[0].picture.is_none(), "a pan names the picture only");
    assert_eq!(
        moved[0].matrix(),
        Projection::scale(1.5).unwrap().offset_by(5, 1).matrix()
    );
    assert!(publication.changes.iter().all(|change| match change {
        PluginSurfaceChange::Patch(patch) => patch.items.iter().all(|item| match item {
            PluginSurfaceItemChange::Upsert(item) => match &item.item {
                RenderLayerItem::Picture(draw) => draw.picture.is_none(),
                _ => true,
            },
            PluginSurfaceItemChange::Remove(_) => true,
        }),
        _ => true,
    }));

    // A version 1 client asks: the stream goes back to cells, for good.
    let cells_again = snapshot_surfaces(&ui.resync(&[]));
    assert_eq!(draws(&cells_again).len(), 0);
    assert_eq!(ui.picture_capabilities(), PictureCapabilities::CELLS_ONLY);
    let again = snapshot_surfaces(&ui.resync(&hello(PROJECTIVE)));
    assert_eq!(draws(&again).len(), 0);
}

/// A snapshot after a pan carries the picture's cells again (a joining client has none).
#[test]
fn snapshots_carry_every_picture() {
    let mut ui = streamed();
    let _ = ui.resync(&hello(PROJECTIVE));
    let _ = ui.update(|plane| plane.pan = 1);
    let surfaces = snapshot_surfaces(&ui.resync(&hello(PROJECTIVE)));
    let shown = draws(&surfaces);
    assert_eq!(shown.len(), 1);
    assert!(shown[0].picture.is_some());
}

/// `count` cards on a grid, each its own picture (its colour names it and `generation`),
/// drawn scaled.
struct Cards {
    count: u8,
    generation: u8,
}

impl Component for Cards {
    fn layout(&self, _: Constraints, _: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf("cards".into(), LogicalSize::new(40, 30))
    }

    fn paint(&self, _: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        for index in 0..self.count {
            let card = PictureRecording::new(Rect::new(0, 0, 2, 1))
                .record(|cx| {
                    cx.fill(
                        LocalRect::new(0, 0, 2, 1),
                        "x",
                        Style::new().bg(Color::Rgb(index, self.generation, 9)),
                    );
                })
                .expect("the card records");
            let (column, row) = (i64::from(index % 10), i64::from(index / 10));
            let projection = Projection::scale(1.5)
                .expect("a scale")
                .offset_by(column * 4, row * 3);
            cx.draw_picture_projected(&card, &projection)
                .expect("a projected draw");
        }
    }
}

/// Two boards of cards side by side on one surface.
struct Boards {
    count: u8,
    generation: u8,
}

impl PluginUi for Boards {
    type Msg = ();

    fn view(&self, cx: &ViewCx) -> Element<()> {
        let board = |generation| Cards {
            count: self.count,
            generation,
        };
        Element::place(vec![
            (
                ExtensionRect::new(0, 0, 40, 30),
                crate::tui::component_for(cx, &board(self.generation), 40, 30, |_| None),
            ),
            (
                ExtensionRect::new(40, 0, 40, 30),
                crate::tui::component_for(
                    cx,
                    &board(self.generation.wrapping_add(128)),
                    40,
                    30,
                    |_| None,
                ),
            ),
        ])
    }

    fn update(&mut self, (): (), _: &mut Effects) {}
}

fn boards(count: u8) -> StreamedUi<Boards> {
    let mut ui = StreamedUi::new(
        Boards {
            count,
            generation: 0,
        },
        Mount::new(
            OWNER,
            "boards",
            PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 80, 30)),
        ),
        None,
        9,
    );
    let _ = ui.resize(80, 30);
    ui
}

/// What a client keeps of a stream: its registry and the pictures sent since the snapshot.
#[derive(Default)]
struct Receiver {
    registry: Option<bmux_plugin::surface::PluginSurfaceRegistry>,
    pictures: std::collections::BTreeMap<
        bmux_presentation_scene::picture::PictureId,
        std::sync::Arc<bmux_presentation_scene::picture::ScenePicture>,
    >,
}

impl Receiver {
    /// Apply `bytes` as a client does, failing on anything it would refuse.
    fn receive(&mut self, bytes: &[u8]) {
        use bmux_plugin::surface::{
            MAX_STREAM_PICTURE_CELLS, MAX_STREAM_PICTURES, PluginSurfaceRegistry,
            PluginSurfaceSnapshot, publication_picture_draws, surface_picture_draws,
        };
        let frame = decode(bytes);
        if matches!(frame.body, PresentationFrameBody::Snapshot(_)) {
            self.pictures.clear();
        }
        let pictures = &mut self.pictures;
        let mut resolve = |draw: &mut PictureDraw| match &draw.picture {
            Some(picture) => {
                pictures.insert(draw.id, std::sync::Arc::clone(picture));
            }
            None => {
                draw.picture = Some(std::sync::Arc::clone(
                    pictures.get(&draw.id).expect("a picture sent before"),
                ));
            }
        };
        match frame.body {
            PresentationFrameBody::Snapshot(mut presentation) => {
                surface_picture_draws(&mut presentation.surfaces).for_each(&mut resolve);
                let registry = PluginSurfaceRegistry::new(8);
                registry
                    .publish(
                        OWNER,
                        PluginSurfaceSnapshot {
                            revision: presentation.revision,
                            surfaces: presentation.surfaces,
                        },
                    )
                    .expect("the registry takes the snapshot");
                self.registry = Some(registry);
            }
            PresentationFrameBody::Changes {
                mut publication, ..
            } => {
                publication_picture_draws(&mut publication).for_each(&mut resolve);
                self.registry
                    .as_ref()
                    .expect("a snapshot first")
                    .apply(OWNER, publication)
                    .expect("the registry takes the changes");
            }
        }
        assert!(self.pictures.len() <= MAX_STREAM_PICTURES);
        let cells: usize = self
            .pictures
            .values()
            .map(|picture| picture.cells.len())
            .sum();
        assert!(cells <= MAX_STREAM_PICTURE_CELLS);
    }
}

/// Two components on one surface paint 80 projected pictures: the surface carries the most a
/// receiver takes and leaves the rest to their cells, which are those a cells-only stream
/// sends. Every client applies the frame.
#[test]
fn draws_past_a_surface_s_bound_are_left_to_their_cells() {
    use bmux_presentation_scene::picture::MAX_SURFACE_PICTURE_DRAWS;
    let cells_only = snapshot_surfaces(&boards(40).snapshot());
    let mut ui = boards(40);
    let bytes = ui.resync(&hello(PROJECTIVE));
    let native = snapshot_surfaces(&bytes);
    assert_eq!(draws(&native).len(), MAX_SURFACE_PICTURE_DRAWS);
    // The same cells, in the same order (their keys number the paint order, pictures included).
    let without = |surfaces: &[PluginSurface]| {
        surfaces
            .iter()
            .flat_map(|surface| &surface.items)
            .filter(|item| !matches!(item.item, RenderLayerItem::Picture(_)))
            .map(|item| item.item.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(without(&native), without(&cells_only));
    Receiver::default().receive(&bytes);
}

/// Every change brings new pictures: past what a client keeps, the stream starts again from
/// a snapshot of what is shown, so no client ever refuses a frame.
#[test]
fn a_stream_never_sends_more_pictures_than_a_client_keeps() {
    let mut ui = boards(32);
    let mut receiver = Receiver::default();
    receiver.receive(&ui.resync(&hello(PROJECTIVE)));
    let mut snapshots = 0;
    for generation in 1..=12 {
        let bytes = ui
            .update(|boards| boards.generation = generation)
            .expect("new cards show");
        if matches!(decode(&bytes).body, PresentationFrameBody::Snapshot(_)) {
            snapshots += 1;
        }
        receiver.receive(&bytes);
    }
    assert!(snapshots > 0, "the stream started again");
    assert!(snapshots < 12, "but not every frame");
}
