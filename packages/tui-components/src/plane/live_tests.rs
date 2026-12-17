//! Unit tests of live items: the content detail ladder, live, reflowed, thumbnail and label
//! painting, layout write-back and input routing.

use std::cell::RefCell;
use std::collections::BTreeMap;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{
    Component, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::{Picture, PictureReplayError, ReplayPath};
use bmux_tui::projection::Projection;
use bmux_tui::style::Style;
use bmux_tui::text::Line;

use super::{
    ContentThresholds, DetailLevel, DetailThresholds, ItemContent, ItemEmphasis, ItemId, ItemLift,
    ItemRole, LiveInput, Plane, PlaneCamera, PlaneIndex, PlaneItem, PlaneItems, PlanePaint,
    PlaneState, PlaneStyles, ProjectedPictures, ScreenSize, ThumbnailRenderer, TransitionConfig,
    WorldRect,
};
use crate::theme::ComponentTheme;

/// A component that writes its size, fills itself with `·`, registers a hit over itself and
/// logs the events it receives with their local coordinates.
struct Probe<'a> {
    log: &'a RefCell<Vec<String>>,
    consume: bool,
}

impl Component for Probe<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        LayoutNode::leaf(
            LayoutId::new("probe"),
            LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or(0),
            ),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let size = layout.terminal_rect(0, 0);
        cx.fill(
            LocalRect::new(0, 0, size.width, size.height),
            "·",
            Style::new(),
        );
        cx.write_line(
            LocalRect::new(0, 0, size.width, 1),
            &Line::raw(format!("{}x{}", size.width, size.height)),
        );
        cx.push_hit(HitRegion::new("probe.body", size).role(HitRole::Action));
    }

    fn event(&self, event: &Event, _layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let text = match event {
            Event::Mouse(mouse) => {
                let (x, y) = cx.local_point(mouse.position);
                format!("{:?} {x},{y}", mouse.kind)
            }
            Event::Key(key) => format!("key {:?}", key.key),
            _ => "other".to_owned(),
        };
        self.log.borrow_mut().push(text);
        if self.consume {
            EventOutcome::Redraw
        } else {
            EventOutcome::Ignored
        }
    }
}

/// How the test items paint at the thumbnail and label levels.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Custom {
    None,
    Thumbnail,
    Summary,
}

struct Items {
    described: BTreeMap<ItemId, PlaneItem<'static>>,
    live: Vec<ItemId>,
    log: RefCell<Vec<String>>,
    consume: bool,
    framed: bool,
    custom: Custom,
}

impl Items {
    fn new() -> Self {
        let mut items = BTreeMap::new();
        for (i, x) in [(1, 0.0), (2, 50.0)] {
            let id = ItemId(i);
            items.insert(
                id,
                PlaneItem::new(id, WorldRect::new(x, 0.0, 30.0, 10.0), format!("live_{i}")),
            );
        }
        Self {
            described: items,
            live: vec![ItemId(1), ItemId(2)],
            log: RefCell::new(Vec::new()),
            consume: true,
            framed: true,
            custom: Custom::None,
        }
    }

    fn index(&self) -> PlaneIndex {
        PlaneIndex::from_items(self.described.values().map(|item| (item.id, item.rect)))
    }
}

impl PlaneItems for Items {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        self.described.get(&id).cloned()
    }

    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        if !self.live.contains(&id) {
            return None;
        }
        let content = ItemContent::component(Probe {
            log: &self.log,
            consume: self.consume,
        })
        .framed(self.framed);
        Some(match self.custom {
            Custom::None => content,
            Custom::Thumbnail => content.thumbnail(|cx, frame| {
                cx.write_line(
                    LocalRect::new(0, 0, frame.size.width, 1),
                    &Line::raw(format!("T{}x{}", frame.size.width, frame.size.height)),
                );
            }),
            Custom::Summary => content.summary(|cx, frame| {
                cx.write_line(
                    LocalRect::new(0, 0, frame.size.width, 1),
                    &Line::raw(format!("S{:?}", frame.level)),
                );
            }),
        })
    }
}

/// Draws the picture translated to the projection's offset, unscaled (a stand-in for the
/// resampler).
struct Stub;

impl ThumbnailRenderer for Stub {
    fn supports(&self, _projection: &Projection) -> bool {
        true
    }

    fn draw(
        &self,
        cx: &mut PaintCx<'_, '_>,
        picture: &Picture,
        projection: &Projection,
    ) -> Result<ReplayPath, PictureReplayError> {
        let [x, y] = projection.apply([0.0, 0.0]);
        // Test offsets are small whole numbers.
        #[allow(clippy::cast_possible_truncation)]
        let (x, y) = (x as i32, y as i64);
        Ok(cx.draw_picture(picture, x, y))
    }
}

const VIEW: Rect = Rect::new(0, 0, 40, 14);

fn state_at(x: f64, y: f64, zoom: f64) -> PlaneState {
    let mut state = PlaneState::default();
    state.set_viewport(VIEW);
    state.set_camera(PlaneCamera::new(x, y, zoom));
    state
}

struct Painted {
    buffer: Buffer,
    hits: Vec<(String, Rect)>,
    paint: PlanePaint,
}

fn paint_with(
    items: &Items,
    state: &mut PlaneState,
    configure: impl FnOnce(Plane<'_, Items>) -> Plane<'_, Items>,
) -> Painted {
    let index = items.index();
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let plane = configure(
        Plane::new(items, &index, styles).options(super::PlaneOptions {
            overview: None,
            zoom_control: None,
            ..super::PlaneOptions::DEFAULT
        }),
    );
    let mut buffer = Buffer::empty(VIEW);
    let (hits, paint) = {
        let mut frame = Frame::new(&mut buffer);
        let paint = plane.paint(&mut PaintCx::new(&mut frame), state, VIEW);
        let hits = frame
            .hits()
            .regions()
            .iter()
            .map(|r| (r.id.as_str().to_owned(), r.area))
            .collect();
        (hits, paint)
    };
    Painted {
        buffer,
        hits,
        paint,
    }
}

fn paint(items: &Items, state: &mut PlaneState) -> Painted {
    paint_with(items, state, |plane| plane)
}

fn row(buffer: &Buffer, y: u16) -> String {
    (0..buffer.area().width)
        .filter_map(|x| buffer.get(Point::new(x, y)))
        .map(|cell| cell.symbol.as_str().to_owned())
        .collect::<String>()
}

fn text(buffer: &Buffer) -> String {
    (0..buffer.area().height)
        .map(|y| row(buffer, y))
        .collect::<Vec<_>>()
        .join("\n")
}

fn mouse(kind: MouseEventKind, x: u16, y: u16) -> Event {
    Event::Mouse(MouseEvent::new(kind, Point::new(x, y)))
}

#[test]
fn content_levels_follow_the_ladder() {
    let d = DetailThresholds::DEFAULT;
    // 30 × 10 framed: content 28 × 8 at zoom 1.
    let level = |zoom: f64| d.content_level(30.0, 10.0, 1.0, zoom, None);
    assert_eq!(level(1.0), DetailLevel::Live);
    assert_eq!(level(1.5), DetailLevel::Reflowed);
    // 30 × 0.8 − 2 = 22 × 6: still readable (16 × 4).
    assert_eq!(level(0.8), DetailLevel::Reflowed);
    // 30 × 0.6 − 2 = 16 × 4: exactly readable.
    assert_eq!(level(0.6), DetailLevel::Reflowed);
    // 13 × 3.5: too small to read, big enough for a thumbnail (4 × 2).
    assert_eq!(level(0.55), DetailLevel::Thumbnail);
    assert_eq!(level(0.4), DetailLevel::Thumbnail);
    // 7 × 1: below a thumbnail; the item is 3 rows: a label.
    assert_eq!(level(0.3), DetailLevel::Label);
    assert_eq!(level(0.08), DetailLevel::Label);
    assert_eq!(level(0.07), DetailLevel::Point);
    // Unframed content gets two more cells each way.
    assert_eq!(
        d.content_level(30.0, 10.0, 0.0, 0.4, None),
        DetailLevel::Thumbnail
    );
    assert_eq!(
        d.content_level(30.0, 10.0, 0.0, 0.6, None),
        DetailLevel::Reflowed
    );
    // An item's own readable size.
    let wide = Some(ScreenSize::new(40.0, 4.0));
    assert_eq!(
        d.content_level(30.0, 10.0, 1.0, 1.5, wide),
        DetailLevel::Reflowed
    );
    assert_eq!(
        d.content_level(30.0, 10.0, 1.0, 1.2, wide),
        DetailLevel::Thumbnail
    );
    // Without thumbnails, and with a wider live band.
    let custom = DetailThresholds {
        live: Some(0.1),
        content: ContentThresholds {
            thumbnail: None,
            ..ContentThresholds::DEFAULT
        },
        ..d
    };
    assert_eq!(
        custom.content_level(30.0, 10.0, 1.0, 0.92, None),
        DetailLevel::Live
    );
    assert_eq!(
        custom.content_level(30.0, 10.0, 1.0, 0.4, None),
        DetailLevel::Label
    );
    // Items without content keep their levels.
    assert_eq!(d.level(30.0, 10.0, 0.4), DetailLevel::Reflowed);
}

#[test]
fn content_thresholds_deserialize_with_defaults() {
    let json =
        r#"{"live":0.0,"reflowed":{"columns":10.0,"rows":3.0},"thumbnail":null,"label_rows":0.8}"#;
    let parsed: DetailThresholds = serde_json::from_str(json).expect("parse");
    assert_eq!(parsed, DetailThresholds::DEFAULT);
}

#[test]
fn live_items_paint_their_component_inside_a_frame_and_report_their_layout() {
    let items = Items::new();
    // Item 1 at (0, 0) 30 × 10 drawn at zoom 1 from screen (5, 2).
    let mut state = state_at(15.0, 5.0, 1.0);
    let painted = paint(&items, &mut state);
    let live = &painted.paint.live;
    assert_eq!(live.len(), 1, "{live:?}");
    let first = &live[0];
    assert_eq!(first.id, ItemId(1));
    assert_eq!(first.level, DetailLevel::Live);
    assert_eq!((first.x, first.y), (6, 3));
    assert_eq!(first.size, Size::new(28, 8));
    assert_eq!(first.clip, Rect::new(6, 3, 28, 8));
    assert_eq!(first.layout.size, LogicalSize::new(28, 8));
    let out = text(&painted.buffer);
    assert!(
        row(&painted.buffer, 2).starts_with("     ╭ ● live_1 ─"),
        "{out}"
    );
    assert!(row(&painted.buffer, 3).starts_with("     │28x8··"), "{out}");
    assert!(row(&painted.buffer, 11).starts_with("     ╰────"), "{out}");
    // The item's region lies under the component's own.
    let ids: Vec<&str> = painted.hits.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["plane.canvas", "plane.item.1", "probe.body"]);
    assert_eq!(painted.hits[1].1, Rect::new(5, 2, 30, 10));
    assert_eq!(painted.hits[2].1, Rect::new(6, 3, 28, 8));
}

#[test]
fn reflowed_items_repaint_at_the_size_they_get_and_offscreen_parts_register_nothing() {
    let items = Items::new();
    // Zoom 0.8: items are 24 × 8 on screen, their content 22 × 6. Item 1 is cut by the left
    // edge, item 2 by the right.
    let mut state = state_at(30.0, 5.0, 0.8);
    let painted = paint(&items, &mut state);
    let live = &painted.paint.live;
    assert_eq!(live.len(), 2);
    assert!(live.iter().all(|l| l.level == DetailLevel::Reflowed));
    assert!(live.iter().all(|l| l.size == Size::new(22, 6)));
    assert_eq!((live[0].x, live[0].y), (-3, 4));
    assert_eq!(live[0].clip, Rect::new(0, 4, 19, 6));
    assert_eq!((live[1].x, live[1].y), (37, 4));
    assert_eq!(live[1].clip, Rect::new(37, 4, 3, 6));
    // The components' regions cover only their visible cells.
    let bodies: Vec<Rect> = painted
        .hits
        .iter()
        .filter(|(id, _)| id == "probe.body")
        .map(|(_, area)| *area)
        .collect();
    assert_eq!(bodies, [live[0].clip, live[1].clip]);
    // Far to the right, item 2 is not painted and not reported.
    let mut state = state_at(15.0, 5.0, 1.0);
    let painted = paint(&items, &mut state);
    assert!(painted.paint.live.iter().all(|l| l.id != ItemId(2)));
}

#[test]
fn thumbnails_draw_through_the_framework_resampler_by_default() {
    let items = Items::new();
    let mut state = state_at(15.0, 5.0, 0.4);
    // The framework resamples pictures through scaling projections.
    assert!(ProjectedPictures.supports(&Projection::scale(0.5).expect("scale")));
    assert!(ProjectedPictures.supports(&Projection::translate(3.0, 1.0).expect("translate")));
    let painted = paint(&items, &mut state);
    assert_eq!(painted.paint.live.len(), 0, "thumbnails are not live");
    let out = text(&painted.buffer);
    // A framed thumbnail of the component, not the label fallback.
    assert!(out.contains('╭'), "{out}");
    assert!(!out.contains("▎live_1"), "{out}");
    let ids: Vec<&str> = painted.hits.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids[..2], ["plane.canvas", "plane.item.1"]);
}

#[test]
fn thumbnails_fall_back_to_labels_when_the_renderer_refuses_the_projection() {
    struct Refuses;
    impl ThumbnailRenderer for Refuses {
        fn supports(&self, _: &Projection) -> bool {
            false
        }
        fn draw(
            &self,
            _: &mut PaintCx<'_, '_>,
            _: &Picture,
            _: &Projection,
        ) -> Result<ReplayPath, PictureReplayError> {
            unreachable!("never asked to draw an unsupported projection")
        }
    }
    let items = Items::new();
    let mut state = state_at(15.0, 5.0, 0.4);
    let painted = paint_with(&items, &mut state, |plane| plane.thumbnails(&Refuses));
    assert_eq!(painted.paint.live.len(), 0);
    let out = text(&painted.buffer);
    assert!(out.contains("▎live_1"), "{out}");
    assert!(!out.contains('╭'), "{out}");
    let ids: Vec<&str> = painted.hits.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["plane.canvas", "plane.item.1", "plane.item.2"]);
}

#[test]
fn thumbnails_draw_a_picture_of_the_component_through_the_renderer() {
    let items = Items::new();
    let mut state = state_at(15.0, 5.0, 0.4);
    let painted = paint_with(&items, &mut state, |plane| plane.thumbnails(&Stub));
    assert_eq!(painted.paint.live.len(), 0, "thumbnails are not live");
    let out = text(&painted.buffer);
    // The item is 12 × 4 on screen; the picture is of the natural 28 × 8 content, drawn
    // unscaled by the stub and clipped to the 10 × 2 content rectangle.
    assert!(out.contains("╭ ● live… ─╮"), "{out}");
    assert!(out.contains("│28x8······│"), "{out}");
    // The plane registers the item's region first; what the picture registers is the
    // renderer's (this stub replays the component's region, clipped).
    let ids: Vec<&str> = painted.hits.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids[..2], ["plane.canvas", "plane.item.1"]);
}

#[test]
fn custom_thumbnail_and_summary_painters_replace_the_defaults() {
    let mut items = Items::new();
    items.custom = Custom::Thumbnail;
    let mut state = state_at(15.0, 5.0, 0.4);
    let painted = paint(&items, &mut state);
    let out = text(&painted.buffer);
    assert!(out.contains("│T10x2"), "{out}");
    items.custom = Custom::Summary;
    let mut state = state_at(15.0, 5.0, 0.2);
    let painted = paint(&items, &mut state);
    let out = text(&painted.buffer);
    assert!(out.contains("SLabel"), "{out}");
    assert!(!out.contains('▎'), "{out}");
}

#[test]
fn unframed_content_fills_its_item() {
    let mut items = Items::new();
    items.framed = false;
    let mut state = state_at(15.0, 5.0, 1.0);
    let painted = paint(&items, &mut state);
    let first = &painted.paint.live[0];
    assert_eq!(first.size, Size::new(30, 10));
    assert!(!text(&painted.buffer).contains('╭'));
}

#[test]
fn far_out_content_is_a_point() {
    let items = Items::new();
    let mut state = state_at(40.0, 5.0, 0.05);
    let painted = paint(&items, &mut state);
    assert_eq!(painted.paint.live.len(), 0);
    let out = text(&painted.buffer);
    assert!(
        out.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)),
        "{out}"
    );
}

#[test]
fn focused_items_draw_a_heavy_frame() {
    let items = Items::new();
    let mut state = state_at(15.0, 5.0, 1.0);
    let painted = paint_with(&items, &mut state, |plane| plane.focused(Some(ItemId(1))));
    assert!(text(&painted.buffer).contains("┏ ● live_1"));
}

#[test]
fn input_routes_through_the_painted_layout() {
    let items = Items::new();
    let mut state = state_at(15.0, 5.0, 1.0);
    let painted = paint(&items, &mut state);
    let live = &painted.paint.live[0];
    assert_eq!((live.x, live.y), (6, 3));
    let mut input = LiveInput::default();
    // A press inside the content: offered at local coordinates, focuses and captures.
    let routed = input.route(
        &mouse(MouseEventKind::Down(MouseButton::Left), 8, 4),
        &items,
        &painted.paint,
    );
    assert_eq!(routed.item, Some(ItemId(1)));
    assert!(routed.consumed() && routed.focus_changed && routed.needs_redraw());
    assert_eq!(input.focused(), Some(ItemId(1)));
    assert_eq!(input.captured(), Some(ItemId(1)));
    // A drag outside the item still goes to it (captured), then the release ends the capture.
    let routed = input.route(
        &mouse(MouseEventKind::Drag(MouseButton::Left), 39, 13),
        &items,
        &painted.paint,
    );
    assert!(routed.consumed());
    let routed = input.route(
        &mouse(MouseEventKind::Up(MouseButton::Left), 39, 13),
        &items,
        &painted.paint,
    );
    assert!(routed.consumed());
    assert_eq!(input.captured(), None);
    // Keys go to the focused item.
    let key = Event::Key(KeyStroke::simple(KeyCode::Down));
    assert!(input.route(&key, &items, &painted.paint).consumed());
    // The wheel goes to the focused item under the pointer.
    assert!(
        input
            .route(
                &mouse(MouseEventKind::ScrollDown, 10, 5),
                &items,
                &painted.paint
            )
            .consumed()
    );
    // The frame is not content: the plane gets it.
    assert!(
        !input
            .route(&mouse(MouseEventKind::Move, 5, 2), &items, &painted.paint)
            .consumed()
    );
    assert_eq!(
        *items.log.borrow(),
        [
            "Down(Left) 2,1",
            "Drag(Left) 33,10",
            "Up(Left) 33,10",
            "key Down",
            "ScrollDown 4,2",
        ]
    );
    // A press on empty plane clears the focus and goes to the plane.
    let routed = input.route(
        &mouse(MouseEventKind::Down(MouseButton::Left), 38, 12),
        &items,
        &painted.paint,
    );
    assert!(!routed.consumed() && routed.focus_changed);
    assert_eq!(input.focused(), None);
    // Unfocused, keys and the wheel go to the plane.
    assert!(!input.route(&key, &items, &painted.paint).consumed());
    assert!(
        !input
            .route(
                &mouse(MouseEventKind::ScrollDown, 10, 5),
                &items,
                &painted.paint
            )
            .consumed()
    );
    assert_eq!(items.log.borrow().len(), 5);
}

#[test]
fn ignored_presses_focus_but_fall_through_and_stale_focus_is_dropped() {
    let mut items = Items::new();
    items.consume = false;
    let mut state = state_at(15.0, 5.0, 1.0);
    let painted = paint(&items, &mut state);
    let mut input = LiveInput::default();
    let routed = input.route(
        &mouse(MouseEventKind::Down(MouseButton::Left), 8, 4),
        &items,
        &painted.paint,
    );
    assert!(!routed.consumed() && routed.focus_changed);
    assert_eq!(input.captured(), None);
    assert_eq!(input.focused(), Some(ItemId(1)));
    // Zoomed out, the item is no longer live: a key drops the focus and goes to the plane.
    let mut far = state_at(15.0, 5.0, 0.4);
    let painted = paint(&items, &mut far);
    let routed = input.route(
        &Event::Key(KeyStroke::simple(KeyCode::Up)),
        &items,
        &painted.paint,
    );
    assert!(!routed.consumed() && routed.focus_changed);
    assert_eq!(input.focused(), None);
    // Non-interactive content and thumbnails receive nothing.
    assert!(
        !input
            .route(
                &mouse(MouseEventKind::Down(MouseButton::Left), 20, 7),
                &items,
                &painted.paint
            )
            .consumed()
    );
}

#[test]
fn a_selected_card_over_live_content_takes_its_cells() {
    let mut items = Items::new();
    // A plain card overlapping item 1's content, selected so it is painted last.
    let id = ItemId(3);
    let mut card = PlaneItem::new(id, WorldRect::new(10.0, 2.0, 12.0, 4.0), "selected");
    card.emphasis = ItemEmphasis::new(ItemRole::Selected);
    items.described.insert(id, card);
    let mut state = state_at(15.0, 5.0, 1.0);
    let painted = paint(&items, &mut state);
    let live = &painted.paint.live[0];
    assert_eq!(live.id, ItemId(1));
    assert_eq!(live.covered, [Rect::new(15, 4, 12, 4)]);
    assert!(!live.contains(Point::new(16, 5)) && live.contains(Point::new(8, 4)));
    // The card's hit region is the topmost one there: the plane selects it.
    let topmost = painted
        .hits
        .iter()
        .rev()
        .find(|(_, area)| area.contains(Point::new(16, 5)))
        .map(|(hit, _)| hit.as_str());
    assert_eq!(topmost, Some("plane.item.3"));
    // A press on the card is the plane's, not the hidden component's.
    let mut input = LiveInput::default();
    let routed = input.route(
        &mouse(MouseEventKind::Down(MouseButton::Left), 16, 5),
        &items,
        &painted.paint,
    );
    assert_eq!(routed.item, None);
    assert!(!routed.consumed() && !routed.focus_changed);
    assert_eq!(input.focused(), None);
    assert_eq!(*items.log.borrow(), Vec::<String>::new());
    // Beside the card the content still takes the press.
    let routed = input.route(
        &mouse(MouseEventKind::Down(MouseButton::Left), 8, 4),
        &items,
        &painted.paint,
    );
    assert_eq!(routed.item, Some(ItemId(1)));
    assert!(routed.consumed());
}

#[test]
fn a_hovered_pill_widened_over_live_content_takes_its_cells() {
    let mut items = Items::new();
    // A pill right of item 1, hovered with a long name: widened leftwards over its content.
    let id = ItemId(4);
    let mut pill = PlaneItem::new(id, WorldRect::new(31.0, 4.0, 4.0, 1.0), "pill");
    pill.expanded_label = Some("a_very_long_pill_name".into());
    pill.emphasis = ItemEmphasis {
        hovered: true,
        ..ItemEmphasis::new(ItemRole::Hovered)
    };
    items.described.insert(id, pill);
    let mut state = state_at(15.0, 5.0, 1.0);
    let painted = paint(&items, &mut state);
    let widened = Rect::new(17, 6, 23, 1);
    assert_eq!(
        painted.paint.expanded,
        [super::ExpandedItem::new(id, widened)]
    );
    // Its hit region covers the widened cells, over the content's.
    assert!(painted.hits.contains(&("plane.item.4".to_owned(), widened)));
    assert!(row(&painted.buffer, 6).contains("a_very_long_pill_name"));
    let live = &painted.paint.live[0];
    assert_eq!(live.covered, [Rect::new(17, 6, 17, 1)]);
    // A press on the widened part is the plane's (its controller hits the expanded pill).
    let mut input = LiveInput::default();
    for x in [17, 20, 33] {
        let routed = input.route(
            &mouse(MouseEventKind::Down(MouseButton::Left), x, 6),
            &items,
            &painted.paint,
        );
        assert!(routed.item.is_none() && !routed.consumed(), "column {x}");
    }
    assert_eq!(*items.log.borrow(), Vec::<String>::new());
    // The row below shows the content again.
    let routed = input.route(
        &mouse(MouseEventKind::Down(MouseButton::Left), 20, 7),
        &items,
        &painted.paint,
    );
    assert_eq!(routed.item, Some(ItemId(1)));
    assert_eq!(*items.log.borrow(), ["Down(Left) 14,4"]);
}

#[test]
fn a_live_item_painted_over_another_takes_its_cells() {
    let mut items = Items::new();
    // Item 2 moved over item 1's right half, on a higher layer.
    if let Some(item) = items.described.get_mut(&ItemId(2)) {
        item.rect = WorldRect::new(20.0, 3.0, 30.0, 10.0);
        item.layer = 1;
    }
    let mut state = state_at(15.0, 5.0, 1.0);
    let painted = paint(&items, &mut state);
    let ids: Vec<ItemId> = painted.paint.live.iter().map(|l| l.id).collect();
    assert_eq!(ids, [ItemId(1), ItemId(2)]);
    assert_eq!(painted.paint.live[0].covered, [Rect::new(25, 5, 9, 6)]);
    assert_eq!(painted.paint.live[1].covered, Vec::<Rect>::new());
    let mut input = LiveInput::default();
    // On item 2's frame (over item 1's content): nobody's content.
    let routed = input.route(
        &mouse(MouseEventKind::Down(MouseButton::Left), 25, 6),
        &items,
        &painted.paint,
    );
    assert!(routed.item.is_none());
    let routed = input.route(
        &mouse(MouseEventKind::Down(MouseButton::Left), 27, 7),
        &items,
        &painted.paint,
    );
    assert_eq!(routed.item, Some(ItemId(2)));
}

#[test]
fn a_lifted_live_item_lays_out_at_its_drawn_size_and_takes_input_there() {
    let items = Items::new();
    let mut state = state_at(15.0, 5.0, 1.0);
    // Item 2 (slot at world x 50, off screen) lifted over item 1, linearly over 200 ms.
    let mut lift = ItemLift::new(TransitionConfig {
        duration: std::time::Duration::from_millis(200),
        easing: bmux_tui::style::Easing::Linear,
        fade: std::time::Duration::ZERO,
    });
    let start = std::time::Instant::now();
    let slot = WorldRect::new(50.0, 0.0, 30.0, 10.0);
    lift.lift(ItemId(2), slot, WorldRect::new(5.0, 1.0, 20.0, 8.0), start);
    // Arrived: world (5, 1) is screen (10, 3); its content is inside the frame.
    let arrived = start + std::time::Duration::from_millis(200);
    let painted = paint_with(&items, &mut state, |plane| {
        plane.lifted(lift.lifted(arrived))
    });
    let ids: Vec<ItemId> = painted.paint.live.iter().map(|l| l.id).collect();
    assert_eq!(ids, [ItemId(1), ItemId(2)], "the lifted item is on top");
    let top = &painted.paint.live[1];
    assert_eq!((top.x, top.y, top.size), (11, 4, Size::new(18, 6)));
    assert!(
        row(&painted.buffer, 4).contains("18x6"),
        "laid out at its drawn size"
    );
    assert!(
        painted.paint.live[0]
            .covered
            .contains(&Rect::new(10, 3, 20, 8).intersection(painted.paint.live[0].clip))
    );
    let mut input = LiveInput::default();
    let routed = input.route(
        &mouse(MouseEventKind::Down(MouseButton::Left), 15, 6),
        &items,
        &painted.paint,
    );
    assert_eq!(routed.item, Some(ItemId(2)));
    assert_eq!(
        items.log.borrow().last().map(String::as_str),
        Some("Down(Left) 4,2")
    );
    // Mid-flight it lays out at the size it is drawn at then, and input follows it.
    let mid = start + std::time::Duration::from_millis(100);
    assert_eq!(lift.rect(mid), Some(WorldRect::new(27.5, 0.5, 25.0, 9.0)));
    let painted = paint_with(&items, &mut state, |plane| plane.lifted(lift.lifted(mid)));
    let top = painted.paint.live.last().unwrap();
    assert_eq!(top.id, ItemId(2));
    assert_eq!((top.x, top.y, top.size), (34, 4, Size::new(23, 7)));
    let mut input = LiveInput::default();
    let routed = input.route(
        &mouse(MouseEventKind::Down(MouseButton::Left), 36, 5),
        &items,
        &painted.paint,
    );
    assert_eq!(routed.item, Some(ItemId(2)));
    assert_eq!(
        items.log.borrow().last().map(String::as_str),
        Some("Down(Left) 2,1")
    );
}

/// An opaque live body (it fills every cell it is given) with a declared revision, counting its
/// paints; `natural` makes it ignore its tight constraints and take that size instead, and
/// `undeclared` leaves its revision to its item's content ([`ItemContent::revision`]).
struct Opaque<'a> {
    id: u64,
    natural: Option<LogicalSize>,
    undeclared: bool,
    paints: &'a std::cell::Cell<usize>,
}

impl Component for Opaque<'_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        let size = self.natural.unwrap_or_else(|| {
            LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or(0),
            )
        });
        LayoutNode::leaf(LayoutId::new(format!("opaque/{}", self.id)), size)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.paints.set(self.paints.get() + 1);
        let width = u16::try_from(layout.size.width).unwrap_or(0);
        let height = u16::try_from(layout.size.height).unwrap_or(0);
        cx.fill(
            LocalRect::new(0, 0, width, height),
            ".",
            Style::new().bg(bmux_tui::style::Color::Blue),
        );
        cx.write_line(
            LocalRect::new(0, 0, width, 1),
            &Line::raw(format!("body {}", self.id)),
        );
    }

    fn revision(&self) -> bmux_tui::component::ComponentRevision {
        if self.undeclared {
            bmux_tui::component::ComponentRevision::default()
        } else {
            bmux_tui::component::ComponentRevision::new(1, self.id)
        }
    }
}

/// Two items with [`Opaque`] bodies, the second ignoring its tight constraints when `natural`;
/// with `by_content`, their contents declare the revisions their bodies leave undeclared.
struct OpaqueItems<'a> {
    described: BTreeMap<ItemId, PlaneItem<'static>>,
    natural: Option<LogicalSize>,
    by_content: bool,
    paints: [&'a std::cell::Cell<usize>; 2],
}

impl PlaneItems for OpaqueItems<'_> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        self.described.get(&id).cloned()
    }

    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        let second = id == ItemId(2);
        let content = ItemContent::component(Opaque {
            id: id.0,
            natural: self.natural.filter(|_| second),
            undeclared: self.by_content,
            paints: self.paints[usize::from(second)],
        });
        Some(if self.by_content {
            content.revision(bmux_tui::component::ComponentRevision::new(1, id.0))
        } else {
            content
        })
    }
}

/// Paint 16 frames of two live items with opaque bodies while the plane pans a column a frame,
/// with the picture cache or without it: the bytes written, each body's paints and the cache
/// counters. With `by_content`, the items' contents declare their bodies' revisions.
fn pan_opaque(
    natural: Option<LogicalSize>,
    by_content: bool,
    cached: bool,
) -> (
    Vec<Vec<u8>>,
    [usize; 2],
    Option<bmux_tui::picture::cache::PictureCacheStats>,
) {
    use bmux_tui::picture::cache::PictureCacheConfig;
    use bmux_tui::terminal::Terminal;

    let paints = [std::cell::Cell::new(0), std::cell::Cell::new(0)];
    let described = [(1, 2.0), (2, 22.0)]
        .into_iter()
        .map(|(i, x)| {
            let id = ItemId(i);
            let item = PlaneItem::new(id, WorldRect::new(x, 2.0, 16.0, 8.0), format!("opaque_{i}"));
            (id, item)
        })
        .collect::<BTreeMap<_, _>>();
    let items = OpaqueItems {
        described,
        natural,
        by_content,
        paints: [&paints[0], &paints[1]],
    };
    let index = PlaneIndex::from_items(items.described.values().map(|item| (item.id, item.rect)));
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let mut terminal = Terminal::new(Vec::new(), VIEW);
    terminal.set_picture_cache(cached.then_some(PictureCacheConfig {
        verify: false,
        ..PictureCacheConfig::DEFAULT
    }));
    let mut written = Vec::new();
    for frame in 0..16_u32 {
        // Both items stay wholly in view while the camera moves.
        let mut state = state_at(20.0 + f64::from(frame % 3), 7.0, 1.0);
        let plane = Plane::new(&items, &index, styles).options(super::PlaneOptions {
            overview: None,
            zoom_control: None,
            ..super::PlaneOptions::DEFAULT
        });
        terminal
            .draw(|cx| {
                let paint = plane.paint(cx, &mut state, VIEW);
                assert_eq!(paint.live.len(), 2, "frame {frame}");
                assert!(
                    paint
                        .live
                        .iter()
                        .all(|live| live.level == DetailLevel::Live),
                    "frame {frame}"
                );
            })
            .expect("drawn");
        written.push(std::mem::take(terminal.writer_mut()));
    }
    (
        written,
        [paints[0].get(), paints[1].get()],
        terminal.picture_cache_stats(),
    )
}

#[test]
fn opaque_bodies_are_drawn_from_the_picture_cache_while_the_plane_pans() {
    let (plain, plain_paints, _) = pan_opaque(None, false, false);
    let (cached, cached_paints, stats) = pan_opaque(None, false, true);
    assert_eq!(plain, cached, "the cache changes no byte written");
    let stats = stats.expect("a cache");
    assert_eq!(plain_paints, [16, 16]);
    // Painted while their pictures warm up, are recorded and confirmed, then drawn.
    assert!(
        cached_paints.iter().all(|&paints| paints <= 4),
        "{cached_paints:?}: {stats:?}"
    );
    assert!(stats.hits >= 24, "{stats:?}");
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
}

#[test]
fn bodies_whose_revision_their_content_declares_are_drawn_from_the_picture_cache() {
    // Laid out to exactly their items' size, with no revision of their own: the content's
    // declared revision keys their pictures.
    let (plain, plain_paints, _) = pan_opaque(None, true, false);
    let (cached, cached_paints, stats) = pan_opaque(None, true, true);
    assert_eq!(plain, cached, "the cache changes no byte written");
    let stats = stats.expect("a cache");
    assert_eq!(plain_paints, [16, 16]);
    assert!(
        cached_paints.iter().all(|&paints| paints <= 4),
        "{cached_paints:?}: {stats:?}"
    );
    assert!(stats.hits >= 24, "{stats:?}");
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
}

#[test]
fn a_body_ignoring_its_constraints_is_drawn_clipped_from_the_picture_cache() {
    // Wider and taller than its item's 14 x 6 content: clipped to the item, and drawn from its
    // picture (keyed by the item and both sizes) while the plane pans.
    let natural = Some(LogicalSize::new(40, 12));
    let (plain, plain_paints, _) = pan_opaque(natural, false, false);
    let (cached, cached_paints, stats) = pan_opaque(natural, false, true);
    assert_eq!(plain, cached, "the cache changes no byte written");
    let stats = stats.expect("a cache");
    assert_eq!(plain_paints, [16, 16]);
    assert!(
        cached_paints.iter().all(|&paints| paints <= 4),
        "{cached_paints:?}: {stats:?}"
    );
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
}

/// Paint 16 frames of two items with [`Opaque`] bodies drawn as thumbnails, the camera at
/// `camera(frame)` (its centre's column and its zoom), with the picture cache (verifying or
/// not) or without it: the bytes written, each body's paints (its recordings) and the cache
/// counters.
fn thumbnails_through(
    camera: impl Fn(u32) -> (f64, f64),
    cache: Option<bool>,
) -> (
    Vec<Vec<u8>>,
    [usize; 2],
    Option<bmux_tui::picture::cache::PictureCacheStats>,
) {
    use bmux_tui::picture::cache::PictureCacheConfig;
    use bmux_tui::terminal::Terminal;

    let paints = [std::cell::Cell::new(0), std::cell::Cell::new(0)];
    let described = [(1, 2.0), (2, 22.0)]
        .into_iter()
        .map(|(i, x)| {
            let id = ItemId(i);
            let item = PlaneItem::new(id, WorldRect::new(x, 2.0, 16.0, 8.0), format!("opaque_{i}"));
            (id, item)
        })
        .collect::<BTreeMap<_, _>>();
    let items = OpaqueItems {
        described,
        natural: None,
        by_content: false,
        paints: [&paints[0], &paints[1]],
    };
    let index = PlaneIndex::from_items(items.described.values().map(|item| (item.id, item.rect)));
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let mut terminal = Terminal::new(Vec::new(), VIEW);
    terminal.set_picture_cache(cache.map(|verify| PictureCacheConfig {
        verify,
        ..PictureCacheConfig::DEFAULT
    }));
    let mut written = Vec::new();
    for frame in 0..16_u32 {
        let (x, zoom) = camera(frame);
        let mut state = state_at(x, 7.0, zoom);
        let plane = Plane::new(&items, &index, styles).options(super::PlaneOptions {
            overview: None,
            zoom_control: None,
            ..super::PlaneOptions::DEFAULT
        });
        terminal
            .draw(|cx| {
                let paint = plane.paint(cx, &mut state, VIEW);
                assert!(paint.live.is_empty(), "frame {frame}: thumbnails, not live");
            })
            .expect("drawn");
        written.push(std::mem::take(terminal.writer_mut()));
    }
    (
        written,
        [paints[0].get(), paints[1].get()],
        terminal.picture_cache_stats(),
    )
}

/// Panning a column a frame at zoom 0.5 (two world units a column).
fn pan_at_half(frame: u32) -> (f64, f64) {
    (f64::from(frame % 3).mul_add(2.0, 20.0), 0.5)
}

/// Zooming in and out a step a frame: the thumbnails' sizes change every frame.
fn zoom_steps(frame: u32) -> (f64, f64) {
    (
        20.0,
        [0.5, 0.55, 0.6, 0.55][usize::try_from(frame % 4).unwrap_or(0)],
    )
}

#[test]
fn thumbnails_are_recorded_once_and_drawn_from_the_picture_cache_while_the_plane_pans() {
    let (plain, plain_paints, _) = thumbnails_through(pan_at_half, None);
    let (cached, cached_paints, stats) = thumbnails_through(pan_at_half, Some(false));
    assert_eq!(plain, cached, "the cache changes no byte written");
    // Without a cache every thumbnail records its body every frame.
    assert_eq!(plain_paints, [16, 16]);
    let stats = stats.expect("a cache");
    // Each body is recorded and confirmed once; its scaled drawing is then replayed as the
    // plane moves, so the source is not even asked for.
    assert!(
        cached_paints.iter().all(|&paints| paints <= 2),
        "{cached_paints:?}: {stats:?}"
    );
    assert!(stats.hits >= 24, "{stats:?}");
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
}

#[test]
fn thumbnails_are_recorded_once_across_zooms() {
    let (plain, plain_paints, _) = thumbnails_through(zoom_steps, None);
    let (cached, cached_paints, stats) = thumbnails_through(zoom_steps, Some(false));
    assert_eq!(plain, cached, "the cache changes no byte written");
    assert_eq!(plain_paints, [16, 16]);
    let stats = stats.expect("a cache");
    // The picture at the natural size is recorded and confirmed once, then drawn through
    // whatever scale each frame's zoom gives.
    assert_eq!(cached_paints, [2, 2], "{stats:?}");
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
}

#[test]
fn verified_thumbnails_record_every_frame_and_find_no_mismatch() {
    for camera in [pan_at_half, zoom_steps] {
        let (plain, _, _) = thumbnails_through(camera, None);
        let (verified, paints, stats) = thumbnails_through(camera, Some(true));
        assert_eq!(plain, verified, "the cache changes no byte written");
        assert_eq!(paints, [16, 16]);
        let stats = stats.expect("a cache");
        assert_eq!(stats.hits, 0, "{stats:?}");
        assert!(stats.confirmed > 0, "{stats:?}");
        assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
    }
}

/// Every item drawn at the plane's size.
const fn one(_: &WorldRect) -> f64 {
    1.0
}

/// Items right of x = 10 drawn at a fifth of the plane's size (far away).
fn receding(rect: &WorldRect) -> f64 {
    if rect.x > 10.0 { 0.2 } else { 1.0 }
}

/// A scale that makes no sense.
const fn nonsense(_: &WorldRect) -> f64 {
    f64::NAN
}

#[test]
fn a_detail_scale_chooses_levels_per_item() {
    let items = Items::new();
    let mut plain = state_at(35.0, 5.0, 1.0);
    let unscaled = paint(&items, &mut plain);
    // A scale of one everywhere changes nothing.
    let mut state = state_at(35.0, 5.0, 1.0);
    let same = paint_with(&items, &mut state, |plane| plane.detail_scale(&one));
    assert_eq!(text(&same.buffer), text(&unscaled.buffer));
    assert_eq!(same.buffer, unscaled.buffer);
    assert_eq!(same.hits, unscaled.hits);
    assert_eq!(same.paint.live, unscaled.paint.live);
    // The far item (right) drawn at a fifth of its size: no longer live, a label; the near
    // one (left) still live. A nonsense scale makes an item a point.
    let mut state = state_at(35.0, 5.0, 1.0);
    let scaled = paint_with(&items, &mut state, |plane| plane.detail_scale(&receding));
    let live: Vec<ItemId> = scaled.paint.live.iter().map(|l| l.id).collect();
    assert_eq!(live, vec![ItemId(1)]);
    assert_eq!(scaled.paint.live[0].level, DetailLevel::Live);
    let mut state = state_at(35.0, 5.0, 1.0);
    let points = paint_with(&items, &mut state, |plane| plane.detail_scale(&nonsense));
    assert_eq!(points.paint.live, Vec::new());
}
